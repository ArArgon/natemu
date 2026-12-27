"""The test scripts' layout (tests/README.md): every script under tests/ finds its imports through tests/lib/testenv.py,
refuses to run outside the framework, and each family's `covers` names every tests/ folder its runners reach."""
import ast
import functools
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


def test_a_script_started_by_hand_says_how_to_run_it():
    env = {k: v for k, v in os.environ.items() if k not in ('NATEMU_TESTKIT', 'NATEMU_VMLOCK_HELD')}
    r = subprocess.run([sys.executable, 'tests/system/run_pcid_mutations.py', '--help'], cwd=ROOT, env=env, capture_output=True, text=True)
    assert r.returncode != 0 and 'tools/vmlock.py shared python3 tests/system/run_pcid_mutations.py' in r.stderr, r.stderr


# Scripts a family's harness or rules import into the testkit process itself.
IN_PROCESS = {'programs': ['tests/lib/program_judge.py', 'tests/lib/testenv.py'],
              'fp': ['tests/lib/program_judge.py', 'tests/lib/fp_deviations.py', 'tests/lib/testenv.py']}


@functools.cache
def _reaches(f, roots) -> list:
    """The repository's modules `f` imports and the scripts it starts by path."""
    def find(mod, base):
        for d in (base, *roots):
            p = d / (mod.split('.')[0] + '.py')
            if p.is_file(): return p.resolve()
    text = f.read_text()
    return [p for m in [*_imports(text)] + re.findall(r"['\"/]([a-z0-9_]+)\.py['\"]", text) if (p := find(m, f.parent))]


def _closure(start, roots):
    seen, todo = set(), [start.resolve()]
    while todo:
        f = todo.pop()
        if f in seen: continue
        seen.add(f)
        todo += _reaches(f, tuple(roots))
    return seen


def _imports(text) -> set[str]:
    """The modules the source imports, at its top or inside a function."""
    return {m for n in ast.walk(ast.parse(text)) for m in ([a.name for a in n.names] if isinstance(n, ast.Import) else
            [n.module] if isinstance(n, ast.ImportFrom) and n.module and not n.level else [])}


def _imports_between_scripts(root) -> list[str]:
    """'importer -> imported' for every test script under `root`/tests that another file there imports. A test script is a
    program (`__main__`) or a module of drivers. A driver may import the module that holds its cases and judges, though that has
    a command too (`prepare`, which makes an input); a unit test may import the
    script it tests, and a script of mutations (*_mutations.py) the test it proves."""
    files = {p.stem: p for p in sorted((root / 'tests').glob('*/*.py')) if not p.name.startswith('test_') and p.name != 'conftest.py'}
    suites = [s for f in (root / 'tests').glob('*/family.toml') for s in tomllib.loads(f.read_text()).get('suite', [])]
    drivers = {d.split(':')[0] for s in suites for d in (s.get('driver'), *(c.get('driver') for c in s.get('cases', {}).values())) if d}
    programs = {n for n, p in files.items() if _mains(p)}
    return [f'{p.relative_to(root).as_posix()} -> {files[m].relative_to(root).as_posix()}'
            for n, p in files.items() if not n.endswith('_mutations')
            for m in sorted(_imports(p.read_text()) & (drivers if n in drivers else drivers | programs) - {n})]


def test_no_test_script_imports_another_test_script():
    """What two scripts share is a module of its own: in testkit when it starts, drives or reads natemu, else in tests/lib or
    beside them (tests/README.md)."""
    assert not (bad := _imports_between_scripts(ROOT)), bad


