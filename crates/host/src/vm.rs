//! Hypervisor.framework VM lifecycle and vCPU state.
//!
//! The VM is process-global: `Machine` creates it with its in-kernel GIC (macOS 15+), maps guest RAM and destroys it.
//! A `Vcpu` belongs to the thread that created it; register access, runs and its
//! destruction happen on that thread. Destroy every vCPU before the VM, and keep
//! the mapped `Memory` alive until the VM is gone.
use super::*;

#[repr(C)]
struct HvException {
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}
#[repr(C)]
struct HvExit {
    reason: u32,
    exception: HvException,
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *const c_void) -> i32;
    fn hv_vm_config_create() -> *mut c_void;
    fn hv_vm_config_get_default_ipa_size(bits: *mut u32) -> i32;
    fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> i32;
    fn hv_vm_config_set_ipa_size(config: *mut c_void, bits: u32) -> i32;
    fn os_release(object: *mut c_void);
    fn hv_gic_config_create() -> *mut c_void;
    fn hv_gic_config_set_distributor_base(config: *mut c_void, ipa: u64) -> i32;
    fn hv_gic_config_set_redistributor_base(config: *mut c_void, ipa: u64) -> i32;
    fn hv_gic_create(config: *mut c_void) -> i32;
    fn hv_gic_get_spi_interrupt_range(base: *mut u32, count: *mut u32) -> i32;
    fn hv_gic_set_spi(intid: u32, level: bool) -> i32;
    fn hv_gic_get_distributor_reg(reg: u16, value: *mut u64) -> i32;
    fn hv_gic_set_distributor_reg(reg: u16, value: u64) -> i32;
    fn hv_gic_set_redistributor_reg(vcpu: u64, reg: u32, value: u64) -> i32;
    fn hv_vm_destroy() -> i32;
    fn hv_vm_map(address: *const c_void, ipa: u64, size: usize, flags: u64) -> i32;
    fn hv_vm_unmap(ipa: u64, size: usize) -> i32;
    fn sys_icache_invalidate(start: *const c_void, length: usize);
    fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const HvExit, config: *const c_void) -> i32;
    fn hv_vcpu_destroy(vcpu: u64) -> i32;
    fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> i32;
    fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> i32;
    fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> i32;
    fn hv_vcpu_run(vcpu: u64) -> i32;
    fn hv_vcpu_set_trap_debug_exceptions(vcpu: u64, value: bool) -> i32;
    fn hv_vcpu_set_trap_debug_reg_accesses(vcpu: u64, value: bool) -> i32;
    fn hv_vcpu_config_create() -> *mut c_void;
    fn hv_vcpu_config_get_feature_reg(config: *mut c_void, reg: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_vtimer_offset(vcpu: u64, offset: u64) -> i32;
    fn hv_vcpus_exit(vcpus: *mut u64, count: u32) -> i32;
    fn hv_vm_get_max_vcpu_count(count: *mut u32) -> i32;
}

const HV_DENIED: u32 = 0xfae9_4007;

pub fn hv(code: i32, operation: &str) -> Result<()> {
    if code == 0 {
        Ok(())
    } else if code as u32 == HV_DENIED {
        Err(format!(
            "{operation}: {:#x} (HV_DENIED: missing com.apple.security.hypervisor entitlement; \
             rebuild with tools/natemu-setup build or sign with: \
             codesign --force --sign - --entitlements crates/host/entitlements.plist <binary>)",
            code as u32
        ))
    } else {
        Err(format!("{operation}: {:#x}", code as u32))
    }
}

/// The hypervisor's vCPU configuration's value of ID register `feature_reg` (`hv_feature_reg_t`): the view a vCPU gets,
/// readable with no VM or vCPU (they agree on every register natemu reads; plan appendix).
pub(crate) fn config_id_register(feature_reg: u32) -> Result<u64> {
    let mut value = 0;
    unsafe {
        let config = hv_vcpu_config_create();
        if config.is_null() {
            return Err("hv_vcpu_config_create failed".into());
        }
        let code = hv_vcpu_config_get_feature_reg(config, feature_reg, &mut value);
        os_release(config);
        hv(code, "hv_vcpu_config_get_feature_reg")?;
    }
    Ok(value)
}

/// Fails unless the host can run `n` vCPUs in one VM.
pub fn require_vcpus(n: usize) -> Result<()> {
    let mut limit = 0;
    unsafe { hv(hv_vm_get_max_vcpu_count(&mut limit), "read host vCPU limit")? };
    if n > limit as usize {
        return Err(format!("{n} vCPUs exceed the host limit of {limit}"));
    }
    Ok(())
}

/// Serializes HVF's GIC calls with vCPU creation and destruction (from any thread): `hv_gic_set_spi` and
/// `hv_vcpu_create` can deadlock each other when they run at once (seen at 4 vCPUs), and a ring must not race a destroy.
// ponytail: one process lock around every GIC call and vCPU create/destroy; per-vCPU locks if kick rates make it contend.
static GIC: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn gic() -> std::sync::MutexGuard<'static, ()> {
    GIC.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forces the listed vCPUs (owned by other threads) out of `hv_vcpu_run`.
pub(crate) fn exit_vcpus(ids: &mut [u64]) -> i32 {
    unsafe { hv_vcpus_exit(ids.as_mut_ptr(), ids.len() as u32) }
}

