//! Hyper-V TLFS enlightenments (`hv_time`, `hv_synic`, `hv_stimer` + Direct Mode, `hv_vapic` + Lazy EOI,
//! `hv_tlbflush`, `hv_ipi`, `hv_spinlocks`, `hv_relaxed`) implemented in the EL1 resident.
use super::segments::Exception;
use super::*;
use core::sync::atomic::{
    AtomicU32, AtomicU64,
    Ordering::{Relaxed, Release, SeqCst},
};
use natemu_abi::execution::cache::{
    GLOBAL_VA, HV_MSRS, HV_STATS_LEN, HV_STAT_IPI_CALLS, HV_STAT_LAZY_EOIS,
    HV_STAT_OTHER_HYPERCALLS, HV_STAT_SPIN_WAITS, HV_STAT_STIMER_FIRES, HV_STAT_TLB_INVLPG_PAGES,
    HV_STAT_TLB_LIST, HV_STAT_TLB_SPACE, HV_TLB_MAX_RANGES, HV_TLB_POOL_SLOTS, HvGlobal, HvTlb,
    HvVcpu, MAX_VCPUS,
};
use natemu_abi::guest_memory::GuestTables;

const SINT_MASKED: u64 = 1 << 16;
const STIMER_ENABLED: u64 = 1 << 0;
const STIMER_PERIODIC: u64 = 1 << 1;
const STIMER_AUTO_ENABLE: u64 = 1 << 3;
const STIMER_DIRECT_MODE: u64 = 1 << 12;
const HVMSG_TIMER_EXPIRED: u32 = 0x8000_0010;

fn global() -> &'static HvGlobal {
    // SAFETY: `GLOBAL_VA + HV_MSRS` is aligned to 64 bytes and sized >= `size_of::<HvGlobal>()`
    // (checked at compile time in `natemu_abi::execution::cache`).
    unsafe { &*((GLOBAL_VA + HV_MSRS as u64) as *const HvGlobal) }
}

fn atomic(ptr: *const u64) -> &'static AtomicU64 {
    // SAFETY: all fields in `HvGlobal`/`HvVcpu`/`HvTlb` are 8-byte aligned inside mapped `GLOBAL_VA`.
    unsafe { AtomicU64::from_ptr(ptr.cast_mut()) }
}

fn vcpu_state(v: usize) -> &'static HvVcpu {
    assert!(v < MAX_VCPUS);
    &global().vcpus[v]
}

fn stat_inc(idx: usize) {
    debug_assert!(idx < HV_STATS_LEN);
    atomic(&raw const global().stats[idx]).fetch_add(1, Relaxed);
}

/// Zeroes a 4 KiB guest RAM page and populates it under natemu's code-write coherence protocol.
fn write_guest_page(
    s: &mut State,
    gpa: u64,
    populate: impl FnOnce(*mut u8),
) -> Result<(), Exception> {
    let Some(p) = guest_ram().range(gpa, 4096) else {
        return Err(GP);
    };
    if cache::translated(gpa) {
        cache::written(gpa);
        s.invalidations += 1;
    }
    // SAFETY: `guest_ram().range(gpa, 4096)` returned a valid 4 KiB mapped RAM alias for `gpa`.
    unsafe {
        core::ptr::write_bytes(p, 0, 4096);
        populate(p);
        asm!("dmb ish", options(nostack));
    }
    cache::rechecked(gpa);
    Ok(())
}

/// Returns the minimum armed CNTVCT deadline across all 4 synthetic timers for the current vCPU, or `u64::MAX`.
pub(super) fn next_deadline_current() -> u64 {
    let hv = vcpu_state(cache::vcpu());
    let mut best = u64::MAX;
    for slot in &hv.stimer_deadline {
        let d = atomic(slot).load(Relaxed);
        if d != 0 && d < best {
            best = d;
        }
    }
    best
}

fn read_sint(v: &HvVcpu, idx: usize) -> u64 {
    atomic(&raw const v.sint[idx]).load(Relaxed) ^ SINT_MASKED
}

fn stimer_vector(v: &HvVcpu, cfg: u64) -> Option<u64> {
    if cfg & STIMER_DIRECT_MODE != 0 {
        let vec = (cfg >> 4) & 0xff;
        return (vec >= 16).then_some(vec);
    }
    let sint_idx = ((cfg >> 16) & 15) as usize;
    let sint = read_sint(v, sint_idx);
    if sint & SINT_MASKED != 0 {
        return None;
    }
    let vec = sint & 0xff;
    (vec >= 16).then_some(vec)
}

pub(super) fn stimer_can_wake(s: &State, ppr: u64) -> bool {
    let v = vcpu_state(s.vcpu as usize);
    for i in 0..4 {
        if atomic(&raw const v.stimer_deadline[i]).load(Relaxed) == 0 {
            continue;
        }
        let cfg = atomic(&raw const v.stimer_config[i]).load(Relaxed);
        if cfg & STIMER_ENABLED != 0
            && stimer_vector(v, cfg).is_some_and(|vec| (vec & 0xf0) > (ppr & 0xf0))
        {
            return true;
        }
    }
    false
}

