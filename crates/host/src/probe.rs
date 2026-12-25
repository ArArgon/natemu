//! The one startup probe (CPU-features plan section 2.2): reads the vCPU's ID registers (the ones admission reads, plus
//! ID_AA64MMFR2_EL1 for LSE2) and Apple's TSO bit, checks every `Required` host item at once, and records the exactness
//! facts (AFP). It fails with one message listing everything missing (`natemu: host lacks lse2 pmull`), and answers CSV3
//! and SB from the vCPU's registers (never sysctl: the resident runs SB in the vCPU's view). [`startup`] runs when a vCPU's
//! compiler is set up (after the resident's setup wrote ACTLR_EL1), and every vCPU repeats the check (cheap, identical).
//! The startup lines (the guest feature map, then one line per code-generation decision) are printed by the Linux boot path only ([`announce`]), once per
//! process: the program driver's stderr stays as it was. The interrupt-controller API is a deployment fact (its functions
//! are strong imports: macOS 15 or later, stated in the README), not probed.
use crate::admission::{
    Class, FEATURES, ID_REGISTERS, MACHINE, detected, index, supported_features,
};
use crate::vm::{ACTLR_EL1, LiveFeatures, Vcpu, config_id_register, live_features};
use natemu_abi::FPTRAPS_MASK;
use std::sync::OnceLock;

/// `hv_feature_reg_t` of each [`ID_REGISTERS`] entry (ISAR0, ISAR1, PFR0, MMFR0, MMFR1, MMFR2), for the config view.
const CONFIG_REGISTERS: [u32; ID_REGISTERS.len()] = [2, 3, 7, 4, 5, 6];

/// The startup lines' topics, in print order; `tests/lib/io_common.py` `STARTUP_TOPICS` is the same list (a test compares them).
pub(crate) const TOPICS: [&str; 6] = ["cpu", "fp", "acceleration", "meltdown", "code cache", "translation"];

/// The launch options that change generated code or its reuse (see [`Probe::lines`]).
pub(crate) struct Launch {
    pub speculation_barriers: bool,
    /// `--fp accurate` (AFP accurate plan chunk 1).
    pub accurate_fp: bool,
    pub pool: bool,
    /// The disk cache's directory and cap in bytes, when on.
    pub compile_cache: Option<(std::path::PathBuf, u64)>,
    /// `debug.translation.tier0`: EL1 Tier-0 compiler on miss.
    pub tier0: bool,
    /// `debug.translation.promotion`: hot-page Variant C multiblock promotion.
    pub promotion: bool,
    pub promotion_interval_us: u64,
    /// When `--profile` is active, the profiler drives the shared sample bell at this interval.
    pub profile_interval_us: Option<u64>,
    pub promotion_warm_threshold: u64,
    pub promotion_hot_threshold: u64,
    pub promotion_fallback_samples: u64,
    pub promotion_region_threshold: u64,
}