def test_the_check_of_imports_between_scripts_finds_each_kind(tmp_path):
    d = tmp_path / 'tests' / 'fam'; d.mkdir(parents=True)
    (d / 'family.toml').write_text('[[suite]]\ndriver = "cases:C"\n[suite.cases.m]\ndriver = "more:M"\n')
    for name, text in {'main.py': "if __name__ == '__main__': pass", 'cases.py': 'import main, more, shared', 'more.py': '',
                       'shared.py': '', 'run_y.py': 'import shared\ndef f():\n    from main import a', 'helper.py': 'import cases as c',
                       'test_x.py': 'import cases, main'}.items(): (d / name).write_text(text)
    assert _imports_between_scripts(tmp_path) == ['tests/fam/cases.py -> tests/fam/more.py', 'tests/fam/helper.py -> tests/fam/cases.py',
                                                  'tests/fam/run_y.py -> tests/fam/main.py']


def _driver_file(folder, driver) -> pathlib.Path:
    """The driver's module: in the family's own folder, else in another family's (tests/system runs tests/smp's run_slice3_vm)."""
    name = f'{driver.split(":")[0]}.py'
    return own if (own := folder / name).exists() else next((ROOT / 'tests').glob(f'*/{name}'), own)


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
            if 'driver' in suite: reached |= _closure(_driver_file(fam.parent, suite['driver']), roots)
            for spec in suite.get('cases', {}).values():
                if 'driver' in spec: reached |= _closure(_driver_file(fam.parent, spec['driver']), roots)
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
                if m := pat.match(c.get('params', {}).get('name', '')): named.setdefault(m[1], set()).add(m[2])
    assert named, 'no case runs a single unittest class'
    for mod, classes in named.items():
        src = (ROOT / 'tools' / 'fexc' / f'{mod}.py').read_text()
        have = set(re.findall(r'^class (\w+)\(unittest\.TestCase\)', src, re.M))
        assert classes == have, (mod, sorted(have - classes), sorted(classes - have))


# --- a case names what it uses (docs/dev/testing.md, "What a case uses") ---

def _scripts(suite, case) -> list[pathlib.Path]:
    """The repository's Python files the case starts: its driver's, a pytest file (the units harness)."""
    spec = suite.extra.get('cases', {}).get(case, {})
    if suite.driver: return [next((ROOT / 'tests').glob(f'*/{spec.get("driver", suite.driver).split(":")[0]}.py'))]
    return [ROOT / case] if case.endswith('.py') and (ROOT / case).is_file() else []


@functools.cache
def _started(path) -> set[str]:
    """What the file can start: the first word of every list or tuple, and every path to a program in it."""
    tree = ast.parse(path.read_text())
    first = {n.elts[0].value for n in ast.walk(tree) if isinstance(n, (ast.List, ast.Tuple)) and n.elts and isinstance(n.elts[0], ast.Constant)}
    return {w for w in first if isinstance(w, str)} | \
        {n.value for n in ast.walk(tree) if isinstance(n, ast.Constant) and isinstance(n.value, str) and n.value.startswith('/opt/homebrew/')}


# (tool, script) a case can reach by an import without ever starting the tool there; a case that does start it needs an input
# made with the same tool.
ONLY_IMPORTED = {('container', 'tools/reference/ref.py'): 'QEMU user mode, only to seed answers',
                 ('e2fsprogs', 'tools/boot_files.py'): 'the setup helper; its unit tests stub it',
                 ('zstd', 'tests/lib/sample_symbols.py'): 'builds the input kernel-symbols, which needs zstd; reports read that input',
                 ('container', 'testkit/tests/test_inputs.py'): 'stubbed, but for one test that is skipped where its service does not run',
                 ('container', 'testkit/tests/test_layout.py'): 'only this name',
                 ('nasm', 'tests/devices/run_platform.py'): 'its `prepare` command, which makes the input root'}


