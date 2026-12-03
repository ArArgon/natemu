# Test framework clean-up (launch files first, shared utilities) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** natemu and natemu-host read no environment variables for settings (every knob still used becomes a grouped
`[debug.*]` key in the launch file), the framework renders each case's launch file from `family.toml`, and the plumbing
the test scripts copy from each other moves into shared `testkit` modules.

**Lean (owner, December 2: "I'd still want the repo to be lean"):** delete rather than migrate; no new machinery or
files unless they replace more than they add. Dead files go first (M0), so nothing dead is migrated. `natemu --help-debug`
is the only listing of the debug keys (no generated page). Exception lists and allowances are transient and end empty,
except the single m1-perf baseline exception (`OLD_BUILDS`).

**Architecture:** Expand, migrate, contract on the branch `mu-cleanup`, one gate before it lands on `main` (spec
"Order", amended December 2). **Expand (E1-E8):** the library gets one plain settings structure,
`natemu::debug::Settings`, carried by `Boot`, `Backing`, `Area` and `Compiler`; a new crate `natemu-launch` replaces `crates/cli/src/config.rs` and
`config/tests.rs` (moved, not added beside them: it is the only new crate) and holds the grouped `[debug.*]` keys and the
removed-variable table; natemu-host takes `--config`/`--set`. Variables, flat keys and old flags keep working through a
temporary overlay. **Migrate (M0-M21):** dead files deleted first, framework launch tables and `testkit.launch`, then every family, one commit
each, with the shared modules landing with their first callers. **Contract (C1-C4):** the framework stops passing
variables, the binaries stop reading them and refuse them, the old flags and flat keys go, the layout checks are final.
Then the gate.

**Tech Stack:** Rust 1.97 (clap 4.6.7, toml 1.2.1, serde, serde_path_to_error), Python 3.11+ (testkit, pytest, tomli-w).

