"""Result categories beyond pass/fail/skip, and the gate verdict (spec R5.8)."""

# category -> (short letter, word shown with -v)
CATEGORIES = {
    'excluded': ('-', 'EXCLUDED'),
    'not-runnable': ('N', 'NOT RUNNABLE'),
    'stale-lock': ('L', 'STALE LOCK'),
    'build-failure': ('B', 'BUILD FAILURE'),
    'unpreparable': ('U', 'UNPREPARABLE'),
    'reused': ('R', 'REUSED'),
    'unsupported': ('u', 'UNSUPPORTED'),
    'measured': ('M', 'MEASURED'),
    'exclusion-changed': ('C', 'EXCLUSION CHANGED'),
    'known-bug': ('k', 'KNOWN BUG'),                    # testkit/known_bugs.py: reported, never a gate failure
    'known-bug-passed': ('K', 'KNOWN BUG PASSED'),
    'flaky': ('~', 'FLAKY'),                            # failed, then passed on its one rerun (testkit/flaky.py): shown first
    'missing': ('m', 'MISSING'),                        # a check that was due but not reported (crash, hang): fails
    # a driver's checks against checks.lock (testkit/worker.py)
    'unlocked': ('n', 'UNLOCKED'),                      # reported, but no check of its group in the lock: fails
    'duplicate': ('d', 'DUPLICATE'),                    # reported twice: fails
    # campaigns (testkit/harness/campaign.py): a test's own verdict, adjusted by the suite's expected list
    'expected-fail': ('x', 'EXPECTED FAIL'),            # listed in `expected` (with its reason) and failed: not a failure
    'unverified': ('?', 'UNVERIFIED'),                  # ran to the end, but nothing decides it is right: never a pass
    'unexpected-pass': ('X', 'UNEXPECTED PASS'),        # listed in `expected` but passed: fails until the entry goes
    'stale-entry': ('!', 'STALE ENTRY'),                # an `expected`/`flaky` entry naming no test of the image: fails
    'changed': ('c', 'CHANGED'),                        # failed otherwise than its recorded failure (libm32): fails
}
# Fail every run, gate or not: something the selection asked for could not run here, and no other run is to blame
# (not-runnable, the machine being too small or lacking a feature, is not a failure: a gate then passes only when another machine's run covers it or a person accepts it, plugin.accepted_without).
RUN_FAILS = ('stale-lock', 'build-failure', 'unpreparable', 'exclusion-changed')
GATE_FAILS = ('failed', 'error', 'stale-lock', 'build-failure', 'unpreparable', 'exclusion-changed',
              'missing', 'unlocked', 'duplicate', 'unexpected-pass', 'stale-entry', 'changed')


def category(report) -> str | None:
    return dict(getattr(report, 'user_properties', ())).get('testkit')         # a collection error's report has none


def teststatus(report):
    c = category(report)
    if c is None: return None
    if report.when == 'call' or (report.when == 'setup' and report.skipped):
        letter, word = CATEGORIES[c]
        return c, letter, word
    return None


def run_failures(stats: dict) -> list[str]:
    return [f'{len(stats[k])} {k}' for k in RUN_FAILS if stats.get(k)]


def gate_verdict(stats: dict) -> tuple[bool, list[str]]:
    bad = [f'{len(stats[k])} {k}' for k in GATE_FAILS if stats.get(k)]
    return not bad, bad