/// Hardware features probed directly by executing inside a tiny throwaway HVF VM before the main VM is created, because
/// HVF masks their architectural ID-register fields (`ID_AA64MMFR0_EL1.ECV`, `ID_AA64ISAR2_EL1.RPRES`) to zero even when
/// silicon executes them natively at EL1 and EL0 without trapping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveFeatures {
    /// `mrs xT, cntvctss_el0` executes natively at both EL1 and EL0 (with `CNTKCTL_EL1.EL0VCTEN=1`) and tracks `cntvct_el0`.
    pub ecv: bool,
    /// With `FEAT_AFP` (`FPCR.AH=1`), `frecpe`/`frsqrte` deliver 12-bit precision matching x86 `RCP*`/`RSQRT*`.
    pub rpres: bool,
}

static LIVE_FEATURES: std::sync::OnceLock<LiveFeatures> = std::sync::OnceLock::new();

/// Returns the cached live-probe result (`LiveFeatures::default()` if no VM has been created in this process yet).
pub(crate) fn live_features() -> LiveFeatures {
    LIVE_FEATURES.get().copied().unwrap_or_default()
}

/// Runs the one-shot live HVF probe before the process's first `hv_vm_create`. Safe on any Mac: catches `UNDEF` traps
/// via a minimal EL1/EL0 vector table and falls back to `false` on any HVF error.
fn probe_live_features() -> LiveFeatures {
    *LIVE_FEATURES.get_or_init(run_live_probe)
}

fn run_live_probe() -> LiveFeatures {
    const PROBE_IPA: u64 = 0x10000;
    const PROBE_SIZE: usize = 16384;
    const VBAR_EL1: u16 = 0xc600;
    const ID_AA64MMFR1_EL1: u16 = 0xc039;

    // EL1 sync handler: mark trap in x20 and skip the faulting word.
    const EL1_SYNC_VEC: [u32; 5] = [
        0xd2800034, // mov x20, #1
        0xd5384033, // mrs x19, ELR_EL1
        0x91001273, // add x19, x19, #4
        0xd5184033, // msr ELR_EL1, x19
        0xd69f03e0, // eret
    ];
    // EL0 sync handler: SVC #0 exits cleanly via HVC #1; any other fault marks x20=1 and skips the word.
    const EL0_SYNC_VEC: [u32; 10] = [
        0xd5385213, // mrs x19, ESR_EL1
        0xd35afe73, // lsr x19, x19, #26
        0xf100567f, // cmp x19, #0x15 (EC_SVC64)
        0x54000041, // b.ne #8
        0xd4000022, // hvc #1
        0xd2800034, // mov x20, #1
        0xd5384033, // mrs x19, ELR_EL1
        0x91001273, // add x19, x19, #4
        0xd5184033, // msr ELR_EL1, x19
        0xd69f03e0, // eret
    ];
    // EL1 entry at PROBE_IPA + 0x800: probe RPRES (when x9 != 0, i.e. AFP present), then probe CNTVCTSS at EL1 and drop to EL0.
    const EL1_PROBE: [u32; 30] = [
        0xd2800014, // mov x20, #0
        0xd2800015, // mov x21, #0
        0xb4000209, // cbz x9, #64 (skip to isb)
        0xd280004a, // mov x10, #2 (FPCR.AH=1)
        0xd51b440a, // msr FPCR, x10
        0xd5033fdf, // isb
        0x52a7f807, // movz w7, #0x3fc0, lsl #16 (1.5f)
        0x1e2700e0, // fmov s0, w7
        0x5ea1d800, // frecpe s0, s0
        0x1e260007, // fmov w7, s0
        0x52a80008, // movz w8, #0x4000, lsl #16 (2.0f)
        0x1e270101, // fmov s1, w8
        0x7ea1d821, // frsqrte s1, s1
        0x1e260028, // fmov w8, s1
        0xd51b441f, // msr FPCR, xzr
        0xd5033fdf, // isb
        0xaa1403f5, // mov x21, x20 (save RPRES trap flag)
        0xd2800014, // mov x20, #0  (clear for ECV)
        0xd5033fdf, // isb
        0xd53be041, // mrs x1, CNTVCT_EL0
        0xd53be0c2, // mrs x2, CNTVCTSS_EL0
        0xd53be0c3, // mrs x3, CNTVCTSS_EL0
        0xd5033fdf, // isb
        0xd53be044, // mrs x4, CNTVCT_EL0
        0xd280780a, // movz x10, #0x3c0 (EL0t, DAIF masked)
        0xd518400a, // msr SPSR_EL1, x10
        0xd281200a, // movz x10, #0x0900
        0xf2a0002a, // movk x10, #1, lsl #16 (0x10900)
        0xd518402a, // msr ELR_EL1, x10
        0xd69f03e0, // eret
    ];
    // EL0 probe at PROBE_IPA + 0x900: verify CNTVCTSS_EL0 executes at EL0 without trapping, then SVC #0 back to EL1 -> HVC #1.
    const EL0_PROBE: [u32; 4] = [
        0xd53be0c5, // mrs x5, CNTVCTSS_EL0
        0xd5033fdf, // isb
        0xd53be046, // mrs x6, CNTVCT_EL0
        0xd4000001, // svc #0
    ];

    let layout = std::alloc::Layout::from_size_align(PROBE_SIZE, PROBE_SIZE).unwrap();
    let page = unsafe { std::alloc::alloc_zeroed(layout) };
    if page.is_null() {
        return LiveFeatures::default();
    }
    let write_words = |off: usize, words: &[u32]| unsafe {
        let dst = page.add(off).cast::<u32>();
        for (i, &w) in words.iter().enumerate() {
            dst.add(i).write(w);
        }
    };
    write_words(0x000, &EL1_SYNC_VEC);
    write_words(0x200, &EL1_SYNC_VEC);
    write_words(0x400, &EL0_SYNC_VEC);
    write_words(0x800, &EL1_PROBE);
    write_words(0x900, &EL0_PROBE);
    unsafe { sys_icache_invalidate(page.cast(), PROBE_SIZE) };

    let mut result = LiveFeatures::default();
    unsafe {
        if hv_vm_create(ptr::null()) == 0 {
            if hv_vm_map(page.cast(), PROBE_IPA, PROBE_SIZE, MAPPED) == 0 {
                let mut vcpu = 0u64;
                let mut exit: *const HvExit = ptr::null();
                if hv_vcpu_create(&mut vcpu, &mut exit, ptr::null()) == 0 {
                    let mut mmfr1 = 0u64;
                    let afp = hv_vcpu_get_sys_reg(vcpu, ID_AA64MMFR1_EL1, &mut mmfr1) == 0
                        && ((mmfr1 >> 44) & 0xf) >= 1;
                    let ok = hv_vcpu_set_reg(vcpu, PC, PROBE_IPA + 0x800) == 0
                        && hv_vcpu_set_reg(vcpu, CPSR, 0x3c5) == 0
                        && hv_vcpu_set_reg(vcpu, 9, u64::from(afp)) == 0
                        && hv_vcpu_set_sys_reg(vcpu, SCTLR_EL1, 0x30d00800) == 0
                        && hv_vcpu_set_sys_reg(vcpu, CPACR_EL1, 3 << 20) == 0
                        && hv_vcpu_set_sys_reg(vcpu, CNTKCTL_EL1, 1 << 1) == 0
                        && hv_vcpu_set_sys_reg(vcpu, VBAR_EL1, PROBE_IPA) == 0
                        && hv_vcpu_run(vcpu) == 0;
                    if ok {
                        let ex = &*exit;
                        if ex.reason == 1 && (ex.exception.syndrome >> 26) == 0x16 && (ex.exception.syndrome & 0xffff) == 1 {
                            let get = |r: u32| -> u64 {
                                let mut v = 0u64;
                                let _ = hv_vcpu_get_reg(vcpu, r, &mut v);
                                v
                            };
                            let (x1, x2, x3, x4, x5, x6) = (get(1), get(2), get(3), get(4), get(5), get(6));
                            let (w7, w8) = (get(7) as u32, get(8) as u32);
                            let (ecv_trapped, rpres_trapped) = (get(20), get(21));
                            result.ecv = ecv_trapped == 0
                                && x2 >= x1
                                && x3 >= x2
                                && x4 >= x3
                                && x5 >= x1
                                && x6 >= x5
                                && x4.wrapping_sub(x1) < 24_000_000
                                && x6.wrapping_sub(x1) < 24_000_000
                                && (x2 != 0 || x4 != 0);
                            result.rpres = afp && rpres_trapped == 0 && w7 == 0x3f2a_a000 && w8 == 0x3f34_f800;
                        }
                    }
                    let _ = hv_vcpu_destroy(vcpu);
                }
                let _ = hv_vm_unmap(PROBE_IPA, PROBE_SIZE);
            }
            let _ = hv_vm_destroy();
        }
        std::alloc::dealloc(page, layout);
    }
    result
}

