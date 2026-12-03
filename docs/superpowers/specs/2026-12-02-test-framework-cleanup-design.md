# Test framework clean-up: launch files first, shared utilities

Status: approved by the owner, December 2, 2026. Usability milestone (MU), December 2, 2026.

## Why

The test scripts are hard to read and change because each one carries its own copy of the same plumbing. A survey of the
157 scripts the families run (December 2, 2026: each script classified from its docstring, functions and family entry)
found:

- natemu is started three ways: the `natemu` command with hand-built flags (about 38 scripts pass `--kernel` themselves;
  9 use `--config`), `natemu-host run-program` with a program description (44), `natemu-host boot-linux` (13).
- Launch-and-judge code is copy-pasted: the disk and network runners (`run_virtio_rng.py`, `run_virtio_block.py`,
  `run_io_matrix.py`, `run_net_linux.py`) each build the command, start it in a process group with a timeout, stop the
  group, read and clean the serial log, check `Power(1)` and the same forbidden kernel lines, and write results. Three
  boot-timing benchmarks (`tools/bench/boot.py`, `fwboot.py`, `run.py`) are copies of one harness.
- About 30 `run-program` scripts in `tests/system` and `tests/smp` repeat the same option parsing, build, invocation,
  state parsing and results writing (`driver()`, `gprs()`, `execute()`, `_parse_kv_json`, `_hooks`, `_clean_env`).
- Four control-socket drivers with their own screenshot logic (`run_fw_shell.py`, `run_fw_gui.py`, `run_control.py`,
  `run_display.py`); two initrd builders copied from `guest_userland.py` (`run_glmark2.py`, `run_desktop.py`); results
  files in several shapes, which `testkit/harness/runner.py` reads through per-shape adapters.
- 19 Python files no family, script or launcher references.

Only about 12 scripts could become pure TOML; the rest generate guest code or compute expected state and stay Python.
So the clean-up is about launch description and shared code, not about replacing scripts with TOML.

## Goals

