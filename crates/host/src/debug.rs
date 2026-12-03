//! The debug settings as one typed structure (test-framework clean-up, task E1): every switch a test or a measurement turns
//! that no user needs, by group. `Default` is natemu's behaviour with none of the old `NATEMU_*` variables set; a launch
//! file's `[debug.*]` tables are this structure (serde, unknown keys refused). The library reads them from here only:
//! [`crate::execution::prepare_with_firmware`] takes them, the backing and each vCPU's area carry them, and
//! `execution::run` writes the resident's control words from them.
//!
//! During the clean-up's expand and migrate phases the old variables still work: [`Settings::with_legacy_env`] lays every
//! one the library read over the settings, with the old parser's rules and messages (they won over flags and the file
//! before, so they still do). It goes when the library stops reading variables (task C4).
use natemu_abi::execution::cache;
use natemu_abi::shadow;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::PathBuf;
use std::str::FromStr;

/// Every debug setting, by group (`debug.<group>.<key>` in a launch file).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub run: Run,
    pub translation: Translation,
    pub store: Store,
    pub pool: Pool,
    pub pcid: Pcid,
    pub memory: Memory,
    pub io: Io,
    pub profile: Profile,
}

/// The run itself: its timing log, inspection, watchdog and exit counters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Run {
    /// The timing log's file (`NATEMU_PERF_LOG`).
    pub perf_log: Option<PathBuf>,
    /// SIGINFO (Ctrl-T) reports each vCPU (default on).
    pub inspect: bool,
    /// A vCPU in the guest this many seconds without a host exit is forced out (`None`: the launch's default).
    pub watchdog: Option<u64>,
    /// Each vCPU's trapped-FP, system-instruction and store counters on stderr after the run (`NATEMU_FP_TRAP_COUNTS`).
    pub counters: bool,
}
impl Default for Run {
    fn default() -> Self {
        Run { perf_log: None, inspect: true, watchdog: None, counters: false }
    }
}

/// Translation and the resident's lookup.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Translation {
    /// The page record of fetch walks (`cache::Control::pages`).
    pub page_currency: PageCurrency,
    /// Every answer used at another RIP is compiled there too and must equal it.
    pub check_reuse: bool,
    /// AVX2 gathers inside the block (default on; off: fexc's `--no-inline-gather`).
    pub inline_gather: bool,
    /// PCMPxSTRx inside the block (default on; off: the resident's `svc #STRING`).
    pub inline_string: bool,
    /// Code sharing (`cache::Control::pic`); `None`: the driver's choice.
    pub pic: Option<Pic>,
    /// PIC study stage 2's test entries (`cache::Control::pic_test`).
    pub pic_test: PicTest,
    /// The forced stop tests (`cache::Control::stop_test`).
    pub stop_at: StopAt,
    /// The cache self-check after the run, trampolines included.
    pub check_links: bool,
    /// The block-at check (`cache::Control::check_block_at`).
    pub check_block_at: bool,
    /// The resident's fast miss path (default on).
    pub fast_miss: bool,
    /// Guarded blocks (default on; off: every link and L1 entry plain).
    pub guards: bool,
    /// Every dead guard stub's successor taken as out of `b` reach.
    pub guard_far_test: bool,
    /// The guard stop hook (`io-test-hooks` builds only): `owner,trigger,layout,word` in hexadecimal.
    pub guard_stop: Option<String>,
    /// The boot-time interpreter (default on; off: a vCPU stops at its entry).
    pub interpreter: bool,
    /// The L1 arena's capacity in items (0: the resident's own).
    pub l1_arena_cap: u64,
    /// Host features fexc is told are absent (fexc names; speed or exactness features only).
    pub hide_features: Vec<String>,
    /// Every request sent to fexc appended to this file (the replay gate's format).
    pub record_requests: Option<PathBuf>,
}
impl Default for Translation {
    fn default() -> Self {
        Translation {
            page_currency: PageCurrency::On,
            check_reuse: false,
            inline_gather: true,
            inline_string: true,
            pic: None,
            pic_test: PicTest::None,
            stop_at: StopAt::None,
            check_links: false,
            check_block_at: false,
            fast_miss: true,
            guards: true,
            guard_far_test: false,
            guard_stop: None,
            interpreter: true,
            l1_arena_cap: 0,
            hide_features: Vec::new(),
            record_requests: None,
        }
    }
}

/// The store's limits and test hooks (`cache::store::Header`); `None`: the layout's own value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Store {
    pub code_limit: Option<u64>,
    pub record_limit: Option<u64>,
    pub l2_limit: Option<u64>,
    pub l2_window: Option<u64>,
    /// Chunks per region.
    pub region_chunks: Option<u64>,
    /// Code bytes placed per region (0: all of it; else a multiple of 16 from `cache::MIN_REGION_CAP`).
    pub region_bytes: u64,
    /// Block entries through the store's trampoline.
    pub trampoline_test: bool,
    /// At most two watched RIPs, hexadecimal.
    pub trampoline_watch: Vec<String>,
}

/// The template pool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Pool {
    /// The pool itself (default on).
    pub enabled: bool,
    /// The resident looks in it (default on; off: publication only).
    pub lookup: bool,
    /// A small pool: its ring in KiB and its index slots (both or neither).
    pub ring_kib: Option<usize>,
    pub index_slots: Option<usize>,
}
impl Default for Pool {
    fn default() -> Self {
        Pool { enabled: true, lookup: true, ring_kib: None, index_slots: None }
    }
}