/// Guest memory rights: read/write/execute.
const MAPPED: u64 = 7;
/// Read only (HV_MEMORY_READ), write (HV_MEMORY_WRITE), and the all-ones page's size (the host's page size).
const READ: u64 = 1;
const WRITE: u64 = 2;
const ALL_ONES: u64 = natemu_abi::ALL_ONES_BYTES;
const _: () = assert!(GIC_REDISTRIBUTORS + (32 << 20) <= natemu_abi::ALL_ONES_IPA);
/// IPAs of the GIC's distributor (64 KiB) and redistributor region (128 KiB per vCPU, 32 MiB), below guest memory.
const GIC_DISTRIBUTOR: u64 = 0x0800_0000;
const GIC_REDISTRIBUTORS: u64 = 0x0900_0000;
const _: () = assert!(GIC_REDISTRIBUTORS + (32 << 20) <= IPA);
/// Distributor registers (GICv3): control, then the per-INTID arrays (`n` = the register holding INTID `n`).
const GICD_CTLR: u16 = 0;
fn gicd(array: u16, n: u32, bits: u32) -> u16 {
    array + (n / (32 / bits) * 4) as u16
}
const GICD_IGROUPR: u16 = 0x80;
const GICD_ISENABLER: u16 = 0x100;
const GICD_ICENABLER: u16 = 0x180;
const GICD_ISPENDR: u16 = 0x200;
const GICD_IPRIORITYR: u16 = 0x400;
const GICD_ICFGR: u16 = 0xc00;
const GICD_IROUTER: u16 = 0x6000;
/// Redistributor SGI-frame registers of the SGIs and PPIs (`hv_gic_redistributor_reg_t`).
const GICR_IGROUPR0: u32 = 0x1_0080;
const GICR_ISENABLER0: u32 = 0x1_0100;
/// The virtual timer's PPI (`hv_gic_types.h`), the resident's LAPIC-timer doorbell.
const VTIMER_PPI: u32 = 27;
const MPIDR_EL1: u16 = 0xc005;