- **A natemu launch in a test is a TOML launch file** (natemu's own format, `docs/guide/configuration.md`) started with
  `natemu --config FILE`. Command-line flags are discouraged: no new script builds them, and existing ones move off them.
- A case's fixed launch settings are declared in its `family.toml` entry, where the case is declared.
- **natemu reads no environment variables** (owner, December 2: "get rid of them and put those knobs to debug params";
  "even thinking about removing env var supports"). Every knob is a key in the launch file, and both binaries,
  `natemu` and `natemu-host`, take the same file.
- One shared module per piece of repeated plumbing, used by every script that needs it.

## Non-goals

- The framework's own environment to scripts (`NATEMU_RAW_ROOT`, `NATEMU_ANSWERS`, ...): "completely" means the
  natemu binaries (owner, December 2); the framework's variables stay.
- Rewriting what a procedural script checks, or turning procedural scripts into TOML.
- Moving or reorganising `tools/` beyond deleting dead files.
- Making the gate faster (a separate item, after a measured profile of where its time goes).

## Anti-goals

- A migrated test that checks less than before, or whose locked answers or expectations change.
- Two launch styles kept side by side indefinitely: the allowance for flag-built launches only shrinks, to zero.
- A shared module that grows options for every caller's special case instead of leaving those in the caller.

## Approaches considered

1. **Launch settings in `family.toml` (chosen).** The case entry holds a `launch` table in natemu's config format; the
   framework writes it to the case's output folder and passes its path. Settings are visible where the case is declared,
   and a script that only boots and checks needs no launch code.
2. **A shared Python helper only.** Scripts keep deciding their launch in code, through one helper that writes the file.
   Less framework change, but the settings stay hidden in scripts. Not taken: the framework passes the TOML; scripts
   only override the settings they compute at run time.
3. **Moving natemu's own knobs (env vars, `natemu-host`) into the config file too (chosen, owner December 2).** Without
   it, test hooks stay environment variables beside the launch file and every script moves twice. Changes natemu, so it
   needs the gate.

## Design

### natemu without environment variables

Today natemu's Rust code reads about 65 `NATEMU_*` variables: about 10 are deprecated duplicates of launch-file keys
(`NATEMU_FP`, `NATEMU_POOL`, `NATEMU_PERF_LOG`, ...), about 50 have no key at all (test hooks such as
`NATEMU_STOP_TEST`, `NATEMU_PIC_TEST`, `NATEMU_LOW_CR3`; tuning such as `NATEMU_PCID_SLOTS`, `NATEMU_STORE_CODE_LIMIT`;
experiment leftovers such as `NATEMU_REPLAY*`), and `natemu-host` takes its RAM, placement and exit log from variables.

- Every knob still used becomes a key under `[debug]` in the launch file, test hooks included, grouped by the part of
  natemu it acts on (owner, December 2: "make it organized: debug.xx"): `debug.translation`, `debug.store`,
  `debug.pool`, `debug.pcid`, `debug.memory`, `debug.io`, `debug.fp`, `debug.run` (watchdog, inspect, perf log, exit
  log). A test hook sits in the group of what it disturbs, named for what it does (`debug.translation.stop_at`, not
  `STOP_TEST`). The existing flat `[debug]` keys (`pool`, `check_reuse`, `page_currency`, `writable_on_read`,
  `perf_log`, `inspect`, `watchdog`) move into their groups too, so there is one scheme. Each key is documented in
  `docs/guide/configuration.md` with what it does and its default; a one-off change goes through
  `--set debug.GROUP.KEY=VALUE`. The exact names and groups are fixed in the plan, with the old variable or key next to
  each.
- The launch file is read once into one settings structure that is passed to the code that needs it; no `env::var`
  remains for settings in `crates/`.
- Knobs no test, benchmark or documented procedure uses (the experiment leftovers) are deleted, not ported.
- Debug settings are hidden from users (owner, December 2): `natemu --help` and `docs/guide/configuration.md` show only user settings, plus one line saying where the debug settings are.
  The debug-only flags (`--page-currency`, `--writable-on-read`, `--fault-around`, `--pool`, `--check-reuse` and the
  like) are removed; those settings are reached through the file or `--set`. Each debug key is declared once in code
  (name, type, default, one-line description); the parser and `natemu --help-debug` (which prints the table, the only
  listing) come from that declaration; `docs/guide/configuration.md` says in one line to run it. *(Amended December 2,
  owner: keep the repo lean: no generated page.)*
- `natemu --help` groups its flags under headings by class (Machine, Boot, Disks and devices, Network, Display and
  console, Engine, Control); `--help-debug` groups the debug keys by their `debug.*` group. How far this goes is what clap offers (`help_heading`, `next_help_heading`, `hide`), not custom help code. *(owner, December 2: "let's see what clap can do")*
- natemu supports no environment variables for settings at all, users included (owner, December 2: "drop env var
  completely", meaning the natemu binaries): a setting someone needs often goes in a launch file or `--set`. A run is then fully described by
  its launch file and command line, which is what a log or a bug report records; nothing invisible leaks in from a shell
  or from a parent process (today the framework and scripts pass `NATEMU_*` variables down to children). So a removed
  variable is never ignored silently, natemu refuses to start when one of the removed names is set and says which key
  replaced it; names it never read (the framework's own) are left alone. *The refusal is transitional (amended December 2, owner: keep the repo lean): its table of removed names
  lives only in Rust, and it is deleted at the start of milestone M4; one milestone of loud failures is enough.*
- The configuration layer "deprecated environment variables" is removed; `docs/guide/configuration.md` and the README say so.
- `natemu-host` takes `--config FILE` (and `--set`) with the same format; its subcommands' remaining flags are what the
  subcommand itself needs (the program description, the dump path), not machine settings.
- Not settings and so not moved: `NATEMU_DEVICE_MEMORY_CHILD`, which natemu sets for a child process it starts itself.
- Tests that set these variables today set the `[debug]` keys in their launch instead; that move happens with the
  launch migration below, so each script moves once. Until a script moves, it cannot run against the new natemu, so this
  natemu change and the migration of the scripts that use a removed variable land together.

### Launch files in the framework

- A runner suite may declare `[suite.launch]`, and a case `[suite.cases.<name>.launch]`; the case's table is merged over
  the suite's (tables merge key by key, arrays such as `[[disk]]` are replaced whole). The content is natemu's config
  format, unchanged; the framework does not interpret natemu settings.
- String values may use the framework's placeholders (`{fexc}`, `{raw}`, `{out}`, input paths, matrix values). A value
  that is exactly one placeholder of a matrix parameter takes that parameter's type (so `vcpus = "{vcpus}"` becomes an
  integer).
- The framework writes the result to `{out}/launch.toml` before the case starts and passes its path as the placeholder
  `{launch}`. The case's log records the file, so a failed case shows exactly what was launched.
- A case without a `launch` table behaves as today.

### The framework owns the shared code (owner, December 2)

The plumbing scripts share is part of the framework, in `testkit/` (a package scripts import, `testkit.case` and the
modules below), not in `tests/lib`: `tests/lib` keeps only test logic several families share (expected-state models,
answer caches).

### `testkit` launch module

The one place that starts the `natemu` command for a test:

- a launch always starts from the framework's `{launch}` file (owner, December 2: the framework handles passing the
  TOML); a script whose launch depends on what it builds at run time (a generated kernel, a cloned disk) changes only
  those settings, with `set("boot.kernel.image", path)` style overrides, and writes the result next to the original;
  it never builds a launch from nothing;
- `start()`: `natemu --config FILE`, in its own process group, standard error and the serial log in the case's folder;
  `wait_for(pattern, timeout)`, `send_signal_at(pattern, sig)`, `stop()` (the whole group), `serial()` with line endings
  cleaned, `exit_status`, and the stop reason natemu reports;
- nothing else: judging stays in the caller or in `results` below.

### Other shared modules (in `testkit`)

- `results`: one results file shape (`{"results": [{"name", "outcome", "diffs"}]}`), an error collector replacing the
  per-script `require`/`need` closures, the forbidden kernel-line check (`BUG:`, `Oops:`, `Kernel panic`,
  `Call Trace:`), and the judge self-check (mutate a golden output, the judge must fail). `runner.py`'s per-shape
  adapters go once every script writes this shape.
- `program_harness`: the `run-program` scripts' shared code: the common options (`--fexc --out --host --runtime --only
  --cpus`), the build, the invocation, parsing the final state and registers, the hooks and the clean environment.
- `control_client` (exists): gains the snapshot and colour/PNG helpers the four control-socket drivers each have.
- `guest_userland` (exists): the only initrd builder; `run_glmark2.py` and `run_desktop.py` use it.
- `boot_timing`: the one boot-timing harness for `tools/bench/boot.py`, `fwboot.py` and `run.py`.

### Discouraging flag-built launches

- A layout check (`testkit/tests/test_layout.py`) fails when a script under `tests/` or `tools/` starts the `natemu`
  command with any flag but `--config` and `--set`, outside the launch module. Scripts not yet migrated are listed in
  the check's allowance; the list may only shrink, and the work ends with it empty.
- `docs/dev/testing.md` and `tests/README.md` say how a case declares its launch and how a script starts natemu.

### Dead files

The 19 unreferenced files are each checked (imports, `family.toml`, launchers, docs that tell a person to run them) and
deleted when nothing uses them.

## Order

*Amended December 2 by the design's author, under the owner's "best practice" direction: expand, migrate, contract on
the work branch, one gate before it lands on `main`. Reason: every commit is green on its own narrow runs, so history
stays bisectable, there is no red stretch, and `main` never carries two launch styles.*

1. **Expand** (natemu, additive): the settings structure, the `natemu-launch` crate (it replaces `crates/cli/src/config*.rs`;
   no other new crate) with the grouped `[debug.*]` keys,
   `--help-debug`, `natemu --help` headings, and `natemu-host --config`/`--set`. The environment
   variables, the flat `[debug]` keys and the old flags still work.
2. **Migrate** (tests and framework only, one family per commit, each green): dead files deleted first (re-derived
   then, so nothing dead is migrated; delete rather than migrate), launch tables in the framework, the launch
   module, the layout check with its allowance, then the scripts family by family (the four disk and network runners
   and the boot-timing benchmarks first), with `results`, `program_harness`, `control_client`, `guest_userland` and
   `boot_timing` landing with their first callers.
3. **Contract**: the framework stops passing removed variables; natemu and natemu-host stop reading them and refuse
   them at start; the debug flags, the flat `[debug]` keys and natemu-host's machine flags go; the allowance and every
   exception list are empty but the m1-perf baseline's, and the layout checks are final.

Then the gate, once, at the tip, before the branch lands on `main` (`docs/dev/testing.md`). Each commit before it runs
the cases it concerns (`tools/natemu-test run`); a check added or changed is shown to fail when it should.

## Left to the builder

- Module and function names, signatures, and where each helper draws its line with its callers.
- For each script, which settings go in `family.toml` and which few it overrides at run time.
- How the layout check recognises a `natemu` launch.

## Settled after the builder check

Calls made by the design's author (marked so the owner can check them), and answers already in the conversation:

- **Flags without a config key:** natemu's command-line flags (`--fexc --kernel --runtime --serial --uefi --net
  --net-forward --net-host-loopback --pool --page-currency --check-reuse --set`) all have keys in the launch file
  (`docs/guide/configuration.md`), so the allowance can end empty. Step 1 audits every flag the scripts pass to confirm it.
  Test hooks become `[debug]` keys (owner, December 2).
- **When `launch.toml` is written:** after the case's inputs are resolved and its matrix variant is chosen, just before
  the case starts. Scripts add run-time settings with overrides on that file (see the launch module). *(answered)*
- **Merge rules:** a case cannot remove a key its suite sets, so suites hold only what all their cases share. A value
  that is exactly one matrix placeholder takes the parameter's type; any other placeholder use stays a string, inside
  arrays of tables too. *(call)*
- **Stop reason:** what natemu prints on standard error when the run ends (today `natemu: Power(1)` and its siblings),
  read where the scripts read it now; the module owns that parsing so it changes in one place. *(call)*
- **Proving a migrated launch is the same:** the old command line and the new launch file both go in the commit's
  review, mapped flag by flag, and the family's existing checks and locked answers must pass unchanged. No
  effective-config dump is added (that would change natemu). *(call)*
- **Old results shapes:** run folders keep only the 20 newest runs and locked answers do not store results files, so
  `runner.py`'s adapters go once the last script writes the new shape; no reader for old runs. *(call)*
- **Dead files:** the list is re-derived at the time; mentions in historical `docs/restructure/` pages do not count as
  uses. *(call)*
- **The layout check** covers the `natemu` command and `natemu-host`'s machine settings: neither is started with a
  machine setting as a flag or a `NATEMU_*` variable. *(call)*
- **Machines:** cases run through the framework's queue on whichever machines it places them; families that need
  hardware not available at the time are run when it is, and the commit says which were run where. A shared module
  with many callers (`program_harness`) lands with its first family; the other families move one commit each, like the
  launch migration. *(call)*
