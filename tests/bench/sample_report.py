#!/usr/bin/env python3
"""Where a sampled run's vCPUs were (the EL0 sampler, docs/dev/el0-sampler.md chunk 0): reads natemu's
`--profile NAME` files, NAME.samples and NAME.objects (their layout: crates/abi/src/sample.rs), and writes
NAME.report.json and NAME.report.md beside them.

    python3 tests/bench/sample_report.py --profile NAME [--markers FILE] [--perf FILE] [--profile NAME ...]
                                         [--window SECONDS] [--require-place PLACE] [--kernel-symbols TABLE] [--boots BZIMAGE] [--image CPIO]
                                         [-- COMMAND ...]

With `-- COMMAND`, the command runs first (a sampling boot: tools/bench/run.py --sample-us, tests/io/run_io5.py --sample-us)
and the report after it, whatever its exit status; the exit status is the command's when it failed, else the report's.
Each `--profile` may be followed by its own `--markers` (the runner's host-stamped console lines: tools/bench/run.py's
NAME.markers.tsv, run_io5.py's markers-PHASE.tsv; CLOCK_UPTIME_RAW ns, the samples' clock) and `--perf` (natemu's timing
log, for each phase's resident buckets: reported, never a decision, since sampling perturbs them). A missing markers or
perf file is noted, not an error (a boot that failed early).

Per profile, per vCPU and summed, per phase: samples by kind (EL0; EL0 with no place: rung in an earlier stretch of
generated code than the one the bell interrupted, so its PC is a later stretch's (format version 2), with how many stretches
back; resident or host: the bell was pending while the vCPU was outside generated code, `resident_old` of them rung before
every stretch the resident kept; halted: the host found it halted and did not ring), and the EL0 share of both EL0 kinds
(`el0_all`, the one to set beside the guest bucket); EL0 samples (with a place) by place (block, probe, dispatch
slot, head, step, no block, outside), by privilege and code mode (from the block's code context; a dispatcher slot's target
by its RIP where the slot has no context), dispatcher samples by their call test (the target is a return address, is not,
or unknown), the top 50 blocks by (RIP, frame, context) with their objects, the cumulative curve of block samples, the lost
and merged counts, and the measured samples per second. Phases: the whole run; the runner's markers (bench: boot, run1 and
its named phases, between, run2 and its phases, after; io5: each step); the guest's marks on the control port (F9H), each to
the next; and fixed windows (`--window`, default 1 s) as a time series in the JSON.

Fails (exit 1) when a file is missing or malformed, the run did not end (no counters), a vCPU's records in the file differ
from what the host drained, no EL0 sample was recorded, the control port counted an ignored access, or a `--require-place`
place has no sample.

Roles and symbols (the plan's chunk 1): each block sample's word gets its role from the object's records and the A64
patterns (tests/lib/sample_roles.py), and its symbol (tests/lib/sample_symbols.py): kernel samples by the kallsyms of
`--kernel-symbols TABLE` (the framework's kernel-symbols input; a bzImage is read too) with the KASLR slide from the
profile's markers (`--boots BZIMAGE`: the kernel the run booted, which must be the table's), user samples by finding their
blocks' guest bytes in
the binaries of `--image CPIO` (the bench image; without it user samples stay at block level). Per phase: block samples by
role, user and kernel and 64- and 32-bit apart, by group (FEX's body, its flag words, natemu's words, other), the shares
the plan's section-7 rows read (split checks and probes, stack checks, REP string bodies, glibc AVX2/EVEX code, flag words,
load-then-move, the kernel's copy and clear routines, FEX's body on the top 50 blocks), and the top 30 symbols; the top
50 blocks of the whole run with each word's role and count. A sample past the code region of its block's own answer (`beyond`)
is a problem; a block whose only objects are answers served for other RIPs of its frame's page offset (a page match) none
of which reaches its sampled words has no object known (`none`): the frame held other bytes when those were served, and
the block's code came from the pool, from an answer served on another frame."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import struct
import subprocess

import sample_symbols
import sampler_format  # noqa: E402
import sampler_profile  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[2]

def reports(profiles, require, window, kernel_path, image_path, boots) -> list[str]:
    """Each profile's report written beside it (main's options of the same names): the problems, printed too."""
    problems, kernel, image = [], None, None
    try:
        if kernel_path: kernel = sample_symbols.kernel_symbols(kernel_path)
        if kernel is not None and boots and (got := sample_symbols.sha256(boots)) != kernel.bzimage_sha256:
            problems.append(f'symbols: the run booted {boots} (sha256 {got[:16]}), the symbols are of {str(kernel.bzimage_sha256)[:16]}')
        if image_path: image = sample_symbols.Image(image_path)
    except (OSError, RuntimeError, struct.error, subprocess.CalledProcessError) as e:
        problems.append(f'symbols: {e}')
    for p in profiles:
        problems += [f'{pathlib.Path(p["name"]).name}: {x}'
                     for x in sampler_profile.report_one(p['name'], p.get('markers'), p.get('perf'), window, require, kernel, image)]
    for x in problems: print('problem:', x, flush=True)
    return problems


def main(argv):
    command = []
    if '--' in argv:
        i = argv.index('--'); argv, command = argv[:i], argv[i + 1:]
    profiles, require, window, kernel_path, image_path, boots = [], [], 1.0, None, None, None
    it = iter(argv)
    for a in it:
        if a == '--profile': profiles.append({'name': next(it)})
        elif a in ('--markers', '--perf'):
            if not profiles: sys.exit(f'{a} before any --profile')
            profiles[-1][a[2:]] = next(it)
        elif a == '--window': window = float(next(it))
        elif a in ('--kernel-symbols', '--kernel'): kernel_path = next(it)
        elif a == '--boots': boots = next(it)
        elif a == '--image': image_path = next(it)
        elif a == '--require-place':
            place = next(it)
            if place not in sampler_format.PLACES.values(): sys.exit(f'--require-place: one of {", ".join(sampler_format.PLACES.values())}')
            require.append(place)
        else: sys.exit(f'unknown argument {a!r}\n\n{__doc__}')
    if not profiles: sys.exit(__doc__)
    code = 0
    if command:
        print('running:', ' '.join(command), flush=True)
        code = subprocess.run(command, cwd=ROOT).returncode
    problems = reports(profiles, require, window, kernel_path, image_path, boots)
    return code if code else (1 if problems else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main(sys.argv[1:]))