fn post_synic_timer_message(s: &mut State, idx: usize, exp_ref: u64) {
    let v = vcpu_state(s.vcpu as usize);
    let cfg = atomic(&raw const v.stimer_config[idx]).load(Relaxed);
    let sint_idx = ((cfg >> 16) & 15) as usize;
    let sint = read_sint(v, sint_idx);
    if sint & SINT_MASKED != 0 {
        return;
    }
    let vec = sint & 0xff;
    if vec < 16 {
        return;
    }
    let simp = atomic(&raw const v.simp).load(Relaxed);
    if simp & 1 != 0 {
        if let Some(page) = guest_ram().range(simp & !0xfff, 4096) {
            let slot = unsafe { page.add(sint_idx * 256) };
            // HV_MESSAGE_HEADER: message_type(u32 @ 0), payload_size(u8 @ 4), message_flags(u8 @ 5),
            // reserved(u16 @ 6), sender(u64 @ 8), payload @ 16: [timer_index(u32), reserved(u32), exp(u64), deliv(u64)].
            let msg_type = unsafe { AtomicU32::from_ptr(slot.cast()) };
            if msg_type.load(SeqCst) == 0 {
                let deliv_ref = cpu::hv_ref_time(super::tsc());
                unsafe {
                    slot.add(4).write_volatile(24);
                    slot.add(5).write_volatile(0);
                    (slot.add(6) as *mut u16).write_volatile(0);
                    (slot.add(8) as *mut u64).write_volatile(0);
                    (slot.add(16) as *mut u32).write_volatile(idx as u32);
                    (slot.add(20) as *mut u32).write_volatile(0);
                    (slot.add(24) as *mut u64).write_volatile(exp_ref);
                    (slot.add(32) as *mut u64).write_volatile(deliv_ref);
                    asm!("dmb ish", options(nostack));
                }
                msg_type.store(HVMSG_TIMER_EXPIRED, Release);
                atomic(&raw const v.stimer_pending).fetch_and(!(1 << idx), SeqCst);
            } else {
                unsafe { slot.add(5).write_volatile(1) };
                atomic(&raw const v.stimer_pending).fetch_or(1 << idx, SeqCst);
                return;
            }
        }
    }
    lapic::hv_raise_local(s, vec);
}

fn fire_stimer(s: &mut State, idx: usize, now_v: u64) {
    stat_inc(HV_STAT_STIMER_FIRES);
    let hv = vcpu_state(s.vcpu as usize);
    let cfg = atomic(&raw const hv.stimer_config[idx]).load(Relaxed);
    let cnt = atomic(&raw const hv.stimer_count[idx]).load(Relaxed);
    let periodic = cfg & STIMER_PERIODIC != 0;
    if periodic && cnt != 0 {
        let freq = lapic::frequency();
        let period_v = natemu_abi::clock::count_at(cnt, cpu::HV_REF_HZ, freq).max(1);
        let old_d = atomic(&raw const hv.stimer_deadline[idx]).load(Relaxed);
        let mut next = old_d.saturating_add(period_v);
        if next <= now_v {
            next = now_v.saturating_add(period_v);
        }
        atomic(&raw const hv.stimer_deadline[idx]).store(next.max(1), Relaxed);
    } else {
        atomic(&raw const hv.stimer_config[idx]).store(cfg & !STIMER_ENABLED, Relaxed);
        atomic(&raw const hv.stimer_deadline[idx]).store(0, Relaxed);
    }
    if cfg & STIMER_DIRECT_MODE != 0 {
        let vec = (cfg >> 4) & 0xff;
        if vec >= 16 {
            lapic::hv_raise_local(s, vec);
        }
    } else {
        post_synic_timer_message(s, idx, if periodic { cpu::hv_ref_time(super::tsc()) } else { cnt });
    }
}

fn arm_stimer(s: &mut State, idx: usize) {
    let hv = vcpu_state(s.vcpu as usize);
    let cfg = atomic(&raw const hv.stimer_config[idx]).load(Relaxed);
    let cnt = atomic(&raw const hv.stimer_count[idx]).load(Relaxed);
    if cfg & STIMER_ENABLED == 0 || cnt == 0 {
        atomic(&raw const hv.stimer_deadline[idx]).store(0, Relaxed);
        lapic::rearm_timer();
        return;
    }
    let now_ref = cpu::hv_ref_time(super::tsc());
    let periodic = cfg & STIMER_PERIODIC != 0;
    if !periodic && cnt <= now_ref {
        fire_stimer(s, idx, lapic::now());
        lapic::rearm_timer();
        return;
    }
    let delta_ref = if periodic { cnt } else { cnt - now_ref };
    let freq = lapic::frequency();
    let delta_v = natemu_abi::clock::count_at(delta_ref, cpu::HV_REF_HZ, freq).max(1);
    let d = lapic::now().saturating_add(delta_v).max(1);
    atomic(&raw const hv.stimer_deadline[idx]).store(d, Relaxed);
    lapic::rearm_timer();
}