def test_every_tool_a_case_can_start_is_one_the_framework_checks_for_it():
    import types
    from testkit import family, uses
    sys.path.insert(0, str(ROOT / 'tests' / 'lib'))
    import testenv
    roots = [*testenv.import_roots(), ROOT / 'tools' / 'bench', ROOT / 'tools' / 'bench' / 'smp']
    closure = functools.cache(lambda p: _closure(p, roots))
    programs = {p: t for t, d in uses.tools().items() for e in d.get('programs', []) for p in ([e] if isinstance(e, str) else e)}
    problems = set()
    for fam in family.families():
        for s in fam.suites:
            h = family.harness_for(fam, s)
            for case in s.extra.get('cases', {}) or (h.cases(fam, s) if s.harness == 'units' else []):
                files = set()
                for p in _scripts(s, case):
                    files |= closure(p)
                need = {(t, f.relative_to(ROOT).as_posix()) for f in files for w in _started(f)
                        for t in [programs.get(w)] + [t for t, d in uses.tools().items() if f'opt/{d.get("brew")}/' in w + '/'] if t}
                item = types.SimpleNamespace(fam=fam, suite=s, case=case, variant=family.Variant(()), harness=h, nodeid=case)
                have = set(uses.needed_by([item]))
                problems |= {f'{fam.name}/{s.name}/{case}: {t} ({f})' for t, f in need - set(ONLY_IMPORTED) if t not in have}
    assert not problems, 'add the tool to `uses`: ' + '; '.join(sorted(problems))


def test_no_test_builds_natemu_or_signs_a_program():
    """Every build is testkit's (testkit/artifacts.py), made before the run starts; a script gets it as an argument."""
    bad = [p.relative_to(ROOT).as_posix() for p in sorted((ROOT / 'tests').rglob('*.py')) if _started(p) & {'cargo', 'codesign', 'cc', 'xcrun'}]
    assert not bad, bad


# --- a driver reaches the outside only through ctx (docs/dev/testing.md, "A test driver") ---

def _outside(text: str) -> list[str]:
    """What the source of a driver's module takes from outside `ctx`: options, the environment, processes, fixed paths."""
    out = []
    for n in ast.walk(ast.parse(text)):
        names = [a.name for a in n.names] if isinstance(n, ast.Import) else [n.module or ''] if isinstance(n, ast.ImportFrom) else []
        out += [f'{n.lineno}: {m}' for m in names if m.split('.')[0] in ('argparse', 'subprocess')]
        if isinstance(n, ast.Attribute) and isinstance(n.value, ast.Name) and n.value.id == 'os' and \
                re.match(r'environ|getenv|system|popen|exec|spawn|posix_spawn', n.attr): out.append(f'{n.lineno}: os.{n.attr}')
        if isinstance(n, ast.ImportFrom) and n.module == 'os': out.append(f'{n.lineno}: from os import')
        if isinstance(n, ast.Constant) and isinstance(n.value, str) and re.match(r'(/(Users|tmp|private|opt|usr|var|home)/|~/)', n.value):
            out.append(f'{n.lineno}: {n.value}')
    return out


# Drivers onboarded on 2026-12-22 whose module is still the old script, which starts processes or reads the environment itself.
# Only gets shorter: a script that no longer does leaves the list, and no other may join it.
STILL_OUTSIDE = set("""bench_drivers repmicro_report run_census run_glmark2 run_sampler_cost run_speedometer sampler_check_judge smp_driver switch_report
    run_boot_smoke run_exit_fw run_fw_boot run_fw_gui run_fw_install run_fw_shell run_kut run_l2_iasl run_ovmf run_diag run_interp_natemu""".split())


def test_a_driver_reaches_the_outside_only_through_ctx():
    from testkit import family
    files = {_scripts(s, c)[0] for f in family.families() for s in f.suites if s.driver for c in s.extra['cases']}
    bad = {p.stem: o for p in files if (o := _outside(p.read_text()))}
    assert files and set(bad) <= STILL_OUTSIDE, {n: o for n, o in bad.items() if n not in STILL_OUTSIDE}
    assert STILL_OUTSIDE <= set(bad), f'take off the list: {sorted(STILL_OUTSIDE - set(bad))}'


