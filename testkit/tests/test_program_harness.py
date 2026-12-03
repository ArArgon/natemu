"""testkit.program_harness: the common run-program options and one invocation reading its settings from the launch file."""
import json
import pathlib
import sys
import types

from testkit import launch, program_harness as ph

# A stand-in for natemu-host: records its argv and prints a one-vCPU report (an exit code of 7 when the program says so).
FAKE = r'''#!{python}
import json, pathlib, sys
pathlib.Path(sys.argv[0] + '.argv').write_text(json.dumps(sys.argv[1:]))
print('s3b: {{"a": 1}}', file=sys.stderr)
print('s3b: {{"a": 2}}', file=sys.stderr)
print(json.dumps({{'stop': 'reached', 'gpr': ['0x1', 2, '0x3']}}))
'''


def _fake(tmp_path):
    f = tmp_path / 'host'
    f.write_text(FAKE.format(python=sys.executable)); f.chmod(0o755)
    return f


def test_options_are_the_common_ones():
    a = ph.options('doc').parse_args(['--fexc', 'f', '--out', 'o', '--launch', 'l.toml'])
    assert (a.fexc, a.out, a.launch, a.host, a.runtime, a.only, a.cpus) == \
        (pathlib.Path('f'), pathlib.Path('o'), pathlib.Path('l.toml'), None, None, None, [1, 2, 4])


def test_run_program_command_line(tmp_path):
    host = _fake(tmp_path)
    a = types.SimpleNamespace(host=host, runtime=tmp_path / 'rt', fexc=tmp_path / 'fexc', launch=tmp_path / 'l.toml')
    r = ph.run_program(a, 'rip 0x1000\n', tmp_path / 'w', extra=[1, '--code-shape'],
                       sets=launch.sets({'debug.pool.enabled': True, 'machine.ram': '4G'}), timeout=30)
    argv = json.loads((tmp_path / 'host.argv').read_text())
    w = tmp_path / 'w'
    assert argv == ['--config', str(tmp_path / 'l.toml'), '--set', 'debug.pool.enabled=true', '--set', 'machine.ram=4G',
                    str(tmp_path / 'rt'), 'run-program', str(tmp_path / 'fexc'), str(w / 'program.txt'), str(w),
                    '1', '--code-shape']
    assert (w / 'program.txt').read_text() == 'rip 0x1000\n' and r.returncode == 0 and r.report['stop'] == 'reached'


def test_a_run_without_a_launch_passes_no_config(tmp_path):
    a = types.SimpleNamespace(host=_fake(tmp_path), runtime='rt', fexc='f')
    ph.run_program(a, '', tmp_path / 'w')
    assert '--config' not in json.loads((tmp_path / 'host.argv').read_text())


def test_gprs_reads_the_report():
    assert ph.gprs({'gpr': ['0x10', 3]}) == [16, 3]


def test_parse_kv_json_takes_the_last_line_with_the_prefix():
    assert ph.parse_kv_json('x\ns3b: {"a": 1}\ns3b: {"a": 2}\ny', 's3b: ') == {'a': 2}
    assert ph.parse_kv_json('nothing', 's3b: ') is None


def test_a_timeout_is_a_run_with_no_report(tmp_path):
    slow = tmp_path / 'slow'
    slow.write_text(f'#!{sys.executable}\nimport time; time.sleep(30)\n'); slow.chmod(0o755)
    r = ph.execute([str(slow)], timeout=0.5)
    assert r.returncode == 'timeout' and r.report is None and 'killed after' in r.stderr


def test_the_case_launch_is_read_for_what_the_script_depends_on(tmp_path):
    from testkit.launchfile import LaunchFile
    lf = tmp_path / 'l.toml'
    LaunchFile({'machine': {'ram': '4G'}, 'debug': {'translation': {'stop_at': 'tail'}}}).save(lf)
    a = types.SimpleNamespace(launch=lf)
    assert ph.ram_bytes(a) == 4 << 30 and ph.setting(a, 'debug.translation.stop_at') == 'tail'
    assert ph.setting(a, 'debug.translation.pic') is None
    none = types.SimpleNamespace(launch=None)
    assert ph.ram_bytes(none) == 2 << 30
    LaunchFile({'machine': {'ram': 0x7ff00000}}).save(lf)
    assert ph.ram_bytes(a) == 0x7ff00000
