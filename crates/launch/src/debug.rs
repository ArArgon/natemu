//! The debug keys: every field of [`natemu::debug::Settings`] as `debug.<group>.<key>`, declared once ([`KEYS`]: name,
//! type, default, one-line description, setter). `--set debug.G.K=V` goes through [`set_text`], the launch file's
//! `[debug.G]` tables through serde (the same structure), and `natemu --help-debug` prints [`help_text`]. The flat keys
//! of the old `[debug]` table are refused with their new place ([`MOVED`]).
use natemu::debug::Settings;
use std::path::PathBuf;
use std::str::FromStr;

type Res<T> = Result<T, String>;

/// A key's value type, as `--help-debug` names it and as the launch file writes it (a TOML boolean, integer, string or
/// array of strings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Unsigned,
    /// Seconds, fractions allowed (`0.3`).
    Seconds,
    Text,
    Path,
    Choice(&'static [&'static str]),
    List,
}
impl Kind {
    fn name(self) -> String {
        match self {
            Kind::Bool => "bool".into(),
            Kind::Unsigned => "unsigned".into(),
            Kind::Seconds => "seconds".into(),
            Kind::Text => "text".into(),
            Kind::Path => "path".into(),
            Kind::Choice(words) => words.join("|"),
            Kind::List => "list".into(),
        }
    }
}

/// One debug key: `debug.<group>.<name>`. `default` is the value an unset key has, as `--set` writes it (`""`: unset,
/// the behaviour the description names).
pub struct Key {
    pub group: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    pub help: &'static str,
    pub set: fn(&mut Settings, &str) -> Res<()>,
}
impl Key {
    /// `debug.<group>.<name>`.
    pub fn path(&self) -> String {
        format!("debug.{}.{}", self.group, self.name)
    }
}

fn boolean(text: &str) -> Res<bool> {
    crate::config::boolish(text)
}
fn unsigned(text: &str) -> Res<u64> {
    let t = text.trim();
    match t.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => t.parse(),
    }
    .map_err(|_| format!("bad number {text:?}: decimal or 0x hex"))
}
fn optional(text: &str) -> Res<Option<u64>> {
    if text.is_empty() { Ok(None) } else { unsigned(text).map(Some) }
}
fn seconds(text: &str) -> Res<Option<f64>> {
    if text.is_empty() {
        return Ok(None);
    }
    match text.trim().parse::<f64>() {
        Ok(s) if s.is_finite() && s > 0.0 && s <= 1e9 => Ok(Some(s)),
        _ => Err(format!("bad number of seconds {text:?}: a positive decimal such as 60 or 0.3")),
    }
}
fn size(text: &str) -> Res<Option<usize>> {
    optional(text)?.map(|n| usize::try_from(n).map_err(|_| format!("{text}: too large"))).transpose()
}
fn path(text: &str) -> Option<PathBuf> {
    (!text.is_empty()).then(|| PathBuf::from(text))
}
fn text(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}
fn list(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}
fn word<T: FromStr<Err = String>>(text: &str) -> Res<T> {
    text.parse()
}

macro_rules! keys {
    ($( $group:ident . $name:ident : $kind:expr, $default:literal, $help:literal, |$s:ident, $t:ident| $body:expr; )*) => {
        /// Every debug key (60), by group, in [`Settings`]' order.
        pub const KEYS: &[Key] = &[$(Key {
            group: stringify!($group),
            name: stringify!($name),
            kind: $kind,
            default: $default,
            help: $help,
            set: |$s: &mut Settings, $t: &str| -> Res<()> {
                $body;
                Ok(())
            },
        }),*];
    };
}

const PAGE_CURRENCY: &[&str] = &["on", "off", "check", "check-halt"];
const PIC: &[&str] = &["off", "user", "user64", "all"];
const PIC_TEST: &[&str] = &["none", "and", "str", "body", "svc", "forge", "forge-noncanonical", "forge-half"];
const STOP_AT: &[&str] =
    &["none", "tail", "step", "x87", "flush", "rep-entry", "rep-move", "rep-svc", "fp-step", "spurious", "tail-x87"];
const LOW_CR3: &[&str] = &["on", "off", "always"];
const FAULT_AROUND: &[&str] = &["off", "8", "16", "32", "64", "512"];
const RAM_IPA: &[&str] = &["on", "off", "check"];
const PROFILE_START: &[&str] = &["run", "guest"];