pub(super) fn poll_timers(s: &mut State) {
    let hv = vcpu_state(s.vcpu as usize);
    let quick = super::ticks();
    let mut any_due = false;
    for i in 0..4 {
        let d = atomic(&raw const hv.stimer_deadline[i]).load(Relaxed);
        if d != 0 && quick >= d {
            any_due = true;
            break;
        }
    }
    if !any_due {
        return;
    }
    let now_v = lapic::now();
    for i in 0..4 {
        let d = atomic(&raw const hv.stimer_deadline[i]).load(Relaxed);
        if d != 0 && now_v >= d {
            fire_stimer(s, i, now_v);
        }
    }
    lapic::rearm_timer();
}

/// Resets per-vCPU Hyper-V synthetic interrupt/timer state on INIT, preserving TLB shootdown sequence counters.
pub(super) fn init_reset(vcpu: u64) {
    let hv = vcpu_state(vcpu as usize);
    for slot in &hv.stimer_config {
        atomic(slot).store(0, Relaxed);
    }
    for slot in &hv.stimer_count {
        atomic(slot).store(0, Relaxed);
    }
    for slot in &hv.stimer_deadline {
        atomic(slot).store(0, Relaxed);
    }
    atomic(&raw const hv.scontrol).store(0, Relaxed);
    atomic(&raw const hv.siefp).store(0, SeqCst);
    atomic(&raw const hv.simp).store(0, SeqCst);
    atomic(&raw const hv.vp_assist).store(0, SeqCst);
    atomic(&raw const hv.lazy_eoi).store(0, Relaxed);
    atomic(&raw const hv.stimer_pending).store(0, SeqCst);
    for slot in &hv.sint {
        atomic(slot).store(0, Relaxed);
    }
}

#[inline(always)]
pub(super) fn has_lazy_eoi(vcpu: u64) -> bool {
    atomic(&raw const vcpu_state(vcpu as usize).lazy_eoi).load(Relaxed) != 0
}

pub(super) fn arm_lazy_eoi(s: &State) {
    let hv = vcpu_state(s.vcpu as usize);
    let page_msr = atomic(&raw const hv.vp_assist).load(Relaxed);
    if page_msr & 1 == 0 {
        return;
    }
    if let Some(p) = guest_ram().range(page_msr & !0xfff, 4) {
        // SAFETY: `p` points to 4 bytes at offset 0 of the 4 KiB-aligned VP Assist Page (`apic_assist`).
        unsafe { AtomicU32::from_ptr(p.cast()).fetch_or(1, SeqCst) };
        atomic(&raw const hv.lazy_eoi).store(1, Relaxed);
    }
}

pub(super) fn sync_lazy_eoi(s: &State, isr: &mut [u64; 4], disarm_if_unconsumed: bool) {
    let hv = vcpu_state(s.vcpu as usize);
    let lazy = atomic(&raw const hv.lazy_eoi);
    if lazy.load(Relaxed) == 0 {
        return;
    }
    let page_msr = atomic(&raw const hv.vp_assist).load(Relaxed);
    let mut consumed = true;
    if page_msr & 1 != 0 {
        if let Some(p) = guest_ram().range(page_msr & !0xfff, 4) {
            let assist = unsafe { AtomicU32::from_ptr(p.cast()) };
            if assist.load(SeqCst) & 1 != 0 {
                consumed = false;
                if disarm_if_unconsumed {
                    assist.fetch_and(!1, SeqCst);
                    lazy.store(0, Relaxed);
                }
            }
        }
    }
    if consumed {
        lazy.store(0, Relaxed);
        if let Some(v) = natemu_abi::lapic::highest(isr) {
            isr[v as usize / 64] &= !(1 << (v % 64));
        }
        stat_inc(HV_STAT_LAZY_EOIS);
    }
}

