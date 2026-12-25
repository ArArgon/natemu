"""Subcommand implementations; each module they need is imported on use."""


def dispatch(command: str, args: list[str]) -> int:
    handler = globals().get('cmd_' + command.replace('-', '_'))
    if handler is None:
        print(f'natemu-test {command}: not implemented yet')
        return 2
    if command in OPTIONS and (unknown := set(args) - OPTIONS[command]) or args[:1] in (['-h'], ['--help']) and command in ('lock', 'check-lock'):
        from testkit import __main__        # before anything is deleted or built
        print('\n'.join(l.strip() for l in __main__.__doc__.splitlines() if f'natemu-test {command} ' in l))
        return 0 if {'-h', '--help'} & set(args) else print(f'natemu-test {command}: unknown: {" ".join(sorted(unknown))}') or 2
    return handler(args)


OPTIONS = {'gc': {'--dry-run'}, 'clean': {'--dry-run', '--all-worktrees'}, 'purge': {'--dry-run', '--all-worktrees'}}     # all of each command's


def cmd_xref(args):
    from testkit import xref
    xref.main(args)
    return 0


def cmd_run(args):
    from testkit import precheck, runs
    if precheck.wants_help(args): return 0
    rid = None
    if args[:1] == ['--run-id']: rid, args = args[1], args[2:]
    args = with_default_tier(args)
    if rid is None and precheck.refused(args): return 4     # a submitted run was checked before it was started
    return runs.run(args, rid)


RECORDING = ('TESTKIT_SEED_ANSWERS', 'TESTKIT_SEED_FAILURES')     # runs that record answers instead of judging


def refuse_settings(args, gate=False, recording=False) -> None:
    from testkit import settings
    try:
        if settings.asks(args): settings.refuse(gate, recording)
    except settings.SettingsError as e: raise SystemExit(f'natemu-test: {e}')


def with_default_tier(args):
    """`run` without --tier, --gate or a path selects the affected tier (spec R6.1). A gate that would record answers
    (RECORDING set) is refused: such a run reports what it records as unverified and could bless a regression."""
    import os
    refuse_settings(args, '--gate' in args)         # the plugin refuses too; here `submit` answers at once
    if '--gate' in args and (rec := [v for v in RECORDING if os.environ.get(v)]):
        raise SystemExit(f'natemu-test: {" and ".join(rec)} set: a recording run is never a gate (docs/dev/testing.md)')
    if any(a.startswith('--tier') or a == '--gate' for a in args): return args
    if any(not a.startswith('-') and os.path.exists(a.split('::')[0]) for a in args): return args
    return ['--tier', 'affected', *args]


def cmd_submit(args):
    from testkit import precheck, runs
    if precheck.wants_help(args): return 0
    args = with_default_tier(args)
    if precheck.refused(args): return 4
    print(runs.submit(args))
    return 0


def cmd_status(args):
    from testkit import runs
    print(runs.status(args[0] if args else None))
    return 0


def cmd_wait(args):
    from testkit import runs
    if not args: print('natemu-test wait RUN'); return 2
    return runs.wait(args[0])


def cmd_prepare(args):
    """Build and fetch everything a selection needs (same selection as `run`), run nothing (spec R14.4)."""
    from testkit import precheck, runs
    if precheck.wants_help(args): return 0
    args = with_default_tier(args)
    if precheck.refused(args): return 4
    return runs.run(args + ['--testkit-prepare-only'])


def cmd_gc(args):
    from testkit import cache, clean
    import pathlib
    from testkit import paths
    import json
    roots = set()
    for f in (paths.state_dir() / 'used').glob('*'):
        rec = json.loads(f.read_text())
        if pathlib.Path(rec['worktree']).exists(): roots |= {pathlib.Path(p) for p in rec['paths']}
    dry = '--dry-run' in args
    deleted = cache.gc(cache.cap_bytes(), roots, dry)
    print(f'{"would delete" if dry else "deleted"} {len(deleted)} entries, {len(clean.drop_build_folders(dry))} unused cargo folders')
    return 0


def cmd_clean(args):
    from testkit import clean
    return clean.clean(dry='--dry-run' in args, all_worktrees='--all-worktrees' in args)


def cmd_purge(args):
    from testkit import clean
    return clean.clean(dry='--dry-run' in args, purge=True, all_worktrees='--all-worktrees' in args)


def cmd_replay(args):
    from testkit.sched import replay
    return replay.main(args)


def cmd_compare(args):
    from testkit import checks
    return checks.main(args)