**Spec:** `docs/superpowers/specs/2026-12-02-test-framework-cleanup-design.md` (owner decisions and "Settled after the
builder check" binding; "Order" amended in the same commit as this revision). Read with `AGENTS.md`,
`docs/dev/testing.md`, `tests/README.md`, `docs/guide/configuration.md`.

**Prerequisite:** the docs clean-up plan's Tasks 1 and 2 (`docs/dev/testing.md`, `docs/dev/benchmarks.md`,
`docs/guide/configuration.md` moved; `crates/cli`'s `include_str!` and help-text paths fixed). After its Task 1,
`crates/cli/src/main.rs` and `crates/launch/**` belong to this plan.

## Global Constraints

- natemu and natemu-host read no environment variable for a setting once C4 lands; `NATEMU_DEVICE_MEMORY_CHILD` (set by
  natemu for a child it starts) stays. Cargo-test inputs (Appendix A, class T) are not read by the binaries: out of scope.
- A removed variable is never ignored silently: from C2/C3 natemu-host and natemu refuse to start when one is set and
  name the key that replaced it. The removed names live only in Rust (a const table in `natemu-launch`); the refusal
  is transitional and is deleted at the start of milestone M4 (spec). Names they never read (`NATEMU_RAW_ROOT`, `NATEMU_ANSWERS`, ...) are left alone.
- Debug settings are hidden from users: `natemu --help` and `docs/guide/configuration.md` show only user settings plus
  one line saying where the debug settings are. Each debug key is declared once in code (name, type, default, one-line
  description); the parser and `natemu --help-debug` (the only listing) both come from it;
  `docs/guide/configuration.md` says in one line to run `natemu --help-debug`.
- `natemu --help` headings: Machine, Boot, Disks and devices, Network, Display and console, Engine, Control. Only clap's
  `help_heading`, `next_help_heading`, `hide`; no custom help code.
- natemu-host takes `--config FILE` and `--set KEY=VALUE` with the same format; a key unknown to the format is an error.
- The library's only registry dependencies stay serde and serde_json; TOML parsing lives in `crates/launch`.
- Launch tables: `[suite.launch]` and `[suite.cases.<name>.launch]`, natemu's format unchanged; the case's table merged
  over the suite's key by key, arrays (such as `[[disk]]`) replaced whole; a case cannot remove a suite key. Placeholders
  as in argv; a string that is exactly one matrix placeholder takes the parameter's type; any other use stays a string,
  inside arrays of tables too. Written to `{out}/launch.toml` after the inputs resolve and the variant is chosen, just
  before the case starts; passed as `{launch}`; the case's log records the file. A case without a launch table behaves
  as today.
- Scripts only override run-time settings on the framework's file (`set("boot.kernel.image", path)` style), saving next to
  it; no script builds a launch from nothing.
- Shared plumbing lives in `testkit/`; `tests/lib` keeps only test logic several families share.
- Results shape: `{"results": [{"name", "outcome", "diffs"}]}`. Forbidden kernel lines: `BUG:`, `Oops:`,
  `Kernel panic`, `Call Trace:`. `program_harness` common options: `--fexc --out --host --runtime --only --cpus`.
- The layout check is `testkit/tests/test_layout.py`; its allowance only shrinks and is empty at C1.
- No migrated test checks less; locked answers and expectations do not change. Each launch migration puts the old command
  line and the new launch file, mapped flag by flag, in the commit message.
- Every commit is green on the narrow runs its task names (bisectable history). Tests run only through
  `tools/natemu-test`. One `--gate` at the branch tip, before landing on `main`.
- Every launch of natemu gets the framework's compile cache (or an explicit `off`); nothing falls back to
  `~/Library/Caches`. During E and M the runner keeps exporting `NATEMU_COMPILE_CACHE` (still read); migrated launches get
  `engine.compile_cache` from the rendered launch.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. `third_party/FEX` is not touched.

## Review Focus

- A removed variable set in the caller's environment (a shell with `NATEMU_FP=accurate`): after contract natemu must
  refuse at start naming `engine.fp`, never run fast mode silently. Tests: E6 (`refuses_every_removed_variable`), C2, C3.
- An old flat `[debug]` key in a hand-written file or `--set` (`[debug] pool = false`, `--set debug.watchdog=5`) after
  contract: refused naming the new key, not "unknown field". Test: C3 (`old_debug_keys_name_their_new_place`).
- A `host.afp = false` variant on a Mac with AFP: hiding must reach every natemu it starts, or the variant passes while
  running with AFP. Tests: M3 (`hidden_feature_reaches_run_program`, `campaign_part_hides_afp_through_set`), M1
  (`placement_settings_without_a_launch_table_are_refused`).
- A launch table with a placeholder the case cannot fill (`{launch}` with no table, `{vcpu}` typo): a collection error
  naming case and placeholder, not a `KeyError` mid-run. Test: M1 (`unknown_placeholder_is_a_collection_error`).
- natemu-host during the transition given a setting both as its old flag and as a key (`--ram 0x4000000 --set
  machine.ram=8M`): refused, never one silently winning; a framework-rendered launch for a run-program case (which names
  kernel-boot keys run-program does not use) is accepted with the unused keys listed once. Tests: E8.

---

## File structure

| Path | Responsibility |
| --- | --- |
| `crates/host/src/debug.rs` (new) | `natemu::debug::Settings`: groups, typed enums, `Default`, `Serialize`/`Deserialize`, `validate`; the E-phase `with_legacy_env` (removed in C4) |
| `crates/host/src/execution.rs` | `ControlWords`; `Backing`, `Area`, `Compiler` carry the settings |
| `crates/host/src/{linux,probe}.rs` | `Boot.debug`; probe takes the hidden-feature mask |
| `crates/launch/` (new crate `natemu-launch`, replacing `crates/cli/src/config*.rs`) | `config.rs` (moved), `config/tests.rs`, `tests/example.toml` (moved), `debug.rs` (key metadata, `--set`, `--help-debug` text), `removed.rs` (const table of removed variables, refusal) |
| `crates/cli/src/{main,flags}.rs` | clap headings, `--help-debug`; the flags layer |
| `crates/driver/src/drivers/{mod,linux,program}.rs` | `--config`/`--set` |
| `testkit/launchfile.py` (new) | merge, render, write and edit launch tables |
| `testkit/launch.py` (new) | `Natemu`: start natemu from a launch file, watch it, stop it |
| `testkit/{results,program_harness,control_client,guest_userland,boot_timing}.py` (new) | shared plumbing |
| `testkit/tests/test_layout.py` | launch, cache and `crates/` environment checks; the allowance (transient); `OLD_BUILDS` |

---

## Phase E: expand (additive natemu changes; nothing callers use stops working)

Each E task ends with `tools/natemu-test run tests/unit -k rust` and `tools/natemu-test run` (affected tier) green.

### Task E1: `natemu::debug::Settings`

**Files:** Create `crates/host/src/debug.rs`; modify `crates/host/src/lib.rs`; test in `debug.rs`.

**Interfaces:**
- Produces (fields `pub`; derive `Clone, Debug, PartialEq, Serialize, Deserialize`, `#[serde(deny_unknown_fields, default)]`;
  `Default` = today's unset-variable behaviour):
  - `Settings { run: Run, translation: Translation, store: Store, pool: Pool, pcid: Pcid, memory: Memory, io: Io, profile: Profile }`
  - `Run { perf_log: Option<PathBuf>, inspect: bool /*true*/, watchdog: Option<u64> /*seconds*/, counters: bool }`
  - `Translation { page_currency: PageCurrency, check_reuse: bool, inline_gather: bool /*true*/, inline_string: bool /*true*/, pic: Option<Pic>, pic_test: PicTest, stop_at: StopAt, check_links: bool, check_block_at: bool, fast_miss: bool /*true*/, guards: bool /*true*/, guard_far_test: bool, guard_stop: Option<String> /*"owner,trigger,layout,word" hex*/, interpreter: bool /*true*/, l1_arena_cap: u64, hide_features: Vec<String>, record_requests: Option<PathBuf> }`
  - `Store { code_limit, record_limit, l2_limit, l2_window, region_chunks: Option<u64>, region_bytes: u64, trampoline_test: bool, trampoline_watch: Vec<String> /*hex RIPs*/ }`
  - `Pool { enabled: bool /*true*/, lookup: bool /*true*/, ring_kib: Option<usize>, index_slots: Option<usize> }`
  - `Pcid { slots: u64 /*cache::PCID_SLOTS_DEFAULT*/, check: bool, list_max: u64, subpool_pages: u64, low_cr3: LowCr3 }`
  - `Memory { writable_on_read: bool /*true*/, fault_around: FaultAround /*default window*/, ram_ipa: RamIpa }`
  - `Io { pci_testdev: bool, mapped_testdev: bool, debugcon: Option<PathBuf> }`
  - `Profile { name: Option<PathBuf>, interval_us: Option<u64>, start: ProfileStart /*Run*/, objects: bool /*true*/ }`
  - Enums, `#[serde(rename_all = "kebab-case")]`: `PageCurrency { On, Off, Check, CheckHalt }`, `Pic { Off, User, User64, All }`,
    `PicTest { None, And, Str, Body, Svc, Forge, ForgeNoncanonical, ForgeHalf }`, `StopAt { None, Tail, Step, X87, Flush, RepEntry, RepMove, RepSvc, FpStep, Spurious, TailX87 }`,
    `LowCr3 { On, Off, Always }`, `RamIpa { On, Off, Check }`, `ProfileStart { Run, Guest }`; `FaultAround(u64)`
    deserialized from `"off"` or `"8"`/.../`"512"`. Each enum has `fn word(self) -> u64` (the `cache::` constant) and
    `FromStr` with the old variable's spellings.
  - `impl Settings { pub fn validate(&self) -> Result<(), String> }`: the env parsers' static checks, messages naming
    the key: `pcid.slots` in `1..=shadow::SLOTS_MAX`; `pcid.list_max` 0 or `1..=shadow::LIST_MAX`; `pcid.subpool_pages`
    0 or `>= shadow::SUBPOOL_MIN`; `store.region_bytes` 0 or a multiple of 16 in `cache::MIN_REGION_CAP..=cache::REGION_BYTES`;
    `store.trampoline_test` refused with `stop_at != None`; `trampoline_watch` at most 2 hex values; `pool.ring_kib` and
    `pool.index_slots` both or neither and a valid layout; `guard_stop` four hex fields, layout 3 or 4, only in an
    `io-test-hooks` build; `hide_features` through `admission::forced_off`.
  - `impl Settings { pub fn with_legacy_env(self) -> Result<Self, String> }` (E only, removed in C4): every class-K
    variable of Appendix A that the library read, when set, overrides its field with the old parser's rules (the library's
    variables won over flags and the file before, so they still do).

- [ ] **Step 1: Write the failing tests:** `defaults_are_the_unset_environment` (`pcid.slots == cache::PCID_SLOTS_DEFAULT`,
  `memory.fault_around.0 == DEFAULT_WINDOW`, `page_currency.word() == cache::PAGES_ON`, `pool.enabled && pool.lookup`,
  `pic.is_none()`); `validate_refuses_what_the_variables_refused` (one assertion per rule, message contains the key);
  `enums_round_trip_their_old_spellings` (every old variable value parses, `word()` equals the old constant);
  `deny_unknown_fields` (`toml`-free: `serde_json::from_str::<Settings>(r#"{"pcid":{"slot":4}}"#)` fails).
- [ ] **Step 2: Run, expect FAIL:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 3: Implement.** (`with_legacy_env` is tested in E2 where it is first called.)
- [ ] **Step 4: Run, expect PASS:** `tools/natemu-test run tests/unit -k rust`
- [ ] **Step 5: Commit** `host: natemu::debug::Settings, the debug settings as one typed structure`

### Task E2: `run` and the control words

**Files:** `crates/host/src/execution.rs` (`run`, `Area`, `Backing::vcpu`, `k1_stats`, `enter`); callers of `prepare_*`
create the settings with `Settings::default().with_legacy_env()?` (cli `main.rs`, driver `linux.rs`/`program.rs`, host
`linux.rs`, `owners.rs`).

**Interfaces:**
- `pub(crate) struct ControlWords { miss_fast_off, guards_off, low_cr3_off, pcid_slots, pcid_check, pcid_list_max, pcid_subpool, guard_far_test, interpreter_off, l1_arena_cap, writable_on_read_off, ram_ipa_mode, fault_around, pic, pic_test, stop_test, region_cap, store_test, check_block_at: u64, store_test_watch: [u64; 2], guard_stop: Option<[u64; 4]>, pool_on: bool }`
- `pub(crate) fn control_words(d: &debug::Settings, driver_pic: u64) -> ControlWords` (pure; the enums' `word()`,
  `pic = d.translation.pic.map_or(driver_pic, Pic::word)`). `run` writes each word where it wrote the env value.
- `Backing.debug: Arc<debug::Settings>`; `Area.debug: &'a debug::Settings`; `k1_stats` reads `check_links`;
  `enter` passes the hidden mask to the probe (E3 changes `Probe::read`; here `enter` keeps calling it as is).
- Temporary in this task: `prepare_*` keep their signatures and store `Arc::new(Settings::default().with_legacy_env()?)`
  in `Backing` (E3 makes it a parameter).

- [ ] **Step 1: Failing tests:** `control_words_of_the_defaults_are_the_unset_environment`; `control_words_follow_each_key`
  (one assertion per word); `legacy_env_overrides_as_before` (with `NATEMU_PCID_SLOTS=2` set for the test under the
  crate's existing env lock, `with_legacy_env` gives `pcid.slots == 2`; with `NATEMU_LOW_CR3=bad` it fails naming the variable).
- [ ] **Step 2: FAIL**, `tools/natemu-test run tests/unit -k rust`. **Step 3: Implement.** **Step 4: PASS**, same, plus
  `tools/natemu-test run tests/system -k "k1 or pcid or stop"` (env-driven cases unchanged).
- [ ] **Step 5: Commit** `host: run writes the control record from the settings (variables still overlay them)`

### Task E3: prepare, store, pool, compiler and probe

**Files:** `crates/host/src/execution.rs` (`prepare_*`, `pool_layout_from_env`, `parse_store_bound_u64`, `Compiler`,
`record_request`), `crates/host/src/probe.rs`, callers.

**Interfaces:**
- `prepare_with_firmware(.., shared_code_mib: Option<usize>, debug: Arc<debug::Settings>)`,
  `prepare_with_guest_state_alias(.., shared_code_mib: Option<usize>, debug: Arc<debug::Settings>)`; `prepare` and
  `prepare_with_pool` pass `Arc::default()`. Store limits from `debug.store.*` (`None`: the layout's value, same bounds,
  error naming `debug.store.<key>`); pool layout from `debug.pool.{ring_kib,index_slots}`.
- `Compiler.debug: Arc<debug::Settings>`; `Compiler::new(fexc: &Path, cpu: &Vcpu, max_instructions: Option<u32>, debug: Arc<debug::Settings>)`;
  `Compiler::record_request(&self, body: &[u8])` writes to `debug.translation.record_requests`.
- `Probe::read(cpu: &Vcpu, hidden: u64)`; `enter` passes `admission::forced_off(&area.debug.translation.hide_features.join(","))?`.
- The env reads these replace move into `with_legacy_env` (E1) so callers that still set them keep working.

- [ ] **Step 1: Failing tests:** `store_limits_come_from_the_settings` (`store.code_limit = Some(1 << 20)` →
  `Header::code_limit == 1 << 20`; `Some(0)` refused naming `debug.store.code_limit`); `pool_layout_comes_from_the_settings`;
  `hidden_features_reach_the_probe_mask` (pure part: `forced_off` of the joined list).
- [ ] **Step 2: FAIL. Step 3: Implement. Step 4: PASS** (`tools/natemu-test run tests/unit -k rust`,
  `tools/natemu-test run tests/faults -k i5c`, `tools/natemu-test run tests/faults -k slice2-probes`).
- [ ] **Step 5: Commit** `host: prepare, the compiler and the probe take the settings`

### Task E4: `Boot` carries the settings

**Files:** `crates/host/src/linux.rs` (`Boot`, `Boot::new`, its `prepare`, the counters print at 1572), readers in
`crates/cli`, `crates/driver`.

**Interfaces:** `linux::Boot.debug: Arc<debug::Settings>` replaces `Boot.{check_reuse, page_currency, writable_on_read,
fault_around, inline_gather, pool, pci_testdev, mapped_testdev, debugcon}`; `NATEMU_FP_TRAP_COUNTS` → `debug.run.counters`
(the variable moves into `with_legacy_env`). `Boot.watchdog` and `Boot.profile` stay typed fields, filled from
`debug.run.watchdog` and `debug.profile` by the launch crate.

- [ ] Steps: failing test `boot_debug_defaults_match_the_old_fields` (`Boot::new(..).debug` equals what the old field
  defaults were); implement; `tools/natemu-test run tests/unit -k rust` and `tools/natemu-test run tests/devices -k
  "pci-multibar or mapped-bar"`; commit `host: Boot.debug replaces its separate debug fields`.

### Task E5: the `natemu-launch` crate (move only)

**Files:**
- Create `crates/launch/Cargo.toml` (package `natemu-launch`; deps `natemu`, `natemu-abi`, `serde`, `toml`,
  `serde_path_to_error`), `crates/launch/src/lib.rs`; workspace `Cargo.toml` members.
- `git mv crates/cli/src/config.rs crates/launch/src/config.rs`, `crates/cli/src/config/tests.rs crates/launch/src/config/tests.rs`,
  `crates/cli/tests/example.toml crates/launch/tests/example.toml` (fix its `include_str!` paths, including
  `docs/guide/configuration.md`); the tests that parse a clap command line stay in `crates/cli`.
- Create `crates/cli/src/flags.rs` (`apply_flags`, `Given`, the old deprecation warnings).
- Modify `testkit/harness/bench.py` (`CLI_CONFIG` → `CONFIG_PATHS = ('crates/launch/src/config.rs', 'crates/cli/src/config.rs')`;
  `platform_off` looks in both, the first that exists at that revision), `testkit/tests/test_bench.py`.
- Modify `tests/diag/family.toml`, `tests/devices/family.toml` covers: add `crates/launch/**`, `crates/host/src/debug.rs`.

**Interfaces:** `natemu_launch::config::{Config, Disk, Nic, Rng, Console, OnReset, Uefi, load_file, set, to_boot, boolish, port_forward, page_currency, profile_start}`;
`validate` split into `pub fn validate_settings(cfg: &Config) -> Result<(), String>` (machine, devices, display,
`cfg.debug.validate()`) and `pub fn validate_boot(cfg: &Config) -> Result<(), String>` (exactly one of kernel, firmware,
UEFI; fexc; initrd and cmdline only with a kernel). `Config` gains `pub debug: natemu::debug::Settings` (the flat
`[debug]` fields map into it) and `pub given: BTreeSet<String>` (keys the file or `--set` assigned).

- [ ] **Step 1:** Move; `cargo build --workspace`. Failing test in `test_bench.py`:
  `platform_off_finds_keys_in_either_config_path` (a fake tree with only `crates/launch/src/config.rs` naming
  `machine.pvpanic` gives `['machine.pvpanic=false']`; one with only the old path too).
- [ ] **Step 2: FAIL**, `tools/natemu-test -m pytest testkit/tests/test_bench.py -q -p no:cacheprovider`.
- [ ] **Step 3:** Implement `platform_off`, the `validate` split.
- [ ] **Step 4: PASS:** the pytest command, `tools/natemu-test run tests/unit -k rust`, `tools/natemu-test run tests/diag`.
- [ ] **Step 5: Commit** `launch: the launch-file format moves into natemu-launch for natemu-host to share`

### Task E6: grouped `[debug.*]` keys, `--set`, the removed-variable table

**Files:** Create `crates/launch/src/debug.rs`, `crates/launch/src/removed.rs`; modify
`crates/launch/src/config.rs`, `config/tests.rs`.

**Interfaces:**
- The file's `[debug]` table: a pre-pass on the `toml::Table` takes the flat keys (Appendix A.2, still accepted in E/M)
  out into their new places, then `Settings` deserializes it (`deny_unknown_fields`); `Path` fields resolved against the
  file's folder afterwards.
- `natemu_launch::debug::Key { group: &'static str, name: &'static str, kind: Kind, default: &'static str, help: &'static str, set: fn(&mut Settings, &str) -> Result<(), String> }`,
  `enum Kind { Bool, Unsigned, Text, Path, Choice(&'static [&'static str]), List }`, `pub const KEYS: &[Key]` (48 keys,
  Appendix A), `pub const MOVED: &[(&str, &str)]` (Appendix A.2); `pub fn set_text(s: &mut Settings, key: &str, text: &str) -> Result<(), String>`
  (the `--set debug.G.K=V` path).
- `removed.rs`: `pub const REMOVED: &[(&str, Option<&str>)]` (name, replacing key or `None` for deleted; one row per
  Appendix A K/D name, 56 rows; the only place the names are listed),
  `pub fn refuse_removed(vars: impl Iterator<Item = (OsString, OsString)>) -> Result<(), String>` (defined and tested
  here, called from C2/C3): one line per set name, e.g. `NATEMU_PCID_SLOTS is no longer read: use --set debug.pcid.slots=... or [debug.pcid] slots in the launch file`.

- [ ] **Step 1: Failing tests:** `grouped_debug_tables_set_the_settings`; `set_reaches_every_debug_key` (walk `KEYS`);
  `file_and_set_agree` (for every key, a non-default value through the file and through `--set` give equal `Settings`);
  `every_settings_leaf_has_a_key` (serialize `Settings::default()` to `serde_json::Value`, every leaf path `g.k` is a
  `KEYS` entry and every entry is a leaf); `every_declared_default_is_settings_default`; `flat_debug_keys_still_work`
  (`[debug] pool = false` → `debug.pool.enabled == false`, until C3); `refuses_every_removed_variable` (each `REMOVED`
  name refused naming its key; `NATEMU_RAW_ROOT`, `NATEMU_DEVICE_MEMORY_CHILD`, `NATEMU_REPLAY` pass).
- [ ] **Step 2: FAIL. Step 3: Implement. Step 4: PASS** (`tools/natemu-test run tests/unit -k rust`).
- [ ] **Step 5: Commit** `launch: grouped [debug.*] keys, one key declaration, the removed-variable table`

### Task E7: `--help-debug` and the `--help` headings

**Files:** `crates/launch/src/debug.rs` (`help_text`), `crates/cli/src/main.rs`; `docs/guide/configuration.md` (one
line: "debug settings: run `natemu --help-debug`"; the `[debug]` rows and the example's `[debug]` block stay until C3).

**Interfaces:**
- `pub fn help_text() -> String` (grouped by `debug.*` group: name, type, default, description).
- `natemu --help-debug` (`#[arg(long, help_heading = "Control")]`):
  handled in `main` right after parsing, before anything else (before the C3 refusal, before inputs are checked); exits 0.
- `help_heading` on every user flag: Machine (`--ram --vcpus`), Boot (`--kernel --uefi --firmware --initrd --cmdline`),
  Disks and devices (`--disk --rng --virtio-transport`), Network (`--net --net-forward --net-host-loopback`), Display and
  console (`--serial --serial-stdin`), Engine (`--fexc --runtime --fp --speculation-barriers --compile-cache
  --compile-cache-mb`), Control (`--config --set --help-debug`). The debug flags (`--page-currency --writable-on-read
  --fault-around --pool --check-reuse --perf-log --profile --profile-us --profile-start --profile-objects`) get
  `hide = true` (they still work until C3).

- [ ] **Step 1: Failing tests:** `help_debug_lists_every_key` (`help_text()` names every `KEYS` entry with its default);
  `help_groups_user_flags_under_headings` (seven headings in order in `render_long_help`; no hidden debug flag shown;
  `--help-debug` shown); `help_debug_prints_the_table` (integration test `crates/cli/tests/help.rs`,
  `env!("CARGO_BIN_EXE_natemu")` with `--help-debug` and no other argument exits 0, prints `debug.pcid.slots`).
- [ ] **Step 2: FAIL. Step 3: Implement. Step 4: PASS** (`tools/natemu-test run tests/unit -k rust`).
- [ ] **Step 5: Commit** `natemu: --help grouped by class, --help-debug lists the debug keys`

### Task E8: natemu-host takes `--config` and `--set`

**Files:** `crates/driver/Cargo.toml`, `crates/driver/src/drivers/{mod,linux,program}.rs` and its tests.

**Interfaces:**
- `Cli { runtime, #[arg(long, global = true)] config: Option<PathBuf>, #[arg(long = "set", global = true)] set: Vec<String>, command }`;
  `fn launch(cli: &Cli) -> Result<Config>` (file, then `--set`, then `validate_settings`; never `validate_boot`);
  `program::run(resident, args, matches: &ArgMatches, cfg: &Config)`, `linux::run(resident, args, matches, cfg)`.
- natemu-host accepts the whole launch format: a key unknown to the format is an error (the format's `deny_unknown_fields`);
  a known key the subcommand does not use (`const PROGRAM_USES` / `const LINUX_USES`, Appendix A.3) is listed once on
  stderr, `natemu-host run-program: not used here: boot.kernel.image, disk.root`.
- Transition rule (until C2): a machine setting given on the command line (`matches.value_source(id) ==
  Some(ValueSource::CommandLine)`; defaults and `args_override_self` repeats do not count) and also in `cfg.given` is
  refused. Otherwise a given key wins over the subcommand's default; an ungiven key keeps it (run-program's pool stays off
  unless `debug.pool.enabled` is given).
- The settings reach `prepare_with_*`, `Compiler::new` and `Boot.debug` as `Arc<Settings>` (then `with_legacy_env`, until C4).

- [ ] **Step 1: Failing tests:** `config_and_set_reach_both_subcommands`; `a_setting_given_as_flag_and_key_is_refused`;
  `a_repeated_flag_alone_is_not_a_conflict` (`--ram A --ram B` with no key); `an_unknown_key_is_an_error`;
  `a_rendered_run_program_launch_is_accepted` (the launch M1 renders for a run-program case, fixture
  `crates/driver/tests/run_program_launch.toml` with `boot.kernel`, `[[disk]]` and `debug.pcid`: accepted, unused keys
  listed); `run_program_keeps_its_pool_default`.
- [ ] **Step 2: FAIL. Step 3: Implement. Step 4: PASS** (`tools/natemu-test run tests/unit -k rust`,
  `tools/natemu-test run --tier smoke`).
- [ ] **Step 5: Commit** `natemu-host: --config and --set in natemu's format`

---

## Phase M: migrate (tests and framework only; one family per commit, each green)

### Task M0: dead files first

Re-derive the list at this point, so nothing dead is migrated. A file under `tests/` or `tools/` is dead when no family
(`family.toml` argv, its harness, `IN_PROCESS`), no launcher (`tools/natemu-test`, `tools/*.sh`), no recipe in
`testkit/inputs.py` or `testkit/artifacts.py`, no import from any of those (`test_layout.py`'s `_closure`) and no current
documented procedure (a doc outside `docs/restructure/` that tells a person to run it) uses it; test files of dead
modules go with them. Such a file is deleted, not migrated. A script that only a person runs under `tools/vmlock.py` is
dead unless a current doc names it.
- [ ] **Step 1:** List each file with the searches that found nothing (commit message).
- [ ] **Step 2:** `git rm` them; `tools/natemu-test run --tier smoke` and
  `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider` pass. Appendices B and C shrink by
  what went.
- [ ] **Step 3:** Commit `tests, tools: delete files nothing runs, imports or documents`.

### Task M1: launch tables in `family.toml`

**Files:** Create `testkit/launchfile.py`; modify `testkit/family.py` (`Suite.launch`), `testkit/collect.py`,
`testkit/harness/runner.py`, `testkit/harness/bench.py`; tests `testkit/tests/test_launchfile.py` (new),
`test_runner.py`, `test_bench.py`.

**Interfaces (`testkit/launchfile.py`):**
- `merge(base: dict, over: dict) -> dict`; `render(table: dict, values: dict[str, object], matrix: dict[str, object]) -> dict`;
  `matrix_values(variant) -> dict[str, object]` (each parameter by the last segment of its key; a collision raises);
  `case_launch(suite, spec, placement_settings: dict) -> dict | None`
  (`merge(merge({"engine": {"compile_cache": "{compile_cache}"}}, suite.launch), spec.get("launch", {}))`, placement
  merged last; a placement key the case also sets raises; `None` when neither has a table);
  `write(table: dict, out: pathlib.Path) -> pathlib.Path` (`tomli_w`); `class LaunchError(ValueError)`.
- Collection errors (`LaunchError` surfaced on the item): an unknown placeholder; `{launch}` without a table; placement
  settings on a runner or bench case without a launch table; the floor: a bench
  case with a launch table whose `baseline`, or a `TESTKIT_BENCH_AT` revision, has no `crates/launch/` (`git cat-file -e
  REV:crates/launch`), "a build before crates/launch cannot read this launch format".
- Runner and bench: render with the argv values plus `compile_cache` and the matrix, write before the case starts, add
  `launch`; `command_header` appends `# launch.toml:` and the file. The runner still exports `NATEMU_COMPILE_CACHE` (C1
  stops it).

- [ ] **Step 1: Failing tests:** `merge_replaces_arrays_and_merges_tables`; `exact_matrix_placeholder_takes_the_type`;
  `unknown_placeholder_is_a_collection_error`; `placement_settings_without_a_launch_table_are_refused`;
  `placement_and_case_setting_the_same_key_is_refused`;
  `runner_writes_launch_toml_and_passes_it`; `bench_launch_needs_a_build_with_crates_launch` (fake repo, a `baseline`
  revision without `crates/launch/`).
- [ ] **Step 2: FAIL** `tools/natemu-test -m pytest testkit/tests/test_launchfile.py testkit/tests/test_runner.py testkit/tests/test_bench.py -q -p no:cacheprovider`
- [ ] **Step 3: Implement. Step 4: PASS**, same command and `tools/natemu-test run --tier smoke`.
- [ ] **Step 5: Commit** `testkit: [suite.launch] and per-case launch tables, rendered to {out}/launch.toml, passed as {launch}`

### Task M2: `testkit.launch` and the testing docs

**Files:** `testkit/launchfile.py` (`LaunchFile`), create `testkit/launch.py`, `testkit/tests/test_launch.py`;
`docs/dev/testing.md` ("Writing tests": a section "A case's launch": example, `{launch}`, merge and typing rules, how a
script starts natemu), `tests/README.md` ("Adding a script"), runner and bench docstrings.

**Interfaces:**
- `class LaunchFile`: `load(path)` (classmethod), `get(key, default=None)`, `set(key, value) -> LaunchFile` (dotted;
  `disk.<id>.<field>` addresses a device by id), `save(path) -> pathlib.Path`, `table: dict`.
- `sets(settings: dict[str, object]) -> list[str]` (`['--set', 'k=v', ...]`, booleans `true`/`false`, lists comma-joined).
- `class Natemu(binary, launch: pathlib.Path | LaunchFile, workdir, sets: Sequence[str] = ())`: `start()` (writes
  `workdir/launch.toml`, `serial.output = workdir/serial.log` unless set; `binary --config ... [--set ...]` in its own
  process group, stdout/stderr to `workdir/{stdout,stderr}.log`); `wait_for(pattern, timeout) -> re.Match | None`;
  `send_signal_at(pattern, sig, timeout) -> bool`; `wait(timeout) -> int | None`; `stop()` (SIGTERM then SIGKILL to the
  group); `serial() -> str` (line endings cleaned); `exit_status`; `stop_reason` (last `natemu: <Stop>` stderr line);
  context manager stops the group. It refuses a launch without `engine.compile_cache` (the fail-closed cache rule).

- [ ] Steps: failing tests with a fake binary (`start_uses_only_config_and_set`, `serial_is_cleaned`,
  `stop_reason_is_read_from_stderr`, `stop_kills_the_group`, `launchfile_set_edits_a_device_by_id`,
  `a_launch_without_a_compile_cache_is_refused`); FAIL with `tools/natemu-test -m pytest testkit/tests/test_launch.py -q -p no:cacheprovider`;
  implement; PASS; write the docs; commit `testkit: launch module (LaunchFile, Natemu); docs: a case's launch`.

### Task M3: the framework's harnesses pass settings

**Files:** `tests/features.toml` (`hide_env` → `hide = { "debug.translation.hide_features" = ["afp"] }`),
`testkit/family.py` (`Placement.settings` replaces `Placement.env`), `testkit/runloop.py:110`, `testkit/collect.py`,
`testkit/harness/programs.py` (`_run_natemu(n, fexc, p, sets: list[str], work, max_block)`), `testkit/xref.py`,
`testkit/harness/campaign.py` (`boot(..., settings: dict)` writes a launch and starts it with `Natemu`; `run_part` reads
the placement and variant, not the environment; `check_reuse = true` → `debug.translation.check_reuse`); tests
`test_family.py`, `test_programs.py`, `test_campaign_harness.py`.

- [ ] Steps: failing tests `hidden_feature_reaches_run_program`, `campaign_part_hides_afp_through_set`,
  `programs_passes_the_framework_cache`; FAIL with `tools/natemu-test -m pytest testkit/tests/test_family.py testkit/tests/test_programs.py testkit/tests/test_campaign_harness.py -q -p no:cacheprovider`;
  implement; PASS, then `tools/natemu-test run tests/fp -k "i8 and afp=False"` and
  `tools/natemu-test run --tier campaign tests/correctness/family.toml -k "libm32 and afp=False"` (one part); commit
  `testkit: feature hiding, fp mode and compile cache reach natemu as settings`.

### Task M4: the layout check with its allowance

**Files:** `testkit/tests/test_layout.py`, fixtures under `testkit/tests/fixtures/layout/`.

**Interfaces:** `MACHINE_FLAGS: frozenset[str]` (every `natemu` long flag but `--config --set --help-debug`, and
natemu-host's machine flags: `--ram --vcpus --fp --pool --page-currency --check-reuse --speculation-barriers
--serial-stdin --compile-cache --compile-cache-mb --perf-log --shadow-pool-pages --shared-code --rng --pvpanic --smbios
--ps2 --transport --pci-testdev --no-mailbox --initrd --cmdline --firmware --firmware-start --serial --watchdog-ms`);
`starts_natemu(path) -> bool` (regex `release/natemu(-host)?\b|\bn\.(stub|host)\b|natemu_(stub|host|entry)|\b(a|args)\.natemu\b|['"](run-program|boot-linux)['"]`);
`flag_launches(path) -> list[int]` (AST: list/tuple literals holding a `MACHINE_FLAGS` string, outside `add_argument`);
`ALLOWANCE: dict[str, str]` (Appendix C as found, transient: empty at C1); a false positive is fixed in the
detector, never listed; `OLD_BUILDS: dict[str, str]` (launches of a fixed old build that takes old flags, not part of the
allowance: `tests/bench/run_m1_perf.py` → "baseline ecec5d77, before crates/launch: the old binary takes old flags").
Tests: `test_natemu_is_started_from_a_launch_file`, `test_the_allowance_only_lists_offenders`, detector tests on the
fixtures (`flags.py`, `config.py`, `argparse.py`).

- [ ] Steps: write; show failing with a scratch `tests/lib/zz_probe.py` (`[n.stub, '--kernel', k]`) and with one
  allowance entry removed; restore; PASS with `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider`;
  commit `testkit: layout check: natemu started from a launch file (shrinking allowance)`.

### Migration procedure (M5-M19)

Each family task applies:
1. Fixed launch settings go into `[suite.cases.<n>.launch]` (or `[suite.launch]`); the script takes `--launch {launch}`.
2. Run-time settings are `LaunchFile.set` and saved next to the original; natemu starts through `testkit.launch.Natemu`;
   natemu-host gets `--config LAUNCH` plus `testkit.launch.sets({...})` per invocation.
3. An environment variable set for natemu or natemu-host becomes its Appendix A key; a `family.toml` `env = { NATEMU_... }`
   or `argv = ["env", "NATEMU_...", ...]` becomes the case's launch table; a variable a script only reads for itself
   (`NATEMU_RAM`) becomes the default it falls back to; a removed `natemu` flag or old flat key becomes its Appendix A.2 key.
4. The script's `NATEMU_PERF_LOG`/`NATEMU_COMPILE_CACHE` pops and its process-group, timeout, stop and serial-cleaning
   code are deleted.
5. A launch that named no compile cache gets the framework's (rendered launch); one that says `off` keeps `off`.
6. Commit message: old command line and new launch file mapped flag by flag; the family's cases run
   (`tools/natemu-test run tests/<family> -k <cases>`), checks and locked answers unchanged; `ALLOWANCE` entries removed.

### Task M5: the four disk and network runners

**Files:** `tests/io/{run_virtio_rng,run_virtio_block,run_io_matrix,run_net_linux}.py`, `tests/io/family.toml`.
Procedure; `tools/natemu-test run tests/io -k "virtio-rng or virtio-block or io-matrix or net"`; commit.

### Task M6: `testkit.boot_timing` and the boot-timing benchmarks

**Files:** create `testkit/boot_timing.py`, `testkit/tests/test_boot_timing.py`; `tools/bench/{boot,fwboot,run}.py`;
`tests/bench/family.toml` (the cases using them, with launch tables); the bench harness renders `engine.compile_cache`
for every case that names none (cases through `tools/bench/run.py` that name no cache today used `~/Library/Caches`).

**Interfaces:** `@dataclass Mark(name: str, pattern: re.Pattern)`; `@dataclass Timing(marks: dict[str, float | None], exit_status: int | None, stop_reason: str | None)`;
`time_boot(natemu: Natemu, marks: Sequence[Mark], cap: float) -> Timing`; `summary(runs: Sequence[Timing]) -> dict`
(per mark `min`, `median`, `max`, `n`: the shape the three tools write today).

- [ ] Steps: failing tests `marks_are_timed_from_start`, `a_missing_mark_is_none_not_an_error`,
  `summary_matches_the_old_shape`; implement; move the three tools; `tools/natemu-test -m pytest testkit/tests/test_boot_timing.py -q -p no:cacheprovider`
  and one boot of each tool's bench case on the M4. A case whose cache changed from the home folder to the framework's is
  an A/B against the stored baseline (AGENTS.md benchmark rules): its difference and cause go in the commit, and
  `docs/dev/benchmarks.md` is updated only if a page number moves beyond its noise. Commit
  `testkit: boot_timing; tools/bench boot.py, fwboot.py, run.py share it and get the framework's cache`.

### Task M7: `testkit.program_harness` with `tests/system` (hooks)

**Files:** create `testkit/program_harness.py`, `testkit/tests/test_program_harness.py`;
`tests/system/{run_k1,run_u4,run_s4a,run_stop}.py`, `tests/system/family.toml`.

**Interfaces:** `options(description: str) -> argparse.ArgumentParser` (`--fexc --out --host --runtime --only --cpus
--launch`); `build(args) -> tuple[pathlib.Path, pathlib.Path]`; `run_program(args, program_text: str, work: pathlib.Path, extra: Sequence[str] = (), sets: Sequence[str] = (), timeout: float | None = None) -> Run`
(`natemu-host RUNTIME run-program FEXC program.txt WORK --config LAUNCH [--set ...] EXTRA`);
`@dataclass Run(returncode: int, report: dict | None, stdout: str, stderr: str)`; `gprs(report) -> list[int]`;
`parse_kv_json(text) -> dict`. (The scripts' `_clean_env` copies are deleted, not ported: natemu refuses a removed
variable, and the framework sets none.)

- [ ] Steps: failing tests (fake natemu-host) `options_are_the_common_ones`, `run_program_command_line`,
  `gprs_reads_the_report`, `parse_kv_json_round_trip`; implement; move the four scripts (their `POOL_ENV` and `env=`
  blocks become `sets`; `NATEMU_LINK_FORM`, `NATEMU_STORE_OFF`, `NATEMU_GUARD_STOP` are read by nothing and go;
  `NATEMU_K1_SUBRUN` is the script's own and stays); `tools/natemu-test run tests/system -k "k1 or u4 or s4a or stop"`;
  commit `testkit: program_harness; tests/system k1, u4, s4a, stop use it and pass hooks as keys`.

### Task M8: `tests/system` (rest)

**Files:** `tests/system/{run_s4,run_pcid,run_pic,run_k2,run_m1,run_m2,run_l3,run_m3,run_x3,run_initsipi}.py` and the
other run-program scripts of the family, `tests/system/family.toml` (argv `env` at 343, 362, 410; pcid `env` at
892-927 → `[suite.cases.<n>.launch.debug.pcid] check = true, list_max = 4, subpool_pages = 40, slots = 4`).
Procedure; `tools/natemu-test run tests/system`; commit.

### Task M9: `tests/smp`

**Files:** `tests/smp/{run_slice3_vm,run_capacity,run_capacity_apic,run_capacity_linux}.py` and other run-program
scripts, `tests/smp/family.toml`. Procedure; `tools/natemu-test run tests/smp`; commit.

### Task M10: `tests/faults` and the shared run-program helpers

**Files:** `tests/faults/*.py` (`run_i5c`, `run_i5a_de`, `run_i6_faults`, `run_i8_faults`, `run_i6b`,
`run_slice2_probes`, `run_i9/i10_faults`, `run_slice1/2_faults`), `tests/faults/family.toml` (101-124: `engine.fp`,
`debug.translation.hide_features`), `tests/lib/{run_slice1_vm,run_i5a_faults}.py` (onto `program_harness`; keep the test
logic: `description`, `declared_limit`, `page_checks`, `evaluate`). Procedure; `tools/natemu-test run tests/faults` and
`tools/natemu-test run tests/programs --tier smoke`; commit.

### Task M11: `tests/fp`

**Files:** `tests/fp/run_approx_special.py`, `tests/fp/family.toml` (57, 62). Procedure; `tools/natemu-test run tests/fp`; commit.

### Task M12: `tests/boot`

**Files:** every `tests/boot` script in Appendix B or C (`run_boot_smoke`: compile cache, region caps, counters;
`run_l1_smoke`; `run_fw_install`, `run_fw_boot`: their own launch files take `{launch}`'s cache; `run_fw_gui`,
`run_fw_shell`: `debug.io.debugcon`; `run_exit_fw`, `run_kut`, `run_l1`, `run_l2`, `run_l2_iasl`, `run_ovmf`),
`tests/boot/family.toml` (57). Procedure; `tools/natemu-test run tests/boot`; commit.

### Task M13: `tests/devices` and `testkit.control_client`

**Files:** `git mv tests/lib/control_client.py testkit/control_client.py` (its test to `testkit/tests/`);
`tests/devices/{run_console,run_control,run_platform,run_display}.py`, `tests/boot/{run_fw_shell,run_fw_gui}.py`,
`tests/bench/run_desktop.py` (import path), `tests/devices/family.toml` (110-133: `debug.io.pci_testdev`,
`debug.io.mapped_testdev`).

**Interfaces:** `snapshot(client, path) -> Image`; `@dataclass Image(width: int, height: int, rgb: bytes)` with
`pixel(x, y)`, `count(colour, tolerance=0) -> int`, `save_png(path)` (pypng), replacing the four drivers' copies.

- [ ] Steps: failing tests `snapshot_decodes`, `count_on_a_fixture_png`; implement; procedure for the devices scripts;
  `tools/natemu-test run tests/devices` and `tools/natemu-test run tests/boot -k "fw-shell or fw-gui"`; commit.

### Task M14: `tests/diag`

**Files:** `tests/diag/run_diag.py` (`debug.run.watchdog`), `tests/diag/family.toml`. Procedure;
`tools/natemu-test run tests/diag` (its three cases); commit.

### Task M15: `tests/io` (rest) and `testkit.results`

**Files:** create `testkit/results.py`, `testkit/tests/test_results.py`. **Step 1 is an inventory:** every `tests/io`
script still in `ALLOWANCE`, setting a removed variable (`run_io_coverage`: pcid `env` at `tests/io/family.toml:33`) or
passing a removed flag (`run_io5`), and every io results writer; the list goes in the commit message.

**Interfaces:** `class Results`: `add(name, outcome, diffs=())`, `need(cond: bool, what: str) -> bool`,
`write(path)` (`{"results": [{"name", "outcome", "diffs"}]}`), `ok: bool`; `FORBIDDEN = ("BUG:", "Oops:", "Kernel panic", "Call Trace:")`;
`forbidden_lines(serial: str) -> list[str]`; `self_check(judge, golden: str, mutate) -> None`. Outcomes: `match`,
`fail`, `unsupported`, `excluded`, `deviated`.

- [ ] Steps: inventory; failing tests `write_has_the_one_shape`, `need_records_a_diff`, `forbidden_lines_finds_each`,
  `self_check_fails_a_judge_that_cannot_fail`; implement; move the M5 runners and the inventoried io scripts onto
  `Results`; show one forbidden-line check failing once (a serial log with `Oops:`); `tools/natemu-test run tests/io`; commit.

### Task M16: `tests/bench` and `testkit.guest_userland`

**Files:** `git mv` the initrd builder of `tests/bench/guest_userland.py` to `testkit/guest_userland.py`
(`build_initrd(spec, out) -> pathlib.Path`, today's signature); `tests/bench/{guest_userland,run_desktop,run_glmark2,run_paper,run_speedometer,run_web_tooling,coldtrip_report,repmicro_report,run_sampler_cost}.py`
and their `test_*.py`; `tests/bench/family.toml` (551, 560: noafp launch tables; 739: `debug.memory.fault_around`).
`guest_userland.natemu_command` becomes a `LaunchFile` builder over `{launch}` (`debug.run.perf_log`,
`debug.profile.name`, `debug.profile.interval_us`); `run_paper`'s noafp check reads the launch file.

- [ ] Steps: a test that each caller's cpio listing is unchanged (`cpio -t` of a fixture spec); procedure;
  `tools/natemu-test run tests/unit -k python` and one short `--tier bench` case per runner on the M4 (launch checked, numbers
  not compared unless the cache changed: then as M6); commit.

### Task M17: interp, static and the remaining tools

**Step 1 is an inventory** of `ALLOWANCE` and Appendix B entries under `tests/interp`, `tests/static`, `tools/bench`
(`canary`, `image/scripts/bench`, `attribution/vmvar`, `run_natemu`, `smp/smp`), `tools/correctness/{boot,public-campaign}.py`,
`tools/fexc/{replay,upstream_tests/run_asm}.py`; the list goes in the commit. `tools/fexc/replay.py` passes
`--set debug.translation.record_requests=FILE`; `docs/fexc-compile-cost.md` and `tools/fexc/README.md` say so;
`docs/floating-point.md`, `docs/implementation.md:365-366` name keys. Procedure per family; their cases
(`tools/natemu-test run tests/static -k replay`, `tests/interp`, `--tier campaign` one part for `tools/correctness`); one
commit per family.

### Task M18: the remaining results writers; the adapters go

**Step 1 is an inventory** of scripts whose results `runner.per_case` reads through `_shape_top_list`,
`_shape_pass_map` or `_shape_single` (grep for `'pass':`, `'problems'`, top-level lists); list in the commit. One commit
per family moving them to `testkit.results`, each family's cases run; the last removes the three adapters from
`testkit/harness/runner.py` and their tests, then `tools/natemu-test run --tier smoke`.

### Task M19: the other run-program families on `program_harness`

**Step 1 is an inventory** of run-program scripts not yet on `testkit.program_harness` (`tests/io`, `tests/interp`,
`tests/programs`); list in the commit. Procedure; their cases; one commit per family.

### Task M20: `tests/lib` keeps only test logic

`tests/lib/*.py`: plumbing left (`io_common.py`'s launch and process helpers) moves to the testkit modules or goes with
its callers moved. `test_layout.py` gains `test_tests_lib_starts_no_process` (no natemu binary started under
`tests/lib`, by `starts_natemu`); show it failing before the move; commit with the families' cases run.

### Task M21: the baseline for the gate's comparison

On the M4, one run of `main` (this branch's merge base) for the bench cases the change can move (M6's and M16's cases),
unless a stored run of that commit with the same cases, inputs and options exists (AGENTS.md reuse rule). Record the run
folders in the plan's checkpoint line; no commit unless the plan is edited.

---

## Phase C: contract

### Task C1: the framework passes no removed variable; the checks are final

**Files:** `testkit/harness/runner.py` (no `NATEMU_COMPILE_CACHE`), `testkit/tests/test_layout.py`.
**Interfaces / tests:** `ALLOWANCE` and `test_the_allowance_only_lists_offenders` removed (must be empty first; `OLD_BUILDS` keeps only `run_m1_perf.py`);
`test_every_cli_or_boot_linux_launch_goes_through_testkit_launch` (a file under `tests/` or `tools/` that `starts_natemu`
with the CLI or `boot-linux` imports `testkit.launch`, outside `OLD_BUILDS`: the fail-closed cache rule).
- [ ] Steps: write the tests; show each failing once (scratch file); PASS with
  `tools/natemu-test -m pytest testkit/tests/test_layout.py -q -p no:cacheprovider`; `tools/natemu-test run --tier smoke`;
  commit `testkit: the framework passes no NATEMU_* setting; layout checks final`.

### Task C2: natemu-host without variables or machine flags

**Files:** `crates/driver/src/drivers/{mod,linux,program}.rs`. Remove every `env = "NATEMU_*"`, `NATEMU_RAM`,
`NATEMU_PLACE` (the `--place` flag stays), `NATEMU_EXIT_LOG`, the machine flags of `MACHINE_FLAGS`, the transition rule
and the `with_legacy_env` call; `main` calls `natemu_launch::removed::refuse_removed(std::env::vars_os())` first.
- [ ] Steps: failing tests `machine_flags_are_refused` (`--ram` is an unknown argument),
  `natemu_host_refuses_a_removed_variable` (integration test `crates/driver/tests/env.rs`, `NATEMU_RAM=0x1000000`: exit 1
  naming `machine.ram`); implement; `tools/natemu-test run tests/unit -k rust` and `tools/natemu-test run --tier smoke`;
  commit `natemu-host: machine settings only from the launch file; no NATEMU_* variables`.

### Task C3: natemu without variables, debug flags or flat keys

**Files:** `crates/cli/src/{main,flags}.rs`, `crates/launch/src/{config,debug}.rs`, `crates/launch/tests/example.toml`,
`docs/guide/configuration.md`, `README.md`.
- Remove every `env = "NATEMU_*"`, `Given.env`, the deprecation warnings, the hidden debug flags, the `with_legacy_env`
  call; `main` order: parse, `--help-debug` (exit 0), `refuse_removed`, then the launch. The flat-key pre-pass now refuses
  each `MOVED` key: `debug.pool is now debug.pool.enabled` (same for `--set`). The example's and the guide's `[debug]`
  block and rows go; the guide says natemu reads no environment variables and, in one line, to run `natemu --help-debug`
  for the debug settings; the README says the same in one sentence where it introduces the launch file.
- [ ] Steps: failing tests `old_debug_keys_name_their_new_place`, `removed_debug_flags_are_refused`,
  `main_refuses_a_removed_variable_before_parsing_the_file` (`NATEMU_FP=accurate --config /nonexistent`: exit 1 naming
  `engine.fp`), `help_debug_works_with_a_removed_variable_set`; implement;
  `tools/natemu-test run tests/unit -k rust`, `tools/natemu-test run --tier smoke`; commit
  `natemu: no environment variables, debug settings only as keys, flat [debug] keys refused with their new place`.

### Task C4: the library reads no variable

**Files:** `crates/host/src/debug.rs` (`with_legacy_env` removed), `crates/host/src/execution.rs` (`NATEMU_ANSWER_CACHE_MB`,
`NATEMU_HALT_POLL_US`, `NATEMU_FP_TRAPS`, `NATEMU_PAGE_GEN_SEED` gone), `crates/host/src/virtio/block.rs` (`NATEMU_IO_SPIN_MAX_US`,
`NATEMU_IO_SPIN_US`, `NATEMU_BLK_HOLD`: constants), `crates/host/src/linux.rs` (`NATEMU_BLK_QUEUES`),
`crates/host/src/virtio/README.md` (lines 357, 381, 385: the knobs named there go), `crates/runtime/src/study.rs`
(`NATEMU_PCID_STUDY_PTI`), `testkit/tests/test_layout.py`.
- [ ] Steps: failing test `test_natemu_reads_no_settings_from_the_environment` (under `crates/`, every
  `env::var`/`var_os`/`option_env!` naming `NATEMU_*` is `NATEMU_DEVICE_MEMORY_CHILD` or a class-T name in `#[cfg(test)]`
  code or a `*_tests.rs` file); implement; PASS with the layout pytest command and `tools/natemu-test run tests/unit -k rust`;
  commit `host, runtime: no NATEMU_* setting is read; unused knobs deleted`.

> **GATE.** `tools/natemu-test run --gate` at the tip after C4 (an M4 runs everything; elsewhere `docs/dev/testing.md`
> for not-runnable variants), the bench cases the change can move compared once against M21's baseline on the M4
> (one run of the change, AGENTS.md rules). Then land `mu-cleanup` on `main` (fast-forward or rebase).

---

## Appendix A: every `NATEMU_*` name read in `crates/` (69), old → new

Classes: **K** kept as a key (refused as a variable from C2/C3, the key named), **D** deleted (refused, "removed"),
**I** internal (stays), **T** cargo-test input, not read by the binaries (unchanged). "Set by" are today's setters
outside `crates/`.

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
| `NATEMU_MISS_FAST` | execution `run` | fast miss (`off`) | run_k1, run_u4 | K | `debug.translation.fast_miss` (default true) |
| `NATEMU_GUARDS` | execution `run` | guarded blocks (`off`) | run_k1, run_u4 | K | `debug.translation.guards` (default true) |
| `NATEMU_GUARD_FAR_TEST` | execution `run` | dead guard stubs as far | run_k1 | K | `debug.translation.guard_far_test` |
| `NATEMU_GUARD_STOP_TEST` | execution `run` (io-test-hooks) | guard stop hook | run_k1, run_u4 | K | `debug.translation.guard_stop` |
| `NATEMU_INTERPRETER` | execution `run` | boot-time interpreter (`off`) | run_initsipi | K | `debug.translation.interpreter` (default true) |
| `NATEMU_L1_ARENA_CAP` | execution `run` | L1 arena capacity | run_pcid, run_k1 | K | `debug.translation.l1_arena_cap` |
| `NATEMU_FEXC_FEATURE_OFF` | probe | hide host features | tests/features.toml; faults, system, bench family.toml | K | `debug.translation.hide_features` (list) |
| `NATEMU_FEXC_RECORD` | execution | record fexc requests | tools/fexc/replay.py | K | `debug.translation.record_requests` |
| `NATEMU_STORE_CODE_LIMIT` | execution prepare | store code limit | run_x3, run_m3, run_s4a, run_slice2_probes | K | `debug.store.code_limit` |
| `NATEMU_STORE_RECORD_LIMIT` | execution prepare | record limit | run_slice2_probes, run_s4a | K | `debug.store.record_limit` |
| `NATEMU_STORE_L2_LIMIT` | execution prepare | L2 limit | run_slice2_probes, run_s4a | K | `debug.store.l2_limit` |
| `NATEMU_STORE_L2_WINDOW` | execution prepare | L2 window | run_s4a | K | `debug.store.l2_window` |
| `NATEMU_STORE_REGION_CAP` | execution prepare | chunks per region | run_boot_smoke, run_slice2_probes, run_s4a | K | `debug.store.region_chunks` |
| `NATEMU_REGION_CAP` | execution `run` | code bytes per region | run_boot_smoke, run_k1 | K | `debug.store.region_bytes` |
| `NATEMU_STORE_TEST` | execution prepare, `run` | store trampoline hook | run_k1, run_s4a | K | `debug.store.trampoline_test` |
| `NATEMU_STORE_TEST_WATCH` | execution `run` | watched RIPs | run_s4a | K | `debug.store.trampoline_watch` |
| `NATEMU_POOL` | cli, driver | template pool | docs only | K | `debug.pool.enabled` |
| `NATEMU_POOL_LOOKUP` | execution `run` | resident looks in the pool | run_k1 | K | `debug.pool.lookup` |
| `NATEMU_POOL_RING_KB` | execution prepare | pool ring size | run_k1 | K | `debug.pool.ring_kib` |
| `NATEMU_POOL_INDEX_SLOTS` | execution prepare | pool index slots | run_k1 | K | `debug.pool.index_slots` |
| `NATEMU_PCID_SLOTS` | execution `run` | shadow slots per vCPU | boot, io, system family.toml; run_pcid | K | `debug.pcid.slots` |
| `NATEMU_PCID_CHECK` | execution `run` | slot check | boot, io, system family.toml | K | `debug.pcid.check` |
| `NATEMU_PCID_LIST_MAX` | execution `run` | kept list length | boot, io, system family.toml | K | `debug.pcid.list_max` |
| `NATEMU_PCID_SUBPOOL` | execution `run` | sub-pool pages | boot, io, system family.toml | K | `debug.pcid.subpool_pages` |
| `NATEMU_LOW_CR3` | execution `run` | low-CR3 guard entry | run_k1, run_u4 | K | `debug.pcid.low_cr3` (on, off, always) |
| `NATEMU_WRITABLE_ON_READ` | cli; execution override | demand reads writable | run_k1 | K | `debug.memory.writable_on_read` |
| `NATEMU_FAULT_AROUND` | execution override | fault-around window | run_k1 | K | `debug.memory.fault_around` |
| `NATEMU_RAM_IPA` | execution `run` | RAM IPA by arithmetic | system family.toml, run_m1 | K | `debug.memory.ram_ipa` (on, off, check) |
| `NATEMU_PERF_LOG` | cli, driver linux | timing log | popped by many scripts | K | `debug.run.perf_log` |
| `NATEMU_FP_TRAP_COUNTS` | linux.rs | per-vCPU counters at exit | run_glmark2, run_boot_smoke, tools/bench/run.py | K | `debug.run.counters` |
| `NATEMU_RAM` | driver program | run-program guest RAM | nothing (scripts only read it) | K | `machine.ram` |
| `NATEMU_FP_TRAPS` | execution `run` | fast-mode trap enables | nothing | D | |
| `NATEMU_HALT_POLL_US` | execution | halt-poll window | nothing | D | |
| `NATEMU_ANSWER_CACHE_MB` | execution | answer cache cap | nothing | D | |
| `NATEMU_PAGE_GEN_SEED` | execution (testing) | seeded page generations | nothing | D | |
| `NATEMU_IO_SPIN_MAX_US` | virtio/block.rs | owner spin bound | nothing | D | |
| `NATEMU_IO_SPIN_US` | virtio/block.rs | fixed spins | nothing | D | |
| `NATEMU_BLK_HOLD` | virtio/block.rs | interrupt hold | nothing | D | |
| `NATEMU_BLK_QUEUES` | linux.rs `Boot::new` | block queues | nothing | D | |
| `NATEMU_PLACE` | driver program | first placed page | nothing | D | (`run-program --place`) |
| `NATEMU_EXIT_LOG` | driver program | exit log line | nothing | D | |
| `NATEMU_PCID_STUDY_PTI` | runtime study.rs (`option_env!`) | PTI in the study build | nothing | D | |
| `NATEMU_DEVICE_MEMORY_CHILD` | pci/memory.rs | natemu's own child | natemu | I | |
| `NATEMU_REPLAY`, `_REPLAY_OLD`, `_REPLAY_ARGS`, `_REPLAY_ADD_ARGS`, `_REPLAY_OLD_ADD_ARGS`, `_REPLAY_DUMP` | execution tests | replay gate test | tools/fexc/README.md | T | |
| `NATEMU_ADMIT_CORPUS`, `NATEMU_ADMISSION_CORPUS_RESEED` | admission tests | corpus test, reseed | unit family note | T | |
| `NATEMU_QCOW_SEEDS`, `NATEMU_QCOW_KILL_CHILD`, `NATEMU_REQUIRE_QEMU_IMG` | qcow tests | seeds, crash child, qemu-img | testkit units harness | T | |
| `NATEMU_PRODUCER_WORDS` | abi fptrap tests | producer words | tools/fexc/test_slice1.py | T | |

Counts: **K 45** (10 deprecated duplicates, 2 overrides of existing keys, 32 new debug keys, `NATEMU_RAM`), **D 11**,
**I 1**, **T 12**; `REMOVED` holds K + D = 56.

### A.2 Flat `[debug]` keys and `natemu` flags (accepted until C3)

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

Groups: `run`, `translation`, `store`, `pool`, `pcid`, `memory`, `io`, `profile` (48 keys). No `fp` group: with
`NATEMU_FP_TRAPS` deleted no knob acts on the FP unit alone (`engine.fp` is a user setting).

### A.3 Keys natemu-host's subcommands use (others listed as unused)

run-program: `machine.ram machine.shadow_pool_pages machine.shared_code_mib engine.fexc engine.fp debug.*`.
boot-linux: `machine.ram machine.vcpus machine.shadow_pool_pages machine.shared_code_mib machine.pvpanic machine.smbios
machine.ps2 machine.mailbox machine.transport serial.output serial.stdin engine.fexc engine.fp engine.speculation_barriers
engine.compile_cache engine.compile_cache_mb boot.kernel.image boot.kernel.initrd boot.kernel.cmdline boot.firmware.start debug.*`.

## Appendix B: scripts that set a removed variable, pass a removed flag or an old key (all moved before C1)

| File | What changes | Task |
| --- | --- | --- |
| `testkit/harness/{runner,bench}.py` | launch tables; runner's `NATEMU_COMPILE_CACHE` export (kept until C1) | M1, C1 |
| `testkit/{family,collect,runloop}.py`, `tests/features.toml` | placement settings instead of `hide_env` | M3 |
| `testkit/harness/programs.py`, `testkit/xref.py`, `testkit/harness/campaign.py` | `NATEMU_COMPILE_CACHE`, `NATEMU_FP`, `NATEMU_CHECK_REUSE`, `NATEMU_FEXC_FEATURE_OFF` → settings | M3 |
| `tests/system/{run_k1,run_u4,run_s4a,run_stop}.py` | store, PIC, guard, pool, stop hooks | M7 |
| `tests/system/{run_s4,run_pcid,run_pic,run_k2,run_m1,run_m2,run_l3,run_m3,run_x3,run_initsipi}.py`, `tests/system/family.toml` | stop, PCID, PIC, gather, RAM IPA, store limit, interpreter; `NATEMU_RAM` reads | M8 |
| `tests/smp/run_slice3_vm.py` | reads `NATEMU_RAM`, `NATEMU_STOP_TEST` | M9 |
| `tests/faults/{run_i5c,run_i5a_de,run_i6_faults,run_i8_faults,run_i6b,run_slice2_probes}.py`, `tests/faults/family.toml`, `tests/lib/{run_slice1_vm,run_i5a_faults}.py` | AFP hidden, accurate FP, inline string, store limits | M10 |
| `tests/fp/run_approx_special.py`, `tests/fp/family.toml` | `NATEMU_FP` env | M11 |
| `tests/boot/{run_boot_smoke,run_l1_smoke,run_fw_install,run_fw_boot,run_fw_gui,run_fw_shell}.py`, `tests/boot/family.toml` | cache, region caps, counters, pcid env, `debug.debugcon` | M12 |
| `tests/devices/family.toml` | `debug.pci_testdev`, `debug.mapped_testdev` | M13 |
| `tests/diag/run_diag.py` | `debug.watchdog` | M14 |
| `tests/io/{run_io_coverage,run_io5,run_net_linux,run_virtio_block}.py`, `tests/io/family.toml` | pcid env, `--perf-log`, `--profile*` | M5, M15 |
| `tests/bench/{guest_userland,run_desktop,run_glmark2,run_paper}.py` (+ `test_run_web_tooling`, `test_run_speedometer`, `test_run_desktop`, `test_run_paper`), `tests/bench/family.toml` | `--perf-log`, `--profile*`, `NATEMU_FP_TRAP_COUNTS`, noafp `env`, `debug.fault_around` | M16 |
| `tools/bench/{run,fwboot}.py` | counters, `--perf-log`, `--profile*`, `debug.debugcon` | M6 |
| `tools/correctness/{boot,public-campaign}.py`, `tools/fexc/replay.py` | `NATEMU_COMPILE_CACHE=off`, `NATEMU_FEXC_RECORD` | M17 |

Scripts that only pop `NATEMU_PERF_LOG`/`NATEMU_COMPILE_CACHE` lose the pop in their family's migration commit. In all:
44 scripts, 4 of their unit tests and 7 `family.toml` files, plus 8 framework modules and `tests/features.toml`.

## Appendix C: the allowance at M4 (files that start natemu or natemu-host with flags)

Found on December 2 (M4 computes the exact list): `tests/bench` (coldtrip_report, guest_userland, repmicro_report,
run_desktop, run_glmark2, run_paper, run_sampler_cost, run_speedometer, run_web_tooling), `tests/boot` (run_boot_smoke,
run_exit_fw, run_fw_gui, run_fw_shell, run_kut, run_l1, run_l1_smoke, run_l2, run_l2_iasl, run_ovmf), `tests/devices`
(run_console, run_control, run_platform), `tests/interp` (run_interp_natemu), `tests/io` (run_fio_admission, run_io5,
run_io_coverage, run_io_lifecycle_stress, run_io_matrix, run_io_pending_compiler, run_io_quiet, run_io_stress,
run_io_window_cases, run_io_windows, run_net_linux, run_serial_stress, run_virtio_block, run_virtio_lifecycle,
run_virtio_net, run_virtio_rng), `tests/smp` (run_capacity, run_capacity_linux), `tests/system` (run_m1, run_m2),
`tools/bench` (boot, canary, fwboot, image/scripts/bench, run), plus the run-program scripts passing natemu-host machine
flags. `OLD_BUILDS`: `tests/bench/run_m1_perf.py` (fixed baseline ecec5d77).

## Open decisions for the owner

1. **`NATEMU_REPLAY*` and the other cargo-test inputs (class T).** The spec names `NATEMU_REPLAY*` as an experiment
   leftover, but only `cargo test` reads them and `tools/fexc/README.md` documents the replay procedure. The plan leaves
   the 12 class-T names alone.
2. **During E and M the old variables win over the launch file** for the knobs the library read directly
   (`with_legacy_env`), as they did before. Nothing in the framework sets one beside its key, so no run is affected;
   stated so a reviewer does not expect the file to win before C4.