pub(super) fn rdmsr(s: &State, index: u32) -> Result<u64, Exception> {
    let g = global();
    let v = vcpu_state(s.vcpu as usize);
    match index {
        cpu::MSR_HV_GUEST_OS_ID => Ok(atomic(&raw const g.guest_os_id).load(SeqCst)),
        cpu::MSR_HV_HYPERCALL => Ok(atomic(&raw const g.hypercall).load(SeqCst)),
        cpu::MSR_HV_VP_INDEX => Ok(s.vcpu),
        cpu::MSR_HV_TIME_REF_COUNT => Ok(cpu::hv_ref_time(super::tsc())),
        cpu::MSR_HV_REFERENCE_TSC => Ok(atomic(&raw const g.reference_tsc).load(SeqCst)),
        cpu::MSR_HV_TSC_FREQUENCY => Ok(cpu_profile::TSC_HZ),
        cpu::MSR_HV_APIC_FREQUENCY => Ok(natemu_abi::clock::CRYSTAL_HZ),
        cpu::MSR_HV_EOI => Ok(0),
        cpu::MSR_HV_ICR => Ok(lapic::hv_icr_read()),
        cpu::MSR_HV_TPR => Ok(s.cpu.cr8 & 0xff),
        cpu::MSR_HV_VP_ASSIST_PAGE => Ok(atomic(&raw const v.vp_assist).load(Relaxed)),
        cpu::MSR_HV_SCONTROL => Ok(atomic(&raw const v.scontrol).load(Relaxed)),
        cpu::MSR_HV_SVERSION => Ok(1),
        cpu::MSR_HV_SIEFP => Ok(atomic(&raw const v.siefp).load(Relaxed)),
        cpu::MSR_HV_SIMP => Ok(atomic(&raw const v.simp).load(Relaxed)),
        cpu::MSR_HV_EOM => Ok(0),
        cpu::MSR_HV_SINT0..=cpu::MSR_HV_SINT15 => {
            Ok(read_sint(v, (index - cpu::MSR_HV_SINT0) as usize))
        }
        cpu::MSR_HV_STIMER0_CONFIG..=cpu::MSR_HV_STIMER3_COUNT => {
            let idx = (index - cpu::MSR_HV_STIMER0_CONFIG) as usize / 2;
            if index & 1 == 0 {
                Ok(atomic(&raw const v.stimer_config[idx]).load(Relaxed))
            } else {
                Ok(atomic(&raw const v.stimer_count[idx]).load(Relaxed))
            }
        }
        _ => Err(GP),
    }
}

pub(super) fn wrmsr(s: &mut State, index: u32, val: u64) -> Result<(), Exception> {
    let g = global();
    match index {
        cpu::MSR_HV_GUEST_OS_ID => {
            atomic(&raw const g.guest_os_id).store(val, SeqCst);
            if val == 0 {
                // TLFS §3.13.2: clearing Guest OS ID disables the hypercall interface.
                atomic(&raw const g.hypercall).fetch_and(!1, SeqCst);
            }
            Ok(())
        }
        cpu::MSR_HV_HYPERCALL => {
            if val >= (1u64 << cpu_profile::MAXPHYADDR) {
                return Err(GP);
            }
            if val & 1 != 0 {
                if atomic(&raw const g.guest_os_id).load(SeqCst) == 0 {
                    // TLFS §3.13.2: enabling while GUEST_OS_ID == 0 has no effect.
                    atomic(&raw const g.hypercall).store(val & !1, SeqCst);
                    return Ok(());
                }
                write_guest_page(s, val & !0xfff, |p| unsafe {
                    core::ptr::copy_nonoverlapping(
                        cpu::HV_HYPERCALL_STUB.as_ptr(),
                        p,
                        cpu::HV_HYPERCALL_STUB.len(),
                    );
                })?;
            }
            atomic(&raw const g.hypercall).store(val, SeqCst);
            Ok(())
        }
        cpu::MSR_HV_REFERENCE_TSC => {
            if val >= (1u64 << cpu_profile::MAXPHYADDR) {
                return Err(GP);
            }
            if val & 1 != 0 {
                write_guest_page(s, val & !0xfff, |p| unsafe {
                    (p.add(8) as *mut u64).write_volatile(cpu::HV_TSC_SCALE);
                    (p.add(16) as *mut i64).write_volatile(0);
                    asm!("dmb ish", options(nostack));
                    AtomicU32::from_ptr(p.cast()).store(2, Release);
                })?;
            }
            atomic(&raw const g.reference_tsc).store(val, SeqCst);
            Ok(())
        }
        cpu::MSR_HV_EOI => {
            lapic::hv_eoi(s);
            Ok(())
        }
        cpu::MSR_HV_ICR => {
            lapic::hv_icr_write(s, val);
            Ok(())
        }
        cpu::MSR_HV_TPR => {
            s.cpu.cr8 = val & 0xff;
            Ok(())
        }
        cpu::MSR_HV_VP_ASSIST_PAGE => {
            if val >= (1u64 << cpu_profile::MAXPHYADDR) {
                return Err(GP);
            }
            lapic::hv_sync_lazy_eoi(s);
            let hv = vcpu_state(s.vcpu as usize);
            if val & 1 != 0 {
                write_guest_page(s, val & !0xfff, |_| {})?;
            }
            atomic(&raw const hv.vp_assist).store(val, SeqCst);
            Ok(())
        }
        cpu::MSR_HV_SCONTROL => {
            atomic(&raw const vcpu_state(s.vcpu as usize).scontrol).store(val & 1, Relaxed);
            Ok(())
        }
        cpu::MSR_HV_SVERSION => Err(GP),
        cpu::MSR_HV_SIEFP => {
            if val >= (1u64 << cpu_profile::MAXPHYADDR) {
                return Err(GP);
            }
            if val & 1 != 0 {
                write_guest_page(s, val & !0xfff, |_| {})?;
            }
            atomic(&raw const vcpu_state(s.vcpu as usize).siefp).store(val, SeqCst);
            Ok(())
        }
        cpu::MSR_HV_SIMP => {
            if val >= (1u64 << cpu_profile::MAXPHYADDR) {
                return Err(GP);
            }
            if val & 1 != 0 {
                write_guest_page(s, val & !0xfff, |_| {})?;
            }
            atomic(&raw const vcpu_state(s.vcpu as usize).simp).store(val, SeqCst);
            Ok(())
        }
        cpu::MSR_HV_EOM => {
            let pending =
                atomic(&raw const vcpu_state(s.vcpu as usize).stimer_pending).swap(0, SeqCst);
            if pending != 0 {
                let now_ref = cpu::hv_ref_time(super::tsc());
                for idx in 0..4 {
                    if (pending >> idx) & 1 != 0 {
                        post_synic_timer_message(s, idx, now_ref);
                    }
                }
            }
            Ok(())
        }
        cpu::MSR_HV_SINT0..=cpu::MSR_HV_SINT15 => {
            let idx = (index - cpu::MSR_HV_SINT0) as usize;
            let hv = vcpu_state(s.vcpu as usize);
            atomic(&raw const hv.sint[idx]).store(val ^ SINT_MASKED, Relaxed);
            lapic::rearm_timer();
            Ok(())
        }
        cpu::MSR_HV_STIMER0_CONFIG..=cpu::MSR_HV_STIMER3_COUNT => {
            let idx = (index - cpu::MSR_HV_STIMER0_CONFIG) as usize / 2;
            let hv = vcpu_state(s.vcpu as usize);
            if index & 1 == 0 {
                atomic(&raw const hv.stimer_config[idx]).store(val, Relaxed);
            } else {
                atomic(&raw const hv.stimer_count[idx]).store(val, Relaxed);
                let cfg = atomic(&raw const hv.stimer_config[idx]).load(Relaxed);
                if val == 0 {
                    atomic(&raw const hv.stimer_config[idx]).store(cfg & !STIMER_ENABLED, Relaxed);
                } else if cfg & STIMER_AUTO_ENABLE != 0 {
                    atomic(&raw const hv.stimer_config[idx]).store(cfg | STIMER_ENABLED, Relaxed);
                }
            }
            arm_stimer(s, idx);
            Ok(())
        }
        _ => Err(GP),
    }
}