def cmd_times(args):
    from testkit import timings
    return timings.main(args)


def cmd_bench(args):
    from testkit import metrics
    return metrics.main(args)


def cmd_lock(args):
    """List the checks of each driver's cases in checks.lock (testkit/groups.py); build each deterministic suite's input, seed its
    answers, write tests.lock (spec R2.3, R2.8)."""
    import pathlib
    from testkit import family, lock
    if not args: print('natemu-test lock FAMILY_DIR [SUITE ...] | FAMILY_DIR --from-run RUN [RUN ...]'); return 2
    refuse_settings(args, recording=True)
    fam = family.load(pathlib.Path(args[0]).resolve() / 'family.toml')
    if args[1:2] == ['--from-run']: return lock_answers(fam, args[2:])
    want = set(args[1:])
    from testkit import groups
    if bad := groups.lock_family(fam, want): return bad
    if not any(s.kind == 'deterministic' and (not want or s.name in want) for s in fam.suites): return 0
    data = lock.read(fam)
    for suite in fam.suites:
        if suite.kind != 'deterministic' or (want and suite.name not in want): continue
        h = family.harness_for(fam, suite)
        print(f'seeding {fam.name}/{suite.name} ...', flush=True)
        data.setdefault('suite', {})[suite.name] = h.seed(fam, suite)
        data.setdefault('input', {})[suite.input] = {'fingerprint': lock.fingerprint_input(fam, suite.input),
                                                    'output': data['suite'][suite.name]['input']}
        s = data['suite'][suite.name]
        print(f'  {len(s["cases"])} cases, {sum(1 for a in s["cases"].values() if not a)} without an answer, '
              f'{sum(len(v) for v in s.get("excluded", {}).values())} exclusions')
    lock.write(fam, data)
    return 0


def lock_answers(fam, runs) -> int:
    """The family's QEMU answers ([answers] in tests.lock) from seeding runs (TESTKIT_SEED_ANSWERS=1): every case's log
    under <run>/answers. An answer that differs from the locked one is an error, not an update: delete the stale entry."""
    import json, pathlib, sys
    from testkit import lock, paths
    sys.path.insert(0, str(paths.repo_root() / 'tools' / 'reference'))
    import answers
    mine = {c for s in fam.suites for c in s.extra.get('cases', {})}
    logs = []
    for r in runs:
        d = pathlib.Path(r) if '/' in r else paths.runs_dir() / r
        got = sorted(p for p in (d / 'answers').glob('*.jsonl') if p.stem in mine)
        if not got: print(f'{d}: no answer logs for {fam.name} (was it run with TESTKIT_SEED_ANSWERS=1?)'); return 2
        logs += got
    dropped = []
    new = answers.build_lock([str(p) for p in logs], dropped)
    data = lock.read(fam)
    old, sets = data.get('answers', {}), data.get('repro', {})
    bad = [k for k, e in new.items() if k in old and old[k]['sha256'] != e.sha256]
    if bad:
        print(f'{len(bad)} answers differ from the locked ones (delete them from tests.lock to reseed): {bad[:5]}'); return 1
    for k, e in new.items():
        old[k] = {'sha256': e.sha256, **({'value': e.value} if e.value is not None else {}),
                  **({'aux': json.dumps(e.aux, sort_keys=True, separators=(',', ':'))} if e.aux else {}),
                  'repro': answers.share_repro(e.repro, sets)}
    data['answers'], data['repro'] = old, sets
    lock.write(fam, data)
    print(f'{fam.name}: {len(new)} answers from {len(logs)} logs ({sum(e.value is not None for e in new.values())} inline), '
          f'{len(dropped)} provisional ones left out (seeds differ); {len(old)} in the lock')
    return 0


def cmd_check_lock(args):
    import pathlib
    from testkit import family, lock
    fams = [family.load(pathlib.Path(a).resolve() / 'family.toml') for a in args] if args else family.families()
    probs = []
    from testkit import groups
    for fam in fams:
        probs += sum(groups.check_lock(fam), [])
        for s in fam.suites:
            if s.driver: continue
            h = family.harness_for(fam, s)
            if s.kind == 'deterministic' and hasattr(h, 'lock_status'):
                from testkit.harness import programs
                probs += lock.check(fam, lambda suite: (programs.sources(), programs.qemu_pin()))
                break
    for p in probs: print(p)
    return 1 if any('stale' in p or 'missing' in p or 'collapsed' in p or 'seeded by' in p for p in probs) else 0