keys! {
    run.perf_log: Kind::Path, "", "the timing log (natemu::perf) written to this file",
        |s, t| s.run.perf_log = path(t);
    run.inspect: Kind::Bool, "true", "SIGINFO (Ctrl-T) prints every vCPU's state and the run goes on",
        |s, t| s.run.inspect = boolean(t)?;
    run.watchdog: Kind::Seconds, "",
        "seconds, fractions allowed (0.3), a vCPU may stay in guest code without a host exit (unset: natemu 60, natemu-host run-program 10)",
        |s, t| s.run.watchdog = seconds(t)?;
    run.counters: Kind::Bool, "false", "each vCPU's trapped-FP, system-instruction and store counters on stderr at the end",
        |s, t| s.run.counters = boolean(t)?;

    translation.page_currency: Kind::Choice(PAGE_CURRENCY), "on",
        "the page record of fetch walks answers fetch translations (check: the walk is made too; check-halt stops at a difference)",
        |s, t| s.translation.page_currency = word(t)?;
    translation.check_reuse: Kind::Bool, "false", "every answer reused at another RIP is compiled there too and must be equal",
        |s, t| s.translation.check_reuse = boolean(t)?;
    translation.inline_gather: Kind::Bool, "true", "AVX2 gathers inside the generated block (false: through the resident)",
        |s, t| s.translation.inline_gather = boolean(t)?;
    translation.inline_string: Kind::Bool, "true", "PCMPxSTRx inside the generated block (false: the resident's svc)",
        |s, t| s.translation.inline_string = boolean(t)?;
    translation.pic: Kind::Choice(PIC), "", "code sharing (unset: the driver's choice; user64: 32-bit code copied)",
        |s, t| s.translation.pic = if t.is_empty() { None } else { Some(word(t)?) };
    translation.pic_test: Kind::Choice(PIC_TEST), "none", "PIC study test entries",
        |s, t| s.translation.pic_test = word(t)?;
    translation.stop_at: Kind::Choice(STOP_AT), "none", "a forced stop test",
        |s, t| s.translation.stop_at = word(t)?;
    translation.check_links: Kind::Bool, "false", "the cache self-check after the run, trampolines included",
        |s, t| s.translation.check_links = boolean(t)?;
    translation.check_block_at: Kind::Bool, "false", "every block_at checked against the independent oracle",
        |s, t| s.translation.check_block_at = boolean(t)?;
    translation.fast_miss: Kind::Bool, "true", "the resident's fast miss path",
        |s, t| s.translation.fast_miss = boolean(t)?;
    translation.guards: Kind::Bool, "true", "guarded blocks (false: every link and L1 entry plain)",
        |s, t| s.translation.guards = boolean(t)?;
    translation.guard_far_test: Kind::Bool, "false", "every dead guard stub's successor taken as out of reach",
        |s, t| s.translation.guard_far_test = boolean(t)?;
    translation.guard_stop: Kind::Text, "", "the guard stop hook, owner,trigger,layout,word in hex (io-test-hooks builds)",
        |s, t| s.translation.guard_stop = text(t);
    translation.interpreter: Kind::Bool, "true", "the boot-time interpreter (false: a vCPU stops at its entry)",
        |s, t| s.translation.interpreter = boolean(t)?;
    translation.l1_arena_cap: Kind::Unsigned, "0", "the L1 arena's capacity in items (0: the resident's own)",
        |s, t| s.translation.l1_arena_cap = unsigned(t)?;
    translation.hide_features: Kind::List, "", "host features fexc is told are absent (fexc names, e.g. afp)",
        |s, t| s.translation.hide_features = list(t);
    translation.record_requests: Kind::Path, "", "every request sent to fexc appended to this file (replay format)",
        |s, t| s.translation.record_requests = path(t);
    translation.fexc_subprocess: Kind::Bool, "false", "use the fexc --serve subprocess instead of in-process libfexc.dylib",
        |s, t| s.translation.fexc_subprocess = boolean(t)?;
    translation.tier0: Kind::Bool, "true", "enable synchronous EL1 Tier-0 compilation on miss (falls back to fexc)",
        |s, t| s.translation.tier0 = boolean(t)?;
    translation.promotion: Kind::Bool, "true", "enable hot-page Variant C multiblock promotion",
        |s, t| s.translation.promotion = boolean(t)?;
    translation.promotion_interval_us: Kind::Unsigned, "",
        "non-profile promotion bell interval in microseconds (unset: 10000)",
        |s, t| s.translation.promotion_interval_us = optional(t)?;
    translation.promotion_warm_threshold: Kind::Unsigned, "12",
        "TIER0 samples on a 4 KiB page before marking it Warm (prefer fexc on new misses)",
        |s, t| s.translation.promotion_warm_threshold = unsigned(t)?;
    translation.promotion_hot_threshold: Kind::Unsigned, "20",
        "TIER0 samples on a 4 KiB page before queuing deferred page turnover",
        |s, t| s.translation.promotion_hot_threshold = unsigned(t)?;
    translation.promotion_fallback_samples: Kind::Unsigned, "2",
        "extra samples beyond the turnover threshold before forcing a bounded fallback stop",
        |s, t| s.translation.promotion_fallback_samples = unsigned(t)?;
    translation.promotion_region_threshold: Kind::Unsigned, "20",
        "fexc samples on a 4 KiB page before queuing Variant C region turnover",
        |s, t| s.translation.promotion_region_threshold = unsigned(t)?;

    store.code_limit: Kind::Unsigned, "", "the store's code limit (unset: the layout's)",
        |s, t| s.store.code_limit = optional(t)?;
    store.record_limit: Kind::Unsigned, "", "the store's record limit (unset: the layout's)",
        |s, t| s.store.record_limit = optional(t)?;
    store.l2_limit: Kind::Unsigned, "", "the store's L2 limit (unset: the layout's)",
        |s, t| s.store.l2_limit = optional(t)?;
    store.l2_window: Kind::Unsigned, "", "the store's L2 window (unset: the layout's)",
        |s, t| s.store.l2_window = optional(t)?;
    store.region_chunks: Kind::Unsigned, "", "chunks per region (unset: the layout's)",
        |s, t| s.store.region_chunks = optional(t)?;
    store.region_bytes: Kind::Unsigned, "0", "code bytes placed per region (0: all; else a multiple of 16)",
        |s, t| s.store.region_bytes = unsigned(t)?;
    store.trampoline_test: Kind::Bool, "false", "block entries through the store's trampoline (not with stop_at)",
        |s, t| s.store.trampoline_test = boolean(t)?;
    store.trampoline_watch: Kind::List, "", "at most two watched RIPs, hex",
        |s, t| s.store.trampoline_watch = list(t);

    pool.enabled: Kind::Bool, "true", "the shared template pool",
        |s, t| s.pool.enabled = boolean(t)?;
    pool.lookup: Kind::Bool, "true", "each resident looks in the pool (false: publication only)",
        |s, t| s.pool.lookup = boolean(t)?;
    pool.ring_kib: Kind::Unsigned, "", "a small pool's ring in KiB (with index_slots)",
        |s, t| s.pool.ring_kib = size(t)?;
    pool.index_slots: Kind::Unsigned, "", "a small pool's index slots (with ring_kib)",
        |s, t| s.pool.index_slots = size(t)?;

    pcid.slots: Kind::Unsigned, "8", "shadow slots per vCPU",
        |s, t| s.pcid.slots = unsigned(t)?;
    pcid.check: Kind::Bool, "false", "every kept or restored slot compared with the guest's tables",
        |s, t| s.pcid.check = boolean(t)?;
    pcid.list_max: Kind::Unsigned, "0", "the kept half's list length (0: the resident's own)",
        |s, t| s.pcid.list_max = unsigned(t)?;
    pcid.subpool_pages: Kind::Unsigned, "0", "each slot's sub-pool in pages (0: the computed size)",
        |s, t| s.pcid.subpool_pages = unsigned(t)?;
    pcid.low_cr3: Kind::Choice(LOW_CR3), "on", "the low-CR3 guard entry: by the CR3 load rate, never, or at every fill",
        |s, t| s.pcid.low_cr3 = word(t)?;

    memory.writable_on_read: Kind::Bool, "true", "a demand read maps the page writable when the guest entry is dirty",
        |s, t| s.memory.writable_on_read = boolean(t)?;
    memory.fault_around: Kind::Choice(FAULT_AROUND), "16", "neighbour shadows a demand install also makes, in pages",
        |s, t| s.memory.fault_around = word(t)?;
    memory.ram_ipa: Kind::Choice(RAM_IPA), "on", "RAM's IPA by arithmetic (off: through AT; check: both compared)",
        |s, t| s.memory.ram_ipa = word(t)?;

    io.pci_testdev: Kind::Bool, "false", "the PCI test function (QEMU's pci-testdev)",
        |s, t| s.io.pci_testdev = boolean(t)?;
    io.mapped_testdev: Kind::Bool, "false", "the mapped-memory test function",
        |s, t| s.io.mapped_testdev = boolean(t)?;
    io.debugcon: Kind::Path, "", "the debug console at port 402H, written to this file",
        |s, t| s.io.debugcon = path(t);
    io.audio_wav: Kind::Path, "", "the HDA controller's output as a 48 kHz 16-bit stereo WAV (192 KB/s from the first stream start)",
        |s, t| s.io.audio_wav = path(t);

    profile.name: Kind::Path, "", "sample every vCPU into NAME.samples and NAME.objects (a resident built with profile)",
        |s, t| s.profile.name = path(t);
    profile.interval_us: Kind::Unsigned, "", "the sampler's interval in microseconds (unset: 250)",
        |s, t| s.profile.interval_us = optional(t)?;
    profile.start: Kind::Choice(PROFILE_START), "run", "sampling from the run's start or the guest's (port F8H)",
        |s, t| s.profile.start = word(t)?;
    profile.objects: Kind::Bool, "true", "every answer served written to NAME.objects",
        |s, t| s.profile.objects = boolean(t)?;
}

