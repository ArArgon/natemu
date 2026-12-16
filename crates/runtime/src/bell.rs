//! Shared sample bell handler (EL0 profiler in `profile` builds and Tier-0 promotion selector across all builds).
//! Active bell state (`bell_intid`, `bell_held`, `bell_ready`) lives in per-vCPU `cache::Control` so ordinary, `profile`,
//! and `pcid-study` builds all share one bell source without reserving `PCID_STUDY` outside `profile` builds.
#[cfg(all(feature = "profile", feature = "pcid-study"))]
compile_error!("`profile` and `pcid-study` both use the study part of the lookup area (`cache::PCID_STUDY`)");

use crate::cache;
use natemu_abi::NativeFrame;

/// The GIC CPU interface's registers (enabled at start).
pub struct Gic;
impl natemu_abi::sample::Gic for Gic {
    #[inline(always)]
    fn signalled(&mut self) -> bool {
        let isr: u64;
        // SAFETY: reads the pending-interrupt status.
        unsafe { core::arch::asm!("isb", "mrs {}, isr_el1", out(reg) isr) };
        isr & 1 << 7 != 0
    }
    #[inline(always)]
    fn acknowledge(&mut self) -> u64 {
        let intid: u64;
        // SAFETY: ICC_IAR1_EL1.
        unsafe { core::arch::asm!("mrs {i}, S3_0_C12_C12_0", i = out(reg) intid) };
        intid
    }
    #[inline(always)]
    fn end(&mut self, intid: u64) {
        // SAFETY: ICC_EOIR1_EL1.
        unsafe { core::arch::asm!("msr S3_0_C12_C12_1, {i}", "isb", i = in(reg) intid) };
    }
}

/// This vCPU's bell state in per-vCPU `cache::Control`.
pub struct Bells;
impl natemu_abi::sample::Bells for Bells {
    #[inline(always)]
    fn bell(&self) -> u64 {
        cache::control().bell_intid
    }
    #[inline(always)]
    fn held(&mut self) -> Option<u64> {
        let c = cache::control();
        let h = c.bell_held;
        if h == 0 {
            return None;
        }
        c.bell_held = 0;
        Some(h - 1)
    }
    #[inline(always)]
    fn hold(&mut self, intid: u64) {
        cache::control().bell_held = intid + 1;
    }
    #[inline(always)]
    fn in_wait(&mut self) {
        #[cfg(feature = "profile")]
        on::in_wait();
    }
}

#[cfg(feature = "profile")]
mod on {
    use crate::cache;
    use core::sync::atomic::{
        AtomicU64,
        Ordering::{Acquire, Relaxed},
    };
    use natemu_abi::NativeFrame;
    use natemu_abi::execution::cache::{DETACHED, PCID_STUDY, PIC, STEP, TAIL_FLAG, TIER0};
    use natemu_abi::sample::{self as sm, BlockView, Head, Places, Ring};