/// The process VM with all of `memory` mapped read/write/execute at `IPA`, and its GIC: each vCPU's doorbells are the
/// SGI `exec::KICK_SGI` (from peers' residents) and its own SPI `spi + v` (from the host), group 1, edge-triggered.
pub struct Machine {
    /// The first SPI: vCPU v's host doorbell is `spi + v`.
    spi: u32,
    /// The SPIs HVF gives the VM from `spi` on.
    spis: u32,
    /// EL0 sampler ([`Machine::bells`]): each vCPU's sample bell, SPI `spi + MAX_VCPUS + v`, is configured and routed.
    bells: bool,
    /// The mapped backing, owned while the VM maps it (R2 review: a borrow could end, and `mem::forget` of the machine
    /// would leave the VM mapping freed memory; an owned `Arc` leaks with it instead).
    memory: std::sync::Arc<Memory>,
    /// The mapped device memory, owned while the VM maps it (as `memory`), and where it is mapped.
    mapped: Vec<std::sync::Arc<crate::pci::DeviceMemory>>,
    plan: MappingPlan,
    /// The VM exists (not yet destroyed).
    live: bool,
}
/// Where [`Machine::create`] maps device memory: `maps` the IPA and length of each region, in order, from the first
/// 1 GiB-aligned IPA at or above the backing's end, each at the sum of the lengths before it (lengths are 2 MiB
/// multiples, so every offset is 2 MiB-aligned); `aliases` the resident's alias of each (`MAPPED_VA` plus the same
/// offset); `ipa_bits` the IPA size that holds the backing and every region.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappingPlan {
    pub ipa_bits: u32,
    pub maps: Vec<(u64, u64)>,
    pub aliases: Vec<(u64, u64)>,
    /// Live device memory's IPA pool, in a VM with a live window: its IPA and length, nothing behind it at launch.
    pub live: Option<(u64, u64)>,
}
impl MappingPlan {
    /// This plan with a live pool of `len` bytes after everything else, 1 GiB-aligned (its alias is 1 GiB blocks).
    fn with_live(mut self, backing_end: u64, len: u64) -> Self {
        let end = self.maps.last().map_or(backing_end, |&(ipa, len)| ipa + len).next_multiple_of(1 << 30);
        self.live = Some((end, len));
        self.ipa_bits = 64 - (end + len - 1).leading_zeros();
        self
    }
}
/// The [`MappingPlan`] of regions of `regions` bytes beside a backing whose IPA range ends at `backing_end`.
pub fn mapping_plan(backing_end: u64, regions: &[u64]) -> MappingPlan {
    let first = backing_end.next_multiple_of(1 << 30);
    let mut plan = MappingPlan::default();
    let mut offset = 0;
    for &len in regions {
        plan.maps.push((first + offset, len));
        plan.aliases.push((natemu_abi::execution::MAPPED_VA + offset, len));
        offset += len;
    }
    let end = if regions.is_empty() { backing_end } else { first + offset };
    plan.ipa_bits = 64 - (end - 1).leading_zeros();
    plan
}
impl Machine {
    /// Where the VM maps its device memory ([`mapping_plan`]; empty without any).
    pub fn mapping(&self) -> &MappingPlan {
        &self.plan
    }
    /// The VM mapping `memory` at `IPA` and each of `mapped` (at most `MAX_MAPPED_REGIONS`, `MAX_MAPPED_BYTES` together)
    /// where [`mapping_plan`] places it, read/write and never executable. Only through `execution::Backing::machine`,
    /// which also writes the resident's aliases of the regions (from [`Machine::mapping`]).
    /// `live`: also reserves the pool of a live window that long ([`MappingPlan::live`]).
    pub(crate) fn create(memory: std::sync::Arc<Memory>, mapped: &[std::sync::Arc<crate::pci::DeviceMemory>], live: Option<u64>) -> Result<Self> {
        use natemu_abi::execution::{MAX_MAPPED_BYTES, MAX_MAPPED_REGIONS};
        let lens: Vec<u64> = mapped.iter().map(|m| m.len()).collect();
        if lens.len() > MAX_MAPPED_REGIONS || lens.iter().sum::<u64>() > MAX_MAPPED_BYTES {
            return Err(format!(
                "{} mapped regions of {:#x} bytes: at most {MAX_MAPPED_REGIONS} of {MAX_MAPPED_BYTES:#x} together",
                lens.len(),
                lens.iter().sum::<u64>()
            ));
        }
        let end = IPA + memory.1 as u64;
        let mut plan = mapping_plan(end, &lens);
        if let Some(len) = live {
            plan = plan.with_live(end, len);
        }
        // Probe ECV/RPRES once in a tiny throwaway VM before the main process VM is created (HVF allows one VM per process).
        let _ = probe_live_features();
        unsafe {
            let config = hv_vm_config_create();
            // M1: the IPA space must hold the whole backing (guest RAM included) and the mapped regions above it; HVF's
            // default IPA size (36 bits on this host) is raised when it does not, up to its maximum.
            let bits = plan.ipa_bits;
            let (mut default, mut max) = (0, 0);
            let sized = hv(
                hv_vm_config_get_default_ipa_size(&mut default),
                "default IPA size",
            )
            .and_then(|()| hv(hv_vm_config_get_max_ipa_size(&mut max), "maximum IPA size"))
            .and_then(|()| match bits {
                b if b <= default => Ok(()),
                b if b <= max => hv(hv_vm_config_set_ipa_size(config, b), "set IPA size"),
                b => Err(match live {
                    Some(len) => format!(
                        "a {} MiB live memory window beside the guest's memory needs {b} address bits; this Mac allows a VM {max}",
                        len >> 20
                    ),
                    None => format!("backing needs {b} IPA bits; HVF allows {max}"),
                }),
            });
            if let Err(e) = sized {
                os_release(config);
                return Err(e);
            }
            let created = hv(hv_vm_create(config), "hv_vm_create");
            os_release(config);
            created?;
        }
        // From here on every early return destroys the VM (Drop).
        let mut machine = Self {
            spi: 0,
            spis: 0,
            bells: false,
            memory,
            mapped: mapped.to_vec(),
            plan,
            live: true,
        };
        let (base, bytes) = (machine.memory.0, machine.memory.1);
        unsafe {
            // After the VM, before any vCPU (hv_gic.h).
            let gic = hv_gic_config_create();
            let created = hv(
                hv_gic_config_set_distributor_base(gic, GIC_DISTRIBUTOR),
                "GIC distributor base",
            )
            .and_then(|()| {
                hv(
                    hv_gic_config_set_redistributor_base(gic, GIC_REDISTRIBUTORS),
                    "GIC redistributor base",
                )
            })
            .and_then(|()| hv(hv_gic_create(gic), "hv_gic_create (macOS 15 or later)"));
            os_release(gic);
            created?;
        }
        let (mut spi, mut count) = (0, 0);
        unsafe {
            hv(
                hv_gic_get_spi_interrupt_range(&mut spi, &mut count),
                "GIC SPI range",
            )?
        };
        if (count as usize) < natemu_abi::execution::cache::MAX_VCPUS {
            return Err(format!("{count} GIC SPIs: one per vCPU needed"));
        }
        (machine.spi, machine.spis) = (spi, count);
        // Affinity routing, both groups enabled.
        let ctlr = machine.distributor(GICD_CTLR)?;
        machine.set_distributor(GICD_CTLR, ctlr | 0x13)?;
        // Every vCPU's SPI.
        machine.configure(spi..spi + natemu_abi::execution::cache::MAX_VCPUS as u32)?;
        unsafe { hv(hv_vm_map(base.cast(), IPA, bytes, MAPPED), "hv_vm_map")? };
        for (region, &(ipa, len)) in machine.mapped.iter().zip(&machine.plan.maps) {
            unsafe {
                hv(
                    hv_vm_map(region.as_ptr().cast(), ipa, len as usize, READ | WRITE),
                    "hv_vm_map device memory",
                )?
            };
        }
        // L3 (amendment): the shared all-ones page that shadows of unassigned guest-physical pages map, read-only here too.
        // ponytail: one page per VM leaked for the process (a VM per process today); free it with the VM if VMs come and go.
        let ones = unsafe {
            std::alloc::alloc(
                std::alloc::Layout::from_size_align(ALL_ONES as usize, ALL_ONES as usize).unwrap(),
            )
        };
        if ones.is_null() {
            return Err("all-ones page: out of memory".into());
        }
        unsafe {
            ones.write_bytes(0xff, ALL_ONES as usize);
            hv(
                hv_vm_map(
                    ones.cast(),
                    natemu_abi::ALL_ONES_IPA,
                    ALL_ONES as usize,
                    READ,
                ),
                "hv_vm_map all-ones page",
            )?;
        }
        Ok(machine)
    }
    /// Maps `len` bytes at `address` (both 16 KiB multiples) at `pool` of the live pool, while vCPUs run.
    ///
    /// # Safety
    /// The memory stays mapped in this process until [`Machine::unmap_live`] of the same range, or the VM's end.
    pub(crate) unsafe fn map_live(&self, pool: u64, address: *const u8, len: u64) -> Result<()> {
        let ipa = self.plan.live.ok_or("no live pool")?.0 + pool;
        hv(unsafe { hv_vm_map(address.cast(), ipa, len as usize, READ | WRITE) }, "hv_vm_map live memory")
    }
    /// Takes that mapping away. A vCPU that still reaches it leaves the VM with an abort, which ends the run: only inside
    /// `execution::Backing::revoke`.
    pub(crate) fn unmap_live(&self, pool: u64, len: u64) -> Result<()> {
        let ipa = self.plan.live.ok_or("no live pool")?.0 + pool;
        hv(unsafe { hv_vm_unmap(ipa, len as usize) }, "hv_vm_unmap live memory")
    }
    /// Configures SPIs `spis` as host doorbells: group 1, edge-triggered, priority 0x80, enabled (one register write
    /// each: these registers hold several INTIDs, so all are set at once). Their routes are written per vCPU ([`route`]).
    ///
    /// [`route`]: Machine::route
    fn configure(&self, spis: std::ops::Range<u32>) -> Result<()> {
        let mut words: std::collections::BTreeMap<u16, u64> = Default::default();
        for n in spis.clone() {
            *words.entry(gicd(GICD_IGROUPR, n, 1)).or_default() |= 1 << (n % 32);
            *words.entry(gicd(GICD_ICFGR, n, 2)).or_default() |= 2 << (2 * (n % 16)); // edge
            *words.entry(gicd(GICD_IPRIORITYR, n, 8)).or_default() |= 0x80 << (8 * (n % 4));
        }
        for (reg, value) in words {
            self.set_distributor(reg, value)?;
        }
        for n in spis {
            self.set_distributor(gicd(GICD_ISENABLER, n, 1), 1 << (n % 32))?;
        }
        Ok(())
    }
    /// EL0 sampler (docs/dev/el0-sampler.md section 3): a second SPI per vCPU, its *sample bell*, after the
    /// whole doorbell range (`spi + MAX_VCPUS + v`), configured as the doorbells are and routed with them; only in a run
    /// that samples (before any vCPU exists), so other runs' GIC is unchanged. Refused when HVF gives fewer than
    /// `2 * MAX_VCPUS` SPIs.
    pub fn bells(&mut self) -> Result<()> {
        let n = natemu_abi::execution::cache::MAX_VCPUS as u32;
        if self.spis < 2 * n {
            return Err(format!("{} GIC SPIs: the sampler needs two per vCPU ({})", self.spis, 2 * n));
        }
        self.configure(self.spi + n..self.spi + 2 * n)?;
        self.bells = true;
        Ok(())
    }
    /// vCPU `v`'s sample bell's INTID ([`Machine::bells`]).
    pub fn bell_intid(&self, v: usize) -> u32 {
        self.spi + natemu_abi::execution::cache::MAX_VCPUS as u32 + v as u32
    }
    fn distributor(&self, reg: u16) -> Result<u64> {
        let mut value = 0;
        let _gic = gic();
        unsafe {
            hv(
                hv_gic_get_distributor_reg(reg, &mut value),
                "read GIC distributor",
            )?
        };
        Ok(value)
    }
    fn set_distributor(&self, reg: u16, value: u64) -> Result<()> {
        let _gic = gic();
        unsafe {
            hv(
                hv_gic_set_distributor_reg(reg, value),
                "write GIC distributor",
            )
        }
    }
    /// Disables vCPU `v`'s host doorbell and (when present) sample/promotion bell (a test driver's peer that never answers).
    pub fn silence(&self, v: usize) -> Result<()> {
        let n = self.spi + v as u32;
        self.set_distributor(gicd(GICD_ICENABLER, n, 1), 1 << (n % 32))?;
        if self.bells {
            let b = self.bell_intid(v);
            self.set_distributor(gicd(GICD_ICENABLER, b, 1), 1 << (b % 32))?;
        }
        Ok(())
    }
    /// Routes vCPU `v`'s SPI to it (Aff0 = `v`). Written after the vCPU exists: HVF delivers an SPI whose route was
    /// written before then to no one (the IROUTER quirk; the probe is in `experiments/`, listed in docs/retired.md).
    pub fn route(&self, v: usize) -> Result<()> {
        self.set_distributor(
            GICD_IROUTER + 8 * (self.spi + v as u32) as u16,
            natemu_abi::execution::vcpu_affinity(v),
        )?;
        if self.bells {
            self.set_distributor(GICD_IROUTER + 8 * self.bell_intid(v) as u16, natemu_abi::execution::vcpu_affinity(v))?;
        }
        Ok(())
    }
    /// Rings vCPU `v`'s host doorbell (an edge on its SPI), from any thread.
    pub(crate) fn ring(&self, v: usize) -> Result<()> {
        self.doorbell().ring(v)
    }
    /// vCPU `v`'s sample bell, from any thread ([`Machine::bells`]).
    pub fn bell(&self) -> Bell {
        Bell { intid: self.bell_intid(0) }
    }
    /// The doorbells alone (X2: what a vCPU's service loop rings for a test driver's event source).
    pub fn doorbell(&self) -> Doorbell {
        Doorbell { spi: self.spi }
    }
    /// vCPU `v`'s host doorbell is pending (rung, not yet acknowledged).
    pub(crate) fn ringing(&self, v: usize) -> Result<bool> {
        let n = self.spi + v as u32;
        Ok(self.distributor(gicd(GICD_ISPENDR, n, 1))? >> (n % 32) & 1 != 0)
    }
    /// Destroys the VM now and returns the framework status.
    pub fn destroy(mut self) -> i32 {
        self.vm_destroy()
    }
    /// Under the GIC lock: no doorbell ring runs during the destroy (vm.rs `GIC`).
    fn vm_destroy(&mut self) -> i32 {
        if !std::mem::replace(&mut self.live, false) {
            return 0;
        }
        let _gic = gic();
        unsafe { hv_vm_destroy() }
    }
}
/// The VM's host doorbells ([`Machine::doorbell`]); valid while the machine exists.
#[derive(Clone, Copy, Debug)]
pub struct Doorbell {
    spi: u32,
}
impl Doorbell {
    /// Rings vCPU `v`'s host doorbell (an edge on its SPI), from any thread.
    pub fn ring(&self, v: usize) -> Result<()> {
        let _gic = gic();
        unsafe { hv(hv_gic_set_spi(self.spi + v as u32, true), "hv_gic_set_spi") }
    }
}
/// The VM's sample bells ([`Machine::bells`]); valid while the machine exists.
#[derive(Clone, Copy, Debug)]
pub struct Bell {
    intid: u32,
}
impl Bell {
    /// Rings vCPU `v`'s sample bell (an edge on its SPI).
    pub fn ring(&self, v: usize) -> Result<()> {
        let _gic = gic();
        unsafe { hv(hv_gic_set_spi(self.intid + v as u32, true), "hv_gic_set_spi") }
    }
}
#[cfg(feature = "testing")]
impl Doorbell {
    /// A doorbell of no machine (unit tests that never ring it).
    pub fn none() -> Self {
        Doorbell { spi: 0 }
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        self.vm_destroy();
    }
}