/// The old flat `[debug]` keys (and the `natemu` flags of the same names), with the key that replaced each.
pub const MOVED: &[(&str, &str)] = &[
    ("debug.check_reuse", "debug.translation.check_reuse"),
    ("debug.page_currency", "debug.translation.page_currency"),
    ("debug.inline_gather", "debug.translation.inline_gather"),
    ("debug.pool", "debug.pool.enabled"),
    ("debug.writable_on_read", "debug.memory.writable_on_read"),
    ("debug.fault_around", "debug.memory.fault_around"),
    ("debug.pci_testdev", "debug.io.pci_testdev"),
    ("debug.mapped_testdev", "debug.io.mapped_testdev"),
    ("debug.debugcon", "debug.io.debugcon"),
    ("debug.perf_log", "debug.run.perf_log"),
    ("debug.inspect", "debug.run.inspect"),
    ("debug.watchdog", "debug.run.watchdog"),
    ("debug.profile", "debug.profile.name"),
    ("debug.profile_us", "debug.profile.interval_us"),
    ("debug.profile_start", "debug.profile.start"),
    ("debug.profile_objects", "debug.profile.objects"),
];

/// The refusal of an old flat key (`debug.pool is now debug.pool.enabled`); `None`: not an old key.
pub fn moved(key: &str) -> Option<String> {
    MOVED.iter().find(|(old, _)| *old == key).map(|(old, new)| format!("{old} is now {new}"))
}

