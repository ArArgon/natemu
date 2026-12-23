import json, os, pathlib, signal, time

from testkit.harness import CaseResult, Requirement
from testkit.resources import Unpreparable


class Sleep:
    def cases(self, fam, suite): return [f'c{i}' for i in range(suite.params['n'])]

    def requirements(self, fam, suite, variant):
        return [Requirement('resource', suite.params['resource'])] if 'resource' in suite.params else []

    def resolve(self, req):
        raise Unpreparable(req.name, 'http://127.0.0.1:9/x: connection refused')

    def run(self, batch, config):
        out = {}
        for it in batch:
            if it.case == it.suite.params.get('die'): os.kill(os.getpid(), signal.SIGKILL)
            if it.suite.params.get('vm'):          # a stand-in for natemu: its own session, stopped by campaign's handler
                import subprocess
                from testkit.harness import campaign
                p = subprocess.Popen(['sleep', '300'], start_new_session=True)
                campaign._LIVE.add(p); campaign._on_term(); campaign._record_group(p, 'sleep')
                pathlib.Path(os.environ['HOLD_PID']).write_text(str(p.pid))
            if it.suite.params.get('script'):      # a benchmark's script: its natemu has its own session, and nothing in it handles SIGTERM
                import subprocess, sys
                subprocess.run([sys.executable, '-c', 'import os, pathlib, subprocess\n'
                                'p = subprocess.Popen(["sleep", "300"], start_new_session=True)\n'
                                'pathlib.Path(os.environ["HOLD_PID"]).write_text(str(p.pid)); p.wait()'])
            t0 = time.time(); time.sleep(it.suite.params['seconds']); t1 = time.time()
            if log := os.environ.get('SLEEP_LOG'):
                with open(log, 'a') as f:
                    f.write(json.dumps([t0, t1, it.suite.needs.exclusive, it.suite.needs.cores, os.environ.get('RUN_TAG')]) + '\n')
            out[it.nodeid] = CaseResult('passed')
        return out


class Outcomes:
    """Cases with every outcome the summary and checks.jsonl tell apart."""
    def cases(self, fam, suite): return ['flaky', 'known', 'new', 'good']

    def run(self, batch, config):
        from testkit.harness import SubResult as S
        two = {'attempts': 2}
        r = {'flaky': CaseResult('passed', 'failed, then passed on its one rerun (why): c\nfirst attempt: exit 1; log A\nrerun: exit 0; log B',
                                 category='flaky', sub=[S('c', 'passed', 'bang', category='flaky', record=two), S('d', 'passed')], record=two),
             'known': CaseResult('failed', 'exit 1', sub=[S('c', 'failed', 'boom')]),
             'new': CaseResult('failed', 'exit 1', sub=[S('c', 'failed', 'boom\nnew')]),
             'good': CaseResult('passed')}
        return {it.nodeid: r[it.case] for it in batch}