/// What the host's vCPU shows: the ID registers and whether Apple's TSO bit (ACTLR_EL1 bit 1) reads back set, and the
/// features `debug.translation.hide_features` clears (FEATURES bits; test only: the fallback gate, plan section 2.2a). The exactness
/// facts and the supported set both follow the effective set, so an M4 told `afp` off is a host without AFP in the fp line
/// too (AFP fallback plan section 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Probe {
    pub id: [u64; ID_REGISTERS.len()],
    pub tso: bool,
    pub forced_off: u64,
    pub live: LiveFeatures,
}
impl Probe {
    /// Reads a created vCPU, after the resident's setup wrote ACTLR_EL1 (`vm.rs enter_resident_with_asid`); `hidden` are the
    /// features `debug.translation.hide_features` names ([`crate::debug::Translation::hidden`]).
    pub(crate) fn read(cpu: &Vcpu, hidden: u64) -> Result<Self, String> {
        let mut id = [0; ID_REGISTERS.len()];
        for (value, (name, reg)) in id.iter_mut().zip(ID_REGISTERS) {
            *value = cpu.sys(reg).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(Self {
            id,
            tso: cpu.sys(ACTLR_EL1)? & 2 != 0,
            forced_off: hidden,
            live: live_features(),
        })
    }
    /// Every `Required` item the host lacks (fexc features by fexc's name, then the machine's rows).
    pub(crate) fn missing(&self) -> Vec<&'static str> {
        self.lacking(Class::Required)
    }
    /// Every `Exactness` feature the host lacks (AFP).
    pub(crate) fn inexact(&self) -> Vec<&'static str> {
        self.lacking(Class::Exactness)
    }
    fn has_afp(&self) -> bool {
        let afp = index("afp");
        (self.forced_off >> afp & 1 == 0) && detected(&FEATURES[afp].detect, &self.id, self.tso)
    }
    fn feature_present(&self, i: usize) -> bool {
        if self.forced_off >> i & 1 != 0 {
            return false;
        }
        if detected(&FEATURES[i].detect, &self.id, self.tso) {
            return true;
        }
        // Live-probed silicon features that HVF masks in architectural ID registers.
        if i == index("ecv") {
            return self.live.ecv;
        }
        if i == index("rpres") {
            // 12-bit RPRES requires FPCR.AH=1 (FEAT_AFP); never expose it when AFP is absent or hidden.
            return self.live.rpres && self.has_afp();
        }
        false
    }
    fn lacking(&self, class: Class) -> Vec<&'static str> {
        let features = (FEATURES.iter().enumerate()).map(|(i, f)| (f.name, f.class, self.feature_present(i)));
        let machine = MACHINE
            .iter()
            .map(|&(n, ref d, c)| (n, c, detected(d, &self.id, self.tso)));
        (features.chain(machine))
            .filter(|&(_, c, present)| c == class && !present)
            .map(|(n, ..)| n)
            .collect()
    }
    /// The refusal, listing everything missing at once (`host lacks lse2 pmull128`; the CLI adds its `natemu: ` prefix);
    /// `None` when the host has all.
    pub(crate) fn refusal(&self) -> Option<String> {
        let missing = self.missing();
        (!missing.is_empty()).then(|| format!("host lacks {}", missing.join(" ")))
    }
    /// The startup lines, `natemu: <topic>: <value>`, one decision each (a verbose option may later gate all but the
    /// first): the guest feature map, the floating-point mode, the Speed-class host features (`+` used, `-` FEX's fallback),
    /// the Meltdown mitigation, then the code reuse (pool and disk cache). The guest CPU is the same on
    /// every supported host (every built feature is core); the other lines vary with the host and options. Tools recognise
    /// a startup line by its topic, one of [`TOPICS`] (not by shape: errors and warnings also read `natemu: disk lock: ...`).
    pub(crate) fn lines(&self, launch: &Launch) -> Vec<String> {
        let mut cpu = String::from("x86-64-v3");
        for name in natemu_abi::cpu_gates::ADVERTISED_BEYOND_V3 {
            cpu.push_str(" +");
            cpu.push_str(name);
        }
        // Accurate mode names itself and nothing else: on a host without AFP it makes the code exact (no degraded note), and on
        // one with AFP it changes no code (the plan's section 1: the line reports the chosen mode). Fast mode adds the note.
        let mut fp = String::from(if launch.accurate_fp { "accurate mode" } else { "fast mode" });
        let inexact = self.inexact_arm();
        if !inexact.is_empty() && !launch.accurate_fp {
            fp.push_str(&format!(", degraded (host lacks {})", inexact.join(" ")));
        }
        let missing = self.lacking(Class::Speed);
        let accel: Vec<_> = (FEATURES.iter().filter(|f| f.class == Class::Speed))
            .map(|f| format!("{}{}", if missing.contains(&f.name) { '-' } else { '+' }, f.arm))
            .collect();
        let onoff = |b: bool| if b { "on" } else { "off" };
        let disk = match &launch.compile_cache {
            Some((dir, cap)) => {
                let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                let shown = match home.and_then(|h| dir.strip_prefix(h).ok().map(|r| r.to_owned())) {
                    Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
                    Some(rest) => format!("~/{}", rest.display()),
                    None => dir.display().to_string(),
                };
                format!("{} MiB at {shown}", cap >> 20)
            }
            None => "off".into(),
        };
        let translation = match (launch.tier0, launch.promotion) {
            (false, false) => "fexc".into(),
            (true, false) => "tier0 (no promotion)".into(),
            (tier0, true) => {
                let interval = match launch.profile_interval_us {
                    Some(us) => format!("{us} us [profile]"),
                    None => format!("{} us", launch.promotion_interval_us),
                };
                if tier0 {
                    format!(
                        "tier0 (promotion, interval {}, warm {}, hot {}, region {}, fallback {})",
                        interval,
                        launch.promotion_warm_threshold,
                        launch.promotion_hot_threshold,
                        launch.promotion_region_threshold,
                        launch.promotion_fallback_samples,
                    )
                } else {
                    format!(
                        "fexc (promotion, interval {}, region {}, fallback {})",
                        interval,
                        launch.promotion_region_threshold,
                        launch.promotion_fallback_samples,
                    )
                }
            }
        };
        let values = [
            cpu,
            fp,
            accel.join(" "),
            (if launch.speculation_barriers { "speculation barriers" } else { "none" }).into(),
            format!("pool {}, disk {disk}", onoff(launch.pool)),
            translation,
        ];
        TOPICS.iter().zip(values).map(|(topic, value)| format!("natemu: {topic}: {value}")).collect()
    }
    /// [`Probe::inexact`] by Arm's names.
    fn inexact_arm(&self) -> Vec<&'static str> {
        let names = self.inexact();
        (FEATURES.iter()).filter(|f| names.contains(&f.name)).map(|f| f.arm).collect()
    }
    /// The fexc feature bits fexc is told: those this vCPU can execute (ID registers + live HVF probes), less `debug.translation.hide_features`.
    pub(crate) fn supported(&self) -> u64 {
        let mut bits = supported_features(&self.id);
        if self.live.ecv {
            bits |= 1 << index("ecv");
        }
        if self.live.rpres {
            bits |= 1 << index("rpres");
        }
        bits &= !self.forced_off;
        if bits & (1 << index("afp")) == 0 {
            bits &= !(1 << index("rpres"));
        }
        bits
    }
}