/// `--set debug.<group>.<name>=<text>`: the key's setter (unknown keys and old flat keys refused).
pub fn set_text(s: &mut Settings, key: &str, text: &str) -> Res<()> {
    if let Some(why) = moved(key) {
        return Err(why);
    }
    let k = KEYS
        .iter()
        .find(|k| k.path() == key)
        .ok_or_else(|| format!("unknown debug key {key}; natemu --help-debug lists them"))?;
    (k.set)(s, text)
}

/// The debug settings a run has in effect, as one line for standard error: `natemu-settings: {"debug.G.K": VALUE, ...}`,
/// each key that is not at its default or that the launch gave (`given`). A caller passes the settings after its own
/// changes to them, so a test can see that a value it asked for was not taken. `None`: nothing given, all defaults.
pub fn in_effect(given: &std::collections::BTreeSet<String>, s: &Settings) -> Option<String> {
    let json = |s: &Settings| serde_json::to_value(s).expect("the settings serialize");
    let (now, default) = (json(s), json(&Settings::default()));
    let line: serde_json::Map<_, _> = KEYS
        .iter()
        .filter(|k| now[k.group][k.name] != default[k.group][k.name] || given.contains(&k.path()))
        .map(|k| (k.path(), now[k.group][k.name].clone()))
        .collect();
    (!line.is_empty()).then(|| format!("natemu-settings: {}", serde_json::Value::Object(line)))
}