    fn word(offset: usize) -> &'static AtomicU64 {
        // SAFETY: this vCPU's study part (its head), shared with the host word by word.
        unsafe { AtomicU64::from_ptr(cache::lookup_area::<u64>(PCID_STUDY + offset)) }
    }
    fn add(offset: usize) {
        word(offset).store(word(offset).load(Relaxed) + 1, Relaxed);
    }
    fn ring() -> Ring {
        // SAFETY: the study part holds the head and the ring (`natemu_abi::sample::BYTES`); this resident writes it alone.
        unsafe { Ring::at(cache::lookup_area::<u8>(PCID_STUDY)) }
    }
    const BELLS: usize = core::mem::offset_of!(Head, bells);
    const IN_WAIT: usize = core::mem::offset_of!(Head, bells_in_wait);
    const UNKNOWN: usize = core::mem::offset_of!(Head, unknown_calls);

    #[inline(always)]
    fn profile_active() -> bool {
        // SAFETY: `Control::profile_active` is a single host-written u64 word in this vCPU's lookup control page.
        unsafe { AtomicU64::from_ptr(&raw mut cache::control().profile_active) }.load(Acquire) != 0
    }

    pub(super) fn in_wait() {
        if word(sm::HEAD_MAGIC).load(Relaxed) == sm::MAGIC && profile_active() {
            add(IN_WAIT);
        }
    }

    /// The code cache and guest RAM, as `sample::record` asks them.
    struct Here;
    impl Places for Here {
        fn block(&self, pc: u64) -> Option<BlockView> {
            cache::block_at(pc).map(|b| {
                let offset = cache::native_offset(b, pc);
                let id = cache::try_id_of(b).unwrap_or(0);
                let class = if b.flags & STEP != 0 {
                    sm::CLASS_STEP
                } else if b.flags & TAIL_FLAG != 0 {
                    sm::CLASS_TAIL
                } else if b.hot_size != 0 {
                    sm::CLASS_SPLIT
                } else if b.flags & TIER0 != 0 {
                    sm::CLASS_TIER0
                } else if b.flags & PIC != 0 {
                    sm::CLASS_PIC
                } else {
                    sm::CLASS_FEXC
                };
                BlockView {
                    rip: b.rip,
                    context: b.context,
                    frame: b.source_gpa[0],
                    offset: offset as i64,
                    id,
                    class,
                    detached: b.flags & DETACHED != 0,
                    hot: offset != pc.wrapping_sub(cache::block_code_va(b)),
                    step: b.flags & STEP != 0,
                    dead: cache::is_dead(b),
                }
            })
        }
        fn slot_context(&self, k: usize) -> u64 {
            cache::control().slot_contexts[k]
        }
        fn target(&self, rip: u64, context: u64) -> Option<u64> {
            let s = unsafe { &*crate::execution::record() };
            cache::target_frame_peek(rip, context, |va| crate::execution::answer_peek_state(s, va))
        }
        fn read(&self, gpa: u64, out: &mut [u8; sm::BEFORE]) -> bool {
            crate::execution::guest_ram().copy_out(gpa, out)
        }
        fn store_epoch(&self) -> u64 {
            cache::store_epoch()
        }
    }

    /// A trip out of generated code begins (`finish`, the first Rust every gate calls): the stretch it ends (the last
    /// resume to now) is kept at `HEAD_STRETCHES`, among which a bell taken from generated code finds its ring time
    /// (`sample::record`). Taken after the gate's register save, so a few tens of nanoseconds late: a ring in that window
    /// is counted EL0 with no place rather than resident.
    #[inline(always)]
    pub fn left() {
        let now: u64;
        // SAFETY: reads the virtual counter.
        unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) now, options(nomem, nostack, preserves_flags)) };
        ring().left(now);
    }

    pub(super) fn start() {
        word(sm::HEAD_MAGIC).store(sm::MAGIC, Relaxed);
    }

    pub(super) fn record_sample(frame: &NativeFrame, elr: u64, t0: u64) {
        if word(sm::HEAD_MAGIC).load(Relaxed) != sm::MAGIC || !profile_active() {
            return;
        }
        add(BELLS);
        let d0 = u64::from_le_bytes(frame.q[0][..8].try_into().unwrap_or([0; 8]));
        let s = sm::record(
            word(sm::HEAD_RING_TIME).load(Relaxed),
            &ring().stretches(),
            t0,
            cache::control().flushes,
            elr,
            frame.x[0],
            d0,
            &Here,
        );
        if s.place == sm::DISPATCH && s.flags >> sm::CALL_SHIFT & 3 == sm::CALL_UNKNOWN {
            add(UNKNOWN);
        }
        ring().push(s.encode());
    }
}

#[cfg(not(feature = "profile"))]
mod off {
    #[inline(always)]
    pub fn left() {}
}

#[cfg(not(feature = "profile"))]
pub use off::left;
#[cfg(feature = "profile")]
pub use on::left;

/// At the resident's start: from now on the host may ring this vCPU's bell.
pub fn start() {
    cache::control().bell_ready = 1;
    #[cfg(feature = "profile")]
    on::start();
}

/// `intid` is this vCPU's sample bell.
#[inline(always)]
pub fn is(intid: u64) -> bool {
    natemu_abi::sample::is_bell(cache::control().bell_intid, intid)
}