const HV_TLB_MAX_PAGES: u64 = 256;
const VA_FLAG_GLOBAL: u64 = 1 << 0;
const VA_FLAG_ALL_SPACES: u64 = 1 << 1;
const VA_FLAG_HAS_RANGES: u64 = 1 << 2;
const VA_COUNT_SHIFT: u32 = 8;
const VA_POOL_SHIFT: u32 = 16;

fn tlb_of(v: usize) -> &'static HvTlb {
    &vcpu_state(v).tlb
}

pub(super) fn has_pending_tlb(v: u64) -> bool {
    let t = tlb_of(v as usize);
    atomic(&raw const t.req_global).load(SeqCst) > atomic(&raw const t.ack_global).load(Relaxed)
        || atomic(&raw const t.req_nonglobal).load(SeqCst)
            > atomic(&raw const t.ack_nonglobal).load(Relaxed)
        || atomic(&raw const t.va_busy).load(SeqCst) & 7 == 2
}

/// Applies a Hyper-V TLB flush on the current vCPU, scoped by `global`, `all_spaces`, `addr_space`, and optional `ranges`.
fn apply_flush(s: &mut State, global: bool, all_spaces: bool, addr_space: u64, ranges: Option<&[u64]>) {
    let cr3_pa = s.cpu.cr3 & paging::PA_MASK;
    let target_pa = addr_space & paging::PA_MASK;
    let pcide = s.cpu.cr4 & CR4_PCIDE != 0;
    let matches_current = all_spaces || cr3_pa == target_pa;

    if let Some(rs) = ranges {
        if global || matches_current {
            for &entry in rs {
                let base = entry & !0xfff;
                let pages = (entry & 0xfff) + 1;
                for k in 0..pages {
                    super::invlpg(s, base.wrapping_add(k << 12));
                }
            }
        }
        if all_spaces || pcide {
            super::drop_other_slots(s);
        } else if !matches_current {
            super::drop_nonpcid_root(target_pa);
        }
        return;
    }

    if global {
        super::tlb(s, true);
        return;
    }

    if all_spaces {
        super::tlb(s, false);
        super::drop_other_slots(s);
    } else if !pcide {
        if matches_current {
            super::tlb(s, false);
        } else {
            super::drop_nonpcid_root(target_pa);
        }
    } else {
        if matches_current {
            super::tlb(s, false);
        }
        super::drop_other_slots(s);
    }
}