/// The PCID shadow slots.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Pcid {
    /// Shadow slots per vCPU (1 to `shadow::SLOTS_MAX`).
    pub slots: u64,
    /// Every kept or restored slot compared with the guest's tables.
    pub check: bool,
    /// The kept half's list length (0: the resident's own).
    pub list_max: u64,
    /// Each slot's sub-pool in pages (0: the computed size).
    pub subpool_pages: u64,
    pub low_cr3: LowCr3,
}
impl Default for Pcid {
    fn default() -> Self {
        Pcid { slots: cache::PCID_SLOTS_DEFAULT, check: false, list_max: 0, subpool_pages: 0, low_cr3: LowCr3::On }
    }
}

/// Guest memory's shadows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Memory {
    /// A demand read installs the shadow writable (default on).
    pub writable_on_read: bool,
    pub fault_around: FaultAround,
    pub ram_ipa: RamIpa,
}
impl Default for Memory {
    fn default() -> Self {
        Memory { writable_on_read: true, fault_around: FaultAround::default(), ram_ipa: RamIpa::On }
    }
}

/// Test devices and the debug console.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Io {
    pub pci_testdev: bool,
    pub mapped_testdev: bool,
    pub debugcon: Option<PathBuf>,
}

/// The EL0 sampler.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Profile {
    /// `NAME.samples` and `NAME.objects`; `None`: no profile.
    pub name: Option<PathBuf>,
    pub interval_us: Option<u64>,
    pub start: ProfileStart,
    pub objects: bool,
}
impl Default for Profile {
    fn default() -> Self {
        Profile { name: None, interval_us: None, start: ProfileStart::Run, objects: true }
    }
}

/// An enum of settings: its words in the resident's control record and its spellings.
macro_rules! words {
    ($(#[$m:meta])* $name:ident, $what:literal, { $($v:ident = $s:literal $(| $alt:literal)* => $w:expr),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        pub enum $name {
            #[default]
            $($v),+
        }
        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$v),+];
            /// The word the resident's control record holds for it.
            pub fn word(self) -> u64 {
                match self { $($name::$v => $w),+ }
            }
            /// The value whose word is `word` (`None`: no value has it).
            pub fn from_word(word: u64) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.word() == word)
            }
            /// Its spelling.
            pub fn name(self) -> &'static str {
                match self { $($name::$v => $s),+ }
            }
        }
        impl FromStr for $name {
            type Err = String;
            fn from_str(text: &str) -> std::result::Result<Self, String> {
                match text {
                    $($s $(| $alt)* => Ok($name::$v),)+
                    other => Err(format!("{other}: {}", $what)),
                }
            }
        }
    };
}

words!(
    /// `debug.translation.page_currency`.
    PageCurrency, "on, off, check or check-halt", {
    On = "on" => cache::PAGES_ON,
    Off = "off" => cache::PAGES_OFF,
    Check = "check" => cache::PAGES_CHECK,
    CheckHalt = "check-halt" => cache::PAGES_CHECK_HALT,
});
words!(
    /// `debug.translation.pic` (`user64`: 32-bit code not shared, copied).
    Pic, "off, user, user64 or all", {
    Off = "off" => cache::PIC_OFF,
    User = "user" => cache::PIC_USER,
    User64 = "user64" => cache::PIC_USER64,
    All = "all" => cache::PIC_ALL,
});
words!(
    /// `debug.translation.pic_test`.
    PicTest, "none, and, str, body, svc, forge, forge-noncanonical or forge-half", {
    None = "none" | "" => 0,
    And = "and" => cache::PIC_TEST_AND,
    Str = "str" => cache::PIC_TEST_STR,
    Body = "body" => cache::PIC_TEST_BODY,
    Svc = "svc" => cache::PIC_TEST_SVC,
    Forge = "forge" => cache::PIC_TEST_FORGE,
    ForgeNoncanonical = "forge-noncanonical" => cache::PIC_TEST_FORGE_NONCANONICAL,
    ForgeHalf = "forge-half" => cache::PIC_TEST_FORGE_HALF,
});
words!(
    /// `debug.translation.stop_at`.
    StopAt, "none, tail, step, x87, flush, rep-entry, rep-move, rep-svc, fp-step, spurious or tail-x87", {
    None = "none" | "" => 0,
    Tail = "tail" => cache::STOP_TEST_TAIL,
    Step = "step" => cache::STOP_TEST_STEP,
    X87 = "x87" => cache::STOP_TEST_X87,
    Flush = "flush" => cache::STOP_TEST_FLUSH,
    RepEntry = "rep-entry" => cache::STOP_TEST_REP_ENTRY,
    RepMove = "rep-move" => cache::STOP_TEST_REP_MOVE,
    RepSvc = "rep-svc" => cache::STOP_TEST_REP_SVC,
    FpStep = "fp-step" => cache::STOP_TEST_FP,
    Spurious = "spurious" => cache::STOP_TEST_SPURIOUS,
    TailX87 = "tail-x87" => cache::STOP_TEST_TAIL_X87,
});
words!(
    /// `debug.pcid.low_cr3`: the low-CR3 guard entry by the CR3 load rate (on), never (off) or at every fill (always).
    LowCr3, "on, off or always", {
    On = "on" => 0,
    Off = "off" => 1,
    Always = "always" => 2,
});
words!(
    /// `debug.memory.ram_ipa`: RAM's IPA by arithmetic (on), through AT (off), or both compared (check).
    RamIpa, "on, off or check", {
    On = "on" => 0,
    Off = "off" => cache::RAM_IPA_OFF,
    Check = "check" => cache::RAM_IPA_CHECK,
});
words!(
    /// `debug.profile.start`: sampling from the start (run) or from the guest's first start through the control port.
    ProfileStart, "run or guest", {
    Run = "run" => 0,
    Guest = "guest" => 1,
});