fn hot_page_sample(elr: u64) -> bool {
    let b = cache::block_at(elr);
    let gens_live = b.is_some_and(cache::gens_live);
    let c = cache::control();
    let Some((frame, sampled_gen, is_tier0)) = crate::cache_s1::hot_page_sample_gate_in(
        c.promotion,
        c.multiblock,
        cache::is_dispatch_pc(elr),
        natemu_abi::execution::probe::at(cache::head_pc(elr)).is_some(),
        b,
        gens_live,
    ) else {
        return false;
    };
    cache::record_hot_page_sample(frame, sampled_gen, is_tier0)
}

fn nominate_sample(elr: u64) -> bool {
    use natemu_abi::execution::cache::store;
    if !matches!(
        cache::control().promotion,
        store::PROMOTION_IDENTICAL | store::PROMOTION_FEXC
    ) {
        return false;
    }
    let b = cache::block_at(elr);
    let owner_id = b.and_then(cache::try_id_of);
    let (block_entry, running_rip, gens_live, slot_word) = match b {
        Some(blk) => (
            cache::block_entry(blk),
            cache::running_rip(blk),
            cache::gens_live(blk),
            if blk.code_size >= natemu_abi::execution::ENTRY_OFFSET + 4 {
                cache::word(u64::from(blk.code) + u64::from(natemu_abi::execution::ENTRY_OFFSET))
            } else {
                0
            },
        ),
        None => (0, 0, false, 0),
    };
    match crate::cache_s1::nomination_gate_in(
        cache::control().promotion,
        cache::is_dispatch_pc(elr),
        natemu_abi::execution::probe::at(cache::head_pc(elr)).is_some(),
        b,
        owner_id,
        elr,
        block_entry,
        running_rip,
        gens_live,
        slot_word,
    ) {
        crate::cache_s1::NominationGate::DetachedHit => {
            cache::control().promotion_stats.detached_samples += 1;
            false
        }
        crate::cache_s1::NominationGate::Excluded => false,
        crate::cache_s1::NominationGate::Eligible { owner_id, rip, context, is_pic } => {
            let can_nominate = cache::can_reach_owner_from_current_chunk(b.unwrap());
            let epoch = cache::store_epoch();
            cache::record_sample_nomination(owner_id, epoch, rip, context, is_pic, can_nominate)
        }
    }
}

/// Handles one sample bell interrupt at `elr`/`t0`: records profile sample (if `profile` build) and updates promotion
/// selection (`identical`/`fexc` or Stage 1 `hot-page`), returning `true` only when a boundary exit (`Ring::Promote`)
/// is requested.
pub fn sample(frame: &NativeFrame, elr: u64, t0: u64) -> bool {
    #[cfg(feature = "profile")]
    on::record_sample(frame, elr, t0);
    #[cfg(not(feature = "profile"))]
    let _ = (frame, t0);
    match cache::control().promotion {
        natemu_abi::execution::cache::store::PROMOTION_HOT_PAGE => hot_page_sample(elr),
        natemu_abi::execution::cache::store::PROMOTION_IDENTICAL
        | natemu_abi::execution::cache::store::PROMOTION_FEXC => nominate_sample(elr),
        _ => false,
    }
}

/// In a wait, with an interrupt signalled: every pending sample bell taken and counted; false when another interrupt is
/// pending (held for `acknowledge`). Fast path when `bell_intid == 0`.
#[inline(always)]
pub fn bells_only() -> bool {
    cache::control().bell_intid != 0 && natemu_abi::sample::bells_only(&mut Gic, &mut Bells)
}

/// `wfi` until something other than a sample bell ended it (each bell taken and counted).
#[inline(always)]
pub fn wfi() {
    loop {
        // SAFETY: waits for an interrupt (masked at EL1: it only wakes the PE); no memory effect.
        unsafe { core::arch::asm!("dsb sy", "wfi") };
        if cache::control().bell_intid == 0
            || !(natemu_abi::sample::Gic::signalled(&mut Gic) && bells_only())
        {
            return;
        }
    }
}