/// `natemu --help-debug`: every debug key by group, with its type, default and description.
pub fn help_text() -> String {
    use std::fmt::Write;
    let mut out = String::from(
        "Debug settings: tests and measurements only; the defaults are right for normal use.\n\
         Set them in the launch file ([debug.GROUP] KEY = VALUE) or with --set debug.GROUP.KEY=VALUE.\n",
    );
    let width = KEYS.iter().map(|k| k.path().len()).max().unwrap_or(0);
    let mut group = "";
    for k in KEYS {
        if k.group != group {
            group = k.group;
            let _ = write!(out, "\n[debug.{group}]\n");
        }
        let default = if k.default.is_empty() { "unset" } else { k.default };
        let _ = writeln!(out, "  {:width$}  {} (default {default}): {}", k.path(), k.kind.name(), k.help);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Every leaf of the settings' serialized form, as `group.key`.
    fn leaves(v: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, v) in m {
                    let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                    leaves(v, &p, out);
                }
            }
            _ => out.push(prefix.to_string()),
        }
    }

    #[test]
    fn every_settings_leaf_has_a_key() {
        let mut found = Vec::new();
        leaves(&serde_json::to_value(Settings::default()).unwrap(), "", &mut found);
        let declared: Vec<String> = KEYS.iter().map(|k| format!("{}.{}", k.group, k.name)).collect();
        found.sort();
        let mut sorted = declared.clone();
        sorted.sort();
        assert_eq!(found, sorted);
        assert_eq!(KEYS.len(), 57);
        // Groups appear in one run each (the listing's grouping).
        let mut groups: Vec<&str> = KEYS.iter().map(|k| k.group).collect();
        groups.dedup();
        assert_eq!(groups, ["run", "translation", "store", "pool", "pcid", "memory", "io", "profile"]);
    }

    #[test]
    fn every_declared_default_is_settings_default() {
        for k in KEYS {
            let mut s = Settings::default();
            (k.set)(&mut s, k.default).unwrap_or_else(|e| panic!("{}: {e}", k.path()));
            assert_eq!(s, Settings::default(), "{} = {:?}", k.path(), k.default);
        }
    }

    #[test]
    fn set_reaches_every_debug_key() {
        for k in KEYS {
            let mut s = Settings::default();
            let value = sample(k);
            set_text(&mut s, &k.path(), &value).unwrap_or_else(|e| panic!("{}: {e}", k.path()));
            assert_ne!(s, Settings::default(), "{}={value} changed nothing", k.path());
            // Every word of a choice is accepted.
            if let Kind::Choice(words) = k.kind {
                for w in words {
                    (k.set)(&mut Settings::default(), w).unwrap_or_else(|e| panic!("{}={w}: {e}", k.path()));
                }
            }
            if k.kind == Kind::Bool {
                assert!((k.set)(&mut Settings::default(), "maybe").is_err());
            }
        }
        assert!(set_text(&mut Settings::default(), "debug.pcid.slot", "2").unwrap_err().contains("--help-debug"));
        assert_eq!(set_text(&mut Settings::default(), "debug.pool", "false").unwrap_err(), "debug.pool is now debug.pool.enabled");
    }

    /// A key a driver changed by itself shows what is in effect, not what was asked; defaults nobody gave are left out.
    #[test]
    fn in_effect_shows_given_keys_and_changed_ones() {
        let given = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect();
        let mut s = Settings::default();
        assert_eq!(in_effect(&given(&["machine.ram"]), &s), None);
        assert_eq!(in_effect(&given(&["debug.pcid.slots"]), &s).unwrap(), r#"natemu-settings: {"debug.pcid.slots":8}"#);
        s.translation.tier0 = false;
        assert_eq!(
            in_effect(&given(&["debug.translation.promotion"]), &s).unwrap(),
            r#"natemu-settings: {"debug.translation.promotion":true,"debug.translation.tier0":false}"#
        );
        for k in KEYS {
            let mut s = Settings::default();
            set_text(&mut s, &k.path(), &sample(k)).unwrap();
            assert!(in_effect(&given(&[]), &s).unwrap().contains(&format!("\"{}\":", k.path())), "{}", k.path());
        }
    }

    #[test]
    fn help_debug_lists_every_key() {
        let help = help_text();
        for k in KEYS {
            let line = help.lines().find(|l| l.trim_start().starts_with(&format!("{} ", k.path()))).unwrap_or_else(|| panic!("{}", k.path()));
            let default = if k.default.is_empty() { "unset" } else { k.default };
            assert!(line.contains(&format!("(default {default})")), "{line}");
        }
        assert!(help.contains("debug.pcid.slots") && help.contains("[debug.translation]"));
    }

    /// A value other than the default, as `--set` writes it.
    pub(crate) fn sample(k: &Key) -> String {
        match k.kind {
            Kind::Bool => (k.default != "true").to_string(),
            Kind::Unsigned => "7".into(),
            Kind::Seconds => "0.3".into(),
            Kind::Text => "1,2,3,0".into(),
            Kind::Path => "/x/p".into(),
            Kind::Choice(words) => words.iter().rev().find(|w| **w != k.default).unwrap().to_string(),
            Kind::List => "afp,sha".into(),
        }
    }
}