/// `debug.memory.fault_around`: the window of neighbour shadows a demand install also makes, in pages (0: off). Written
/// `"off"` or `"8"` .. `"512"` (a number is taken too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultAround(pub u64);
impl Default for FaultAround {
    fn default() -> Self {
        FaultAround(natemu_abi::fault_around::DEFAULT_WINDOW)
    }
}
impl FaultAround {
    pub fn word(self) -> u64 {
        self.0
    }
    fn valid(w: u64) -> bool {
        w == 0 || natemu_abi::fault_around::valid(w)
    }
}
impl FromStr for FaultAround {
    type Err = String;
    fn from_str(text: &str) -> std::result::Result<Self, String> {
        match text {
            "off" => Ok(FaultAround(0)),
            _ => text
                .parse::<u64>()
                .ok()
                .filter(|&w| w != 0 && natemu_abi::fault_around::valid(w))
                .map(FaultAround)
                .ok_or_else(|| format!("{text}: off, 8, 16, 32, 64 or 512")),
        }
    }
}
impl Serialize for FaultAround {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        if self.0 == 0 { s.serialize_str("off") } else { s.serialize_str(&self.0.to_string()) }
    }
}
impl<'de> Deserialize<'de> for FaultAround {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = FaultAround;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("off, 8, 16, 32, 64 or 512")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<FaultAround, E> {
                v.parse().map_err(E::custom)
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<FaultAround, E> {
                (v != 0 && natemu_abi::fault_around::valid(v))
                    .then_some(FaultAround(v))
                    .ok_or_else(|| E::custom(format!("{v}: off, 8, 16, 32, 64 or 512")))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<FaultAround, E> {
                self.visit_u64(u64::try_from(v).map_err(|_| E::custom(format!("{v}: off, 8, 16, 32, 64 or 512")))?)
            }
        }
        d.deserialize_any(V)
    }
}

/// `pcid.slots`'s range.
fn check_slots(v: u64) -> std::result::Result<(), String> {
    match (1..=shadow::SLOTS_MAX as u64).contains(&v) {
        true => Ok(()),
        false => Err(format!("1 to {}", shadow::SLOTS_MAX)),
    }
}
fn check_list_max(v: u64) -> std::result::Result<(), String> {
    match v == 0 || (1..=shadow::LIST_MAX as u64).contains(&v) {
        true => Ok(()),
        false => Err(format!("0 or 1 to {}", shadow::LIST_MAX)),
    }
}
fn check_subpool(v: u64) -> std::result::Result<(), String> {
    match v == 0 || (shadow::SUBPOOL_MIN as u64..=u64::from(u32::MAX)).contains(&v) {
        true => Ok(()),
        false => Err(format!("0 or {} to {}", shadow::SUBPOOL_MIN, u32::MAX)),
    }
}
fn check_region_bytes(v: u64) -> std::result::Result<(), String> {
    match v == 0 || ((cache::MIN_REGION_CAP..=cache::REGION_BYTES).contains(&v) && v % 16 == 0) {
        true => Ok(()),
        false => Err(format!("0 or a multiple of 16 from {} to {}", cache::MIN_REGION_CAP, cache::REGION_BYTES)),
    }
}
/// A hexadecimal value, `0x` optional.
fn hex(text: &str) -> std::result::Result<u64, String> {
    let t = text.trim();
    let digits = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u64::from_str_radix(digits, 16).map_err(|e| format!("{text:?}: {e}"))
}
/// The guard stop hook's four words from `owner,trigger,layout,word` (hexadecimal; layout 3 or 4).
fn guard_stop_words(spec: &str) -> std::result::Result<[u64; 4], String> {
    let fields = spec
        .split(',')
        .map(|v| u64::from_str_radix(v, 16))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    let [owner, trigger, layout, word] = fields.as_slice() else {
        return Err("needs four hexadecimal fields".into());
    };
    // (Layouts 1 and 2 checked the private placement order, gone with the private code rows: 3 and 4 remain.)
    if !matches!(layout, 3 | 4) {
        return Err(format!("layout {layout:x}: 3 or 4"));
    }
    Ok([*owner, *trigger, *layout, *word])
}
/// The trampoline's watched RIPs (at most two; unset ones 0).
fn watch_words(list: &[String]) -> std::result::Result<[u64; 2], String> {
    if list.len() > 2 {
        return Err("at most two hex RIPs".into());
    }
    let mut watch = [0; 2];
    for (w, s) in watch.iter_mut().zip(list) {
        *w = hex(s)?;
    }
    Ok(watch)
}
/// The template pool's layout for a small pool's ring (KiB) and index slots: production's when both are `None`.
pub(crate) fn pool_layout(ring_kib: Option<usize>, slots: Option<usize>) -> std::result::Result<natemu_abi::pool::Layout, String> {
    let (ring, slots) = match (ring_kib, slots) {
        (None, None) => return Ok(natemu_abi::pool::PRODUCTION),
        (Some(r), Some(s)) => (r, s),
        _ => return Err("ring_kib and index_slots: both or neither".into()),
    };
    let layout = natemu_abi::pool::Layout {
        index_slots: slots,
        ring_bytes: ring.saturating_mul(1024),
        control_bytes: natemu_abi::pool::PRODUCTION.control_bytes,
    };
    if !layout.valid() || layout.ring_bytes < 4096 || layout.mapped_bytes() > cache::POOL_BYTES {
        return Err("a ring of 4 KiB or more and a power of two of 8 or more slots, the whole within the pool's address range".into());
    }
    Ok(layout)
}