def test_the_check_of_drivers_finds_each_way_out():
    for text in ('import argparse', 'from subprocess import run', 'import os\nos.environ["X"]', 'import os\nos.getenv("X")', 'from os import environ',
                 'a = "/tmp/x"', 'a = "~/x"', 'import os\nos.system("x")'):
        assert _outside(text), text
    assert not _outside('import os, json\nos.path.join("a", "/dev/vda")\nfrom testkit.driver import Driver')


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
    loop adding arguments, nor the options given to a module's `main`), and not starting a Python script or the compiler (by the list's first element, or what it
    is added to: `py + ['run', '--fexc', f]`)."""
    text = pathlib.Path(path).read_text(errors='replace')
    tree = ast.parse(text)
    parent = {c: n for n in ast.walk(tree) for c in ast.iter_child_nodes(n)}
    adds = lambda n: isinstance(n, ast.Call) and getattr(n.func, 'attr', getattr(n.func, 'id', None)) == 'add_argument'
    skip = set()
    for n in ast.walk(tree):
        if adds(n): skip |= set(ast.walk(n))
        if isinstance(n, ast.Call) and getattr(n.func, 'attr', None) == 'main': skip |= set(ast.walk(n))      # a Python module's own options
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


# --- natemu-host and natemu start at one place each ---

STARTERS = ('testkit/program_harness.py', 'testkit/launch.py')
NOT_A_TEST = {'tools/natemu_run.py': "starts the user's own VMs (tools/workspace), for no test"}
PROCESS = re.compile(r'(subprocess|sp)\.(run|Popen|call|check_call|check_output)|os\.(exec\w+|spawn\w+|posix_spawnp?)|Popen')
NATEMU = re.compile(STARTS.pattern + r'|\b(a|args|o)\.(host|stub)\b|\bprogram_harness\.command\(|\bnatemu_bin\b|\bNatemu\(|\.argv\b(?<!sys\.argv)')
WORDS = ('run-program', 'boot-linux', 'admit-corpus')


def other_starts(path) -> list[int]:
    """Lines that start natemu or natemu-host themselves, or write such a command: a list with one of natemu-host's commands
    outside a call of program_harness, a list with `--config`, a process whose program is a natemu (a name stands for what its
    function, or else the file, gave it)."""
    text = pathlib.Path(path).read_text(errors='replace')
    if not NATEMU.search(text) and '--config' not in text: return []
    tree = ast.parse(text)
    source = ast.unparse
    given, scope = {}, {}

    def scopes(n, at):
        for c in ast.iter_child_nodes(n):
            scope[c] = at
            if isinstance(c, (ast.Assign, ast.AnnAssign)) and c.value:
                for t in c.targets if isinstance(c, ast.Assign) else [c.target]:
                    names, values = (t.elts, c.value.elts) if isinstance(t, ast.Tuple) and isinstance(c.value, ast.Tuple) else ([t], [c.value])
                    for x, v in zip(names, values):
                        if isinstance(x, ast.Name): given.setdefault((at, x.id), []).append(v)
            if isinstance(c, ast.Return) and c.value: given.setdefault((at[:-1], at[-1].name + '()'), []).append(c.value)
            scopes(c, (*at, c) if isinstance(c, ast.FunctionDef) else at)
    scopes(tree, ())

    def programs(n, at, seen=()):
        """The source of what a command's first word can be (behind `/usr/bin/time -lp` and the like)."""
        if isinstance(n, ast.Name) and n.id not in seen:
            have = next((given[at[:k], n.id] for k in range(len(at), -1, -1) if (at[:k], n.id) in given), None)
            for v in have or (): yield from programs(v, at, (*seen, n.id))
            if not have: yield source(n)
        elif isinstance(n, (ast.List, ast.Tuple)):
            if e := next((e for e in n.elts if not isinstance(e, ast.Constant)), None): yield from programs(e, at, seen)
        elif isinstance(n, ast.BinOp): yield from programs(n.left, at, seen)
        elif isinstance(n, ast.IfExp):
            for v in (n.body, n.orelse): yield from programs(v, at, seen)
        elif isinstance(n, ast.Starred): yield from programs(n.value, at, seen)
        elif isinstance(n, (ast.ListComp, ast.GeneratorExp)): yield from programs(n.generators[0].iter, at, seen)
        elif isinstance(n, ast.Call) and source(n.func) in ('str', 'list', 'map') and n.args: yield from programs(n.args[-1], at, seen)
        elif isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and ((), k := n.func.id + '()') in given and k not in seen:
            for v in given[(), k]: yield from programs(v, at, (*seen, k))
        else: yield source(n)
    ours = {x for n in ast.walk(tree) if isinstance(n, ast.Call) and source(n.func).startswith('program_harness.') for x in ast.walk(n)}
    out = set()
    for n in ast.walk(tree):
        if isinstance(n, (ast.List, ast.Tuple)) and n not in ours:
            words = [e.value for e in n.elts if isinstance(e, ast.Constant)]
            if any(w in WORDS for w in words) or '--config' in words and NATEMU.search(source(n)): out.add(n.lineno)
        if isinstance(n, ast.Call) and PROCESS.fullmatch(source(n.func)) and n.args and any(NATEMU.search(p) for p in programs(n.args[0], scope[n])):
            out.add(n.lineno)
    return sorted(out)