pub(super) fn serve_tlb(s: &mut State) {
    let t = tlb_of(s.vcpu as usize);
    let cur = atomic(&raw const t.va_busy).load(SeqCst);
    if cur & 7 == 2
        && atomic(&raw const t.va_busy)
            .compare_exchange(cur, (cur & !7) | 3, SeqCst, SeqCst)
            .is_ok()
    {
        let tag = cur & !7;
        let meta = atomic(&raw const t.va_meta).load(Relaxed);
        let addr_space = atomic(&raw const t.va_addr_space).load(Relaxed);
        let range0 = atomic(&raw const t.va_range0).load(Relaxed);

        let is_global = meta & VA_FLAG_GLOBAL != 0;
        let all_spaces = meta & VA_FLAG_ALL_SPACES != 0;
        let has_ranges = meta & VA_FLAG_HAS_RANGES != 0;
        let count = ((meta >> VA_COUNT_SHIFT) as usize & 0xff).min(HV_TLB_MAX_RANGES);
        let pool_idx = ((meta >> VA_POOL_SHIFT) as usize & 0xff).min(HV_TLB_POOL_SLOTS - 1);

        let mut ranges = [0u64; HV_TLB_MAX_RANGES];
        if has_ranges {
            if count == 1 {
                ranges[0] = range0;
            } else if count > 1 {
                for (i, dst) in ranges.iter_mut().take(count).enumerate() {
                    *dst = atomic(&raw const global().tlb_pool[pool_idx][i]).load(Relaxed);
                }
            }
        }
        core::sync::atomic::fence(SeqCst);
        atomic(&raw const t.va_busy).store(tag | 4, SeqCst);

        apply_flush(
            s,
            is_global,
            all_spaces,
            addr_space,
            has_ranges.then_some(&ranges[..count]),
        );

        core::sync::atomic::fence(SeqCst);
        atomic(&raw const t.va_busy).store(tag, SeqCst);
    }

    let req_g = atomic(&raw const t.req_global).load(SeqCst);
    let req_ng = atomic(&raw const t.req_nonglobal).load(SeqCst);
    let ack_g = atomic(&raw const t.ack_global).load(Relaxed);
    let ack_ng = atomic(&raw const t.ack_nonglobal).load(Relaxed);
    if ack_g < req_g {
        super::tlb(s, true);
        atomic(&raw const t.ack_global).store(req_g, SeqCst);
        if ack_ng < req_ng {
            atomic(&raw const t.ack_nonglobal).store(req_ng, SeqCst);
        }
    } else if ack_ng < req_ng {
        super::tlb(s, false);
        super::drop_other_slots(s);
        atomic(&raw const t.ack_nonglobal).store(req_ng, SeqCst);
    }
}