pub(crate) const PC: u32 = 31;
pub(crate) const CPSR: u32 = 34;
pub(crate) const ACTLR_EL1: u16 = 0xc081;
const SCTLR_EL1: u16 = 0xc080;
const CPACR_EL1: u16 = 0xc082;
const CNTV_CTL_EL0: u16 = 0xdf19;
const MDSCR_EL1: u16 = 0x8012;
const CNTKCTL_EL1: u16 = 0xc708;
/// MDSCR_EL1.TDCC: EL0 accesses to the debug communication channel (MDCCSR_EL0, DBGDTR*_EL0) trap to EL1. Clear, HVF
/// traps them to the host instead, and the resident never sees them.
const MDSCR_TDCC: u64 = 1 << 12;

/// Why `hv_vcpu_run` returned.
pub(crate) enum Exit {
    /// An HVC with this immediate (PC is after it).
    Hvc(u64),
    /// The host forced the exit ([`exit_vcpus`]).
    Cancelled,
}

pub struct Vcpu {
    id: u64,
    exit: *const HvExit,
    alive: bool,
}
impl Vcpu {
    /// Creates a vCPU on the calling thread. The host's features are checked once by [`crate::probe`], not here.
    pub fn create() -> Result<Self> {
        let mut cpu = Self {
            id: 0,
            exit: ptr::null(),
            alive: false,
        };
        unsafe {
            let _gic = gic();
            hv(
                hv_vcpu_create(&mut cpu.id, &mut cpu.exit, ptr::null()),
                "hv_vcpu_create",
            )?
        };
        cpu.alive = true;
        Ok(cpu)
    }
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
    /// Makes this vCPU vCPU `v` of the GIC (MPIDR_EL1 Aff0 = `v`) and enables its peer doorbell, SGI `KICK_SGI`, in
    /// group 1 (on the owning thread, before it first runs). Its virtual count is the host's (CNTVCT =
    /// `mach_absolute_time`), so the resident's stop times compare with the host's kick times.
    /// `enabled` false leaves the SGI disabled (a test driver's peer that never answers).
    pub(crate) fn doorbell(&self, v: usize, enabled: bool) -> Result<()> {
        // GICR_IGROUPR0 holds the group of every SGI and PPI: this write sets the kick SGI and the virtual timer's PPI 27
        // (X3: the LAPIC timer's doorbell) to group 1 and leaves the rest in group 0 (only group 1 reaches the resident,
        // ICC_IGRPEN1_EL1).
        let bit = 1 << natemu_abi::execution::KICK_SGI | 1 << VTIMER_PPI;
        self.set_sys(MPIDR_EL1, natemu_abi::execution::vcpu_affinity(v))?;
        let _gic = gic();
        unsafe {
            hv(
                hv_vcpu_set_vtimer_offset(self.id, 0),
                "hv_vcpu_set_vtimer_offset",
            )?;
            hv(
                hv_gic_set_redistributor_reg(self.id, GICR_IGROUPR0, bit),
                "GICR_IGROUPR0",
            )?;
            if enabled {
                hv(
                    hv_gic_set_redistributor_reg(self.id, GICR_ISENABLER0, bit),
                    "GICR_ISENABLER0",
                )?;
            }
            Ok(())
        }
    }
    pub(crate) fn set_reg(&self, reg: u32, value: u64) -> Result<()> {
        unsafe { hv(hv_vcpu_set_reg(self.id, reg, value), "set register") }
    }
    pub(crate) fn reg(&self, reg: u32) -> Result<u64> {
        let mut value = 0;
        unsafe { hv(hv_vcpu_get_reg(self.id, reg, &mut value), "read register")? };
        Ok(value)
    }
    pub(crate) fn set_sys(&self, reg: u16, value: u64) -> Result<()> {
        unsafe {
            hv(
                hv_vcpu_set_sys_reg(self.id, reg, value),
                "set system register",
            )
        }
    }
    pub(crate) fn sys(&self, reg: u16) -> Result<u64> {
        let mut value = 0;
        unsafe {
            hv(
                hv_vcpu_get_sys_reg(self.id, reg, &mut value),
                "read system register",
            )?
        };
        Ok(value)
    }
    /// Sets the architectural EL1 state the resident `_start` consumes for the
    /// owner window at `window`: PC at the window, EL1h with DAIF masked, x0 = the
    /// window's lower private root tagged `asid` (TTBR0_EL1[63:48]; 8-bit or 16-bit ASIDs), x1 = TCR_EL1, x2 = MAIR_EL1; MMU
    /// off, TSO on (ACTLR_EL1 bit 1), FP/SIMD untrapped, virtual timer off. Generated code runs at EL0: every EL0 access
    /// the resident does not grant traps to EL1 (SCTLR_EL1 has UCI, UCT, DZE, UMA, nTWI, nTWE clear; MDSCR_EL1.TDCC set
    /// for the debug channel; CNTKCTL_EL1 = 0 for the counters and timers), never to the host.
    pub(crate) fn enter_resident_with_asid(&self, window: usize, tcr: u64, asid: u16) -> Result<()> {
        let base = IPA + window as u64;
        self.set_reg(PC, base)?;
        self.set_reg(CPSR, 0x3c5)?;
        self.set_reg(0, base + shadow::LOWER_ROOT as u64 | u64::from(asid) << 48)?;
        self.set_reg(1, tcr)?;
        self.set_reg(2, 0xff)?;
        self.set_sys(SCTLR_EL1, 0x30d00980)?;
        self.set_sys(ACTLR_EL1, 2)?;
        self.set_sys(CPACR_EL1, 3 << 20)?;
        self.set_sys(MDSCR_EL1, MDSCR_TDCC)?;
        // S4: the VM owns its debug registers and debug exceptions: the resident programs the watchpoints that implement
        // x86 data breakpoints and takes their exceptions and its own software steps (never the host's).
        unsafe {
            hv(
                hv_vcpu_set_trap_debug_reg_accesses(self.id, false),
                "hv_vcpu_set_trap_debug_reg_accesses",
            )?;
            hv(
                hv_vcpu_set_trap_debug_exceptions(self.id, false),
                "hv_vcpu_set_trap_debug_exceptions",
            )?;
        }
        // EL0 may read the virtual count (EL0VCTEN, bit 1: CNTVCT_EL0, CNTVCTSS_EL0 and CNTFRQ_EL0, read-only; perf chunk 15's
        // inline RDTSC, which admission allows only there): the value the guest already reads, scaled, by RDTSC. Everything
        // else traps to EL1 (`trapped`): the physical count (EL0PCTEN), both timers (EL0VTEN, EL0PTEN), the event stream.
        self.set_sys(CNTKCTL_EL1, 1 << 1)?;
        self.set_sys(CNTV_CTL_EL0, 0)
    }
    /// Runs until the next exit: an HVC or a forced exit ([`exit_vcpus`]); any other exit is an error reporting the
    /// exit and PC.
    pub(crate) fn run_until_exit(&self) -> Result<Exit> {
        const CANCELED: u32 = 0;
        unsafe {
            hv(hv_vcpu_run(self.id), "hv_vcpu_run")?;
            let exit = &*self.exit;
            let (syndrome, ipa) = (exit.exception.syndrome, exit.exception.physical_address);
            match (exit.reason, syndrome >> 26) {
                (CANCELED, _) => Ok(Exit::Cancelled),
                (1, 0x16) => Ok(Exit::Hvc(syndrome & 0xffff)),
                (reason, _) => Err(self.unexpected(reason, syndrome, ipa)),
            }
        }
    }
    fn unexpected(&self, reason: u32, syndrome: u64, ipa: u64) -> String {
        let va = unsafe { (*self.exit).exception.virtual_address };
        format!(
            "unexpected exit: reason={reason} syndrome={syndrome:#x} PC={:#x} VA={va:#x} IPA={ipa:#x}",
            self.reg(PC).unwrap_or(0)
        )
    }
    /// Destroys the vCPU now and returns the framework status.
    pub(crate) fn destroy(&mut self) -> i32 {
        let result = {
            let _gic = gic();
            unsafe { hv_vcpu_destroy(self.id) }
        };
        if result == 0 {
            self.alive = false;
        }
        result
    }
}
impl Drop for Vcpu {
    fn drop(&mut self) {
        if self.alive {
            self.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ffi_layout_matches_sdk() {
        assert_eq!(size_of::<HvExit>(), 32);
        assert_eq!(std::mem::offset_of!(HvExit, exception), 8);
    }
    /// Without device memory the plan is today's: no maps, no aliases, the IPA bits of the backing's last byte (no VM is
    /// created here).
    #[test]
    fn empty_plan_matches_today() {
        for bytes in [0x1_0000u64, 0x1234_5000, (1 << 30) - IPA, 7 << 30, 63 << 30] {
            let today = 64 - (IPA + bytes - 1).leading_zeros();
            assert_eq!(
                mapping_plan(IPA + bytes, &[]),
                MappingPlan { ipa_bits: today, ..Default::default() },
                "{bytes:#x}"
            );
        }
    }
    /// Regions go from the first 1 GiB-aligned IPA at or above the backing's end, one after another in order; their
    /// aliases at the same offsets from `MAPPED_VA`.
    #[test]
    fn plan_places_regions_above_backing() {
        use natemu_abi::execution::MAPPED_VA;
        const M: u64 = 1 << 20;
        let p = mapping_plan(IPA + 0x1234_5000, &[2 * M, 32 * M, 4 * M]);
        let first = 2 << 30;
        assert_eq!(p.maps, [(first, 2 * M), (first + 2 * M, 32 * M), (first + 34 * M, 4 * M)]);
        assert_eq!(p.aliases, [(MAPPED_VA, 2 * M), (MAPPED_VA + 2 * M, 32 * M), (MAPPED_VA + 34 * M, 4 * M)]);
        assert!(p.maps.iter().all(|&(ipa, _)| ipa >= IPA + 0x1234_5000 && ipa % (2 * M) == 0));
        // A backing ending on a GiB boundary: the regions start right there.
        assert_eq!(mapping_plan(3 << 30, &[2 * M]).maps, [(3 << 30, 2 * M)]);
    }
    /// The IPA size grows to hold the regions above the backing.
    #[test]
    fn plan_grows_ipa_bits() {
        const M: u64 = 1 << 20;
        // A small backing ends below 2 GiB (31 bits); a region at 2 GiB needs 32.
        assert_eq!(mapping_plan(IPA + 0x1234_5000, &[]).ipa_bits, 31);
        assert_eq!(mapping_plan(IPA + 0x1234_5000, &[2 * M]).ipa_bits, 32);
        // A backing ending just below 64 GiB: 36 bits alone, 37 with a region at 64 GiB.
        let end = (64 << 30) - (2 * M);
        assert_eq!(mapping_plan(end, &[]).ipa_bits, 36);
        assert_eq!(mapping_plan(end, &[256 * M]).ipa_bits, 37);
        // A live pool: at the next GiB after everything else, all of it counted.
        let plan = mapping_plan(end, &[2 * M]).with_live(end, 1024 * M);
        assert_eq!((plan.live, plan.ipa_bits), (Some((65 << 30, 1024 * M)), 37));
        let end = 62 << 30;
        let live = |gib: u64| mapping_plan(end, &[]).with_live(end, gib << 30);
        assert_eq!((live(2).live, live(2).ipa_bits), (Some((62 << 30, 2 << 30)), 36));
        assert_eq!(live(4).ipa_bits, 37);
    }
    #[test]
    fn hv_denied_explains_entitlement() {
        let denied = super::hv(0xfae9_4007_u32 as i32, "hv_vm_create").unwrap_err();
        assert!(denied.contains("HV_DENIED"), "{denied}");
        assert!(denied.contains("crates/host/entitlements.plist"), "{denied}");
        assert_eq!(super::hv(-1, "hv_vcpu_run").unwrap_err(), "hv_vcpu_run: 0xffffffff");
        assert!(super::hv(0, "hv_vm_create").is_ok());
    }
}
