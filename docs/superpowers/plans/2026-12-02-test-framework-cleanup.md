# Test framework clean-up (launch files first, shared utilities) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** natemu and natemu-host read no environment variables for settings (every knob still used becomes a grouped
`[debug.*]` key in the launch file), the framework renders each case's launch file from `family.toml`, and the plumbing
the test scripts copy from each other moves into shared `testkit` modules.

**Architecture:** The library gets one plain settings structure, `natemu::debug::Settings`, carried by `Boot`, `Backing`,
`Area` and `Compiler` to every place that read a variable. A new crate, `natemu-launch`, holds the launch-file format
(moved out of `crates/cli/src/config.rs`), the one declaration of every debug key, the removed-variable table and the
generated documentation; both binaries use it. The framework merges `[suite.launch]` and `[suite.cases.<n>.launch]`,
writes `{out}/launch.toml` and passes it as `{launch}`; `testkit.launch` starts natemu from such a file. Landing 1 (Tasks
1-16) changes natemu and moves every script that sets a removed variable, passes a removed flag or an old `[debug]` key,
and passes the gate together; Tasks 17-32 change only tests and the framework; Task 33 (natemu-host's last flags) is
an open owner decision.

**Tech Stack:** Rust 1.97 (clap 4.6.7, toml 1.2.1, serde, serde_path_to_error), Python 3.11+ (testkit, pytest, tomli-w).

**Spec:** `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md` (its owner decisions and "Settled after
the builder check" are binding). Read with `AGENTS.md`, `docs/testing.md`, `tests/README.md`, `docs/configuration.md`.

## Global Constraints

- natemu and natemu-host read no environment variable for a setting; `NATEMU_DEVICE_MEMORY_CHILD` (set by natemu for a
  child it starts) stays. Cargo-test inputs (Appendix A, class T) are not read by the binaries and are out of scope.
- A removed variable is never ignored silently: natemu and natemu-host refuse to start when one is set and name the key
  that replaced it. Names they never read (the framework's `NATEMU_RAW_ROOT`, `NATEMU_ANSWERS`, ...) are left alone.
- Debug settings are hidden from users: `natemu --help` and `docs/configuration.md` show only user settings plus one line
  saying where the debug settings are. Each debug key is declared once in code (name, type, default, one-line
  description); the parser, `natemu --help-debug` and `docs/dev/debug-settings.md` all come from it, and a test fails when
  the page and the declaration differ.
- `natemu --help` headings: Machine, Boot, Disks and devices, Network, Display and console, Engine, Control. Only what clap
  offers (`help_heading`, `next_help_heading`, `hide`); no custom help code.
- natemu-host takes `--config FILE` and `--set KEY=VALUE` with the same format.
- The library's only registry dependencies stay serde and serde_json (`crates/cli/Cargo.toml` policy); TOML parsing lives
  outside `crates/host`.
- Launch tables: `[suite.launch]` and `[suite.cases.<name>.launch]`, natemu's config format unchanged; the case's table
  merged over the suite's key by key, arrays (such as `[[disk]]`) replaced whole; a case cannot remove a suite key.
  Placeholders as in argv; a string that is exactly one matrix placeholder takes the parameter's type; any other use stays
  a string, inside arrays of tables too. Written to `{out}/launch.toml` after the inputs resolve and the variant is
  chosen, just before the case starts; passed as `{launch}`; the case's log records the file. A case without a launch
  table behaves as today.
- Scripts only override run-time settings on the framework's file (`set("boot.kernel.image", path)` style), writing the
  result next to it; no script builds a launch from nothing.
- Shared plumbing lives in `testkit/`; `tests/lib` keeps only test logic several families share.
- Results shape: `{"results": [{"name", "outcome", "diffs"}]}`. Forbidden kernel lines: `BUG:`, `Oops:`,
  `Kernel panic`, `Call Trace:`.
- `program_harness` common options: `--fexc --out --host --runtime --only --cpus`.
- The layout check is `testkit/tests/test_layout.py`; its allowance only shrinks and ends empty.
- No migrated test checks less; locked answers and expectations do not change. Each launch migration puts the old command
  line and the new launch file, mapped flag by flag, in the commit message.
- Tests run only through `tools/natemu-test`. Landing 1 needs `--gate` at its exact commit; later tasks re-run every test
  they add, change or can weaken, each new check shown failing once (`docs/testing.md`, "Test-only changes").
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- `third_party/FEX` is not touched.

## Review Focus

- A removed variable set in the caller's environment (a shell with `NATEMU_FP=accurate`, a stale script): natemu must
  refuse at start naming `engine.fp`, never run in fast mode silently. Tests: Task 5 (`refuses_every_removed_variable`),
  Task 6 (`main_refuses_a_removed_variable_before_parsing_the_file`), Task 7 (natemu-host).
- An old flat `[debug]` key in a hand-written file or `--set` (`[debug] pool = false`, `--set debug.watchdog=5`):
  refused with the new key named, not "unknown field". Test: Task 4 (`old_debug_keys_name_their_new_place`).
- A `host.afp = false` variant on a Mac with AFP: hiding must reach every natemu it starts (programs and campaign
  harnesses, runner and bench cases with a launch table), or the variant passes while running with AFP. Tests: Task 10
  (`hidden_feature_reaches_run_program`, `campaign_part_hides_afp_through_set`).
- A launch table with a placeholder the case cannot fill (`{launch}` in a case with no table, `{vcpus}` with no such
  parameter, a typo): a collection error naming the case and the placeholder, not a `KeyError` in the middle of a run.
  Test: Task 8 (`unknown_placeholder_is_a_collection_error`).
- natemu-host during the transition, given a machine setting both as its old flag and through `--config`/`--set`
  (`--ram 0x4000000 --set machine.ram=8M`): refused, never one silently winning. Test: Task 7
  (`a_setting_given_as_flag_and_key_is_refused`).

---

## File structure

| Path | Responsibility |
| --- | --- |
| `crates/host/src/debug.rs` (new) | `natemu::debug::Settings` and its groups: plain data, `Default`, `validate` |
| `crates/host/src/execution.rs` | `ControlWords` (pure: settings to the control record's words); `Backing`, `Area`, `Compiler` carry the settings |
| `crates/host/src/{linux,probe}.rs`, `virtio/block.rs`, `crates/runtime/src/study.rs` | env reads replaced or deleted |
| `crates/launch/` (new crate `natemu-launch`) | `config.rs` (moved from `crates/cli/src/config.rs`), `debug.rs` (key declaration, parsing, renderers), `env.rs` (removed variables, refusal) |
| `crates/cli/src/main.rs` | clap headings, `--help-debug`, no env, no debug flags; flags layer `apply_flags` stays here |
| `crates/driver/src/drivers/{mod,linux,program}.rs` | `--config`/`--set`, settings from the launch, no env |
| `docs/dev/debug-settings.md` (new, generated) | every debug key, the moved flat keys, the removed variables |
| `testkit/launchfile.py` (new) | merge, render, write and edit launch tables |
| `testkit/launch.py` (new) | `Natemu`: start natemu from a launch file, watch it, stop it |
| `testkit/family.py`, `testkit/harness/{runner,bench,programs,campaign}.py`, `testkit/xref.py` | launch tables, `{launch}`, placement settings instead of env |
| `testkit/results.py`, `testkit/program_harness.py`, `testkit/control_client.py`, `testkit/guest_userland.py`, `testkit/boot_timing.py` (new, Tasks 17-31) | the shared plumbing |
| `testkit/tests/test_layout.py` | launch and environment checks, the allowance |

---

## Landing 1: natemu without environment variables (Tasks 1-16, one gate)

### Task 1: `natemu::debug::Settings` in the library

**Files:**
- Create: `crates/host/src/debug.rs`
- Modify: `crates/host/src/lib.rs` (add `pub mod debug;`)
- Test: `crates/host/src/debug.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces (every field `pub`; derive `Clone, Debug, PartialEq`; `Default` gives today's unset-variable behaviour):
  - `Settings { run: Run, translation: Translation, store: Store, pool: Pool, pcid: Pcid, memory: Memory, io: Io, profile: Profile }`
  - `Run { perf_log: Option<PathBuf>, inspect: bool /*true*/, watchdog_s: Option<u64>, counters: bool }`
  - `Translation { page_currency: u64 /*cache::PAGES_ON*/, check_reuse: bool, inline_gather: bool /*true*/, inline_string: bool /*true*/, pic: Option<u64> /*None: the driver's*/, pic_test: u64, stop_at: u64, check_links: bool, check_block_at: bool, fast_miss: bool /*true*/, guards: bool /*true*/, guard_far_test: bool, guard_stop: Option<[u64; 4]>, interpreter: bool /*true*/, l1_arena_cap: u64, hide_features: Vec<String>, record_requests: Option<PathBuf> }`
  - `Store { code_limit: Option<u64>, record_limit: Option<u64>, l2_limit: Option<u64>, l2_window: Option<u64>, region_chunks: Option<u64>, region_bytes: u64, trampoline_test: bool, trampoline_watch: Vec<u64> }`
  - `Pool { enabled: bool /*true*/, lookup: bool /*true*/, ring_kib: Option<usize>, index_slots: Option<usize> }`
  - `Pcid { slots: u64 /*cache::PCID_SLOTS_DEFAULT*/, check: bool, list_max: u64, subpool_pages: u64, low_cr3: u64 /*0 on, 1 off, 2 always*/ }`
  - `Memory { writable_on_read: bool /*true*/, fault_around: u64 /*natemu_abi::fault_around::DEFAULT_WINDOW*/, ram_ipa: u64 /*0, cache::RAM_IPA_OFF, cache::RAM_IPA_CHECK*/ }`
  - `Io { pci_testdev: bool, mapped_testdev: bool, debugcon: Option<PathBuf> }`
  - `Profile { name: Option<PathBuf>, interval_us: Option<u64>, start_at_guest: bool, objects: bool /*true*/ }`
  - `impl Settings { pub fn validate(&self) -> Result<(), String> }`: the static checks the env parsers made, with the
    messages naming the key (`debug.pcid.slots=0: 1 to 16`): `pcid.slots` in `1..=shadow::SLOTS_MAX`; `pcid.list_max` 0
    or `1..=shadow::LIST_MAX`; `pcid.subpool_pages` 0 or `>= shadow::SUBPOOL_MIN`; `store.region_bytes` 0 or a multiple
    of 16 in `cache::MIN_REGION_CAP..=cache::REGION_BYTES`; `store.trampoline_test` refused with `translation.stop_at != 0`;
    `store.trampoline_watch` at most 2; `pool.ring_kib` and `pool.index_slots` both or neither and a valid layout
    (`pool_layout_from_env`'s rule); `memory.fault_around` by `natemu_abi::fault_around::valid` or 0;
    `translation.guard_stop` layout 3 or 4 and only in a build with `io-test-hooks`; `translation.hide_features` through
    `admission::forced_off`.

- [ ] **Step 1: Write the failing tests** `defaults_are_the_unset_environment` (each default equals the value the code used
  with the variable unset: `pcid.slots == cache::PCID_SLOTS_DEFAULT`, `memory.fault_around == DEFAULT_WINDOW`,
  `translation.page_currency == cache::PAGES_ON`, `pool.enabled && pool.lookup`, `translation.pic.is_none()`),
  `validate_refuses_what_the_variables_refused` (one `assert!(..validate().unwrap_err().contains("debug.pcid.slots"))`
  per rule above, including `trampoline_test` with `stop_at = cache::STOP_TEST_TAIL`), and `validate_accepts_defaults`.
- [ ] **Step 2: Run, expect FAIL (module missing):** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement `crates/host/src/debug.rs`** with the types above.
- [ ] **Step 4: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 5: Commit** `git add crates/host/src/debug.rs crates/host/src/lib.rs && git commit -m "host: natemu::debug::Settings, the debug settings as one structure"`

### Task 2: execution.rs reads the settings, not the environment

**Files:**
- Modify: `crates/host/src/execution.rs` (`run` 6136-6440, `prepare_*` 700-1150, `pool_layout_from_env`, `parse_store_bound_u64`, `k1_stats`, `record_request`, `Compiler`, `Area`, `Backing`, `enter`)
- Modify: `crates/host/src/probe.rs` (`Probe::read`), `crates/host/src/linux.rs` (`Boot`, its `prepare`, `Compiler` setup)
- Modify callers: `crates/driver/src/drivers/{linux,program}.rs`, `crates/host/src/owners.rs`, `crates/cli/src/main.rs` (compile only; Tasks 6-7 fill the values)
- Test: `crates/host/src/execution.rs` tests module

**Interfaces:**
- Consumes: `natemu::debug::Settings` (Task 1).
- Produces:
  - `pub(crate) struct ControlWords { miss_fast_off, guards_off, low_cr3_off, pcid_slots, pcid_check, pcid_list_max, pcid_subpool, guard_far_test, interpreter_off, l1_arena_cap, writable_on_read_off, ram_ipa_mode, fault_around, pic, pic_test, stop_test, region_cap, store_test, check_block_at: u64, store_test_watch: [u64; 2], guard_stop: Option<[u64; 4]>, pool_on: bool }`
  - `pub(crate) fn control_words(d: &debug::Settings, driver_pic: u64) -> ControlWords` (pure); `run` writes each word
    where it wrote the env-derived value, `pic` = `d.translation.pic.unwrap_or(driver_pic)`.
  - `Backing.debug: Arc<debug::Settings>`; `Area.debug: &'a debug::Settings` (filled by `Backing::vcpu`).
  - `prepare_with_firmware(.., shared_code_mib: Option<usize>, debug: Arc<debug::Settings>)` and
    `prepare_with_guest_state_alias(.., shared_code_mib: Option<usize>, debug: Arc<debug::Settings>)`; `prepare` and
    `prepare_with_pool` pass `Arc::default()`. Store limits come from `debug.store.*` (`None`: the layout's value, the
    same bounds checks), the pool layout from `debug.pool.{ring_kib,index_slots}`.
  - `Compiler.debug: Arc<debug::Settings>`; `Compiler::new(fexc: &Path, cpu: &Vcpu, max_instructions: Option<u32>, debug: Arc<debug::Settings>)`;
    `record_request` becomes a `Compiler` method writing to `debug.translation.record_requests`.
  - `Probe::read(cpu: &Vcpu, hidden: u64)`; `enter` passes `admission::forced_off(&area.debug.translation.hide_features.join(","))`.
  - `linux::Boot.debug: Arc<debug::Settings>` replaces `Boot.{check_reuse, page_currency, writable_on_read, fault_around, inline_gather, pool, pci_testdev, mapped_testdev, debugcon, blk_queues}`; readers read `boot.debug`.
- Deleted (Appendix A, class D): `NATEMU_ANSWER_CACHE_MB` (`answer_cache_mb_from_env`; `prepare_at_alias` passes
  `None`), `NATEMU_HALT_POLL_US` (`halt_poll_max_us` returns `exec::HALT_POLL_MAX_US`), `NATEMU_FP_TRAPS`,
  `NATEMU_PAGE_GEN_SEED`, and the `NATEMU_REGION_CAP` / `NATEMU_STORE_TEST` "test hook" stderr lines keep their text with
  the key's name.

- [ ] **Step 1: Write the failing tests** in the execution tests module:
  `control_words_of_the_defaults_are_the_unset_environment` (all zero except `pcid_slots == cache::PCID_SLOTS_DEFAULT`,
  `fault_around == DEFAULT_WINDOW`, `pic == driver_pic`, `pool_on`); `control_words_follow_each_key` (one assertion per
  word: `pcid.low_cr3 = 2` gives `low_cr3_off == 2`, `translation.fast_miss = false` gives `miss_fast_off == 1`,
  `memory.writable_on_read = false` gives `writable_on_read_off == 1`, `translation.pic = Some(cache::PIC_OFF)` wins over
  `driver_pic`, and so on for every field); `store_limits_come_from_the_settings` (a `prepare_with_firmware` with
  `store.code_limit = Some(1 << 20)` writes `Header::code_limit == 1 << 20`; `Some(0)` is refused with
  `debug.store.code_limit`); rewrite the test at old line 8229 (`NATEMU_STOP_TEST` with `NATEMU_STORE_TEST`) as a
  `Settings::validate` assertion and delete the `NATEMU_ANSWER_CACHE_MB` branch at old line 8209.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement** as in Interfaces; `cargo build --workspace` must pass (callers pass
  `Arc::new(Settings::default())` until Tasks 6-7).
- [ ] **Step 4: Check** `grep -n 'env::var\|var_os' crates/host/src/execution.rs crates/host/src/probe.rs` lists only
  `FEXC`, `SURVEY_*`, `HOME` and the cargo-test inputs inside `#[cfg(test)]` (Appendix A, class T).
- [ ] **Step 5: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 6: Commit** `git commit -m "host: run, prepare and the compiler take natemu::debug::Settings instead of NATEMU_* variables"`

### Task 3: the remaining library reads, and the deleted knobs

**Files:**
- Modify: `crates/host/src/linux.rs:1572` (`NATEMU_FP_TRAP_COUNTS` → `boot.debug.run.counters`; also `Boot::new`'s `blk_queues`)
- Modify: `crates/host/src/virtio/block.rs` (`owner_spin_max`, `spins`, the `NATEMU_BLK_HOLD` hold: constants only; doc comments say the measured values)
- Modify: `crates/runtime/src/study.rs:20` (`NATEMU_PCID_STUDY_PTI`: `const PTI: bool = false;` and the dead branch removed)
- Modify: `crates/host/src/linux.rs` `perf` hint text (names `debug.run.perf_log`)

- [ ] **Step 1: Write the failing test** `test_natemu_reads_no_settings_from_the_environment` in
  `testkit/tests/test_layout.py` (its rule is in Task 11's Interfaces): on this tree it names every remaining read.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_layout.py -k environment -q -p no:cacheprovider`
- [ ] **Step 3: Implement** the replacements and deletions above.
- [ ] **Step 4: Run, expect PASS:** the same command, and `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 5: Commit** `git commit -m "host, runtime: the last NATEMU_* reads gone (counters from the settings; unused I/O and study knobs deleted)"`

### Task 4: the `natemu-launch` crate and the grouped `[debug.*]` tables

**Files:**
- Create: `crates/launch/Cargo.toml` (package `natemu-launch`; deps `natemu` path, `natemu-abi` path, `serde`, `toml`, `serde_path_to_error`), `crates/launch/src/lib.rs`
- Move: `crates/cli/src/config.rs` → `crates/launch/src/config.rs`; `crates/cli/src/config/tests.rs` → `crates/launch/src/config/tests.rs` (the tests that parse a clap command line stay in the CLI, Task 6)
- Create: `crates/launch/src/debug.rs`
- Modify: `Cargo.toml` (workspace member and default member), `crates/cli/Cargo.toml` (depends on `natemu-launch`)

**Interfaces:**
- Produces:
  - `natemu_launch::config::{Config, Disk, Nic, Rng, Console, OnReset, Uefi}` as today, with the flat debug fields
    (`check_reuse, pool, pci_testdev, mapped_testdev, page_currency, writable_on_read, fault_around, inline_gather, perf_log, debugcon, inspect, watchdog, profile, profile_us, profile_start_guest, profile_objects`)
    replaced by `pub debug: natemu::debug::Settings`, and `pub given: BTreeSet<String>` (every key the file or `--set`
    assigned, for natemu-host's Task 7).
  - `pub fn load_file(cfg: &mut Config, path: &Path) -> Result<(), String>`; `pub fn set(cfg: &mut Config, arg: &str, seen: &mut BTreeSet<String>) -> Result<(), String>`;
    `pub fn validate(cfg: &Config) -> Result<(), String>` (calls `cfg.debug.validate()`); `pub fn to_boot(..)` as today
    (copies `Arc::new(cfg.debug.clone())` into `boot.debug`, builds `boot.profile` from `debug.profile`,
    `boot.watchdog` from `debug.run.watchdog_s`); `Config::new(file: Option<&Path>) -> Config`.
  - `pub fn boolish(text: &str) -> Result<bool, String>` (1/0, yes/no, on/off, true/false; no clap), `pub fn port_forward(text: &str) -> Result<PortForward, String>`,
    `pub fn page_currency(text: &str) -> Result<u64, String>`, `pub fn profile_start(text: &str) -> Result<bool, String>` (moved from `main.rs`).
  - `natemu_launch::debug::Key { group: &'static str, name: &'static str, kind: Kind, default: &'static str, help: &'static str, set: fn(&mut Settings, &str) -> Result<(), String> }`,
    `enum Kind { Bool, Unsigned, Text, Path, Choice(&'static [&'static str]), List }`, `pub const KEYS: &[Key]` (Appendix A
    and the flat keys of Appendix A.2: 48 keys), `pub const MOVED: &[(&str, &str)]` (Appendix A.2).
  - `pub fn set_text(s: &mut Settings, key: &str, text: &str) -> Result<(), String>` (`key` without `debug.`),
    `pub fn apply_table(s: &mut Settings, table: &toml::Table, base: &Path) -> Result<(), String>` (TOML type must match
    `Kind`; `Path` values resolved against `base`; `List` takes an array of strings or one comma-separated string).
- `FileConfig.debug` becomes `Option<toml::Table>` handed to `apply_table`; `KEYS` for `--set` is the user keys plus
  `debug.` + every `Key`.

- [ ] **Step 1: Move the files** with `git mv`, make `natemu-cli` use the crate, `cargo build --workspace`; the moved
  tests still pass (`tools/natemu-test run tests/unit -k rust`). Commit this move alone:
  `git commit -m "launch: the launch-file format moves into its own crate, natemu-launch, for natemu-host to share"`.
- [ ] **Step 2: Write the failing tests** in `crates/launch/src/config/tests.rs`:
  `grouped_debug_tables_set_the_settings` (a file with `[debug.pcid]\nslots = 4\ncheck = true\n[debug.translation]\nhide_features = ["afp"]\n` gives `debug.pcid.slots == 4`, `hide_features == ["afp"]`);
  `set_reaches_every_debug_key` (for every `Key`, `--set debug.GROUP.NAME=<a valid non-default value>` changes the
  settings: the walk over `KEYS` the old `KEYS` test does);
  `old_debug_keys_name_their_new_place` (`[debug]\npool = false` and `--set debug.watchdog=5` each fail with a message
  containing `debug.pool.enabled` / `debug.run.watchdog`);
  `every_declared_default_is_settings_default` (applying each key's `default` text to `Settings::default()` leaves it equal);
  `debug_paths_are_relative_to_the_file` (`[debug.run] perf_log = "p.log"` resolves against the file's folder,
  `--set debug.run.perf_log=p.log` stays as given);
  `a_bad_debug_value_names_its_key` (`[debug.pcid] slots = 0` fails naming `debug.pcid.slots`).
- [ ] **Step 3: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 4: Implement** `crates/launch/src/debug.rs` and the `FDebug` replacement.
- [ ] **Step 5: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 6: Commit** `git commit -m "launch: grouped [debug.*] tables from one key declaration; old flat keys refused with their new place"`

### Task 5: removed variables, `--help-debug` text and the generated page

**Files:**
- Create: `crates/launch/src/env.rs`, `docs/dev/debug-settings.md` (generated)
- Modify: `crates/launch/src/debug.rs` (renderers), `crates/cli/src/main.rs` (the `--help-debug` flag only)

**Interfaces:**
- Produces:
  - `pub enum Replacement { Key(&'static str), Flag(&'static str), Gone(&'static str /*why*/) }`,
    `pub const REMOVED: &[(&str, Replacement)]` (Appendix A classes K and D: 56 names).
  - `pub fn refuse_removed(vars: impl Iterator<Item = (OsString, OsString)>) -> Result<(), String>`: one line per set
    name, e.g. `NATEMU_PCID_SLOTS is no longer read: use --set debug.pcid.slots=... or [debug.pcid] slots in the launch file`.
  - `pub fn help_text() -> String` (the keys grouped by `debug.*` group: name, type, default, description) and
    `pub fn markdown() -> String` (title, one paragraph, a table per group, the moved-key table, the removed-variable
    table under the heading `## Environment variables natemu no longer reads`, first column the name in backticks).
  - `natemu --help-debug[=text|markdown]` (`#[arg(long, value_name = "FORMAT", num_args = 0..=1, require_equals = true, default_missing_value = "text", value_parser = ["text", "markdown"], help_heading = "Control")]`):
    prints `help_text()` or `markdown()` and exits 0 before any input is checked.

- [ ] **Step 1: Write the failing tests:** `help_debug_prints_the_table` (integration test `crates/cli/tests/help.rs`:
  `env!("CARGO_BIN_EXE_natemu")` with `--help-debug` exits 0 and prints `debug.pcid.slots`); `refuses_every_removed_variable` (each `REMOVED` name with any value is refused
  and the message names its replacement; `NATEMU_RAW_ROOT`, `NATEMU_DEVICE_MEMORY_CHILD` and `NATEMU_REPLAY` pass);
  `every_key_and_removed_name_is_documented` (`markdown()` contains each `debug.G.K` and each removed name);
  `the_debug_settings_page_is_generated_from_the_declaration` (reads
  `concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/dev/debug-settings.md")`, compares with `markdown()`; on a difference
  the message says `regenerate: target/release/natemu --help-debug=markdown > docs/dev/debug-settings.md`).
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement**; generate the page with `cargo run -p natemu-cli --release -- --help-debug=markdown > docs/dev/debug-settings.md`.
- [ ] **Step 4: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 5: Commit** `git commit -m "launch: the removed NATEMU_* variables and their replacements; docs/dev/debug-settings.md generated from the key declaration"`

### Task 6: the `natemu` command: no environment, no debug flags, grouped help

**Files:**
- Modify: `crates/cli/src/main.rs` (the `Cli` struct, the module doc comment, `parse_cli`, `boot`, `main`, its tests)
- Create: `crates/cli/src/flags.rs` (`apply_flags`, the flags layer, moved out of the old config.rs)
- Modify: `docs/configuration.md` (or `docs/guide/configuration.md` if the docs clean-up moved it), `README.md`

**Interfaces:**
- Consumes: `natemu_launch::{config, debug, env}`; `--help-debug` (Task 5).
- Removed: every `env = "NATEMU_*"` attribute, `config::Given.env`, `deprecations`, the `ENV` table; the flags
  `--page-currency`, `--writable-on-read`, `--fault-around`, `--pool`, `--check-reuse`, `--perf-log`, `--profile`,
  `--profile-us`, `--profile-start`, `--profile-objects` (their keys stay, Appendix A.2).
- Headings (`help_heading` on each arg): Machine (`--ram --vcpus`), Boot (`--kernel --uefi --firmware --initrd
  --cmdline`), Disks and devices (`--disk --rng --virtio-transport`), Network (`--net --net-forward
  --net-host-loopback`), Display and console (`--serial --serial-stdin`), Engine (`--fexc --runtime --fp
  --speculation-barriers --compile-cache --compile-cache-mb`), Control (`--config --set --help-debug`). `after_help`
  says: layers are defaults, `--config`, flags, `--set`; debug settings: `natemu --help-debug`; exit statuses as today.
- `main` calls `natemu_launch::env::refuse_removed(std::env::vars_os())` first; a refusal exits 1 with `natemu: ...`.
- `boot` enables `natemu::perf` from `cfg.debug.run.perf_log`.

- [ ] **Step 1: Write the failing tests** in `main.rs` tests: `help_groups_user_flags_under_headings` (render
  `Cli::command().render_long_help()`; the seven headings appear in order; none of `--pool`, `--page-currency`,
  `--perf-log`, `--profile` appears; `--help-debug` does); `removed_debug_flags_are_refused` (`parse_cli(["natemu",
  "--pool=false"])` is an error); `main_refuses_a_removed_variable_before_parsing_the_file` (run the built binary with
  `NATEMU_FP=accurate` and `--config /nonexistent`: exit 1, stderr names `engine.fp`, not the missing file; use
  `env!("CARGO_BIN_EXE_natemu")` in an integration test `crates/cli/tests/env.rs`). Rewrite `check_reuse_option` as
  `--set debug.translation.check_reuse=...` and drop `CLI_ENV` where nothing touches the environment any more.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement**; regenerate `docs/dev/debug-settings.md` with `--help-debug=markdown` if the help text changed.
- [ ] **Step 4: Docs:** in `docs/configuration.md` replace "Deprecated environment variables" with one paragraph
  ("natemu reads no environment variables: every setting is in the launch file or `--set`; one that was a variable is
  refused at start with its key") and the `[debug]` rows/example with one line pointing to
  `docs/dev/debug-settings.md`; layer lists drop the environment. `README.md` gets the same sentence where it introduces
  the launch file. Update the `main.rs` module comment to match.
- [ ] **Step 5: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 6: Commit** `git commit -m "natemu: no environment variables, debug flags only as keys, --help grouped by class, --help-debug"`

### Task 7: `natemu-host` takes `--config` and `--set`

**Files:**
- Modify: `crates/driver/Cargo.toml` (depends on `natemu-launch`), `crates/driver/src/drivers/mod.rs`, `linux.rs`, `program.rs`
- Test: `crates/driver/src/drivers/mod.rs` tests (the `command_lines` style)

**Interfaces:**
- Consumes: `natemu_launch::config::{Config, load_file, set, validate}`, `Config.given`, `env::refuse_removed`.
- Produces: `Cli { runtime, #[arg(long, global = true)] config: Option<PathBuf>, #[arg(long = "set", global = true)] set: Vec<String>, command }`;
  `fn launch(cli: &Cli) -> Result<Config>`; `program::run(resident, args, &Config)`, `linux::run(resident, args, &Config)`.
- Each subcommand reads a fixed list of keys, `const PROGRAM_KEYS` / `const LINUX_KEYS` (non-debug keys only;
  `debug.*` always): run-program `machine.ram machine.shadow_pool_pages machine.shared_code_mib engine.fp`; boot-linux
  `machine.ram machine.vcpus machine.shadow_pool_pages machine.shared_code_mib machine.pvpanic machine.smbios machine.ps2
  machine.mailbox machine.transport serial.output serial.stdin engine.fp engine.speculation_barriers engine.compile_cache
  engine.compile_cache_mb boot.kernel.initrd boot.kernel.cmdline boot.firmware.start`. A given key outside its list is
  refused (`run-program does not use boot.kernel.image`).
- A setting given both as the subcommand's old flag and in `Config.given` is refused (transition rule, until Task 33).
  Otherwise a given key wins over the subcommand's default; an ungiven key keeps the subcommand's default (run-program's
  pool stays off unless `debug.pool.enabled` is given).
- Removed: every `env = "NATEMU_*"`; `NATEMU_RAM` (now `machine.ram`), `NATEMU_PLACE` (the `--place` flag stays),
  `NATEMU_EXIT_LOG` (deleted, Appendix A). The settings reach `prepare_with_*`, `Compiler::new` and `Boot.debug` as
  `Arc<Settings>`; the old debug flags (`--check-reuse`, `--page-currency`, `--pool`) set the matching settings field.

- [ ] **Step 1: Write the failing tests:** `config_and_set_reach_both_subcommands` (parse `natemu-host r run-program f p w
  --set debug.pcid.slots=4` and `boot-linux f k --config x.toml`); `a_setting_given_as_flag_and_key_is_refused`
  (`--ram 0x4000000 --set machine.ram=8M`); `a_key_the_subcommand_does_not_use_is_refused`;
  `run_program_keeps_its_pool_default` (no key: pool off; `--set debug.pool.enabled=true`: on);
  `natemu_host_refuses_a_removed_variable` (integration test `crates/driver/tests/env.rs`, `NATEMU_RAM=0x1000000`:
  exit 1 naming `machine.ram`).
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 5: Commit** `git commit -m "natemu-host: --config and --set in natemu's format; no NATEMU_* variables"`

### Task 8: launch tables in `family.toml`

**Files:**
- Create: `testkit/launchfile.py`
- Modify: `testkit/family.py` (`Suite.launch: dict`, the case spec's `launch`), `testkit/collect.py` (collection-time check), `testkit/harness/runner.py`, `testkit/harness/bench.py`
- Test: `testkit/tests/test_launchfile.py` (new), `testkit/tests/test_runner.py`, `testkit/tests/test_bench.py`

**Interfaces:**
- Produces in `testkit/launchfile.py`:
  - `merge(base: dict, over: dict) -> dict` (tables recursively, everything else replaced whole);
  - `render(table: dict, values: dict[str, object], matrix: dict[str, object]) -> dict` (`str.format_map` on every
    string, recursively through tables and arrays; a string exactly `"{name}"` with `name` in `matrix` becomes the typed
    value; an unknown placeholder raises `LaunchError(placeholder)`);
  - `matrix_values(variant) -> dict[str, object]`: each parameter by the last segment of its key (`machine.vcpus` →
    `vcpus`); two keys with the same last segment raise `LaunchError`;
  - `case_launch(suite, spec, placement_settings: dict) -> dict | None`: `merge(merge({"engine": {"compile_cache": "{compile_cache}"}}, suite.launch), spec["launch"])`,
    then placement settings merged last; a placement key the case also sets raises `LaunchError`; `None` when neither
    the suite nor the case has a launch table;
  - `write(table: dict, out: pathlib.Path) -> pathlib.Path` (`out / "launch.toml"`, `tomli_w`);
  - `class LaunchError(ValueError)`.
- Runner and bench: when `case_launch` is not `None`, render it with the argv's values plus `compile_cache`
  (`artifacts.compile_cache(n)`) and the variant's matrix values, write it before `once()`, add `launch` to the argv
  values; `command_header` appends `# launch.toml:` and the file's lines. A spec `env` naming a removed variable (the
  names parsed from `docs/dev/debug-settings.md`, function `removed_variables() -> frozenset[str]` in
  `testkit/launchfile.py`) is a collection error. A bench case with `baseline` and a launch table is a collection error
  ("a baseline build may not read this launch format").
- The runner stops exporting `NATEMU_COMPILE_CACHE`; it exports `TESTKIT_COMPILE_CACHE` (the framework's own variable)
  for scripts that write their own launch files (Appendix B).

- [ ] **Step 1: Write the failing tests** in `test_launchfile.py`: `merge_replaces_arrays_and_merges_tables`
  (`[[disk]]` of the case replaces the suite's; `machine.ram` of the suite survives a case setting `machine.vcpus`);
  `exact_matrix_placeholder_takes_the_type` (`vcpus = "{vcpus}"` → `4`; `cmdline = "x {vcpus}"` → `"x 4"`;
  `[[disk]] path = "{raw}/d.img"` → string); `unknown_placeholder_is_a_collection_error` (collect a fixture family with
  `{launch}` in argv and no table, and one with `"{vcpu}"`: each item is an error naming the case and the placeholder);
  `placement_and_case_setting_the_same_key_is_refused`; `removed_variable_in_case_env_is_refused`. In `test_runner.py`:
  `runner_writes_launch_toml_and_passes_it` (a fake case whose argv is `python -c` printing argv: `{launch}` is
  `<out>/launch.toml`, the file parses with `tomllib`, has `engine.compile_cache`, and the log header shows it). In
  `test_bench.py`: `bench_case_with_baseline_and_launch_is_refused`.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_launchfile.py testkit/tests/test_runner.py testkit/tests/test_bench.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS:** the same command.
- [ ] **Step 5: Commit** `git commit -m "testkit: [suite.launch] and per-case launch tables, rendered to {out}/launch.toml and passed as {launch}"`

### Task 9: `testkit.launch`, the one place a test starts natemu

**Files:**
- Modify: `testkit/launchfile.py` (`LaunchFile`)
- Create: `testkit/launch.py`
- Test: `testkit/tests/test_launch.py`

**Interfaces:**
- Produces:
  - `class LaunchFile`: `load(path) -> LaunchFile` (classmethod), `get(key: str, default=None)`, `set(key: str, value) -> LaunchFile`
    (dotted key, tables created; a `[[disk]]`/`[[nic]]` entry addressed as `disk.<id>.<field>` as natemu's `--set` does),
    `save(path: pathlib.Path) -> pathlib.Path`; attribute `table: dict`.
  - `sets(settings: dict[str, object]) -> list[str]`: `['--set', 'k=v', ...]`, booleans as `true`/`false`, lists
    comma-joined (for natemu-host invocations that run many programs from one file).
  - `class Natemu(binary: pathlib.Path, launch: pathlib.Path | LaunchFile, workdir: pathlib.Path, sets: Sequence[str] = ())`:
    `start() -> Natemu` (writes `workdir/launch.toml` with `serial.output = workdir/serial.log` unless the launch sets it;
    runs `binary --config workdir/launch.toml [--set ...]` with `start_new_session=True`, stdout and stderr to
    `workdir/stdout.log` and `workdir/stderr.log`); `wait_for(pattern: str | re.Pattern, timeout: float) -> re.Match | None`
    (on `serial()`); `send_signal_at(pattern, sig: int, timeout: float) -> bool`; `wait(timeout: float) -> int | None`;
    `stop() -> None` (SIGTERM then SIGKILL to the whole process group); `serial() -> str` (CR LF and lone CR made LF);
    properties `exit_status: int | None`, `stop_reason: str | None` (the last `natemu: <Stop>` line on stderr, e.g.
    `Power(1)`); context manager stops the group on exit.

- [ ] **Step 1: Write the failing tests** with a fake binary (a Python script that writes its argv to a file, prints a
  serial line with `\r\n` to the configured `serial.output`, prints `natemu: Power(1)` on stderr): `start_uses_only_config_and_set`
  (argv is exactly `[binary, '--config', <workdir>/launch.toml, '--set', 'debug.run.counters=true']`);
  `serial_is_cleaned`; `stop_reason_is_read_from_stderr`; `stop_kills_the_group` (the fake forks a child that sleeps;
  after `stop()` neither pid exists); `launchfile_set_edits_a_device_by_id`.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_launch.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS:** the same command.
- [ ] **Step 5: Commit** `git commit -m "testkit: launch module (LaunchFile, Natemu): natemu started from a launch file, watched and stopped as one group"`

### Task 10: the framework's own harnesses pass settings, not variables

**Files:**
- Modify: `tests/features.toml` (`hide_env = { NATEMU_FEXC_FEATURE_OFF = "afp" }` → `hide = { "debug.translation.hide_features" = ["afp"] }`), `testkit/family.py` (`Placement.settings: tuple` replaces `Placement.env`; `placement()` merges `hide`), `testkit/runloop.py:110` (no placement env), `testkit/collect.py`
- Modify: `testkit/harness/programs.py` (`_run_natemu(n, fexc, p, sets: list[str], work, max_block)`), `testkit/xref.py`, `testkit/harness/campaign.py` (`boot(...)` through `testkit.launch.Natemu`; `run_part` reads `it.place.settings` and the variant, not `NATEMU_FEXC_FEATURE_OFF`/`NATEMU_FP` from the environment; `check_reuse = true` → `debug.translation.check_reuse`)
- Test: `testkit/tests/test_family.py:32`, `test_programs.py`, `test_campaign_harness.py` (lines 331-617)

**Interfaces:**
- Consumes: `testkit.launch.{Natemu, sets}`, `testkit.launchfile.LaunchFile`.
- Produces: `Placement.settings: tuple[tuple[str, object], ...]` (e.g. `(("debug.translation.hide_features", ("afp",)),)`);
  `programs` passes `--set engine.compile_cache=<cache>` plus `sets(engine.fp, placement)`; `campaign.boot(..., settings: dict)`
  writes a launch file in the part's work folder (kernel, initrd, cmdline, vcpus, serial, `engine.compile_cache = "off"`,
  the settings) and starts it with `Natemu`.

- [ ] **Step 1: Write the failing tests:** `hidden_feature_reaches_run_program` (a `host.afp = false` item on a host
  reporting AFP: the recorded natemu-host argv contains `--set debug.translation.hide_features=afp`, the environment has
  no `NATEMU_FEXC_FEATURE_OFF`); `campaign_part_hides_afp_through_set` (the part's launch file has
  `debug.translation.hide_features = ["afp"]` and `engine.fp = "accurate"` for that variant, and the verdict mode is
  `afp=False`); update `test_family.py:32` to `dict(p.settings) == {'debug.translation.hide_features': ('afp',)}`;
  rewrite the campaign tests that `monkeypatch.setenv('NATEMU_FP'/'NATEMU_FEXC_FEATURE_OFF')` to pass placements.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_family.py testkit/tests/test_programs.py testkit/tests/test_campaign_harness.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect PASS:** the same command; then `tools/natemu-test run tests/fp -k "i8 and afp=False"` and
  `tools/natemu-test run --tier campaign tests/correctness/family.toml -k "libm32 and afp=False"` (one part each) pass.
- [ ] **Step 5: Commit** `git commit -m "testkit: feature hiding, fp mode and compile cache reach natemu as settings (programs, campaign, xref)"`

### Task 11: the layout check

**Files:**
- Modify: `testkit/tests/test_layout.py`

**Interfaces:**
- Produces: `MACHINE_FLAGS: frozenset[str]` (every `natemu` long flag except `--config`, `--set`, `--help-debug`, and
  every natemu-host flag Task 7 lists as a machine setting: `--ram --vcpus --fp --pool --page-currency --check-reuse
  --speculation-barriers --serial-stdin --compile-cache --compile-cache-mb --perf-log --shadow-pool-pages --shared-code
  --rng --pvpanic --smbios --ps2 --transport --pci-testdev --no-mailbox --initrd --cmdline --firmware --firmware-start
  --serial --watchdog-ms`); `starts_natemu(path) -> bool` (the source names a natemu binary: regex
  `release/natemu(-host)?\b|\bn\.(stub|host)\b|natemu_(stub|host|entry)|\b(a|args)\.natemu\b|['"](run-program|boot-linux)['"]`);
  `flag_launches(path) -> list[int]` (AST: line numbers of list or tuple literals holding a `MACHINE_FLAGS` string,
  outside `add_argument(...)` calls); `ALLOWANCE: dict[str, str]` (path → family; Appendix C, as the check finds it
  after Tasks 12-15); `NOT_A_LAUNCH: dict[str, str]` (reviewed false positives with the reason, e.g. a script that passes
  `--kernel` to `tools/bench/run.py`).
- Tests (new): `test_natemu_is_started_from_a_launch_file` (every file under `tests/` and `tools/` (not `tools/fexc/target`)
  with `starts_natemu` and `flag_launches` is in `ALLOWANCE` or `NOT_A_LAUNCH`); `test_the_allowance_only_lists_offenders`
  (every `ALLOWANCE` entry still offends: a migrated script must leave the list); `test_no_script_passes_a_removed_variable`
  (no string literal in `tests/`, `tools/`, `testkit/`, `family.toml` or `features.toml` equals a removed name from
  `launchfile.removed_variables()`, except in `testkit/launchfile.py` and comments); `test_natemu_reads_no_settings_from_the_environment`
  (added in Task 3: under `crates/`, every `env::var`/`var_os`/`option_env!` naming `NATEMU_*` is `NATEMU_DEVICE_MEMORY_CHILD`
  or a class-T name inside `#[cfg(test)]` code or a `*_tests.rs` file).

- [ ] **Step 1: Write the tests** with fixture files under `testkit/tests/fixtures/layout/` (`flags.py`: `[n.stub,
  '--kernel', k]`; `config.py`: `[n.stub, '--config', f]`; `argparse.py`: `ap.add_argument('--kernel')`; `env.py`:
  `dict(os.environ, NATEMU_PCID_SLOTS='4')`): unit tests `test_detector_flags_a_flag_launch` etc. assert the detectors on
  the fixtures (flags.py and env.py flagged, config.py and argparse.py not).
- [ ] **Step 2: Show each check failing:** add a scratch `tests/lib/zz_probe.py` with `[n.stub, '--kernel', k]` and run
  `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider` (FAIL naming it); remove it; remove one
  `ALLOWANCE` entry (FAIL); restore.
- [ ] **Step 3: Run, expect PASS:** the same command.
- [ ] **Step 4: Commit** `git commit -m "testkit: layout check: natemu started only from a launch file (shrinking allowance), no removed variable passed or read"`

### Tasks 12-15: moving every script that uses a removed variable, flag or key

Each of these four tasks applies **procedure L1** to its files (Appendix B):

1. An environment variable a script sets for natemu-host becomes `--set debug.G.K=V` (or `testkit.launch.sets({...})`)
   on that invocation; one set for natemu becomes a `LaunchFile.set` on the launch it starts; a variable it only reads
   for itself (`NATEMU_RAM` in `run_m1.py`, `run_m2.py`, `run_l3.py`, `run_slice3_vm.py`) becomes the default it already
   falls back to.
2. A `family.toml` case `env = { NATEMU_... }` or `argv = ["env", "NATEMU_...=..", ...]` becomes
   `[suite.cases.<n>.launch]` with the Appendix A key, and the script gains `--launch {launch}`, which it passes to
   every natemu-host or natemu it starts as `--config`.
3. A removed `natemu` flag (`--perf-log F`, `--profile N --profile-us U`, `--profile-start`, `--profile-objects=false`,
   `--page-currency`, `--pool`, ...) becomes `--set debug.run.perf_log=F` etc. (Appendix A.2); an old flat key in a
   `--set` or a generated file moves to its group.
4. Unit tests of these scripts (`test_run_*.py`) are updated to the new command lines.
5. Run the cases that run each changed script; their checks and locked answers must not change. The commit message maps
   each old variable or flag to its key.

### Task 12: system and smp scripts

**Files:** `tests/system/{run_k1,run_u4,run_s4a,run_stop,run_s4,run_pcid,run_pic,run_k2,run_m1,run_m2,run_l3,run_m3,run_x3,run_initsipi}.py`, `tests/system/family.toml` (lines 343, 362, 410, 892-927), `tests/smp/run_slice3_vm.py`

- [ ] **Step 1:** Apply procedure L1 to `run_k1.py`, `run_u4.py`, `run_s4a.py`, `run_stop.py` (their `POOL_ENV`,
  `env = dict(os.environ, NATEMU_PIC=...)` blocks become per-run `--set` lists; `NATEMU_LINK_FORM`, `NATEMU_STORE_OFF`
  and `NATEMU_GUARD_STOP` are read by nothing and are dropped; `NATEMU_K1_SUBRUN` is the script's own and stays).
- [ ] **Step 2:** Run `tools/natemu-test run tests/system -k "k1 or u4 or s4a or stop"`; expect PASS. Commit
  `git commit -m "tests/system: k1, u4, s4a, stop pass test hooks as natemu-host --set (no NATEMU_* variables)"`.
- [ ] **Step 3:** Apply procedure L1 to the other files listed (the pcid `-check` cases get `[suite.cases.<n>.launch.debug.pcid]
  check = true, list_max = 4, subpool_pages = 40, slots = 4`; `s4` stop-fp gets `debug.translation.stop_at = "fp-step"`,
  `engine.fp = "accurate"`, `debug.translation.hide_features = ["afp"]`).
- [ ] **Step 4:** Run `tools/natemu-test run tests/system -k "s4 or pcid or pic or k2 or m1 or m2 or l3 or m3 or x3 or initsipi"`
  and `tools/natemu-test run tests/smp -k slice3`; expect PASS. Commit
  `git commit -m "tests/system, tests/smp: the remaining test hooks as launch keys"`.

### Task 13: faults, fp and the shared run-program helpers

**Files:** `tests/faults/{run_i5c,run_i5a_de,run_i6_faults,run_i8_faults,run_i6b,run_slice2_probes}.py`, `tests/faults/family.toml` (lines 101-124), `tests/lib/{run_slice1_vm,run_i5a_faults}.py`, `tests/fp/run_approx_special.py`, `tests/fp/family.toml` (lines 57, 62)

- [ ] **Step 1:** Apply procedure L1. `run_slice1_vm.run_program` and `run_i5a_faults` gain `config: pathlib.Path | None = None, sets: Sequence[str] = ()`, passed to natemu-host.
- [ ] **Step 2:** Run `tools/natemu-test run tests/faults` and `tools/natemu-test run tests/fp -k approx`; expect PASS.
- [ ] **Step 3:** Commit `git commit -m "tests/faults, tests/fp: AFP hiding, FP mode and inline-string switch as launch keys"`

### Task 14: boot, devices, diag and io scripts

**Files:** `tests/boot/{run_boot_smoke,run_l1_smoke,run_fw_install,run_fw_boot,run_fw_gui,run_fw_shell}.py`, `tests/boot/family.toml` (line 57), `tests/devices/family.toml` (lines 110-133), `tests/diag/run_diag.py`, `tests/io/{run_io_coverage,run_io5,run_net_linux,run_virtio_block}.py`, `tests/io/family.toml` (line 33)

- [ ] **Step 1:** Apply procedure L1. `run_fw_install.py` and `run_fw_boot.py` read `TESTKIT_COMPILE_CACHE` where they
  read `NATEMU_COMPILE_CACHE`; `run_l1_smoke.py` and `run_boot_smoke.py` pass `--compile-cache off` (natemu-host's flag)
  where they set the variable; `run_boot_smoke.py`'s `--regions` mode passes `debug.store.region_bytes`,
  `debug.store.region_chunks` and `debug.run.counters`.
- [ ] **Step 2:** Run `tools/natemu-test run tests/boot -k "smoke or fw"`, `tools/natemu-test run tests/devices -k "pci-multibar or mapped-bar"`,
  `tools/natemu-test run tests/io -k "coverage or io5 or net or virtio-block"`; expect PASS. (`run_diag.py` is run by no
  suite: run it once under `python3 tools/vmlock.py shared python3 tests/diag/run_diag.py ...` as its docstring says.)
- [ ] **Step 3:** Commit `git commit -m "tests/boot, devices, diag, io: removed flags and keys moved to their debug groups"`

### Task 15: bench, tools and the procedures in docs

**Files:** `tests/bench/{guest_userland,run_desktop,run_glmark2,run_paper}.py` and their `test_*.py`, `tests/bench/family.toml` (lines 551, 560, 739), `tools/bench/{run,fwboot}.py`, `tools/correctness/{boot,public-campaign}.py`, `tools/fexc/replay.py`, `docs/fexc-compile-cost.md`, `tools/fexc/README.md` (the `NATEMU_FEXC_FEATURE_OFF` mention), `docs/floating-point.md`, `docs/implementation.md:365-366`, `docs/testing.md` (`hide_env`, `NATEMU_FP` mentions)

- [ ] **Step 1:** Apply procedure L1. `guest_userland.natemu_command` and `run_io5`'s command pass `--set
  debug.run.perf_log=F`, `--set debug.profile.name=N --set debug.profile.interval_us=U`; `tools/bench/run.py` the same
  plus `debug.profile.objects=false` and `debug.run.counters=true`; `run_paper.py`'s noafp check reads the case's launch
  file, not the environment; `tools/fexc/replay.py` passes `--set debug.translation.record_requests=FILE`.
- [ ] **Step 2:** Update the docs named above to the keys (the replay procedure: `--set debug.translation.record_requests=<file>`).
- [ ] **Step 3:** Run `tools/natemu-test run tests/unit -k python`, `tools/natemu-test run tests/static -k replay`, and one
  short bench case per changed runner: `tools/natemu-test run --tier bench tests/bench -k "guest-paper-noafp or glmark2"`
  (the bench numbers are not compared: this checks the launch only); expect PASS.
- [ ] **Step 4:** Commit `git commit -m "tests/bench, tools: perf log, profile and counters as debug keys; replay records through a key"`

### Task 16: the testing docs, then the gate

**Files:** `docs/testing.md` ("Writing tests": a section "A case's launch" with a `[suite.cases.<n>.launch]` example,
`{launch}`, the merge and typing rules, and how a script starts natemu: `testkit.launch.Natemu` from `{launch}`, run-time
overrides with `LaunchFile.set`), `tests/README.md` ("Adding a script": start natemu through `testkit.launch`; the layout
check's allowance), `testkit/harness/runner.py` and `bench.py` docstrings (`launch` and `{launch}`).

- [ ] **Step 1:** Write the docs.
- [ ] **Step 2:** `tools/natemu-test run` (affected tier) at the tip; fix what fails.
- [ ] **Step 3:** Commit `git commit -m "docs: a case's launch table and how a script starts natemu"`

> **GATE (landing 1).** Tasks 1-16 land together. Run `tools/natemu-test run --gate` at this exact commit (an M4 runs
> everything; elsewhere follow `docs/testing.md` for not-runnable variants). Do not merge Tasks 1-15 without it. After
> the gate passes, merge to `main` (fast-forward or rebase).

---

## Step 2: scripts that start natemu, family by family (Tasks 17-23)

Each task applies **procedure L2** to its files and empties their `ALLOWANCE` entries:

1. The script's fixed launch settings go into the case's `[suite.cases.<n>.launch]` (or `[suite.launch]` for what all
   cases share); the script takes `--launch {launch}`.
2. What the script computes at run time (a built kernel, a cloned disk, a port) it sets with `LaunchFile.set` and saves
   next to the original; it starts natemu with `testkit.launch.Natemu`.
3. Its process-group, timeout, stop and serial-cleaning code is deleted in favour of `Natemu`.
4. The old command line and the new launch file, mapped flag by flag, go in the commit message; the family's cases run
   (`tools/natemu-test run tests/<family> -k <script's cases>`), checks and locked answers unchanged.

### Task 17: the four disk and network runners

**Files:** `tests/io/{run_virtio_rng,run_virtio_block,run_io_matrix,run_net_linux}.py`, `tests/io/family.toml`, `testkit/tests/test_layout.py` (`ALLOWANCE`)

- [ ] **Step 1:** Procedure L2 for the four runners.
- [ ] **Step 2:** `tools/natemu-test run tests/io -k "virtio-rng or virtio-block or io-matrix or net"`; expect PASS.
- [ ] **Step 3:** Commit `git commit -m "tests/io: the disk and network runners start natemu from their case's launch file"`

### Task 18: `testkit.boot_timing` and the boot-timing benchmarks

**Files:**
- Create: `testkit/boot_timing.py`; Test: `testkit/tests/test_boot_timing.py`
- Modify: `tools/bench/{boot,fwboot,run}.py`, their callers in `tests/bench/family.toml`

**Interfaces:**
- Produces: `@dataclass Mark(name: str, pattern: re.Pattern)`; `@dataclass Timing(marks: dict[str, float], exit_status: int | None, stop_reason: str | None)`;
  `time_boot(natemu: testkit.launch.Natemu, marks: Sequence[Mark], cap: float) -> Timing` (seconds from `start()` to
  the first serial line matching each mark, then stops the group); `summary(runs: Sequence[Timing]) -> dict` (per mark:
  `min`, `median`, `max`, `n`), the shape the three tools write today.

- [ ] **Step 1: Write the failing tests** with the fake binary of Task 9: `marks_are_timed_from_start`,
  `a_missing_mark_is_none_not_an_error`, `summary_matches_the_old_shape` (keys of `tools/bench/boot.py`'s current JSON).
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_boot_timing.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement**, then move the three tools onto it with procedure L2.
- [ ] **Step 4: Run, expect PASS:** the same command, then one boot of each tool's bench case
  (`tools/natemu-test run --tier bench tests/bench -k "<the boot, fwboot and run.py cases>"`; numbers not compared).
- [ ] **Step 5: Commit** `git commit -m "testkit: boot_timing, one harness for tools/bench boot.py, fwboot.py and run.py"`

### Task 19: boot family

**Files:** every `tests/boot/*.py` in `ALLOWANCE` (Appendix C), `tests/boot/family.toml`. Steps: procedure L2;
`tools/natemu-test run tests/boot`; commit `tests/boot: launch files`.

### Task 20: devices family

**Files:** `tests/devices/{run_console,run_control,run_platform}.py`, `tests/devices/family.toml`. Steps: procedure L2;
`tools/natemu-test run tests/devices`; commit `tests/devices: launch files`.

### Task 21: bench family

**Files:** every `tests/bench/*.py` in `ALLOWANCE` (`guest_userland.natemu_command` becomes a `LaunchFile` builder over
`{launch}`), `tests/bench/family.toml`. Steps: procedure L2; `tools/natemu-test run tests/unit -k python` plus one short
case per runner in `--tier bench`; commit `tests/bench: launch files`.

### Task 22: io (rest), smp, interp, and the remaining tools

**Files:** the rest of `ALLOWANCE` under `tests/io`, `tests/smp`, `tests/interp`, `tools/bench` (`canary.py`,
`image/scripts/bench.py`, `attribution/vmvar.py`, `run_natemu.py`, `smp/smp.py`), `tools/fexc/upstream_tests/run_asm.py`
if flagged. Steps: procedure L2 (natemu-host callers: `--config {launch}` instead of machine flags); run each family's
cases; one commit per family.

### Task 23: natemu-host's boot-linux callers

**Files:** every `ALLOWANCE` entry that passes natemu-host `boot-linux` machine flags. Steps: procedure L2 with
`--config`; run their cases; commit. (Run-program callers move with Tasks 26-27.)

## Step 3: shared modules with their callers (Tasks 24-31)

### Task 24: `testkit.results`

**Files:**
- Create: `testkit/results.py`; Test: `testkit/tests/test_results.py`
- Modify: the four runners of Task 17 (first callers)

**Interfaces:**
- Produces: `class Results`: `add(name: str, outcome: str, diffs: Sequence[str] = ())`, `need(cond: bool, what: str) -> bool`
  (the per-script `require`/`need` closures: records a diff on the current entry), `write(path: pathlib.Path) -> None`
  (`{"results": [{"name", "outcome", "diffs"}]}`), `ok: bool`; `FORBIDDEN = ("BUG:", "Oops:", "Kernel panic", "Call Trace:")`;
  `forbidden_lines(serial: str) -> list[str]`; `self_check(judge: Callable[[str], list[str]], golden: str, mutate: Callable[[str], str]) -> None`
  (raises when the judge passes the mutated output). Outcomes: `match`, `fail`, `unsupported`, `excluded`, `deviated`
  (what `runner._shape_results_list` maps today).
- [ ] **Step 1: Write the failing tests:** `write_has_the_one_shape`, `need_records_a_diff`, `forbidden_lines_finds_each`,
  `self_check_fails_a_judge_that_cannot_fail`.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_results.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement**; move the four runners' results, forbidden-line checks and judge self-checks onto it.
- [ ] **Step 4: Run, expect PASS:** the test file, then `tools/natemu-test run tests/io -k "virtio-rng or virtio-block or io-matrix or net"`;
  show one forbidden-line check failing once (feed a serial log with `Oops:` to the runner's judge).
- [ ] **Step 5: Commit** `git commit -m "testkit: results, one results shape and the forbidden kernel lines; the disk and network runners use it"`

### Task 25: remaining results writers, then the adapters go

**Files:** every script whose results file `runner.per_case` reads through `_shape_top_list`, `_shape_pass_map` or
`_shape_single` (find them: run the gate's runner cases' `results.json` shapes, or grep the scripts for `'pass':`,
`'problems'`, top-level lists), one commit per family; last commit removes those three adapters from
`testkit/harness/runner.py` and their tests. Run each family's cases; the last commit runs `tools/natemu-test run --tier smoke`.

### Task 26: `testkit.program_harness` with `tests/system`

**Files:**
- Create: `testkit/program_harness.py`; Test: `testkit/tests/test_program_harness.py`
- Modify: the `tests/system` run-program scripts (`driver()`, `gprs()`, `execute()`, `_parse_kv_json`, `_hooks`, `_clean_env` copies)

**Interfaces:**
- Produces: `options(description: str) -> argparse.ArgumentParser` (`--fexc --out --host --runtime --only --cpus`, plus
  `--launch`); `build(args) -> tuple[pathlib.Path, pathlib.Path]` (host, runtime: `run_slice1_vm.build`'s rule);
  `run_program(args, program_text: str, work: pathlib.Path, extra: Sequence[str] = (), sets: Sequence[str] = (), timeout: float | None = None) -> Run`
  (`natemu-host RUNTIME run-program FEXC program.txt WORK --config LAUNCH [--set ...] EXTRA`);
  `@dataclass Run(returncode: int, report: dict | None, stdout: str, stderr: str)`; `gprs(report: dict) -> list[int]`;
  `parse_kv_json(text: str) -> dict`; `clean_env() -> dict` (the environment without anything natemu once read:
  `launchfile.removed_variables()`).
- [ ] **Step 1: Write the failing tests** (fake natemu-host): `options_are_the_common_six`, `run_program_command_line`,
  `gprs_reads_the_report`, `parse_kv_json_round_trip`.
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test -m pytest testkit/tests/test_program_harness.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement**; move `tests/system`'s copies onto it (their natemu-host machine flags go to `--config`).
- [ ] **Step 4: Run, expect PASS:** the test file, then `tools/natemu-test run tests/system`.
- [ ] **Step 5: Commit** `git commit -m "testkit: program_harness, the run-program scripts' shared code; tests/system uses it"`

### Task 27: the other run-program families

**Files:** `tests/smp`, `tests/faults`, `tests/io`, `tests/interp`, `tests/fp` run-program scripts and `tests/lib/run_slice1_vm.py`,
`tests/lib/run_i5a_faults.py` (onto `program_harness`; `run_slice1_vm` keeps its test logic: `description`,
`declared_limit`, `page_checks`, `evaluate`). One commit per family, its cases run.

### Task 28: `testkit.control_client`

**Files:**
- Move: `tests/lib/control_client.py` → `testkit/control_client.py` (its test with it, `testkit/tests/test_control_client.py`)
- Modify: `tests/boot/{run_fw_shell,run_fw_gui}.py`, `tests/devices/{run_control,run_display}.py`, `tests/bench/run_desktop.py` (import path only)

**Interfaces:** adds `snapshot(client, path: pathlib.Path) -> Image`, `@dataclass Image(width: int, height: int, rgb: bytes)`,
`Image.pixel(x, y) -> tuple[int, int, int]`, `Image.count(colour: tuple[int, int, int], tolerance: int = 0) -> int`,
`Image.save_png(path)` (pypng), replacing the four drivers' copies.
- [ ] Steps: failing tests for `snapshot` decode and `count` on a fixture PNG; implement; move the four drivers;
  `tools/natemu-test run tests/boot -k fw-shell or fw-gui`, `tools/natemu-test run tests/devices -k "control or display"`;
  commit `testkit: control_client with the snapshot helpers; the four control-socket drivers use it`.

### Task 29: `testkit.guest_userland`, the one initrd builder

**Files:** Move `tests/bench/guest_userland.py`'s initrd builder to `testkit/guest_userland.py` (`build_initrd(spec, out: pathlib.Path) -> pathlib.Path` with the signature it has today); `tests/bench/{run_glmark2,run_desktop}.py` drop their copies; their tests follow.
- [ ] Steps: a test that each caller (`run_glmark2`, `run_desktop`, `guest_userland`'s own users) produces the same cpio listing as before (`cpio -t` of a small fixture spec);
  implement; `tools/natemu-test run tests/unit -k python` and one short `--tier bench` case each; commit.

### Task 30: `tests/lib` keeps only test logic

**Files:** `tests/lib/*.py`: anything left that is plumbing (`io_common.py`'s launch and process helpers) moves to the
modules above or is deleted with its callers moved. `testkit/tests/test_layout.py` gains
`test_tests_lib_starts_no_process` (no `subprocess.Popen`/`run` of a natemu binary under `tests/lib`, using
`starts_natemu`). Show it failing on the tree before the move; commit with the families' cases run.

### Task 31: the allowance is empty

**Files:** `testkit/tests/test_layout.py`: `ALLOWANCE = {}`, the dict and `test_the_allowance_only_lists_offenders`
removed; the check now fails on any flag launch. Run `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider`
and `tools/natemu-test run --tier smoke`; commit.

## Step 4: dead files (Task 32) and natemu-host's last flags (Task 33)

### Task 32: dead files

**Files:** re-derived at the time. A Python file under `tests/` or `tools/` is dead when none of these names it:
an import (`testkit/tests/test_layout.py::_closure` from every `family.toml` argv, every harness, `IN_PROCESS`, and every
`test_*.py`), a `family.toml` or `features.toml`, a shell launcher (`tools/natemu-test`, `tools/*.sh`), a recipe in
`testkit/inputs.py` or `testkit/artifacts.py`, or a doc outside `docs/restructure/` that tells a person to run it.
- [ ] **Step 1:** Write the list with, for each file, the searches that found nothing (in the commit message).
- [ ] **Step 2:** `git rm` them; `tools/natemu-test run --tier smoke` and `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider` pass.
- [ ] **Step 3:** Commit `git commit -m "tests, tools: delete files nothing runs or imports"`.

### Task 33: natemu-host's machine-setting flags removed (needs the gate; see open decision 1)

**Files:** `crates/driver/src/drivers/{linux,program}.rs`, `mod.rs` tests: the flags Task 11 lists as machine settings
are removed; their values come from `--config`/`--set` only; the transition refusal of Task 7 goes. Tests:
`machine_flags_are_refused` (`--ram` is an unknown argument). Run `tools/natemu-test run tests/unit -k rust`, then
`tools/natemu-test run --gate`; commit `natemu-host: machine settings only from the launch file`.

---

## Appendix A: every `NATEMU_*` name read in `crates/` (69), old → new

Classes: **K** kept as a key (refused as a variable, the key named), **D** deleted (refused as a variable, "removed"),
**I** internal (stays), **T** cargo-test input, not read by the binaries (out of scope, unchanged). "Set by" lists the
places outside `crates/` that set it today (Appendix B moves them).

### A.1 Variables

| Variable | Where read | What it controls | Set by | Class | New key |
| --- | --- | --- | --- | --- | --- |
| `NATEMU_SERIAL_STDIN` | cli, driver linux (clap env) | COM1 from stdin | docs only | K | `serial.stdin` |
| `NATEMU_SPECULATION_BARRIERS` | cli, driver linux | page-walk barriers | docs only | K | `engine.speculation_barriers` |
| `NATEMU_FP` | cli, driver linux, program | fast/accurate FP | fp, faults, system family.toml; testkit programs, campaign, xref | K | `engine.fp` |
| `NATEMU_COMPILE_CACHE` | cli, driver linux | persistent compile cache | testkit runner, programs, campaign; boot scripts; tools/correctness | K | `engine.compile_cache` |
| `NATEMU_COMPILE_CACHE_MB` | cli, driver linux | its cap | docs only | K | `engine.compile_cache_mb` |
| `NATEMU_PAGE_CURRENCY` | cli, driver linux, program | fetch-walk record | docs only | K | `debug.translation.page_currency` |
| `NATEMU_CHECK_REUSE` | cli | reuse checked by the host | testkit campaign | K | `debug.translation.check_reuse` |
| `NATEMU_INLINE_GATHER` | execution `run` | AVX2 gathers inline | run_k2 | K | `debug.translation.inline_gather` |
| `NATEMU_INLINE_STRING` | execution `run` | PCMPxSTRx inline or svc | run_i6b | K | `debug.translation.inline_string` |
| `NATEMU_PIC` | execution `run` | code sharing mode | run_k1, run_pcid, run_u4 | K | `debug.translation.pic` (off, user, user64, all) |
| `NATEMU_PIC_TEST` | execution `run` | PIC test entries | run_pic, run_k1 | K | `debug.translation.pic_test` (none, and, str, body, svc, forge, forge-noncanonical, forge-half) |
| `NATEMU_STOP_TEST` | execution `run` | forced stop tests | system family.toml, run_s4, run_stop, run_k1 | K | `debug.translation.stop_at` (none, tail, step, x87, flush, rep-entry, rep-move, rep-svc, fp-step, spurious, tail-x87) |
| `NATEMU_CHECK_LINKS` | execution `k1_stats` | cache self-check after the run | run_k1 | K | `debug.translation.check_links` |
| `NATEMU_CHECK_BLOCK_AT` | execution `run` | block-at check | run_k1, run_u4, run_s4a | K | `debug.translation.check_block_at` |
| `NATEMU_MISS_FAST` | execution `run` | resident's fast miss (`off`) | run_k1, run_u4 | K | `debug.translation.fast_miss` (bool, default true) |
| `NATEMU_GUARDS` | execution `run` | guarded blocks (`off`) | run_k1, run_u4 | K | `debug.translation.guards` (bool, default true) |
| `NATEMU_GUARD_FAR_TEST` | execution `run` | dead guard stubs as far | run_k1 | K | `debug.translation.guard_far_test` |
| `NATEMU_GUARD_STOP_TEST` | execution `run` (io-test-hooks) | guard stop hook | run_k1, run_u4 | K | `debug.translation.guard_stop` ("owner,trigger,layout,word" hex) |
| `NATEMU_INTERPRETER` | execution `run` | boot-time interpreter (`off`) | run_initsipi | K | `debug.translation.interpreter` (bool, default true) |
| `NATEMU_L1_ARENA_CAP` | execution `run` | L1 arena capacity | run_pcid, run_k1 | K | `debug.translation.l1_arena_cap` |
| `NATEMU_FEXC_FEATURE_OFF` | probe | hide host features | tests/features.toml, faults, system, bench family.toml | K | `debug.translation.hide_features` (list) |
| `NATEMU_FEXC_RECORD` | execution `record_request` | record fexc requests | tools/fexc/replay.py | K | `debug.translation.record_requests` (path) |
| `NATEMU_STORE_CODE_LIMIT` | execution prepare | store code limit | run_x3, run_m3, run_s4a, run_slice2_probes | K | `debug.store.code_limit` |
| `NATEMU_STORE_RECORD_LIMIT` | execution prepare | store record limit | run_slice2_probes, run_s4a | K | `debug.store.record_limit` |
| `NATEMU_STORE_L2_LIMIT` | execution prepare | L2 limit | run_slice2_probes, run_s4a | K | `debug.store.l2_limit` |
| `NATEMU_STORE_L2_WINDOW` | execution prepare | L2 window | run_s4a | K | `debug.store.l2_window` |
| `NATEMU_STORE_REGION_CAP` | execution prepare | chunks per region | run_boot_smoke, run_slice2_probes, run_s4a | K | `debug.store.region_chunks` |
| `NATEMU_REGION_CAP` | execution `run` | code bytes per region | run_boot_smoke, run_k1 | K | `debug.store.region_bytes` |
| `NATEMU_STORE_TEST` | execution prepare and `run` | store trampoline hook | run_k1, run_s4a | K | `debug.store.trampoline_test` |
| `NATEMU_STORE_TEST_WATCH` | execution `run` | watched RIPs | run_s4a | K | `debug.store.trampoline_watch` (list of hex) |
| `NATEMU_POOL` | cli, driver | template pool | docs only | K | `debug.pool.enabled` |
| `NATEMU_POOL_LOOKUP` | execution `run` | resident looks in the pool | run_k1 | K | `debug.pool.lookup` |
| `NATEMU_POOL_RING_KB` | execution prepare | pool ring size | run_k1 | K | `debug.pool.ring_kib` |
| `NATEMU_POOL_INDEX_SLOTS` | execution prepare | pool index slots | run_k1 | K | `debug.pool.index_slots` |
| `NATEMU_PCID_SLOTS` | execution `run` | shadow slots per vCPU | boot, io, system family.toml; run_pcid | K | `debug.pcid.slots` |
| `NATEMU_PCID_CHECK` | execution `run` | slot check mode | boot, io, system family.toml | K | `debug.pcid.check` |
| `NATEMU_PCID_LIST_MAX` | execution `run` | kept list length | boot, io, system family.toml | K | `debug.pcid.list_max` |
| `NATEMU_PCID_SUBPOOL` | execution `run` | sub-pool pages | boot, io, system family.toml | K | `debug.pcid.subpool_pages` |
| `NATEMU_LOW_CR3` | execution `run` | low-CR3 guard entry | run_k1, run_u4 | K | `debug.pcid.low_cr3` (on, off, always) |
| `NATEMU_WRITABLE_ON_READ` | cli; execution `run` override | demand reads writable | run_k1 | K | `debug.memory.writable_on_read` |
| `NATEMU_FAULT_AROUND` | execution `run` override | fault-around window | run_k1 | K | `debug.memory.fault_around` |
| `NATEMU_RAM_IPA` | execution `run` | RAM IPA by arithmetic | system family.toml, run_m1 | K | `debug.memory.ram_ipa` (on, off, check) |
| `NATEMU_PERF_LOG` | cli, driver linux | timing log | popped by many scripts | K | `debug.run.perf_log` |
| `NATEMU_FP_TRAP_COUNTS` | linux.rs | per-vCPU counters at exit | run_glmark2, run_boot_smoke, tools/bench/run.py | K | `debug.run.counters` |
| `NATEMU_RAM` | driver program | run-program guest RAM | nothing (scripts only read it) | K | `machine.ram` |
| `NATEMU_FP_TRAPS` | execution `run` | fast-mode trap enables (measurement) | nothing | D | |
| `NATEMU_HALT_POLL_US` | execution | halt-poll window | nothing | D | |
| `NATEMU_ANSWER_CACHE_MB` | execution | answer cache cap | nothing | D | |
| `NATEMU_PAGE_GEN_SEED` | execution `run` (testing) | seeded page generations | nothing | D | |
| `NATEMU_IO_SPIN_MAX_US` | virtio/block.rs | owner spin bound | nothing | D | |
| `NATEMU_IO_SPIN_US` | virtio/block.rs | fixed spins | nothing | D | |
| `NATEMU_BLK_HOLD` | virtio/block.rs | interrupt hold | nothing | D | |
| `NATEMU_BLK_QUEUES` | linux.rs `Boot::new` | block queues | nothing | D | |
| `NATEMU_PLACE` | driver program | first placed page | nothing | D | (`run-program --place`) |
| `NATEMU_EXIT_LOG` | driver program | per-vCPU exit log line | nothing | D | |
| `NATEMU_PCID_STUDY_PTI` | runtime study.rs (`option_env!`, build time) | PTI in the PCID study build | nothing | D | |
| `NATEMU_DEVICE_MEMORY_CHILD` | pci/memory.rs | natemu's own child process | natemu | I | |
| `NATEMU_REPLAY`, `NATEMU_REPLAY_OLD`, `NATEMU_REPLAY_ARGS`, `NATEMU_REPLAY_ADD_ARGS`, `NATEMU_REPLAY_OLD_ADD_ARGS`, `NATEMU_REPLAY_DUMP` | execution tests | the replay gate test | tools/fexc/README.md procedure | T | |
| `NATEMU_ADMIT_CORPUS`, `NATEMU_ADMISSION_CORPUS_RESEED` | admission tests | corpus test, reseed | unit family note | T | |
| `NATEMU_QCOW_SEEDS`, `NATEMU_QCOW_KILL_CHILD`, `NATEMU_REQUIRE_QEMU_IMG` | qcow tests | seeds, crash child, qemu-img required | testkit units harness | T | |
| `NATEMU_PRODUCER_WORDS` | abi fptrap tests | producer word list | tools/fexc/test_slice1.py | T | |

Counts: **K 45** (10 deprecated duplicates of keys, 2 overrides of existing keys, 32 new debug keys, `NATEMU_RAM`),
**D 11**, **I 1**, **T 12**. Refused names (`REMOVED`): K + D = 56.

### A.2 Existing flat `[debug]` keys and removed `natemu` flags

| Old key | Old flag | New key |
| --- | --- | --- |
| `debug.check_reuse` | `--check-reuse` | `debug.translation.check_reuse` |
| `debug.page_currency` | `--page-currency` | `debug.translation.page_currency` |
| `debug.inline_gather` | | `debug.translation.inline_gather` |
| `debug.pool` | `--pool` | `debug.pool.enabled` |
| `debug.writable_on_read` | `--writable-on-read` | `debug.memory.writable_on_read` |
| `debug.fault_around` | `--fault-around` | `debug.memory.fault_around` |
| `debug.pci_testdev` | | `debug.io.pci_testdev` |
| `debug.mapped_testdev` | | `debug.io.mapped_testdev` |
| `debug.debugcon` | | `debug.io.debugcon` |
| `debug.perf_log` | `--perf-log` | `debug.run.perf_log` |
| `debug.inspect` | | `debug.run.inspect` |
| `debug.watchdog` | | `debug.run.watchdog` |
| `debug.profile` | `--profile` | `debug.profile.name` |
| `debug.profile_us` | `--profile-us` | `debug.profile.interval_us` |
| `debug.profile_start` | `--profile-start` | `debug.profile.start` (run, guest) |
| `debug.profile_objects` | `--profile-objects` | `debug.profile.objects` |

Groups: `run`, `translation`, `store`, `pool`, `pcid`, `memory`, `io`, `profile` (48 keys). No `fp` group: after
`NATEMU_FP_TRAPS` is deleted no knob acts on the FP unit alone (`engine.fp` is a user setting).

## Appendix B: landing 1's scripts (every file that sets a removed variable, passes a removed flag or an old key)

| File | What changes | Task |
| --- | --- | --- |
| `testkit/harness/runner.py` | `NATEMU_COMPILE_CACHE` → launch / `TESTKIT_COMPILE_CACHE`; launch tables | 8 |
| `testkit/harness/bench.py` | launch tables | 8 |
| `testkit/family.py`, `testkit/collect.py`, `testkit/runloop.py`, `tests/features.toml` | placement settings instead of `hide_env` | 10 |
| `testkit/harness/programs.py`, `testkit/xref.py` | `NATEMU_COMPILE_CACHE`, `NATEMU_FP` → `--set` | 10 |
| `testkit/harness/campaign.py` | `NATEMU_COMPILE_CACHE`, `NATEMU_FP`, `NATEMU_CHECK_REUSE`, `NATEMU_FEXC_FEATURE_OFF` → launch | 10 |
| `testkit/tests/{test_family,test_campaign_harness,test_programs,test_runner,test_bench}.py` | follow | 8, 10 |
| `tests/system/run_k1.py` | 20 variables (PIC, PIC_TEST, STOP_TEST, STORE_*, POOL_*, GUARDS, MISS_FAST, LOW_CR3, ...); `--page-currency`/`--pool` stay natemu-host flags | 12 |
| `tests/system/{run_u4,run_s4a,run_stop}.py` | store, guard, stop hooks | 12 |
| `tests/system/{run_s4,run_pcid,run_pic,run_k2,run_m1,run_m3,run_x3,run_initsipi}.py` | stop, PCID, PIC, gather, RAM IPA, store limit, interpreter | 12 |
| `tests/system/{run_m2,run_l3}.py`, `tests/smp/run_slice3_vm.py` | read `NATEMU_RAM` / `NATEMU_STOP_TEST` | 12 |
| `tests/system/family.toml` | argv `env` (343, 362, 410) and pcid `env` (892-927) | 12 |
| `tests/faults/{run_i5c,run_i5a_de,run_i6_faults,run_i8_faults}.py`, `tests/faults/family.toml` | AFP hidden, accurate FP | 13 |
| `tests/faults/{run_i6b,run_slice2_probes}.py` | inline string, store limits | 13 |
| `tests/lib/{run_slice1_vm,run_i5a_faults}.py` | `config`/`sets` parameters | 13 |
| `tests/fp/run_approx_special.py`, `tests/fp/family.toml` | `NATEMU_FP` env | 13 |
| `tests/boot/{run_boot_smoke,run_l1_smoke}.py`, `tests/boot/family.toml` | compile cache, region caps, counters, pcid env | 14 |
| `tests/boot/{run_fw_install,run_fw_boot}.py` | read the framework's compile cache | 14 |
| `tests/boot/{run_fw_gui,run_fw_shell}.py`, `tests/diag/run_diag.py`, `tests/devices/family.toml` | old `debug.debugcon`, `debug.watchdog`, `debug.pci_testdev`, `debug.mapped_testdev` | 14 |
| `tests/io/run_io_coverage.py`, `tests/io/family.toml` | pcid env | 14 |
| `tests/io/{run_io5,run_net_linux,run_virtio_block}.py` | `--perf-log`, `--profile*` | 14 |
| `tests/bench/{guest_userland,run_desktop}.py` (+ `test_run_web_tooling`, `test_run_speedometer`, `test_run_desktop`) | `--perf-log`, `--profile*` | 15 |
| `tests/bench/run_glmark2.py` | `NATEMU_FP_TRAP_COUNTS` | 15 |
| `tests/bench/run_paper.py`, `test_run_paper.py`, `tests/bench/family.toml` | noafp `env`, `--perf-log`, `debug.fault_around` | 15 |
| `tools/bench/run.py` | `NATEMU_FP_TRAP_COUNTS`, `--perf-log`, `--profile*` | 15 |
| `tools/bench/fwboot.py` | `debug.debugcon` | 15 |
| `tools/correctness/{boot,public-campaign}.py` | `NATEMU_COMPILE_CACHE=off` | 15 |
| `tools/fexc/replay.py` | `NATEMU_FEXC_RECORD` | 15 |

Scripts that only pop `NATEMU_PERF_LOG`/`NATEMU_COMPILE_CACHE` from a child's environment (the io runners,
`run_console`, `run_control`, `run_platform`, `tools/bench/{boot,image/scripts/bench}.py`, `run_capacity_linux`) keep
working; the pop goes with their Step 2 migration. In all: 44 scripts, 4 of their unit tests and 7 `family.toml` files
under `tests/` and `tools/`, plus 8 framework modules, `tests/features.toml` and 5 framework test files.

## Appendix C: the allowance after landing 1 (files that start natemu or natemu-host with flags)

Found by `starts_natemu` and a flag literal on December 2 (Task 11 computes the exact list): `tests/bench`
(coldtrip_report, guest_userland, repmicro_report, run_desktop, run_glmark2, run_m1_perf, run_paper, run_sampler_cost,
run_speedometer, run_web_tooling), `tests/boot` (run_boot_smoke, run_exit_fw, run_fw_gui, run_fw_shell, run_kut, run_l1,
run_l1_smoke, run_l2, run_l2_iasl, run_ovmf), `tests/devices` (run_console, run_control, run_platform), `tests/interp`
(run_interp_natemu), `tests/io` (run_fio_admission, run_io5, run_io_coverage, run_io_lifecycle_stress, run_io_matrix,
run_io_pending_compiler, run_io_quiet, run_io_stress, run_io_window_cases, run_io_windows, run_net_linux, run_serial_stress,
run_virtio_block, run_virtio_lifecycle, run_virtio_net, run_virtio_rng), `tests/smp` (run_capacity, run_capacity_linux),
`tests/system` (run_m1, run_m2), `tools/bench` (boot, canary, fwboot, image/scripts/bench, run). The run-program scripts
that pass natemu-host machine flags (`--ram`, `--pool`, `--page-currency`, `--check-reuse`, `--shadow-pool-pages`,
`--shared-code`) join it as the check finds them and leave with Tasks 26-27.

## Open decisions for the owner

1. **natemu-host's machine-setting flags.** Landing 1 adds `--config`/`--set` to natemu-host but keeps its old machine
   flags (about 57 scripts pass them), refusing a setting given both ways. Removing those flags once no script uses them
   (Task 33) changes `crates/` again and so needs a second gate, against decision (8)'s "later steps are tests-only".
   Alternatives: move all natemu-host callers in landing 1 (a much larger landing), or keep the flags with the layout
   check alone forbidding them (no second gate, dead flags remain).
2. **`NATEMU_REPLAY*` and the other cargo-test inputs (class T).** The spec names `NATEMU_REPLAY*` as an experiment
   leftover, but they are read only by `cargo test` (not the binaries) and `tools/fexc/README.md` documents the replay
   procedure. The plan leaves the 12 class-T names alone; deleting the replay test instead is a one-line change of scope.