def test_natemu_and_natemu_host_start_at_one_place_each():
    files = [p for d in ('tests', 'tools', 'testkit') for p in sorted((ROOT / d).rglob('*.py'))
             if 'third_party' not in p.parts and not p.is_relative_to(ROOT / 'testkit' / 'tests')]
    bad = {rel: at for p in files if (rel := p.relative_to(ROOT).as_posix()) not in (*STARTERS, *NOT_A_TEST) and (at := other_starts(p))}
    assert not bad, f'start natemu-host through testkit.program_harness and natemu through testkit.launch.Natemu: {bad}'
    for f, name in (('program_harness.py', '_host'), ('launch.py', 'Natemu')):        # and there: in one function, one class
        text = (ROOT / 'testkit' / f).read_text()
        starts = [n for n in ast.walk(ast.parse(text)) if isinstance(n, ast.Call) and PROCESS.fullmatch(ast.unparse(n.func))]
        assert len(starts) == {'_host': 2, 'Natemu': 1}[name], (f, [n.lineno for n in starts])


def test_every_way_the_scripts_started_natemu_is_found(tmp_path):
    """The spellings there were before they went through one place, and what must not be taken for one."""
    f = tmp_path / 'x.py'
    for text, found in {
            "subprocess.run(program_harness.command(h, r, f, p, w, l) + ['1'], capture_output=True)": True,
            "def go():\n    cmd = program_harness.command(h, r, f, p, w, l)\n    return subprocess.run(cmd, timeout=30)": True,
            "command = [str(args.host), str(args.runtime)]\ncommand += ['run-program', f]": True,
            "x = [a, b]\nc = ['/usr/bin/time', *x, 'boot-linux']": True,
            "vm = Natemu(b, l, w)\nsubprocess.Popen(vm.argv)": True,
            "def command():\n    return program_harness.command(h)\nsubprocess.run(command(), text=True)": True,
            "subprocess.Popen([args.natemu, *more])": True,
            "cmd = [str(natemu_bin), '--config', f]\nsubprocess.Popen(cmd)": True,
            "def go(h, x):\n    cmd = ['/usr/bin/time', '-lp', str(a.host), *x]\n    subprocess.Popen(cmd)": True,
            "program_harness.start([h, 'unused', 'admit-corpus', d])": False,
            "r = program_harness.start(program_harness.command(h, r, f, p, w))": False,
            "vm = Natemu(b, l, w)\ncmd = [qemu, '-m', a.host]\nsubprocess.Popen(cmd)": False,
            "def f():\n    cmd = program_harness.command(h)\ndef g():\n    cmd = [qemu]\n    subprocess.run(cmd)": False,
            "subprocess.run([sys.executable, *sys.argv])": False,
            "[fexc, '--config', 'X=1']": False}.items():
        f.write_text(text)
        assert bool(other_starts(f)) == found, text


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
    assert flag_launches(ROOT / 'tests/bench/kde_desktop.py') == []         # sample_report.main(['--profile', ...])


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