/// The refusal for the resident's FPCR readback `fpcr` (`Shared::fpcr_traps`, read after the vCPU ran): `host lacks fptraps`
/// unless every [`FPTRAPS_MASK`] bit read back set.
pub(crate) fn fptraps_refusal(fpcr: u64) -> Option<String> {
    (fpcr & FPTRAPS_MASK != FPTRAPS_MASK).then(|| "host lacks fptraps".into())
}

/// The startup probe for a created vCPU: refuses with one message, prints the startup line once per process, and
/// returns the probe. Called at the end of `execution::enter` (after the resident's setup wrote ACTLR_EL1), which is in
/// the owners' setup error path: one setup error reaches the caller, and the CLI prints it once as `natemu: host lacks ...`.
pub(crate) fn startup(cpu: &Vcpu, hidden: u64) -> Result<Probe, String> {
    startup_with(Probe::read(cpu, hidden)?)
}
/// [`startup`] on a probe already read: the bare refusal string.
fn startup_with(probe: Probe) -> Result<Probe, String> {
    match probe.refusal() {
        Some(refusal) => Err(refusal),
        None => Ok(probe),
    }
}
/// Prints the startup lines to stderr, once per process (each carries its own `natemu: ` prefix). Called by the Linux boot
/// path after a vCPU's setup passed [`startup`]; the program driver never calls it.
pub(crate) fn announce(cpu: &Vcpu, launch: &Launch, hidden: u64) {
    static PRINTED: OnceLock<()> = OnceLock::new();
    PRINTED.get_or_init(|| {
        if let Ok(probe) = Probe::read(cpu, hidden) {
            for line in probe.lines(launch) {
                eprintln!("{line}");
            }
        }
    });
}

