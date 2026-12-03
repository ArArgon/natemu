# tests/

Everything here runs through `tools/natemu-test` ([docs/dev/testing.md](../docs/dev/testing.md)).

- **`tests/<family>/`**: one test family. `family.toml` declares its suites and cases, `tests.lock` holds its locked
  answers, and the folder holds the scripts its cases run (`run_*.py`), what only those scripts use (`*_expected.py`
  models, judges), and their unit tests (`test_*.py`, run by the `unit` family).
- **`tests/lib/`**: test logic that more than one family uses (`run_slice1_vm.py`, `io_common.py`, the answer caches,
  the shared expected models), with their unit tests. It starts no process: natemu, natemu-host and the processes around
  them start through `testkit`.
- **`testkit/`** (beside `tests/`): the framework, and the plumbing scripts share: `launch` (start natemu from a launch
  file), `program_harness` (natemu-host `run-program`), `results` (the case's `results.json`), `control_client` (the
  control socket), `guest_userland` (the benchmarks' initramfs), `boot_timing` (timed boots).
- **`tools/`** keeps the development tools: `natemu-test`, the compiler (`tools/fexc`), the reference supplier
  (`tools/reference`), the models (`tools/models`), the benchmarks' and campaigns' image builders (`tools/bench`,
  `tools/correctness`, `tools/io`), `check_setup.py`, `vmlock.py`, `raw_root.py`.

## The scripts refuse to run by hand

Every script here starts with one line that imports `tests/lib/testenv.py`. That puts `tests/lib`, every family folder,
`tools` and `tools/reference` on the import path, so a script finds what it shares with other families wherever it
lives. Run as a program, a script first calls `testenv.require_framework(__file__)`:

- A script a suite runs only starts under `tools/natemu-test`, which queues its VMs, gives it the framework's inputs and
  locked answers, and judges it. Started by hand, it says which command runs it, for example
  `tools/natemu-test run tests/faults -k i5c --keep-outputs`. The case's log starts with the exact command and the
  settings the framework gave it.
- A script no suite runs (the mutation checks in `tests/system`, the I/O measurements and diagnostics in `tests/io`) starts only under `python3 tools/vmlock.py
  shared|exclusive python3 tests/...`, which queues it with the framework's work.

Importing a script, as the unit tests do, is never refused.

## Adding a script

Put it in the folder of the family whose cases run it, or in `tests/lib` if several families import it. Start it with the
same import line as its neighbours, and call `testenv.require_framework(__file__)` first thing under
`if __name__ == '__main__':`. If another family's runners reach it (by import or by path), add its folder to that
family's `covers`. A script that starts natemu or natemu-host takes the case's launch file (`--launch {launch}`, declared
in `family.toml` under `[suite.launch]` or `[suite.cases.<n>.launch]`) and starts natemu through `testkit.launch` (or
natemu-host through `testkit.program_harness`), overriding only what it decides at run time, never with a command line
of flags or `NATEMU_*` setting variables of its own: natemu reads none ([A case's
launch](../docs/dev/testing.md#a-cases-launch)). Shared plumbing (starting and stopping a VM, cleaning its serial output,
writing results, talking to the control socket) belongs in `testkit/`, not in a script, and `tests/lib` keeps only test
logic. A script reads its inputs only from the framework's cache (the input root the framework gives it), never from a
folder prepared by hand. `testkit/tests/test_layout.py` checks all of this.