fn flush_targets(
    s: &mut State,
    targets: u64,
    is_global: bool,
    all_spaces: bool,
    addr_space: u64,
    ranges: Option<&[u64]>,
) {
    let me = s.vcpu;
    let addr_space = addr_space & paging::PA_MASK;
    let peers = targets & !(1u64 << me) & natemu_abi::execution::vcpu_mask(s.vcpus);

    // Local vCPU first.
    if targets >> me & 1 != 0 {
        apply_flush(s, is_global, all_spaces, addr_space, ranges);
    }
    if peers == 0 {
        return;
    }

    let mut pool_slot = None;
    let mut effective_ranges = ranges;
    if let Some(rs) = ranges.filter(|rs| rs.len() > 1) {
        for slot in 0..HV_TLB_POOL_SLOTS {
            if atomic(&raw const global().tlb_pool_busy[slot])
                .compare_exchange(0, 1, SeqCst, Relaxed)
                .is_ok()
            {
                for (i, &val) in rs.iter().enumerate() {
                    atomic(&raw const global().tlb_pool[slot][i]).store(val, Relaxed);
                }
                core::sync::atomic::fence(SeqCst);
                pool_slot = Some(slot);
                break;
            }
        }
        if pool_slot.is_none() {
            effective_ranges = None;
        }
    }

    let use_scoped_va = effective_ranges.is_some() || (!is_global && !all_spaces);
    let meta = (if is_global { VA_FLAG_GLOBAL } else { 0 })
        | (if all_spaces { VA_FLAG_ALL_SPACES } else { 0 })
        | if let Some(rs) = effective_ranges {
            VA_FLAG_HAS_RANGES
                | ((rs.len() as u64) << VA_COUNT_SHIFT)
                | ((pool_slot.unwrap_or(0) as u64) << VA_POOL_SHIFT)
        } else {
            0
        };
    let range0 = effective_ranges.and_then(|rs| rs.first().copied()).unwrap_or(0);

    let mut seqs = [0u64; MAX_VCPUS];
    let mut va_gens = [0u64; MAX_VCPUS];
    let mut seq_mask = 0u64;
    let mut va_mask = 0u64;
    let mut pool_peers = 0u64;
    for p in 0..s.vcpus as usize {
        if peers >> p & 1 == 0 {
            continue;
        }
        let t = tlb_of(p);
        if use_scoped_va {
            let cur = atomic(&raw const t.va_busy).load(SeqCst);
            if cur & 7 == 0 {
                let next = (cur & !7).wrapping_add(8);
                if atomic(&raw const t.va_busy)
                    .compare_exchange(cur, next | 1, SeqCst, SeqCst)
                    .is_ok()
                {
                    atomic(&raw const t.va_meta).store(meta, Relaxed);
                    atomic(&raw const t.va_addr_space).store(addr_space, Relaxed);
                    atomic(&raw const t.va_range0).store(range0, Relaxed);
                    atomic(&raw const t.va_busy).store(next | 2, SeqCst);
                    va_gens[p] = next;
                    cache::ask_hv_tlb(p);
                    va_mask |= 1 << p;
                    if pool_slot.is_some() {
                        pool_peers |= 1 << p;
                    }
                    continue;
                }
            }
        }
        let seq = if is_global {
            atomic(&raw const t.req_global).fetch_add(1, SeqCst) + 1
        } else {
            atomic(&raw const t.req_nonglobal).fetch_add(1, SeqCst) + 1
        };
        seqs[p] = seq;
        seq_mask |= 1 << p;
        cache::ask_hv_tlb(p);
    }

    while va_mask != 0 || seq_mask != 0 {
        super::serve_in_barrier(s);
        let mut rem_va = va_mask;
        while rem_va != 0 {
            let p = rem_va.trailing_zeros() as usize;
            let st = atomic(&raw const tlb_of(p).va_busy).load(SeqCst);
            if (st & !7) != va_gens[p] || (st & 7) == 0 {
                va_mask &= !(1 << p);
                pool_peers &= !(1 << p);
            } else if cache::is_host_away(p) {
                va_mask &= !(1 << p);
            }
            rem_va &= rem_va - 1;
        }
        let mut rem_seq = seq_mask;
        while rem_seq != 0 {
            let p = rem_seq.trailing_zeros() as usize;
            let ack = if is_global {
                atomic(&raw const tlb_of(p).ack_global).load(SeqCst)
            } else {
                atomic(&raw const tlb_of(p).ack_nonglobal).load(SeqCst)
            };
            if ack >= seqs[p] || cache::is_host_away(p) {
                seq_mask &= !(1 << p);
            }
            rem_seq &= rem_seq - 1;
        }
        if va_mask != 0 || seq_mask != 0 {
            core::hint::spin_loop();
        }
    }

    if let Some(slot) = pool_slot {
        let mut rem_pool = pool_peers;
        while rem_pool != 0 {
            let p = rem_pool.trailing_zeros() as usize;
            let t = tlb_of(p);
            let g = va_gens[p];
            if is_global {
                atomic(&raw const t.req_global).fetch_add(1, SeqCst);
            } else {
                atomic(&raw const t.req_nonglobal).fetch_add(1, SeqCst);
            }
            cache::ask_hv_tlb(p);
            if let Err(cur) = atomic(&raw const t.va_busy).compare_exchange(g | 2, g, SeqCst, SeqCst)
            {
                if cur == (g | 3) {
                    while atomic(&raw const t.va_busy).load(SeqCst) == (g | 3) {
                        core::hint::spin_loop();
                    }
                }
            }
            rem_pool &= rem_pool - 1;
        }
        atomic(&raw const global().tlb_pool_busy[slot]).store(0, SeqCst);
    }
}