impl Translation {
    /// The guard stop hook's words (`None`: off).
    pub fn guard_stop_words(&self) -> std::result::Result<Option<[u64; 4]>, String> {
        self.guard_stop.as_deref().map(guard_stop_words).transpose()
    }
    /// The feature bits [`Translation::hide_features`] names ([`crate::admission::forced_off`]).
    pub fn hidden(&self) -> std::result::Result<u64, String> {
        crate::admission::forced_off(&self.hide_features.join(","))
    }
}
impl Store {
    /// The watched RIPs' words.
    pub fn watch_words(&self) -> std::result::Result<[u64; 2], String> {
        watch_words(&self.trampoline_watch)
    }
}
impl Pool {
    /// The template pool's layout ([`pool_layout`]).
    pub fn layout(&self) -> std::result::Result<natemu_abi::pool::Layout, String> {
        pool_layout(self.ring_kib, self.index_slots)
    }
}

impl Settings {
    /// The defaults, shared (an [`crate::execution::Area`] made without a backing borrows them).
    pub fn defaults() -> &'static Settings {
        static DEFAULT: std::sync::LazyLock<Settings> = std::sync::LazyLock::new(Settings::default);
        &DEFAULT
    }
    /// The checks the old variables' parsers made that need no machine (the store's bounds depend on its layout: `prepare`
    /// checks them); each message names its key.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let key = |k: &str, e: String| format!("debug.{k}: {e}");
        check_slots(self.pcid.slots).map_err(|e| key("pcid.slots", format!("{}: {e}", self.pcid.slots)))?;
        check_list_max(self.pcid.list_max).map_err(|e| key("pcid.list_max", format!("{}: {e}", self.pcid.list_max)))?;
        check_subpool(self.pcid.subpool_pages)
            .map_err(|e| key("pcid.subpool_pages", format!("{}: {e}", self.pcid.subpool_pages)))?;
        check_region_bytes(self.store.region_bytes)
            .map_err(|e| key("store.region_bytes", format!("{}: {e}", self.store.region_bytes)))?;
        if !FaultAround::valid(self.memory.fault_around.0) {
            return Err(key("memory.fault_around", format!("{}: off, 8, 16, 32, 64 or 512", self.memory.fault_around.0)));
        }
        if self.store.trampoline_test && self.translation.stop_at != StopAt::None {
            return Err("debug.store.trampoline_test cannot be used together with debug.translation.stop_at".into());
        }
        self.store.watch_words().map_err(|e| key("store.trampoline_watch", e))?;
        self.pool.layout().map_err(|e| key("pool.ring_kib / debug.pool.index_slots", e))?;
        if self.translation.guard_stop.is_some() {
            if !cfg!(feature = "io-test-hooks") {
                return Err("debug.translation.guard_stop: only in a build with the io-test-hooks feature".into());
            }
            self.translation.guard_stop_words().map_err(|e| key("translation.guard_stop", e))?;
        }
        self.translation.hidden().map_err(|e| key("translation.hide_features", e))?;
        Ok(())
    }

    /// The settings with every old `NATEMU_*` variable the library read laid over them, by the old parser's rules and with
    /// its messages (each names its variable). Transitional: removed when the library stops reading variables (task C4).
    pub fn with_legacy_env(self) -> std::result::Result<Self, String> {
        self.with_vars(|name| std::env::var(name).ok())
    }

    /// [`Settings::with_legacy_env`] over any source of variables (the tests' own).
    pub(crate) fn with_vars(mut self, var: impl Fn(&str) -> Option<String>) -> std::result::Result<Self, String> {
        let bad = |name: &str, v: &str, e: String| format!("{name}={v}: {e}");
        // on/off switches: only `off` turns them off (MISS_FAST, GUARDS, INTERPRETER), `off` or `0` (POOL_LOOKUP).
        if let Some(v) = var("NATEMU_MISS_FAST") {
            self.translation.fast_miss = v != "off";
        }
        if let Some(v) = var("NATEMU_GUARDS") {
            self.translation.guards = v != "off";
        }
        if let Some(v) = var("NATEMU_INTERPRETER") {
            self.translation.interpreter = v != "off";
        }
        if let Some(v) = var("NATEMU_POOL_LOOKUP") {
            self.pool.lookup = !matches!(v.as_str(), "off" | "0");
        }
        // 0/1 switches (an empty value 0).
        let zero_one = |name: &str| -> std::result::Result<Option<bool>, String> {
            match var(name).as_deref() {
                None => Ok(None),
                Some("1") => Ok(Some(true)),
                Some("0" | "") => Ok(Some(false)),
                Some(v) => Err(bad(name, v, "0 or 1".into())),
            }
        };
        if let Some(b) = zero_one("NATEMU_GUARD_FAR_TEST")? {
            self.translation.guard_far_test = b;
        }
        if let Some(b) = zero_one("NATEMU_CHECK_BLOCK_AT")? {
            self.translation.check_block_at = b;
        }
        if let Some(v) = var("NATEMU_STORE_TEST") {
            self.store.trampoline_test = match v.as_str() {
                "0" => false,
                "1" => true,
                _ => return Err(bad("NATEMU_STORE_TEST", &v, "0 or 1".into())),
            };
        }
        // Set at all: on.
        if var("NATEMU_CHECK_LINKS").is_some() {
            self.translation.check_links = true;
        }
        if var("NATEMU_FP_TRAP_COUNTS").is_some() {
            self.run.counters = true;
        }
        if let Some(v) = var("NATEMU_PCID_CHECK") {
            self.pcid.check = match v.as_str() {
                "off" => false,
                "on" => true,
                _ => return Err(bad("NATEMU_PCID_CHECK", &v, "on or off".into())),
            };
        }
        // Enumerations.
        fn parsed<T: FromStr<Err = String>>(
            var: &impl Fn(&str) -> Option<String>,
            name: &str,
        ) -> std::result::Result<Option<T>, String> {
            var(name).map(|v| v.parse::<T>().map_err(|e| format!("{name}={e}"))).transpose()
        }
        if let Some(v) = parsed(&var, "NATEMU_LOW_CR3")? {
            self.pcid.low_cr3 = v;
        }
        if let Some(v) = parsed(&var, "NATEMU_RAM_IPA")? {
            self.memory.ram_ipa = v;
        }
        if let Some(v) = parsed(&var, "NATEMU_PIC")? {
            self.translation.pic = Some(v);
        }
        if let Some(v) = parsed(&var, "NATEMU_PIC_TEST")? {
            self.translation.pic_test = v;
        }
        if let Some(v) = parsed(&var, "NATEMU_STOP_TEST")? {
            self.translation.stop_at = v;
        }
        if let Some(v) = parsed(&var, "NATEMU_FAULT_AROUND")? {
            self.memory.fault_around = v;
        }
        let on_off = |name: &str, accept_bool: bool| -> std::result::Result<Option<bool>, String> {
            match var(name).as_deref() {
                None => Ok(None),
                Some("on") => Ok(Some(true)),
                Some("off") => Ok(Some(false)),
                Some("true" | "1") if accept_bool => Ok(Some(true)),
                Some("false" | "0") if accept_bool => Ok(Some(false)),
                Some(v) => Err(bad(name, v, "on or off".into())),
            }
        };
        if let Some(b) = on_off("NATEMU_WRITABLE_ON_READ", false)? {
            self.memory.writable_on_read = b;
        }
        if let Some(b) = on_off("NATEMU_INLINE_GATHER", true)? {
            self.translation.inline_gather = b;
        }
        if let Some(b) = on_off("NATEMU_INLINE_STRING", true)? {
            self.translation.inline_string = b;
        }
        // Numbers.
        let number = |name: &str| -> std::result::Result<Option<u64>, String> {
            var(name).map(|v| v.trim().parse::<u64>().map_err(|e| bad(name, &v, e.to_string()))).transpose()
        };
        if let Some(n) = number("NATEMU_PCID_SLOTS")? {
            check_slots(n).map_err(|e| bad("NATEMU_PCID_SLOTS", &n.to_string(), e))?;
            self.pcid.slots = n;
        }
        if let Some(n) = number("NATEMU_PCID_LIST_MAX")? {
            match n {
                0 => return Err(bad("NATEMU_PCID_LIST_MAX", "0", format!("1 to {}", shadow::LIST_MAX))),
                _ => check_list_max(n).map_err(|_| bad("NATEMU_PCID_LIST_MAX", &n.to_string(), format!("1 to {}", shadow::LIST_MAX)))?,
            }
            self.pcid.list_max = n;
        }
        if let Some(n) = number("NATEMU_PCID_SUBPOOL")? {
            match n {
                0 => return Err(bad("NATEMU_PCID_SUBPOOL", "0", format!("{} to {}", shadow::SUBPOOL_MIN, u32::MAX))),
                _ => check_subpool(n).map_err(|e| bad("NATEMU_PCID_SUBPOOL", &n.to_string(), e))?,
            }
            self.pcid.subpool_pages = n;
        }
        if let Some(n) = number("NATEMU_L1_ARENA_CAP")? {
            self.translation.l1_arena_cap = n;
        }
        if let Some(n) = number("NATEMU_REGION_CAP")? {
            match n {
                0 => return Err(bad("NATEMU_REGION_CAP", "0", format!("a multiple of 16 from {} to {}", cache::MIN_REGION_CAP, cache::REGION_BYTES))),
                _ => check_region_bytes(n).map_err(|e| bad("NATEMU_REGION_CAP", &n.to_string(), e))?,
            }
            self.store.region_bytes = n;
        }
        // The store's limits: their bounds depend on the layout (`prepare` checks them, naming the key).
        for (name, field) in [
            ("NATEMU_STORE_CODE_LIMIT", &mut self.store.code_limit),
            ("NATEMU_STORE_RECORD_LIMIT", &mut self.store.record_limit),
            ("NATEMU_STORE_L2_LIMIT", &mut self.store.l2_limit),
            ("NATEMU_STORE_L2_WINDOW", &mut self.store.l2_window),
            ("NATEMU_STORE_REGION_CAP", &mut self.store.region_chunks),
        ] {
            if let Some(v) = var(name) {
                *field = Some(v.trim().parse::<u64>().map_err(|_| format!("{name}={v:?}: expected unsigned integer"))?);
            }
        }
        let size = |name: &str| -> std::result::Result<Option<usize>, String> {
            var(name).map(|v| v.parse::<usize>().map_err(|_| bad(name, &v, "a number".into()))).transpose()
        };
        let (ring, slots) = (size("NATEMU_POOL_RING_KB")?, size("NATEMU_POOL_INDEX_SLOTS")?);
        // (Before, one without the other was the production layout.)
        if ring.is_some() && slots.is_some() {
            pool_layout(ring, slots).map_err(|e| format!("NATEMU_POOL_RING_KB / NATEMU_POOL_INDEX_SLOTS: {e}"))?;
            (self.pool.ring_kib, self.pool.index_slots) = (ring, slots);
        }
        // Lists and paths.
        if let Some(v) = var("NATEMU_STORE_TEST_WATCH")
            && !v.trim().is_empty()
        {
            let list: Vec<String> = v.split(',').map(|s| s.trim().to_string()).collect();
            watch_words(&list).map_err(|e| format!("NATEMU_STORE_TEST_WATCH: {e}"))?;
            self.store.trampoline_watch = list;
        }
        if let Some(v) = var("NATEMU_FEXC_FEATURE_OFF") {
            let list: Vec<String> = v.split(',').filter(|n| !n.is_empty()).map(String::from).collect();
            crate::admission::forced_off(&list.join(","))?;
            self.translation.hide_features = list;
        }
        if let Some(v) = var("NATEMU_FEXC_RECORD") {
            self.translation.record_requests = Some(v.into());
        }
        // The guard stop hook exists in `io-test-hooks` builds only (the variable was not read elsewhere).
        #[cfg(feature = "io-test-hooks")]
        if let Some(v) = var("NATEMU_GUARD_STOP_TEST") {
            guard_stop_words(&v).map_err(|e| format!("NATEMU_GUARD_STOP_TEST: {e}"))?;
            self.translation.guard_stop = Some(v);
        }
        // A store test with a stop test is refused, as `run` refused it.
        if self.store.trampoline_test && self.translation.stop_at != StopAt::None {
            return Err("NATEMU_STORE_TEST=1 cannot be used together with NATEMU_STOP_TEST".into());
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_unset_environment() {
        let d = Settings::default();
        assert_eq!(d.pcid.slots, cache::PCID_SLOTS_DEFAULT);
        assert_eq!(d.memory.fault_around.0, natemu_abi::fault_around::DEFAULT_WINDOW);
        assert_eq!(d.translation.page_currency.word(), cache::PAGES_ON);
        assert!(d.pool.enabled && d.pool.lookup);
        assert!(d.translation.pic.is_none());
        assert!(d.translation.inline_gather && d.translation.inline_string && d.translation.fast_miss);
        assert!(d.translation.guards && d.translation.interpreter && d.memory.writable_on_read);
        assert!(d.run.inspect && d.profile.objects);
        assert_eq!((d.pcid.low_cr3.word(), d.memory.ram_ipa.word()), (0, 0));
        assert_eq!((d.translation.pic_test.word(), d.translation.stop_at.word()), (0, 0));
        assert_eq!(d.profile.start, ProfileStart::Run);
        d.validate().unwrap();
        // No variable set: the overlay changes nothing.
        assert_eq!(d.clone().with_vars(|_| None).unwrap(), d);
    }

    #[test]
    fn validate_refuses_what_the_variables_refused() {
        let refused = |f: &dyn Fn(&mut Settings), key: &str| {
            let mut d = Settings::default();
            f(&mut d);
            let e = d.validate().expect_err(key);
            assert!(e.contains(key), "{e:?} does not name {key}");
        };
        refused(&|d| d.pcid.slots = 0, "pcid.slots");
        refused(&|d| d.pcid.slots = shadow::SLOTS_MAX as u64 + 1, "pcid.slots");
        refused(&|d| d.pcid.list_max = shadow::LIST_MAX as u64 + 1, "pcid.list_max");
        refused(&|d| d.pcid.subpool_pages = shadow::SUBPOOL_MIN as u64 - 1, "pcid.subpool_pages");
        refused(&|d| d.store.region_bytes = cache::MIN_REGION_CAP + 8, "store.region_bytes");
        refused(&|d| d.store.region_bytes = cache::MIN_REGION_CAP - 16, "store.region_bytes");
        refused(&|d| d.store.region_bytes = cache::REGION_BYTES + 16, "store.region_bytes");
        refused(
            &|d| (d.store.trampoline_test, d.translation.stop_at) = (true, StopAt::Tail),
            "store.trampoline_test",
        );
        refused(&|d| d.store.trampoline_watch = vec!["1".into(), "2".into(), "3".into()], "store.trampoline_watch");
        refused(&|d| d.store.trampoline_watch = vec!["xyz".into()], "store.trampoline_watch");
        refused(&|d| d.pool.ring_kib = Some(64), "pool.ring_kib");
        refused(&|d| (d.pool.ring_kib, d.pool.index_slots) = (Some(1), Some(8)), "pool.ring_kib");
        refused(&|d| (d.pool.ring_kib, d.pool.index_slots) = (Some(64), Some(7)), "pool.ring_kib");
        refused(&|d| d.translation.guard_stop = Some("1,2,5,0".into()), "translation.guard_stop");
        refused(&|d| d.translation.guard_stop = Some("1,2,3".into()), "translation.guard_stop");
        refused(&|d| d.translation.hide_features = vec!["no-such-feature".into()], "translation.hide_features");
        refused(&|d| d.memory.fault_around = FaultAround(3), "memory.fault_around");
        // And what they accepted.
        let mut d = Settings::default();
        (d.pcid.slots, d.pcid.list_max, d.pcid.subpool_pages) = (1, 1, shadow::SUBPOOL_MIN as u64);
        d.store.region_bytes = cache::MIN_REGION_CAP;
        d.store.trampoline_watch = vec!["0x1000".into(), "ffff".into()];
        (d.pool.ring_kib, d.pool.index_slots) = (Some(64), Some(8));
        d.translation.hide_features = vec!["afp".into()];
        d.validate().unwrap();
        if cfg!(feature = "io-test-hooks") {
            d.translation.guard_stop = Some("1,2,3,0".into());
            d.validate().unwrap();
        }
    }

    #[test]
    fn enums_round_trip_their_old_spellings() {
        fn all<T: FromStr<Err = String> + Copy + PartialEq + std::fmt::Debug>(
            spellings: &[(&str, T, u64)],
            word: impl Fn(T) -> u64,
            name: impl Fn(T) -> &'static str,
        ) {
            for &(s, v, w) in spellings {
                assert_eq!(s.parse::<T>().unwrap(), v, "{s}");
                assert_eq!(word(v), w, "{s}");
                if !s.is_empty() {
                    assert_eq!(name(v), s);
                }
            }
            assert!("bogus".parse::<T>().is_err());
        }
        all(
            &[
                ("on", PageCurrency::On, cache::PAGES_ON),
                ("off", PageCurrency::Off, cache::PAGES_OFF),
                ("check", PageCurrency::Check, cache::PAGES_CHECK),
                ("check-halt", PageCurrency::CheckHalt, cache::PAGES_CHECK_HALT),
            ],
            PageCurrency::word,
            PageCurrency::name,
        );
        all(
            &[
                ("off", Pic::Off, cache::PIC_OFF),
                ("user", Pic::User, cache::PIC_USER),
                ("user64", Pic::User64, cache::PIC_USER64),
                ("all", Pic::All, cache::PIC_ALL),
            ],
            Pic::word,
            Pic::name,
        );
        all(
            &[
                ("", PicTest::None, 0),
                ("none", PicTest::None, 0),
                ("and", PicTest::And, cache::PIC_TEST_AND),
                ("str", PicTest::Str, cache::PIC_TEST_STR),
                ("body", PicTest::Body, cache::PIC_TEST_BODY),
                ("svc", PicTest::Svc, cache::PIC_TEST_SVC),
                ("forge", PicTest::Forge, cache::PIC_TEST_FORGE),
                ("forge-noncanonical", PicTest::ForgeNoncanonical, cache::PIC_TEST_FORGE_NONCANONICAL),
                ("forge-half", PicTest::ForgeHalf, cache::PIC_TEST_FORGE_HALF),
            ],
            PicTest::word,
            PicTest::name,
        );
        all(
            &[
                ("", StopAt::None, 0),
                ("none", StopAt::None, 0),
                ("tail", StopAt::Tail, cache::STOP_TEST_TAIL),
                ("step", StopAt::Step, cache::STOP_TEST_STEP),
                ("x87", StopAt::X87, cache::STOP_TEST_X87),
                ("flush", StopAt::Flush, cache::STOP_TEST_FLUSH),
                ("rep-entry", StopAt::RepEntry, cache::STOP_TEST_REP_ENTRY),
                ("rep-move", StopAt::RepMove, cache::STOP_TEST_REP_MOVE),
                ("rep-svc", StopAt::RepSvc, cache::STOP_TEST_REP_SVC),
                ("fp-step", StopAt::FpStep, cache::STOP_TEST_FP),
                ("spurious", StopAt::Spurious, cache::STOP_TEST_SPURIOUS),
                ("tail-x87", StopAt::TailX87, cache::STOP_TEST_TAIL_X87),
            ],
            StopAt::word,
            StopAt::name,
        );
        all(
            &[("on", LowCr3::On, 0), ("off", LowCr3::Off, 1), ("always", LowCr3::Always, 2)],
            LowCr3::word,
            LowCr3::name,
        );
        all(
            &[("on", RamIpa::On, 0), ("off", RamIpa::Off, cache::RAM_IPA_OFF), ("check", RamIpa::Check, cache::RAM_IPA_CHECK)],
            RamIpa::word,
            RamIpa::name,
        );
        all(&[("run", ProfileStart::Run, 0), ("guest", ProfileStart::Guest, 1)], ProfileStart::word, ProfileStart::name);
        assert_eq!("off".parse::<FaultAround>().unwrap(), FaultAround(0));
        for w in [8, 16, 32, 64, 512] {
            assert_eq!(w.to_string().parse::<FaultAround>().unwrap().word(), w);
        }
        assert!("0".parse::<FaultAround>().is_err() && "7".parse::<FaultAround>().is_err());
        // serde: the same spellings (kebab-case), and the whole structure round trips.
        let mut d = Settings::default();
        (d.translation.stop_at, d.translation.pic, d.memory.fault_around) = (StopAt::RepEntry, Some(Pic::User64), FaultAround(0));
        let text = serde_json::to_string(&d).unwrap();
        assert!(text.contains("\"rep-entry\"") && text.contains("\"user64\"") && text.contains("\"fault_around\":\"off\""), "{text}");
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), d);
        let d: Settings = serde_json::from_str(r#"{"memory":{"fault_around":32},"pcid":{"low_cr3":"always"}}"#).unwrap();
        assert_eq!((d.memory.fault_around, d.pcid.low_cr3), (FaultAround(32), LowCr3::Always));
    }

    /// The variables lay over the settings with their old rules, and their errors name them.
    #[test]
    fn legacy_env_overrides_as_before() {
        let with = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            Settings::default().with_vars(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
        };
        // The process environment itself (nextest runs each test in its own process; set and removed at once).
        {
            static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _held = ENV.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: only this test sets the variable; no thread of it reads the environment meanwhile.
            unsafe { std::env::set_var("NATEMU_PCID_SLOTS", "2") };
            let slots = Settings::default().with_legacy_env().map(|d| d.pcid.slots);
            unsafe { std::env::set_var("NATEMU_PCID_SLOTS", "bad") };
            let bad = Settings::default().with_legacy_env();
            unsafe { std::env::remove_var("NATEMU_PCID_SLOTS") };
            assert_eq!(slots, Ok(2));
            assert!(bad.unwrap_err().contains("NATEMU_PCID_SLOTS"));
        }
        assert_eq!(with(&[("NATEMU_PCID_SLOTS", "2")]).unwrap().pcid.slots, 2);
        let e = with(&[("NATEMU_LOW_CR3", "bad")]).unwrap_err();
        assert!(e.contains("NATEMU_LOW_CR3"), "{e}");
        for (name, value) in [
            ("NATEMU_PCID_SLOTS", "0"),
            ("NATEMU_PCID_SLOTS", "9"),
            ("NATEMU_PCID_CHECK", "yes"),
            ("NATEMU_PCID_LIST_MAX", "0"),
            ("NATEMU_PCID_LIST_MAX", "65"),
            ("NATEMU_PCID_SUBPOOL", "1"),
            ("NATEMU_GUARD_FAR_TEST", "2"),
            ("NATEMU_CHECK_BLOCK_AT", "on"),
            ("NATEMU_L1_ARENA_CAP", "x"),
            ("NATEMU_WRITABLE_ON_READ", "1"),
            ("NATEMU_RAM_IPA", "x"),
            ("NATEMU_FAULT_AROUND", "7"),
            ("NATEMU_INLINE_GATHER", "x"),
            ("NATEMU_INLINE_STRING", "x"),
            ("NATEMU_PIC", "x"),
            ("NATEMU_PIC_TEST", "x"),
            ("NATEMU_STOP_TEST", "x"),
            ("NATEMU_REGION_CAP", "17"),
            ("NATEMU_STORE_TEST", "2"),
            ("NATEMU_STORE_TEST_WATCH", "1,2,3"),
            ("NATEMU_STORE_CODE_LIMIT", "x"),
            ("NATEMU_POOL_RING_KB", "x"),
            ("NATEMU_FEXC_FEATURE_OFF", "nosuch"),
        ] {
            let e = with(&[(name, value)]).expect_err(name);
            assert!(e.contains(name), "{name}={value}: {e}");
        }
        let d = with(&[
            ("NATEMU_MISS_FAST", "off"),
            ("NATEMU_GUARDS", "off"),
            ("NATEMU_INTERPRETER", "off"),
            ("NATEMU_POOL_LOOKUP", "0"),
            ("NATEMU_LOW_CR3", "always"),
            ("NATEMU_PCID_CHECK", "on"),
            ("NATEMU_PCID_LIST_MAX", "4"),
            ("NATEMU_PCID_SUBPOOL", &shadow::SUBPOOL_MIN.to_string()),
            ("NATEMU_GUARD_FAR_TEST", "1"),
            ("NATEMU_CHECK_BLOCK_AT", "1"),
            ("NATEMU_CHECK_LINKS", ""),
            ("NATEMU_FP_TRAP_COUNTS", "1"),
            ("NATEMU_L1_ARENA_CAP", "3"),
            ("NATEMU_WRITABLE_ON_READ", "off"),
            ("NATEMU_RAM_IPA", "check"),
            ("NATEMU_FAULT_AROUND", "off"),
            ("NATEMU_INLINE_GATHER", "0"),
            ("NATEMU_INLINE_STRING", "off"),
            ("NATEMU_PIC", "user64"),
            ("NATEMU_PIC_TEST", "forge"),
            ("NATEMU_REGION_CAP", &cache::MIN_REGION_CAP.to_string()),
            ("NATEMU_STORE_TEST", "1"),
            ("NATEMU_STORE_TEST_WATCH", "0x10, 20"),
            ("NATEMU_STORE_CODE_LIMIT", "4096"),
            ("NATEMU_STORE_RECORD_LIMIT", "8192"),
            ("NATEMU_STORE_L2_LIMIT", "3"),
            ("NATEMU_STORE_L2_WINDOW", "4"),
            ("NATEMU_STORE_REGION_CAP", "5"),
            ("NATEMU_POOL_RING_KB", "64"),
            ("NATEMU_POOL_INDEX_SLOTS", "8"),
            ("NATEMU_FEXC_FEATURE_OFF", "afp"),
            ("NATEMU_FEXC_RECORD", "/x/requests"),
        ])
        .unwrap();
        let (t, p, st) = (&d.translation, &d.pcid, &d.store);
        assert!(!t.fast_miss && !t.guards && !t.interpreter && !d.pool.lookup);
        assert_eq!((p.low_cr3, p.check, p.list_max, p.subpool_pages), (LowCr3::Always, true, 4, shadow::SUBPOOL_MIN as u64));
        assert!(t.guard_far_test && t.check_block_at && t.check_links && d.run.counters);
        assert_eq!(t.l1_arena_cap, 3);
        assert!(!d.memory.writable_on_read && !t.inline_gather && !t.inline_string);
        assert_eq!((d.memory.ram_ipa, d.memory.fault_around), (RamIpa::Check, FaultAround(0)));
        assert_eq!((t.pic, t.pic_test), (Some(Pic::User64), PicTest::Forge));
        assert_eq!((st.region_bytes, st.trampoline_test), (cache::MIN_REGION_CAP, true));
        assert_eq!(st.watch_words(), Ok([0x10, 0x20]));
        assert_eq!(
            (st.code_limit, st.record_limit, st.l2_limit, st.l2_window, st.region_chunks),
            (Some(4096), Some(8192), Some(3), Some(4), Some(5))
        );
        assert_eq!((d.pool.ring_kib, d.pool.index_slots), (Some(64), Some(8)));
        assert_eq!(t.hide_features, ["afp"]);
        assert_eq!(t.record_requests.as_deref(), Some(std::path::Path::new("/x/requests")));
        d.validate().unwrap();
        // Anything but `off` keeps the on/off switches on; one of the two pool sizes alone is the production layout.
        let d = with(&[("NATEMU_MISS_FAST", "on"), ("NATEMU_GUARDS", "1"), ("NATEMU_POOL_RING_KB", "64")]).unwrap();
        assert!(d.translation.fast_miss && d.translation.guards && d.pool.ring_kib.is_none());
        // A store test beside a stop test is refused, as before.
        assert!(with(&[("NATEMU_STORE_TEST", "1"), ("NATEMU_STOP_TEST", "tail")]).is_err());
    }

    #[test]
    fn deny_unknown_fields() {
        assert!(serde_json::from_str::<Settings>(r#"{"pcid":{"slot":4}}"#).is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"pcids":{}}"#).is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"translation":{"stop_at":"bogus"}}"#).is_err());
        assert_eq!(serde_json::from_str::<Settings>("{}").unwrap(), Settings::default());
    }
}