/// The hypervisor's configuration view of the ID registers (no VM or vCPU needed; they agree on every register natemu
/// reads), for the answers needed before any vCPU exists: CSV3 and SB. Cached, the error too: a hypervisor failure is
/// reported as such, never as an absent feature.
fn config_view() -> Result<&'static [u64; ID_REGISTERS.len()], String> {
    static VIEW: OnceLock<Result<[u64; ID_REGISTERS.len()], String>> = OnceLock::new();
    VIEW.get_or_init(|| {
        let mut id = [0; ID_REGISTERS.len()];
        for ((value, reg), (name, _)) in id.iter_mut().zip(CONFIG_REGISTERS).zip(ID_REGISTERS) {
            *value = config_id_register(reg).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(id)
    })
    .as_ref()
    .map_err(Clone::clone)
}
fn machine(name: &str) -> Result<bool, String> {
    let row = MACHINE.iter().find(|r| r.0 == name).expect("machine row");
    Ok(detected(&row.1, config_view()?, true))
}
/// FEAT_CSV3 (ID_AA64PFR0_EL1[63:60]): the host's loads do not pass faulting data on (the only condition for RDCL_NO
/// besides `--speculation-barriers`). An error when the hypervisor cannot be read.
pub(crate) fn csv3() -> Result<bool, String> {
    machine("csv3")
}
/// Whether the vCPU exposes 16-bit Stage-1 ASIDs (`ID_AA64MMFR0_EL1.ASIDBits[7:4] == 0b0010`).
pub(crate) fn asid16(cpu: &Vcpu) -> Result<bool, String> {
    let (name, reg) = ID_REGISTERS[3];
    debug_assert_eq!(name, "ID_AA64MMFR0_EL1");
    let mmfr0 = cpu.sys(reg).map_err(|e| format!("{name}: {e}"))?;
    Ok(((mmfr0 >> 4) & 0xf) == 2)
}
/// Whether the speculation barriers are on by default (owner, December 2): this host has both FEAT_SB (the barriers' leaf
/// instruction) and FEAT_CSV3 (so the barriers make RDCL_NO true and Linux skips PTI). A host lacking either, or whose
/// ID registers cannot be read, runs without them and without an error.
pub(crate) fn barriers_by_default() -> bool {
    matches!((sb(), csv3()), (Ok(true), Ok(true)))
}
/// FEAT_SB (ID_AA64ISAR1_EL1[39:36]): the page-walk barriers' leaf instruction.
pub(crate) fn sb() -> Result<bool, String> {
    machine("sb")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::index;

    /// ID registers of a host with everything required (bits set only for what natemu reads).
    const FULL: [u64; ID_REGISTERS.len()] = [
        2 << 20 | 2 << 52 | 1 << 16 | 2 << 4 | 1 << 8 | 1 << 12 | 1 << 44, // LSE, FlagM2, CRC32, PMULL, SHA1/2, DotProd
        1 << 16 | 1 << 32 | 1 << 36 | 1 << 20,                              // FCMA, FRINTTS, SB, LRCPC
        1 << 60,                                                            // CSV3
        0,
        1 << 44,      // AFP
        1 << 32,      // LSE2
    ];
    const LAUNCH: Launch = Launch {
        speculation_barriers: false,
        accurate_fp: false,
        pool: true,
        compile_cache: None,
        tier0: false,
        promotion: false,
        promotion_interval_us: natemu_abi::execution::cache::store::PROMOTION_INTERVAL_US_DEFAULT,
        profile_interval_us: None,
        promotion_warm_threshold: natemu_abi::execution::cache::store::PROMOTION_WARM_THRESHOLD_DEFAULT,
        promotion_hot_threshold: natemu_abi::execution::cache::store::PROMOTION_HOT_THRESHOLD_DEFAULT,
        promotion_fallback_samples: natemu_abi::execution::cache::store::PROMOTION_FALLBACK_SAMPLES_DEFAULT,
        promotion_region_threshold: natemu_abi::execution::cache::store::PROMOTION_REGION_THRESHOLD_DEFAULT,
    };
    fn probe(f: impl FnOnce(&mut Probe)) -> Probe {
        let mut p = Probe { id: FULL, tso: true, forced_off: 0, live: LiveFeatures::default() };
        f(&mut p);
        p
    }

    /// The topics are the tools' list, and every line printed is one of them.
    #[test]
    fn topics_match_the_tools_list() {
        let tools = include_str!("../../../tests/lib/io_common.py");
        let list = TOPICS.map(|t| format!("'{t}'")).join(", ");
        assert!(tools.contains(&format!("STARTUP_TOPICS = ({list})")), "tests/lib/io_common.py STARTUP_TOPICS differs from {list}");
        let lines = probe(|_| {}).lines(&LAUNCH);
        for (line, topic) in lines.iter().zip(TOPICS) {
            assert!(line.starts_with(&format!("natemu: {topic}: ")), "{line}");
        }
        assert_eq!(lines.len(), TOPICS.len());
    }

    /// Every Speed and Exactness row has the Arm name the startup lines print.
    #[test]
    fn speed_and_exactness_rows_have_arm_names() {
        for f in FEATURES.iter().filter(|f| matches!(f.class, Class::Speed | Class::Exactness)) {
            assert!(f.arm.starts_with("FEAT_"), "{}", f.name);
        }
    }

    #[test]
    fn a_full_host_passes() {
        let p = probe(|_| {});
        assert_eq!(p.refusal(), None);
        let lines = p.lines(&LAUNCH);
        assert_eq!(
            lines[0],
            "natemu: cpu: x86-64-v3 +adx +aes +avx_vnni +cldemote +clflushopt +clwb +fsgsbase +invpcid +pcid +pclmulqdq +prefetchw +rdpid +rdrand +rdseed +rdtscp +sha +smep +umip +vaes +vpclmulqdq +xsavec +xsaveopt"
        );
        assert_eq!(lines[1], "natemu: fp: fast mode");
        assert_eq!(
            lines[2],
            "natemu: acceleration: -FEAT_RPRES +FEAT_FlagM2 -FEAT_CSSC +FEAT_FRINTTS -FEAT_MOPS -FEAT_I8MM +FEAT_DotProd -FEAT_ECV"
        );
        assert_eq!(lines[3], "natemu: meltdown: none");
        assert_eq!(lines[4], "natemu: code cache: pool on, disk off");
        assert_eq!(lines[5], "natemu: translation: fexc");
        let on = Launch {
            speculation_barriers: true,
            accurate_fp: false,
            pool: false,
            compile_cache: Some(("/c".into(), 64 << 20)),
            tier0: true,
            promotion: false,
            promotion_interval_us: 10_000,
            profile_interval_us: None,
            promotion_warm_threshold: 2,
            promotion_hot_threshold: 3,
            promotion_fallback_samples: 2,
            promotion_region_threshold: 20,
        };
        let lines = p.lines(&on);
        assert_eq!(lines[3], "natemu: meltdown: speculation barriers");
        assert_eq!(lines[4], "natemu: code cache: pool off, disk 64 MiB at /c");
        assert_eq!(lines[5], "natemu: translation: tier0 (no promotion)");
        let promo = Launch {
            promotion: true,
            ..on
        };
        assert_eq!(
            p.lines(&promo)[5],
            "natemu: translation: tier0 (promotion, interval 10000 us, warm 2, hot 3, region 20, fallback 2)"
        );
        let promo_profile = Launch {
            profile_interval_us: Some(250),
            ..promo
        };
        assert_eq!(
            p.lines(&promo_profile)[5],
            "natemu: translation: tier0 (promotion, interval 250 us [profile], warm 2, hot 3, region 20, fallback 2)"
        );
        let fexc_promo = Launch {
            tier0: false,
            profile_interval_us: None,
            ..promo_profile
        };
        assert_eq!(
            p.lines(&fexc_promo)[5],
            "natemu: translation: fexc (promotion, interval 10000 us, region 20, fallback 2)"
        );
        assert_ne!(p.supported() & 1 << index("flagm"), 0);
    }

    #[test]
    fn one_refusal_lists_everything_missing() {
        // FlagM, LSE and LSE2 missing; the order is FEATURES' then the machine rows'.
        let p = probe(|p| {
            p.id[0] &= !(15 << 52) & !(15 << 20);
            p.id[5] = 0;
        });
        assert_eq!(
            p.refusal().as_deref(),
            Some("host lacks atomics_lse flagm lse2")
        );
        // Each alone, and the TSO bit and PMULL (AES field 1: AES yes, PMULL no).
        assert_eq!(probe(|p| p.id[5] = 0).missing(), ["lse2"]);
        assert_eq!(probe(|p| p.tso = false).missing(), ["apple_tso"]);
        // The resident's FPCR readback: a RES0 bit (0x20) or no bit reads 0 and is refused; all six pass.
        assert_eq!(fptraps_refusal(0x9f00).as_deref(), None);
        assert_eq!(fptraps_refusal(0x9f20).as_deref(), None);
        assert_eq!(fptraps_refusal(0).as_deref(), Some("host lacks fptraps"));
        assert_eq!(fptraps_refusal(0x9e00).as_deref(), Some("host lacks fptraps"));
        assert_eq!(
            probe(|p| p.id[0] = FULL[0] & !(15 << 4) | 1 << 4).missing(),
            ["pmull128"]
        );
        assert_eq!(
            probe(|p| p.id[0] = 0).refusal().as_deref(),
            Some("host lacks atomics_lse flagm crc32 aes sha pmull128")
        );
    }

    #[test]
    fn the_startup_refusal_is_the_bare_string() {
        // One line `natemu: host lacks ...` reaches the user: the CLI (and the driver's main) add the prefix once.
        let bad = probe(|p| p.id[5] = 0);
        assert_eq!(startup_with(bad).unwrap_err(), "host lacks lse2");
        assert!(startup_with(probe(|_| {})).is_ok());
    }

    #[test]
    fn fp_and_advsimd_are_probed() {
        // PFR0.FP [19:16] and AdvSIMD [23:20] read 0xF when absent (0 and 1 are implemented).
        assert_eq!(probe(|p| p.id[2] |= 0xf << 16).missing(), ["fp"]);
        assert_eq!(probe(|p| p.id[2] |= 0xf << 20).missing(), ["advsimd"]);
        assert_eq!(probe(|p| p.id[2] |= 1 << 16 | 1 << 20).missing(), Vec::<&str>::new());
        assert_eq!(
            probe(|p| p.id[2] |= 0xff << 16).refusal().as_deref(),
            Some("host lacks fp advsimd")
        );
    }

    #[test]
    fn a_host_without_afp_runs_with_a_note() {
        let p = probe(|p| p.id[4] = 0);
        assert_eq!(p.refusal(), None);
        let lines = p.lines(&LAUNCH);
        assert!(lines.iter().all(|l| l.starts_with("natemu: ") && !l.contains('\n')));
        assert!(lines.iter().all(|l| l["natemu: ".len()..].split_once(": ").is_some_and(|(t, _)| !t.contains(['(', '\n']))));
        assert!(lines[0].ends_with(" +xsaveopt"), "{}", lines[0]);
        assert_eq!(
            lines[1],
            "natemu: fp: fast mode, degraded (host lacks FEAT_AFP)"
        );
        assert_eq!(p.supported() & 1 << index("afp"), 0);
    }

    /// AFP accurate plan chunk 1: accurate mode prints `accurate mode`, with no degraded note, on a host with AFP (where it changes no
    /// code) and on one without (where it makes the code exact); every other line is the same as in fast mode.
    #[test]
    fn accurate_mode_names_itself_on_every_host() {
        let accurate = Launch { accurate_fp: true, ..LAUNCH };
        for p in [probe(|_| {}), probe(|p| p.forced_off = 1 << index("afp")), probe(|p| p.id[4] = 0)] {
            let (fast, acc) = (p.lines(&LAUNCH), p.lines(&accurate));
            assert_eq!(acc[1], "natemu: fp: accurate mode");
            assert_eq!([&acc[..1], &acc[2..]].concat(), [&fast[..1], &fast[2..]].concat());
        }
        assert_eq!(probe(|_| {}).lines(&LAUNCH)[1], "natemu: fp: fast mode");
        assert_eq!(probe(|p| p.forced_off = 1 << index("afp")).lines(&LAUNCH)[1], "natemu: fp: fast mode, degraded (host lacks FEAT_AFP)");
    }

    /// The startup line and the supported set follow the effective set: `debug.translation.hide_features = ["afp"]` on a host with AFP
    /// prints the degraded fp line and clears the bit fexc is told; forcing a Speed feature off changes neither the line nor a Required item.
    #[test]
    fn a_forced_off_afp_is_a_host_without_afp() {
        let forced = probe(|p| p.forced_off = 1 << index("afp"));
        assert_eq!(forced.refusal(), None);
        assert!(forced.lines(&LAUNCH)[1].contains("degraded (host lacks FEAT_AFP)"));
        assert_eq!(forced.supported() & 1 << index("afp"), 0);
        assert_eq!(forced.supported(), probe(|p| p.id[4] = 0).supported());
        let speed = probe(|p| p.forced_off = 1 << index("flagm2"));
        assert_eq!(speed.lines(&LAUNCH)[..2], probe(|_| {}).lines(&LAUNCH)[..2]);
        assert!(speed.lines(&LAUNCH)[2].contains("-FEAT_FlagM2"));
        assert_eq!(speed.supported() & 1 << index("flagm2"), 0);
    }

    #[test]
    fn live_ecv_and_rpres_respect_afp_and_hide_features() {
        let live = probe(|p| p.live = LiveFeatures { ecv: true, rpres: true });
        assert_ne!(live.supported() & (1 << index("ecv")), 0);
        assert_ne!(live.supported() & (1 << index("rpres")), 0);
        assert!(live.lines(&LAUNCH)[2].contains("+FEAT_ECV"));
        assert!(live.lines(&LAUNCH)[2].contains("+FEAT_RPRES"));
        // Hiding AFP must also disable RPRES (12-bit precision requires FPCR.AH=1), while keeping ECV.
        let no_afp = probe(|p| {
            p.live = LiveFeatures { ecv: true, rpres: true };
            p.forced_off = 1 << index("afp");
        });
        assert_ne!(no_afp.supported() & (1 << index("ecv")), 0);
        assert_eq!(no_afp.supported() & (1 << index("rpres")), 0);
        assert!(no_afp.lines(&LAUNCH)[2].contains("-FEAT_RPRES"));
        assert!(no_afp.lines(&LAUNCH)[2].contains("+FEAT_ECV"));
        // Hiding ECV or RPRES individually disables only that feature.
        let hide_both = probe(|p| {
            p.live = LiveFeatures { ecv: true, rpres: true };
            p.forced_off = (1 << index("ecv")) | (1 << index("rpres"));
        });
        assert_eq!(hide_both.supported() & (1 << index("ecv")), 0);
        assert_eq!(hide_both.supported() & (1 << index("rpres")), 0);
        assert!(hide_both.lines(&LAUNCH)[2].contains("-FEAT_ECV"));
        assert!(hide_both.lines(&LAUNCH)[2].contains("-FEAT_RPRES"));
    }

    /// The startup probe reads the vCPU's registers; so does [`config_view`], and CSV3 and SB answered from it equal sysctl's
    /// (plan chunk 2 gate). Needs the real host and no entitlement: `cargo test -p natemu probe -- --ignored`.
    #[test]
    #[ignore = "real host: compares the hypervisor's registers with sysctl"]
    fn csv3_and_sb_from_registers_equal_sysctl() {
        let sysctl = |n: &str| crate::execution::host_feature(n);
        assert_eq!(csv3(), Ok(sysctl("FEAT_CSV3")));
        assert_eq!(sb(), Ok(sysctl("FEAT_SB")));
    }
}
