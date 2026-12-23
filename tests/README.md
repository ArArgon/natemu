# tests/

Everything here runs through `tools/natemu-test` ([docs/dev/testing.md](../docs/dev/testing.md)).

- **`tests/<family>/`**: one test family. `family.toml` declares its suites and cases, `tests.lock` holds its locked
  answers and `checks.lock` the names of its drivers' checks, and the folder holds its drivers
  ([docs](../docs/dev/testing.md#a-test-driver)), what only they use (cases and judges, often in a `run_*.py`;
  `*_expected.py`: models), and their unit tests (`test_*.py`, run by the `unit` family).
- **`tests/lib/`**: test logic that more than one script uses (`program_judge.py`, `io_common.py`, the answer caches,
  the shared expected models, `netboot_guest` (the device tests' initramfs), `perf_log` and `sampler_*` (natemu's timing log and
  samples read back)), with their unit tests. It starts no natemu or natemu-host: they and the processes around them start
  through `testkit`.
- **`testkit/`** (beside `tests/`): the framework, and the plumbing scripts share: `launch` (start natemu from a launch
  file), `program_harness` (natemu-host `run-program`), `results` (a check's outcomes, the kernel lines no Linux guest
  may print), `control_client` (the control socket), `guest_userland` (the benchmarks' initramfs), `boot_timing` (timed
  boots), `guest_boot` (one benchmark boot under natemu, QEMU or KVM), `cloud_image` (the Debian cloud image, logged in
  on its console), `pty_session` (a VM typed to on a pty), `control_vm` (a VM driven over the control socket),
  `guest_files` (files a guest fetches from this Mac), `qemu_machine` (the QEMU controls' board and CPU).
- **`tools/`** keeps the development tools: `natemu-test`, the compiler (`tools/fexc`), the reference supplier
  (`tools/reference`), the models (`tools/models`), the benchmarks' and campaigns' image builders (`tools/bench`,
  `tools/correctness`, `tools/io`), `check_setup.py`, `vmlock.py`, `raw_root.py`.

A test script holds one test's own logic and imports no other test script (`testkit/tests/test_layout.py` checks it); what two
scripts share goes into one of the modules above. Not counted: a driver importing the module of its cases and judges, a unit
test the script it tests, and a script of mutations (`*_mutations.py`) the test it proves.

## How the code here starts

A test is a class, a [driver](../docs/dev/testing.md#a-test-driver), which `family.toml` names; the framework imports it
and calls it in a process of its own. Program lists, the campaigns' parts, unit tests and `system/hvf_asid.py` have a
`harness` instead. `tests/lib/testenv.py`, imported by the first line of code of nearly every file here, puts
`tests/lib`, every family folder, `tools` and `tools/reference` on the import path. No test is a program. The few
programs left start with `testenv.require_framework(__file__)` and say how to run them:

- the preparations of inputs (`run_*.py prepare`), which `testkit/inputs.py` runs;
- the mutation checks in `tests/system` and the hand tools (`run_io5.py profile`, the reports of `tests/bench`,
  `interp/write_interp_cases.py`): under `python3 tools/vmlock.py shared|exclusive python3 tests/...`, which queues them with
  the framework's work.

Importing a script, as the unit tests do, is never refused.

## Adding a test

An x86 instruction's test is a program in a corpus: [Adding a test for an instruction](../docs/dev/testing.md#adding-a-test-for-an-instruction).
For anything else:

1. **Write the driver** in the folder of the family it belongs to: a `Driver` class with `groups` (what there is to
   check) and `judge` or `run` (the verdicts). `system/icebp.py` is a short one for small programs, `io/net_linux.py` a
   short one that boots a guest. Its first import is the `testenv` line, copied from either.
2. **Name it in `family.toml`**: a `[[suite]]` with `driver = "MODULE:CLASS"`, `uses` (all it needs from outside) and,
   if it starts natemu, `launch` (natemu's settings), and a `[suite.cases.<name>]` per case. The driver sets only what
   it decides at run time; natemu reads no environment variables. Give a case `smoke = true`, or a number of checks, if
   a quick sample is useful.
3. **List its checks**: `tools/natemu-test lock tests/<family> <suite>` writes `checks.lock`. The first time it builds
   natemu and the compiler, which takes minutes.
4. **Run it**: `tools/natemu-test run tests/<family> -k <suite>`. Then show that each new check can fail: once against a wrong
   input or a reverted fix.
5. **Commit** the driver, `family.toml` and `checks.lock` together.

What several families use goes into `tests/lib`; plumbing (starting a VM, its serial output, the control socket) into
`testkit/`. If another family's drivers reach a file, add its folder to that family's `covers`. Inputs come only from the
framework's cache, never from a folder prepared by hand. `testkit/tests/test_layout.py` checks these rules.

## Moving a test from the old form

On a branch from before December 23, 2026 a test is a script with a `main()`, which a case started by its `argv` line.
After merging `main` into such a branch:

- `main()` and its `argparse` options become a driver class: options that differ between cases are its `Params`, set by
  `params` in `family.toml`; the loop over the cases becomes `groups`; what `results.json`, the exit status or a
  `judge = "MODULE:FUNCTION"` decided becomes the `Check`s of `judge` or `ctx.check`.
- The case's `argv` and `judge` lines and the suite's `harness` go away. `{fexc}` and inputs become names in `uses`, reached with
  `ctx.need`; `{out}` is `ctx.out`; `{launch}` with `{natemu_stub}` is `ctx.natemu`, with `{natemu_host}` `ctx.program`.
- Then `tools/natemu-test lock tests/<family>`: the diff of `checks.lock` must show only the checks the branch adds, renames
  or removes.
