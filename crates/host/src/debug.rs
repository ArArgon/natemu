//! The debug settings as one typed structure (test-framework clean-up): every switch a test or a measurement turns that no
//! user needs, by group. `Default` is natemu's normal behaviour; a launch file's `[debug.*]` tables are this structure
//! (serde, unknown keys refused; `natemu-launch` declares each key and `natemu --help-debug` lists them). The library reads
//! them from here only, never from the environment: [`crate::execution::prepare_with_firmware`] takes them, the backing
//! and each vCPU's area carry them, and `execution::run` writes the resident's control words from them.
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
    /// The timing log's file (`natemu::perf`).
    pub perf_log: Option<PathBuf>,
    /// SIGINFO (Ctrl-T) reports each vCPU (default on).
    pub inspect: bool,
    /// A vCPU in the guest this many seconds (fractions allowed) without a host exit is forced out (`None`: the
    /// launch's default).
    pub watchdog: Option<f64>,
    /// Each vCPU's trapped-FP, system-instruction and store counters on stderr after the run.
    pub counters: bool,
}
impl Run {
    /// The watchdog's time: the key's seconds (at least a millisecond), else `default`.
    pub fn watchdog_or(&self, default: std::time::Duration) -> std::time::Duration {
        self.watchdog.map_or(default, |s| std::time::Duration::from_secs_f64(s.max(0.001)))
    }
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
    /// Use the fexc --serve subprocess instead of in-process libfexc.dylib (default off).
    pub fexc_subprocess: bool,
    /// Enable synchronous EL1 Tier-0 compilation on miss (default off; falls back to fexc).
    pub tier0: bool,
    /// Tier-0 promotion mode (`off`, `slot`, `identical`, `fexc`, `hot-page`; requires `tier0 = true`).
    pub promotion: Promotion,
    /// Positive execution sample count per owner before promotion nomination.
    pub promotion_threshold: u64,
    /// Per-store-epoch byte budget for detached promotion code and metadata.
    pub promotion_budget_bytes: u64,
    /// Directed-test guest RIP to force-nominate on its first execution (optional).
    pub promotion_force_rip: Option<u64>,
    /// Optional sample bell interval in microseconds for non-profile promotion (`None`: 10_000 for `hot-page`, 2_000 for `identical`/`fexc`).
    pub promotion_interval_us: Option<u64>,
    /// Stage 1 hot-page `Warm` threshold (`K_warm`, default 2).
    pub promotion_warm_threshold: u64,
    /// Stage 1 hot-page `Persistently Hot` threshold (`K_hot`, default 3; `0` = Warm-only mode with zero forced turnover).
    pub promotion_hot_threshold: u64,
    /// Stage 1 hot-page bounded fallback stop extra samples (`F`, default 2; fallback stop at `K_hot + F`).
    pub promotion_fallback_samples: u64,
    /// Stage 2 single-page multiblock compilation mode (`off` or `variant-c`; requires `promotion = "hot-page"`).
    pub multiblock: Multiblock,
    /// Stage 2 hot-page `fexc` sample threshold (`K_region`, default 20) before queuing region turnover.
    pub promotion_region_threshold: u64,
}
impl Translation {
    /// Effective non-profile promotion bell interval in microseconds.
    pub fn effective_promotion_interval_us(&self) -> u64 {
        self.promotion_interval_us
            .unwrap_or_else(|| self.promotion.default_interval_us())
    }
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
            fexc_subprocess: false,
            tier0: false,
            promotion: Promotion::Off,
            promotion_threshold: cache::store::PROMOTION_THRESHOLD_DEFAULT,
            promotion_budget_bytes: cache::store::PROMOTION_BUDGET_DEFAULT,
            promotion_force_rip: None,
            promotion_interval_us: None,
            promotion_warm_threshold: cache::store::PROMOTION_WARM_THRESHOLD_DEFAULT,
            promotion_hot_threshold: cache::store::PROMOTION_HOT_THRESHOLD_DEFAULT,
            promotion_fallback_samples: cache::store::PROMOTION_FALLBACK_SAMPLES_DEFAULT,
            multiblock: Multiblock::Off,
            promotion_region_threshold: cache::store::PROMOTION_REGION_THRESHOLD_DEFAULT,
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
    /// `debug.translation.promotion`: Tier-0 promotion mode (`off`, `slot`, `identical`, `fexc`, `hot-page`).
    Promotion, "off, slot, identical, fexc or hot-page", {
    Off = "off" | "" => cache::store::PROMOTION_OFF,
    Slot = "slot" => cache::store::PROMOTION_SLOT,
    Identical = "identical" => cache::store::PROMOTION_IDENTICAL,
    Fexc = "fexc" => cache::store::PROMOTION_FEXC,
    HotPage = "hot-page" => cache::store::PROMOTION_HOT_PAGE,
});
words!(
    /// `debug.translation.multiblock`: Stage 2 single-page multiblock mode (`off` or `variant-c`).
    Multiblock, "off or variant-c", {
    Off = "off" | "" => cache::store::MULTIBLOCK_OFF,
    VariantC = "variant-c" => cache::store::MULTIBLOCK_VARIANT_C,
});
impl Promotion {
    /// Whether this promotion mode requires periodic sample bells (`identical`, `fexc`, `hot-page`).
    pub fn needs_bells(self) -> bool {
        matches!(self, Promotion::Identical | Promotion::Fexc | Promotion::HotPage)
    }
    /// Default non-profile sample bell period in microseconds (`10_000` us for `hot-page`, `2_000` us for legacy modes).
    pub fn default_interval_us(self) -> u64 {
        match self {
            Promotion::HotPage => cache::store::PROMOTION_HOT_PAGE_INTERVAL_US_DEFAULT,
            _ => crate::sampler::PROMOTION_INTERVAL_US,
        }
    }
}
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
        if self.translation.promotion != Promotion::Off && !self.translation.tier0 {
            return Err(key("translation.promotion", "requires debug.translation.tier0 = true".into()));
        }
        if self.translation.promotion_threshold == 0 {
            return Err(key("translation.promotion_threshold", "must be positive".into()));
        }
        if self.translation.promotion_budget_bytes == 0 {
            return Err(key("translation.promotion_budget_bytes", "must be positive".into()));
        }
        if self.translation.promotion_interval_us == Some(0) {
            return Err(key("translation.promotion_interval_us", "must be positive".into()));
        }
        if self.translation.promotion_warm_threshold == 0 {
            return Err(key("translation.promotion_warm_threshold", "must be positive".into()));
        }
        if self.translation.promotion_hot_threshold != 0
            && self.translation.promotion_hot_threshold < self.translation.promotion_warm_threshold
        {
            return Err(key(
                "translation.promotion_hot_threshold",
                "must be 0 (Warm-only) or >= debug.translation.promotion_warm_threshold".into(),
            ));
        }
        if self.translation.promotion_region_threshold == 0 {
            return Err(key("translation.promotion_region_threshold", "must be positive".into()));
        }
        if self.translation.multiblock == Multiblock::VariantC {
            if self.translation.promotion != Promotion::HotPage {
                return Err(key(
                    "translation.multiblock",
                    "requires debug.translation.promotion = \"hot-page\"".into(),
                ));
            }
            if self.translation.promotion_hot_threshold == 0 {
                return Err(key(
                    "translation.multiblock",
                    "requires debug.translation.promotion_hot_threshold > 0".into(),
                ));
            }
        }
        self.translation.hidden().map_err(|e| key("translation.hide_features", e))?;
        Ok(())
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
        assert_eq!(d.translation.promotion_threshold, 8);
        assert_eq!(d.translation.promotion_interval_us, None);
        assert_eq!(d.translation.promotion_warm_threshold, 12);
        assert_eq!(d.translation.promotion_hot_threshold, 20);
        assert_eq!(d.translation.promotion_fallback_samples, 2);
        assert_eq!(d.translation.multiblock, Multiblock::Off);
        assert_eq!(d.translation.promotion_region_threshold, 20);
        assert_eq!(Promotion::Fexc.default_interval_us(), 2_000);
        assert_eq!(Promotion::HotPage.default_interval_us(), 10_000);
        assert!(Promotion::HotPage.needs_bells());
        d.validate().unwrap();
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
        refused(&|d| d.translation.promotion = Promotion::Slot, "translation.promotion");
        refused(&|d| (d.translation.tier0, d.translation.promotion) = (false, Promotion::Identical), "translation.promotion");
        refused(&|d| (d.translation.tier0, d.translation.promotion) = (false, Promotion::Fexc), "translation.promotion");
        refused(&|d| (d.translation.tier0, d.translation.promotion) = (false, Promotion::HotPage), "translation.promotion");
        refused(&|d| d.translation.promotion_threshold = 0, "translation.promotion_threshold");
        refused(&|d| d.translation.promotion_budget_bytes = 0, "translation.promotion_budget_bytes");
        refused(&|d| d.translation.promotion_interval_us = Some(0), "translation.promotion_interval_us");
        refused(&|d| d.translation.promotion_warm_threshold = 0, "translation.promotion_warm_threshold");
        refused(
            &|d| (d.translation.promotion_warm_threshold, d.translation.promotion_hot_threshold) = (3, 2),
            "translation.promotion_hot_threshold",
        );
        refused(&|d| d.translation.promotion_region_threshold = 0, "translation.promotion_region_threshold");
        refused(
            &|d| d.translation.multiblock = Multiblock::VariantC,
            "translation.multiblock",
        );
        refused(
            &|d| {
                (d.translation.tier0, d.translation.promotion, d.translation.multiblock) =
                    (true, Promotion::Fexc, Multiblock::VariantC);
            },
            "translation.multiblock",
        );
        refused(
            &|d| {
                (
                    d.translation.tier0,
                    d.translation.promotion,
                    d.translation.promotion_hot_threshold,
                    d.translation.multiblock,
                ) = (true, Promotion::HotPage, 0, Multiblock::VariantC);
            },
            "translation.multiblock",
        );
        refused(
            &|d| {
                (
                    d.translation.tier0,
                    d.translation.promotion,
                    d.translation.promotion_region_threshold,
                    d.translation.multiblock,
                ) = (true, Promotion::HotPage, 0, Multiblock::VariantC);
            },
            "translation.promotion_region_threshold",
        );
        refused(&|d| d.memory.fault_around = FaultAround(3), "memory.fault_around");
        // And what they accepted.
        let mut d = Settings::default();
        (d.pcid.slots, d.pcid.list_max, d.pcid.subpool_pages) = (1, 1, shadow::SUBPOOL_MIN as u64);
        d.store.region_bytes = cache::MIN_REGION_CAP;
        d.store.trampoline_watch = vec!["0x1000".into(), "ffff".into()];
        (d.pool.ring_kib, d.pool.index_slots) = (Some(64), Some(8));
        d.translation.hide_features = vec!["afp".into()];
        (d.translation.tier0, d.translation.promotion) = (true, Promotion::Fexc);
        (d.translation.promotion_threshold, d.translation.promotion_budget_bytes) = (8, 1 << 20);
        d.translation.promotion_force_rip = Some(0x401000);
        d.validate().unwrap();
        d.translation.promotion = Promotion::HotPage;
        d.translation.promotion_interval_us = Some(5_000);
        d.translation.promotion_warm_threshold = 2;
        d.translation.promotion_hot_threshold = 0; // Warm-only mode allowed
        d.translation.promotion_fallback_samples = 0;
        d.validate().unwrap();
        assert_eq!(d.translation.effective_promotion_interval_us(), 5_000);
        d.translation.promotion_interval_us = None;
        assert_eq!(d.translation.effective_promotion_interval_us(), 10_000);
        d.translation.promotion_hot_threshold = 4;
        d.translation.promotion_region_threshold = 15;
        d.translation.multiblock = Multiblock::VariantC;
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
                ("", Promotion::Off, cache::store::PROMOTION_OFF),
                ("off", Promotion::Off, cache::store::PROMOTION_OFF),
                ("slot", Promotion::Slot, cache::store::PROMOTION_SLOT),
                ("identical", Promotion::Identical, cache::store::PROMOTION_IDENTICAL),
                ("fexc", Promotion::Fexc, cache::store::PROMOTION_FEXC),
                ("hot-page", Promotion::HotPage, cache::store::PROMOTION_HOT_PAGE),
            ],
            Promotion::word,
            Promotion::name,
        );
        all(
            &[
                ("", Multiblock::Off, cache::store::MULTIBLOCK_OFF),
                ("off", Multiblock::Off, cache::store::MULTIBLOCK_OFF),
                ("variant-c", Multiblock::VariantC, cache::store::MULTIBLOCK_VARIANT_C),
            ],
            Multiblock::word,
            Multiblock::name,
        );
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

    #[test]
    fn deny_unknown_fields() {
        assert!(serde_json::from_str::<Settings>(r#"{"pcid":{"slot":4}}"#).is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"pcids":{}}"#).is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"translation":{"stop_at":"bogus"}}"#).is_err());
        assert_eq!(serde_json::from_str::<Settings>("{}").unwrap(), Settings::default());
    }
}
