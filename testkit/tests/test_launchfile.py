"""Launch tables in family.toml (testkit.launchfile): merge, render, and the errors a case reports before it starts."""
import pathlib
import tomllib
from types import SimpleNamespace as NS

import pytest

from testkit import family, launchfile
from testkit.harness import runner


def _family(tmp_path, text):
    d = tmp_path / 'tests' / 'f'; d.mkdir(parents=True)
    (d / 'family.toml').write_text('[family]\nname = "f"\n' + text)
    family.load.cache_clear()
    return family.load(d / 'family.toml')


def test_merge_replaces_arrays_and_merges_tables():
    base = {'machine': {'ram': '2G', 'vcpus': 1}, 'disk': [{'id': 'a', 'path': 'a.raw'}, {'id': 'b', 'path': 'b.raw'}]}
    over = {'machine': {'vcpus': 4}, 'disk': [{'id': 'c', 'path': 'c.raw'}]}
    assert launchfile.merge(base, over) == {'machine': {'ram': '2G', 'vcpus': 4}, 'disk': [{'id': 'c', 'path': 'c.raw'}]}
    assert base['machine']['vcpus'] == 1                                  # the inputs are not changed


def test_exact_matrix_placeholder_takes_the_type():
    table = {'machine': {'vcpus': '{vcpus}'}, 'engine': {'fp': '{fp}', 'fexc': '{fexc}'},
             'boot': {'kernel': {'cmdline': 'console=ttyS0 nr={vcpus}'}}, 'disk': [{'id': 'r', 'path': '{out}/r.raw'}],
             'debug': {'translation': {'check_reuse': '{reuse}'}}}
    v = family.Variant((('engine.fp', 'accurate'), ('machine.vcpus', 4), ('x.reuse', True)))
    got = launchfile.render(table, {'fexc': '/b/fexc', 'out': pathlib.Path('/o')}, launchfile.matrix_values(v))
    assert got == {'machine': {'vcpus': 4}, 'engine': {'fp': 'accurate', 'fexc': '/b/fexc'},
                   'boot': {'kernel': {'cmdline': 'console=ttyS0 nr=4'}}, 'disk': [{'id': 'r', 'path': '/o/r.raw'}],
                   'debug': {'translation': {'check_reuse': True}}}
    with pytest.raises(launchfile.LaunchError):
        launchfile.matrix_values(family.Variant((('engine.fp', 'fast'), ('other.fp', 'x'))))


def test_unknown_placeholder_is_a_collection_error(tmp_path):
    fam = _family(tmp_path, '''[[suite]]
name = "s"
kind = "judged"
harness = "runner"
[suite.launch]
machine = { vcpus = "{vcpu}" }
[suite.cases.typo]
argv = ["tests/f/run_x.py", "--launch", "{launch}"]
[suite.cases.nolaunch]
argv = ["tests/f/run_x.py"]
''')
    s = fam.suite('s')
    place = family.Placement(True)
    why = runner.HARNESS.launch_error(fam, s, 'typo', family.Variant(()), place)
    assert why == 'unknown placeholder {vcpu} in the launch table'
    fam = _family(tmp_path / 'b', '''[[suite]]
name = "s"
kind = "judged"
harness = "runner"
[suite.cases.c]
argv = ["tests/f/run_x.py", "--launch", "{launch}"]
''')
    assert 'no launch table' in runner.HARNESS.launch_error(fam, fam.suite('s'), 'c', family.Variant(()), place)


def test_placement_settings_without_a_launch_table_are_refused():
    suite = NS(launch={})
    with pytest.raises(launchfile.LaunchError, match='debug.translation.hide_features'):
        launchfile.case_launch(suite, {'argv': []}, {'debug.translation.hide_features': ['afp']})
    assert launchfile.case_launch(suite, {'argv': []}, {}) is None
    got = launchfile.case_launch(NS(launch={'machine': {'vcpus': 1}}), {}, {'debug.translation.hide_features': ['afp']})
    assert got == {'engine': {'compile_cache': '{compile_cache}'}, 'machine': {'vcpus': 1},
                   'debug': {'translation': {'hide_features': ['afp']}}}


def test_placement_and_case_setting_the_same_key_is_refused():
    suite = NS(launch={'machine': {'vcpus': 1}})
    spec = {'launch': {'debug': {'translation': {'hide_features': []}}}}
    with pytest.raises(launchfile.LaunchError, match='sets debug.translation.hide_features'):
        launchfile.case_launch(suite, spec, {'debug.translation.hide_features': ['afp']})


def test_a_case_may_turn_the_framework_cache_off():
    t = launchfile.case_launch(NS(launch={}), {'launch': {'engine': {'compile_cache': 'off'}}}, {})
    assert launchfile.render(t, {'compile_cache': '/c'}, {}) == {'engine': {'compile_cache': 'off'}}
    t = launchfile.case_launch(NS(launch={'machine': {'vcpus': 2}}), {}, {})
    assert launchfile.render(t, {'compile_cache': '/c'}, {})['engine'] == {'compile_cache': '/c'}