#[inline(never)]
pub(super) fn hypercall_regs(s: &mut State, rcx: u64, rdx: u64, r8: u64) -> u64 {
    let code = (rcx & 0xffff) as u16;
    let fast = (rcx >> 16) & 1 != 0;
    match code {
        cpu::HVCALL_FLUSH_VIRTUAL_ADDRESS_SPACE => {
            if fast || (rdx & 7) != 0 {
                return cpu::HV_STATUS_INVALID_HYPERCALL_INPUT;
            }
            let Some(p) = guest_ram().range(rdx, 24) else {
                return cpu::HV_STATUS_INVALID_PARAMETER;
            };
            let (addr_space, flags, proc_mask) = unsafe {
                (
                    (p as *const u64).read_volatile(),
                    (p.add(8) as *const u64).read_volatile(),
                    (p.add(16) as *const u64).read_volatile(),
                )
            };
            stat_inc(HV_STAT_TLB_SPACE);
            let all_spaces = flags & cpu::HV_FLUSH_ALL_VIRTUAL_ADDRESS_SPACES != 0;
            let global = flags & cpu::HV_FLUSH_NON_GLOBAL_MAPPINGS_ONLY == 0;
            let targets = if flags & cpu::HV_FLUSH_ALL_PROCESSORS != 0 {
                natemu_abi::execution::vcpu_mask(s.vcpus)
            } else {
                proc_mask
            };
            flush_targets(s, targets, global, all_spaces, addr_space, None);
            cpu::HV_STATUS_SUCCESS
        }
        cpu::HVCALL_FLUSH_VIRTUAL_ADDRESS_LIST => {
            if fast {
                return cpu::HV_STATUS_INVALID_HYPERCALL_INPUT;
            }
            if (rdx & 7) != 0 {
                return cpu::HV_STATUS_INVALID_ALIGNMENT;
            }
            let rep_count = (rcx >> 32) & 0xfff;
            let rep_start = (rcx >> 48) & 0xfff;
            if rep_start >= rep_count || 24 + rep_count * 8 > 4096 {
                return cpu::HV_STATUS_INVALID_HYPERCALL_INPUT;
            }
            let Some(p) = guest_ram().range(rdx, 24 + rep_count * 8) else {
                return cpu::HV_STATUS_INVALID_PARAMETER;
            };
            let (addr_space, flags, proc_mask) = unsafe {
                (
                    (p as *const u64).read_volatile(),
                    (p.add(8) as *const u64).read_volatile(),
                    (p.add(16) as *const u64).read_volatile(),
                )
            };
            stat_inc(HV_STAT_TLB_LIST);
            let all_spaces = flags & cpu::HV_FLUSH_ALL_VIRTUAL_ADDRESS_SPACES != 0;
            let is_global = flags & cpu::HV_FLUSH_NON_GLOBAL_MAPPINGS_ONLY == 0;
            let extended = flags & cpu::HV_FLUSH_USE_EXTENDED_RANGE_FORMAT != 0;
            let targets = if flags & cpu::HV_FLUSH_ALL_PROCESSORS != 0 {
                natemu_abi::execution::vcpu_mask(s.vcpus)
            } else {
                proc_mask
            };
            let count = rep_count - rep_start;
            let mut total_pages = 0u64;
            let mut ranges = [0u64; HV_TLB_MAX_RANGES];
            if !extended && count <= HV_TLB_MAX_RANGES as u64 {
                for i in 0..count as usize {
                    let entry = unsafe {
                        (p.add(24 + (rep_start as usize + i) * 8) as *const u64).read_volatile()
                    };
                    ranges[i] = entry;
                    total_pages = total_pages.saturating_add((entry & 0xfff) + 1);
                }
            }
            if !extended && count <= HV_TLB_MAX_RANGES as u64 && total_pages <= HV_TLB_MAX_PAGES {
                atomic(&raw const global().stats[HV_STAT_TLB_INVLPG_PAGES])
                    .fetch_add(total_pages, Relaxed);
                flush_targets(
                    s,
                    targets,
                    is_global,
                    all_spaces,
                    addr_space,
                    Some(&ranges[..count as usize]),
                );
            } else {
                flush_targets(s, targets, is_global, all_spaces, addr_space, None);
            }
            (rep_count << 32) | cpu::HV_STATUS_SUCCESS
        }
        cpu::HVCALL_NOTIFY_LONG_SPIN_WAIT => {
            stat_inc(HV_STAT_SPIN_WAITS);
            core::hint::spin_loop();
            cpu::HV_STATUS_SUCCESS
        }
        cpu::HVCALL_SEND_IPI => {
            let (vector, mask) = if fast {
                (rdx & 0xffff_ffff, r8)
            } else {
                if (rdx & 7) != 0 {
                    return cpu::HV_STATUS_INVALID_ALIGNMENT;
                }
                let Some(p) = guest_ram().range(rdx, 16) else {
                    return cpu::HV_STATUS_INVALID_PARAMETER;
                };
                unsafe {
                    (
                        (p as *const u64).read_volatile() & 0xffff_ffff,
                        (p.add(8) as *const u64).read_volatile(),
                    )
                }
            };
            if !(16..=255).contains(&vector) {
                return cpu::HV_STATUS_INVALID_PARAMETER;
            }
            stat_inc(HV_STAT_IPI_CALLS);
            lapic::hv_send_fixed_mask(s, vector, mask);
            cpu::HV_STATUS_SUCCESS
        }
        _ => {
            stat_inc(HV_STAT_OTHER_HYPERCALLS);
            cpu::HV_STATUS_INVALID_HYPERCALL_CODE
        }
    }
}

pub(super) fn hypercall_msr() -> u64 {
    atomic(&raw const global().hypercall).load(SeqCst)
}

/// Checks whether a CPL-0 `#UD` occurred at offset 0 of the enabled Hyper-V hypercall page;
/// if so, executes the hypercall and advances `RIP` past `ud2` onto `ret`.
pub(super) fn try_hypercall(s: &mut State) -> bool {
    let hc = hypercall_msr();
    if hc & 1 == 0 {
        return false;
    }
    let mut tables = GuestTables::new(guest_ram());
    let Ok(t) = paging::walk(&mut tables, controls(s), s.cpu.rip, Access::Fetch, false) else {
        return false;
    };
    if t.gpa != (hc & !0xfff) {
        return false;
    }
    s.cpu.gpr[0] = hypercall_regs(s, s.cpu.gpr[1], s.cpu.gpr[2], s.cpu.gpr[8]);
    true
}
