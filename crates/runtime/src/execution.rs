//! Block execution in the resident (`natemu_abi::execution`): find the block
//! for the banked RIP in the code cache ([`cache`]) or walk its fetch, mark its
//! pages as code (shooting down peers' writable shadows of them), ask the host for
//! it and place it, enter it from the state bank, take exits the dispatcher
//! (`gates.S` `dispatch_template`, run from the code area) cannot resolve back into the bank, and serve
//! shadow misses at the recorded access sites of the block holding the faulting
//! PC by walking the guest tables and retrying the same instruction. A write to a
//! page holding translations drops that page's blocks first, or, when the running
//! block came from that page, runs the writing instruction alone in the slot
//! (self-modifying code, [`code_written`]). Literal exits
//! enter the linker (`svc #LINK`), which finds their target the same way
//! and links the exit to it. A miss at a system instruction (every block ends before one) gets the host's decode of
//! it instead of a block, which the resident keeps in the code cache like a block of those bytes (K2: decoded once per
//! translation, later runs make no host exit) and executes as a transaction ([`system`]). Also the 128/64 division
//! generated code asks for with `svc #DIV_U/DIV_S`. Generated code runs at EL0 and reaches the resident only by
//! exceptions (`svc`, check stubs, aborts, traps, interrupts); it reads and writes no emulator data, and the hardware
//! enforces it: every private page is EL1-only except the code area, which EL0 may only execute. Interrupts are doorbells (a host SPI, a
//! peer's SGI): each stops the vCPU precisely at a block boundary ([`interrupted`]) and the resident drains there.
use super::*;
use crate::cache::{self, Block};
use core::sync::atomic::Ordering::SeqCst;
use natemu_abi::execution::cache::{self as area, fast_decline, tail};
use natemu_abi::execution::perf::SysFastDecline;
mod compat;
mod delivery;
mod events;
mod fault_around;
mod fp;
mod gather;
#[cfg(feature = "io-test-hooks")]
mod guard_stop;
mod half;
mod helpers;
mod hv;
mod interpret;
mod lapic;
mod maskmov;
mod mmio;
pub(crate) mod page_record;
#[cfg(feature = "page-study")]
pub(crate) mod page_study;
mod ports;
pub(crate) mod root_cache;
mod rotate;
mod segments;
mod sse;
mod stack;
mod startup;
mod strings;
mod syscalls;
mod watch;
mod x87;
mod xsave;
use delivery::{Event, deliver};
use natemu_abi::{
    code_object::{self as object, Header, Site},
    cpu, cpu_profile,
    execution::*,
    guest_memory::{self, CodePages, CodeWrites, WalkRecorder},
    paging::{self, Access, Fault},
    shadow::{self, READ_ONLY},
    tiny,
};

#[inline(always)]
fn host_cpu() -> &'static cpu::HostCpu {
    // SAFETY: `GLOBAL_VA + area::HOST_CPU` is 64-byte aligned, mapped EL1 RW inside `GLOBAL_VA`,
    // and written once by the host before any vCPU runs (read-only during execution).
    unsafe { &*((area::GLOBAL_VA + area::HOST_CPU as u64) as *const cpu::HostCpu) }
}

unsafe extern "C" {
    fn enter_allocated(frame: *const NativeFrame, pc: u64, spsr: u64, alignment: u64) -> !;
    fn resume_exception(frame: *const NativeFrame, pc: u64, spsr: u64, alignment: u64) -> !;
    fn dispatch_template();
    fn dispatch_template_end();
}
/// The dispatcher's code (copied into the code area); its last word is its `svc #MISS`.
fn dispatcher() -> &'static [u8] {
    let (start, end) = (
        dispatch_template as *const u8,
        dispatch_template_end as *const u8,
    );
    unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
}

/// Guest-physical RAM `[0, R)` less the legacy hole (`LEGACY_HOLE`), through the resident's alias (M1: R is the VM's,
/// `Control::ram_bytes`, set by the host).
pub(crate) fn guest_ram() -> GuestRam {
    unsafe { natemu_abi::execution::guest_ram(cache::control().ram_bytes, GUEST_RAM_VA) }
}
/// Guest RAM and the firmware image (M2 Part 2, docs/restructure/firmware-mode.md: `Control::firmware_bytes`, none when 0),
/// for the boot-time interpreter, which reads and fetches both as memory (and drops its stores to the image itself). The
/// translator's paths keep [`guest_ram`] and reach the image only where a page is not RAM ([`mmio::rom`]).
pub(crate) fn ram_and_rom() -> GuestRam {
    let c = cache::control();
    unsafe { natemu_abi::execution::guest_memory(c.ram_bytes, c.firmware_bytes, GUEST_RAM_VA) }
}
/// [`ram_and_rom`] and the legacy ROM range (platform-devices plan, `Control::legacy_rom`: [`mmio::rom`]), the interpreter's
/// data: what it reads (its fetches keep [`ram_and_rom`]: nothing runs from that range). The host never sets the range
/// with a firmware image, so the regions are four at most.
pub(crate) fn ram_and_roms() -> GuestRam {
    let (start, end) = cache::control().legacy_rom;
    let m = ram_and_rom();
    if start == end {
        m
    } else {
        // SAFETY: the hole's part of the alias's low span backs the range for the VM's life.
        unsafe { m.and(start, end - start, GUEST_RAM_VA + start) }
    }
}
/// EL0t, IRQs unmasked (the doorbell), D, A and F masked; NZCV is or-ed in. The resident itself runs with DAIF masked.
const BLOCK_SPSR: u64 = 0x340;
/// SPSR.M of generated code (EL0t): every exception the resident serves came from there.
fn from_el0(spsr: u64) -> bool {
    spsr & 0x1f == 0
}
/// The resident's private window (its pages are EL1-only, the code area EL0 execute-only; the guest-RAM alias included)
/// and, above it, the code area's two aliases (the region row) and the store (`cache::store`), then live device
/// memory's alias, with the unmapped addresses between.
const WINDOW: core::ops::Range<u64> = PRIVATE..natemu_abi::execution::LIVE_VA + natemu_abi::execution::MAX_LIVE_BYTES;

pub(crate) fn record() -> *mut State {
    STATE_VA as *mut State
}
#[cfg(feature = "profile")]
pub(crate) fn answer_peek_state(s: &State, va: u64) -> Option<(u64, u32)> {
    page_record::answer_peek(s, va)
}
unsafe fn load() -> State {
    unsafe { read_record(record()) }
}
/// The staged object's header (host-written at a translation reply).
fn staged() -> Header {
    unsafe { read_record(STAGING_VA as *const Header) }
}

/// Stops this vCPU; the host reads `reason` and the record. The host may never resume it, so it first drops every
/// shadow and writable bit unasked (as if serving `SHADOWS`): no peer ever waits on a vCPU that has stopped.
#[track_caller]
fn halt(s: &State, reason: u64) -> ! {
    let mut s = *s; // the one copy, in this frame (callers pass a reference: the resident stack bound)
    // (A link record or word that is not the cache's names nothing of its own: the halting line, for the report.)
    // (Its sites write [0, 0, ELR] or nothing: the line goes in the first word, a stale record's being no use.)
    if reason == stop::BAD_LINK {
        s.native[0] = u64::from(core::panic::Location::caller().line());
    }
    served(&mut s);
    reset_shadows(&mut s);
    // U3: a stopped vCPU runs no code: its armed breakpoints hold up nobody's links (it raises its share again, with
    // the flush, if the host runs it again: `find_from`).
    cache::set_armed(false);
    cache::barrier_leave_halt(s.vcpus as usize);
    s.stop = reason;
    unsafe { write_record(record(), &s) };
    stop(SUCCESS, reason)
}

/// The bank's walk controls ([`Cpu::paging`]) while its code segment is one that runs ([`Cpu::code_mode`]): a 64-bit
/// one, or at CPL 3 a compatibility-mode one (M2 task 3a: 32-bit code with flat segments runs; any other shape takes a
/// #GP before its first instruction, [`find`]); else it stops, `unsupported_mode` for the paging mode or CPL,
/// `unsupported_code_mode` for the code segment (compatibility-mode code at CPL 0). Inlined: out of line (the resident is
/// built for size) it copied the `Control` out through a `memcpy` call even where it is discarded (`set_cpl`, `commit`:
/// each SYSCALL and SYSRET passes through both).
#[inline(always)]
pub(super) fn controls(s: &State) -> paging::Control {
    match (s.cpu.paging(), s.cpu.code_mode()) {
        (Some(c), Some(CodeMode::Bits64)) => c,
        (Some(c), Some(_)) if c.cpl == 3 => c,
        (None, _) => halt(s, stop::UNSUPPORTED_MODE),
        _ => halt(s, stop::UNSUPPORTED_CODE_MODE),
    }
}
/// [`controls`]' check at the end of a system transaction ([`commit`], and [`set_cpl`] inside one), where the controls are
/// not needed: its two returning arms (the compatibility one also zero-extends EAX..EDI); where it halts, M2 Part 2: a state the boot-time interpreter runs is
/// recorded ([`debug::INTERPRET`]) for the next boundary to enter once the transaction has completed, any other halts as
/// there ([`interpret::record`], out of line). Inlined, as [`controls`] is (SYSCALL and SYSRET pass through both callers).
#[inline(always)]
fn ends_in_mode(s: &mut State) {
    match (s.cpu.paging(), s.cpu.code_mode()) {
        (Some(_), Some(CodeMode::Bits64)) => {}
        // A transaction that ends in compatibility code (far JMP, CALL, RET, IRET, SYSRET, SYSEXIT from 64-bit code
        // included) leaves EAX..EDI zero-extended, as [`enter`] and [`bank`] keep them: the resident's own accesses
        // there (POP Sreg, POPA, POPFD) then use ESP, never a 64-bit RSP the transfer kept.
        (Some(c), Some(_)) if c.cpl == 3 => {
            for r in &mut s.cpu.gpr[..8] {
                *r = *r as u32 as u64;
            }
        }
        (None, _) => interpret::record(s, stop::UNSUPPORTED_MODE),
        _ => interpret::record(s, stop::UNSUPPORTED_CODE_MODE),
    }
}

pub unsafe fn start() -> ! {
    crate::perf::start();
    crate::bell::start();
    #[cfg(feature = "page-study")]
    page_study::init();
    cache::read_ctr_el0();
    cache::read_cntfrq_el0();
    tables::init_ram_ipa();
    // PCID stage 2: the launch's shadow slots (the host's `debug.pcid.slots`), everything reset.
    tables::init_slots(cache::control().pcid_slots as usize);
    cache::fast_sys_invalidate_all();
    {
        let c = cache::control();
        if c.pcid_list_max != 0 || c.pcid_subpool != 0 {
            tables::set_limits(c.pcid_list_max as usize, c.pcid_subpool as usize);
        }
    }
    // The entry frame's fields `enter` never writes are zero ([`enter`]).
    unsafe { (*shared()).initial = NativeFrame::ZERO };
    fp::reset();
    let mut s = unsafe { load() };
    let broken = !guest_state_alias_valid(cache::control().guest_state_va)
        || !shadow::pool_pages_valid(cache::control().shadow_pool_pages)
        || s.request != NONE
        || s.vcpu >= s.vcpus
        || s.vcpus as usize > cache::MAX_VCPUS;
    // M2 Part 2: a vCPU that starts in a state the boot-time interpreter runs enters it directly once it is set up (below).
    let interpreted = !broken && s.cpu.interpreted_mode().is_some();
    let unusable = broken || s.cpu.paging().is_none();
    let mode_ok = s.cpu.code_mode() == Some(CodeMode::Bits64)
        || (s.cpu.cpl == 3 && s.cpu.code_mode() == Some(CodeMode::Compat32) && s.cpu.compat_refused().is_none());
    if !interpreted && (unusable || !mode_ok) {
        // Before anything is shadowed or marked (and before the vCPU number is known to be valid). The code segment is
        // named only when all else is usable (as [`controls`]).
        s.stop = if unusable {
            stop::UNSUPPORTED_MODE
        } else {
            stop::UNSUPPORTED_CODE_MODE
        };
        unsafe { write_record(record(), &s) };
        stop(SUCCESS, s.stop)
    }
    // The dispatcher's miss is its last word, where L1 entries branch to.
    if dispatcher().len() + cache::DISPATCH != cache::DISPATCH_MISS + 4 {
        halt(&s, stop::UNSUPPORTED_MODE)
    }
    // The head first: the slots a reset empties are written from it (the lookup binds the current table's, D10).
    if !cache::fill_head(dispatcher()) {
        halt(&s, stop::UNSUPPORTED_MODE)
    }
    cache::fill_probes();
    cache::reset();
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::ready(s.vcpu as usize);
    lapic::init();
    // The GIC CPU interface: system registers on, every priority unmasked, group 1 (the doorbells) enabled.
    unsafe {
        asm!("mrs {t}, S3_0_C12_C12_5", "orr {t}, {t}, #1", "msr S3_0_C12_C12_5, {t}", "isb", // ICC_SRE_EL1.SRE
             "mov {t}, #0xff", "msr S3_0_C4_C6_0, {t}",                                     // ICC_PMR_EL1
             "mov {t}, #1", "msr S3_0_C12_C12_7, {t}", "isb",                                // ICC_IGRPEN1_EL1
             t = out(reg) _);
    }
    // X4: an AP waits for the ACPI mailbox before it first runs; M2 Part 2: an INIT ends that wait (the INIT state, then the
    // wait for a SIPI), and an AP the host left waiting for a SIPI waits for it (each then starts at the SIPI's state).
    if s.mailbox != 0 {
        if !events::wait_mailbox(&mut s) {
            startup::init(&mut s);
        }
    } else if startup::waiting(&s) {
        startup::wait(&mut s);
        // (An INIT that came after the SIPI, before the start's first boundary: taken there, as `startup::init` does.)
        if startup::init_pending(&s) {
            startup::init(&mut s);
        }
    }
    cache::barrier_return(&mut s);
    cache::store_test_start();
    if s.cpu.interpreted_mode().is_some() {
        interpret::run(&mut s)
    }
    unsafe { dispatch(&mut s) }
}

/// Enters the block for `s.cpu.rip`, or steps its first instruction when a write killed it as it was placed.
unsafe fn dispatch(s: &mut State) -> ! {
    loop {
        match unsafe { find(s) } {
            Some((block, _)) => {
                let id = (block.flags & cache::STEP == 0).then(|| cache::id_of(block));
                unsafe { try_enter(s, id) };
            }
            None => step(s),
        }
    }
}
/// Borrow-safe `cache::lookup` wrapper using `WalkCache` for first/second fetch walks.
fn lookup_with_walks(
    s: &mut State,
    rip: u64,
    context: u64,
    walks: &mut WalkCache,
    count_remap: bool,
) -> Option<(&'static Block, u32)> {
    #[cfg(feature = "page-study")]
    let run_lookup = match walks.peek_first_study(s, rip) {
        Ok((gpa0, _)) => cache::has_lookup_candidate(rip, gpa0, context),
        Err(_) => false,
    };
    #[cfg(not(feature = "page-study"))]
    let run_lookup = true;
    if !run_lookup {
        return None;
    }
    #[cfg(feature = "page-study")]
    page_study::block_begin();
    let Ok((gpa0, flags0)) = walks.reval_first(s, rip) else {
        return None;
    };
    let va1 = (rip & !4095).wrapping_add(4096);
    cache::lookup(rip, context, gpa0, count_remap, &mut |snap| {
        // (U6: `execute_match` has just found the candidate's generations live; no second read here.)
        let f1 = if snap.paddr2 == u64::MAX {
            cache::WALK_GLOBAL
        } else {
            match walks.reval_second(s, va1) {
                Ok((g1, f1)) if g1 == snap.paddr2 => f1,
                _ => return cache::Mapped::No,
            }
        };
        cache::Mapped::Yes(leaves(s, [flags0, f1]))
    })
    .ok()
    .flatten()
}
/// The block for `s.cpu.rip`: from the cache (L2; L1 was probed by the fast dispatcher), else asks the host for it and
/// places it. Pending invalidations are taken first, and again after placing. A write that raced the block's fetch (a
/// peer's, or this vCPU's own fetch walk writing an A bit into it) killed it, cleared this vCPU's mark of a source page
/// (its post may have been drained before the block existed, in [`mark`]'s wait) or flushed the cache during the miss:
/// the block, if still live, is then killed, and `None` says to step the instruction instead (re-dispatching could
/// starve under a peer rewriting the page on every fetch; the step always runs one instruction). This keeps the
/// invariant that every live block's source pages carry this vCPU's mark, unless a write since cleared it, which then
/// either posted the page to this vCPU (a peer's) or invalidates its blocks at once (its own, [`code_written`]). A
/// system instruction at the RIP is executed ([`system`]) and the search goes on at the next RIP (so the block found
/// may be for a later RIP than the one asked for).
#[inline(always)]
unsafe fn find(s: &mut State) -> Option<(&'static Block, u32)> {
    unsafe { find_from(s, false, None) }
}
/// S4a forward progress (D14, 5.2's open question): a guest instruction's lookup gets one store reclamation, its own or
/// a peer's. A full store asks for the VM-wide barrier and reclaims (preclaiming a chunk for this vCPU when it leads);
/// a second `Full`, or another lost epoch ([`lost_epoch`]), takes the private step slot ([`step_here`]) instead, which
/// runs the instruction without placing into the store. So a requester that loses the freed space to its peers, or
/// whose pooled answer's validation keeps losing the epoch to their reclamations, still completes the instruction.
fn handle_store_full(s: &mut State, full_retries: &mut u32, preclaim: u8) -> bool {
    cache::control().store_full_retries += 1;
    if *full_retries == 0 {
        cache::control().capacity_flushes += 1;
        flush_with_preclaim(s, preclaim);
        *full_retries = 1;
        #[cfg(feature = "io-test-hooks")]
        crate::io_test::point(
            s.vcpu as usize,
            natemu_abi::execution::cache::io_test::AFTER_STORE_RETRY,
        );
        return true;
    }
    // (The freed space went to a peer, or the epoch was already lost once.)
    cache::control().store_contended_retries += 1;
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(
        s.vcpu as usize,
        natemu_abi::execution::cache::io_test::BEFORE_STORE_FALLBACK,
    );
    cache::control().store_full_fallbacks += 1;
    cache::control().reset_cause = 0; // (no reset follows this one)
    false
}
/// A lookup's epoch lost to a reclamation (`ReuseOutcome::Flushed`: a pooled answer's validation or a copy saw the
/// generation change): it counts against [`handle_store_full`]'s per-instruction budget, so the first is
/// retried and the next takes the step slot (`false`).
fn lost_epoch(full_retries: &mut u32) -> bool {
    let c = cache::control();
    if *full_retries == 0 {
        *full_retries = 1;
        c.store_lost_retries += 1;
        return true;
    }
    c.store_lost_fallbacks += 1;
    false
}
/// [`find`]; `after_system`: the search goes on right after a system instruction run outside it ([`sys_fast`]), so a
/// system instruction found first is counted as chained (`perf`), as `find` counts it.
unsafe fn find_from(
    s: &mut State,
    after_system: bool,
    mut carry_walks: Option<(u64, u64, u64, u64, u64, u64, WalkCache)>,
) -> Option<(&'static Block, u32)> {
    let mut full_retries: u32 = 0;
    #[cfg(feature = "perf")]
    let mut chained = after_system;
    #[cfg(not(feature = "perf"))]
    let _ = after_system;
    loop {
        if s.cpu.seg[SREG_CS].attributes & ATTR_L == 0 {
            // M2 task 3a: EIP is 32 bits. A computed branch's target is its register whole in FEX's 32-bit code, upper
            // half included (nonzero after a POP at FFFF_FFFCH, or an access made again at a wrapped address,
            // [`access_aborted`]), and a system instruction's end may pass 4 GiB ([`commit`]).
            s.cpu.rip &= 0xffff_ffff;
        }
        io_checkpoint(s);
        take_invalidations(s);
        // U3: what cuts this vCPU's blocks and nobody else's: an armed instruction breakpoint (its share of the VM's
        // count, lowered while it was stopped), its stop RIP and the host's fences (published for every linker). Each
        // is made known first, then a VM-wide flush takes the direct links made before.
        {
            let armed = s.cpu.dr[5] & DR7_ENABLES != 0 && s.cpu.code_breakpoints().next().is_some();
            let rearmed = armed && cache::control().bp_armed == 0;
            cache::set_armed(armed);
            // (New limits with no blocks or direct links placed yet under the old ones need no flush: the first run's own.)
            if (cache::publish_limits(s.stop_at) && (cache::direct_links_made() || cache::has_blocks())) || rearmed {
                cache::control().reset_cause = area::unified::RESET_BREAKPOINT as u64 + 1;
                flush(s);
            }
        }
        // X3: the LAPIC timer's expiries due by now (its virtual-timer doorbell only stopped the vCPU).
        lapic::poll(s);
        // S4 (one test on the common path): a pending trap, TF or an armed breakpoint.
        let debugging = s.debug & debug::TRAP != 0
            || s.cpu.rflags & RFLAGS_TF != 0
            || s.cpu.dr[5] & DR7_ENABLES != 0;
        // S4: a trap-class #DB owed by the instruction that just completed comes first (Table 7-2 class 4).
        if debugging && trap_due(s) {
            continue;
        }
        // X2: the events this boundary may take; an event a shadow alone blocks waits for exactly one more instruction,
        // run alone (never cached or linked: the linker does not link to the step block).
        let held = s.debug & debug::TRAP; // (a data trap a MOV SS shadow holds)
        let shadowed = events::take(s);
        // S4: an event's frame store that met a data breakpoint: its trap comes before the handler's first instruction.
        if s.debug & debug::TRAP != held {
            continue;
        }
        // S4: an armed instruction breakpoint at RIP (Table 7-2 class 7).
        if debugging && code_break(s) {
            continue;
        }
        // M2 task 3a: compatibility-mode code this boundary would run that translated code cannot run right (a 16-bit or
        // non-flat segment, not a null one, [`Cpu::compat_refused`]): #GP(that selector) here, where the code identity is
        // chosen, whatever loaded the segments (IRET, SYSRET, a segment load in 32-bit code): the recorded deviation.
        // After the traps the last instruction owes and the events this boundary takes (they come before the next
        // instruction's faults), before anything is fetched or compiled for it.
        if s.cpu.seg[SREG_CS].attributes & ATTR_L == 0
            && let Some(selector) = s.cpu.compat_refused()
        {
            deliver(s, Event::Exception([13, u64::from(selector & 0xfffc), 0]));
            continue;
        }
        // S4: under TF the instruction runs alone and owes a single-step trap when it completes (SDM Vol.3 18.3.1.4).
        let traced = s.cpu.rflags & RFLAGS_TF != 0;
        // (A data breakpoint trap held by a MOV SS shadow waits for exactly one more instruction, SDM Vol.3 7.15 #DB.)
        if shadowed || traced || s.debug & debug::TRAP != 0 {
            s.debug = s.debug & !debug::STEP | if traced { debug::STEP } else { 0 };
            if traced {
                cache::control().debug_steps += 1;
            } else {
                s.shadow_steps += 1;
            }
            let cache_sys = !traced && s.debug & debug::TRAP == 0;
            match unsafe { step_here(s, cache_sys, true) } {
                Some(block) => return Some((block, 0)),
                None => continue,
            }
        }
        let context = s.cpu.code_context();
        cache::select_l1(context);
        if cache::control().promotion != 0 && cache::service_hot_page_queue() {
            carry_walks = None;
            cache::select_l1(context);
        }
        let missed = s.generation;
        let (tlb_epoch, invlpg_serial) = {
            let c = cache::control();
            (c.epoch, c.invlpg_serial)
        };
        let mut walks = carry_walks
            .take()
            .filter(|&(r, c, cr3, g, ep, inv, _)| {
                crate::cache_s1::carry_walk_current(
                    (r, c, cr3, g, ep, inv),
                    (s.cpu.rip, context, s.cpu.cr3, missed, tlb_epoch, invlpg_serial),
                )
            })
            .map_or_else(WalkCache::new, |(_, _, _, _, _, _, w)| w);
        let p = crate::perf::enter(crate::perf::LOOKUP);
        let found = if s.cpu.rip == s.stop_at {
            None
        } else {
            lookup_with_walks(s, s.cpu.rip, context, &mut walks, true)
        };
        crate::perf::leave(p);
        let (block, block_walked) = match found {
            // K2: a system instruction's decode, kept when it was translated: executed with no host exit.
            Some((b, _)) if b.flags & cache::SYSTEM != 0 => {
                // (U2: a decode kept by any vCPU, used only once this vCPU holds its frames' marks.)
                let i = cache::system_of(b);
                match admit(s, cache::id_of(b), s.cpu.rip, missed, true) {
                    cache::Admit::Yes => {}
                    cache::Admit::Flushed => continue,
                    cache::Admit::Stale => return None,
                }
                s.l2_hits += 1;
                #[cfg(feature = "perf")]
                {
                    cache::control().system_chained += chained as u64;
                    chained = true;
                }
                cache::control().guard_dead_stub = 0;
                match unsafe { executed(s, i) } {
                    Some(block) => return Some((block, 0)),
                    None => continue,
                }
            }
            Some(pair) => {
                s.l2_hits += 1;
                pair
            }
            None => {
                let outcome = if s.cpu.rip == s.stop_at {
                    ReuseOutcome::Ask(unsafe { request_with_walks(s, REQUEST_TRANSLATE, &mut walks) })
                } else {
                    unsafe { reused(s, context, missed, &mut walks) }
                };
                match outcome {
                    ReuseOutcome::Ready(copy) => {
                        let copy_id = cache::id_of(copy);
                        let shared = copy.flags & cache::TRANSLATION != 0;
                        if shared && !entered_shared(s, copy_id, missed) {
                            return None;
                        }
                        if cache::control().reuse == cache::REUSE_CHECK && copy.flags & cache::TIER0 == 0 {
                            let target = {
                                let copy = cache::block_by_id(copy_id);
                                if shared && cache::entry_checked(copy, s.cpu.rip) {
                                    None
                                } else if shared {
                                    Some(CheckedTarget::Virtual(cache::virtual_instance(
                                        copy,
                                        s.cpu.rip,
                                        s.source_gpa,
                                        walked(s),
                                    )))
                                } else {
                                    Some(CheckedTarget::Arena(copy_id))
                                }
                            };
                            if let Some(target) = target {
                                if !unsafe { checked(s, target) } {
                                    return None;
                                }
                                if shared {
                                    cache::note_checked(cache::block_by_id(copy_id), s.cpu.rip);
                                }
                            }
                        }
                        let copy = cache::block_by_id(copy_id);
                        let copy_walked = walked(s);
                        let Some(block) = maybe_promote_placed_to_pic(s, copy, copy_walked, missed) else {
                            return None;
                        };
                        (block, copy_walked)
                    }
                    ReuseOutcome::Stale => return None,
                    ReuseOutcome::Flushed => {
                        if lost_epoch(&mut full_retries) {
                            continue;
                        }
                        match unsafe { step_here(s, false, false) } {
                            Some(block) => return Some((block, 0)),
                            None => {
                                full_retries = 0;
                                continue;
                            }
                        }
                    }
                    ReuseOutcome::TooBig => halt(s, stop::BAD_REPLY),
                    ReuseOutcome::Full => {
                        if handle_store_full(s, &mut full_retries, 1) {
                            continue;
                        }
                        match unsafe { step_here(s, false, false) } {
                            Some(block) => return Some((block, 0)),
                            None => {
                                full_retries = 0;
                                continue;
                            }
                        }
                    }
                    ReuseOutcome::Ask(Reply::Block(h)) => {
                        if s.generation != missed {
                            return None;
                        }
                        s.requests += 1;
                        let p = crate::perf::enter(crate::perf::PLACE);
                        let block_walked = walked(s);
                        let placed_epoch = s.generation;
                        let reuse_fences = cache::control().reuse_fences;
                        let page_fenced = |f| natemu_abi::execution::reuse_fenced(h.guest_rip & !4095, true, f);
                        let page_limited = s.cpu.dr[5] & DR7_ENABLES != 0
                            || reuse_fences.iter().any(|&f| page_fenced(f))
                            || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)]);
                        let outcome = cache::place(
                            &h,
                            STAGING_VA as *const u8,
                            context,
                            s.source_gpa,
                            cache::control().fetch_gen,
                            block_walked,
                            s.link_points,
                            s.dispatch_exit,
                            s.rep_exits,
                            s.relocatable != 0,
                            s.sti_first != 0,
                            page_limited,
                            placed_epoch,
                            missed,
                            s,
                        );
                        crate::perf::leave(p);
                        if cache::control().reuse == cache::REUSE_CHECK
                            && cache::control().pic_counts[natemu_abi::pic::count::UNPROVED] != 0
                        {
                            halt(s, stop::REUSE_MISMATCH)
                        }
                        match outcome {
                            cache::PlaceOutcome::Ready(block) => {
                                let block = if block.flags & cache::TRANSLATION != 0 {
                                    if !entered_shared(s, cache::id_of(block), missed) {
                                        unwalk(s);
                                        return None;
                                    }
                                    match cache::shared_at(block, s.cpu.rip, block_walked) {
                                        Ok(shared) => shared,
                                        Err(_) => {
                                            unwalk(s);
                                            return None;
                                        }
                                    }
                                } else {
                                    let Some(block) =
                                        maybe_promote_placed_to_pic(s, block, block_walked, missed)
                                    else {
                                        return None;
                                    };
                                    block
                                };
                                (block, block_walked)
                            }
                            cache::PlaceOutcome::Stale | cache::PlaceOutcome::Flushed => return None,
                            cache::PlaceOutcome::TooBig => halt(s, stop::BAD_REPLY),
                            cache::PlaceOutcome::Full => {
                                if handle_store_full(s, &mut full_retries, 1) {
                                    continue;
                                }
                                match unsafe { step_here(s, false, false) } {
                                    Some(block) => return Some((block, 0)),
                                    None => {
                                        full_retries = 0;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    ReuseOutcome::Ask(Reply::System(instruction)) => {
                        if !matches!(instruction.kind, system::SET_CPL | system::EVENT_HOOK) {
                            if s.generation != missed {
                                return None;
                            }
                            let bytes = if s.source_gpa[1] == u64::MAX {
                                instruction.length
                            } else {
                                instruction.length.max(4097 - (s.cpu.rip & 4095) as u32)
                            };
                            let p = crate::perf::enter(crate::perf::PLACE);
                            let placed_epoch = s.generation;
                            let outcome = cache::place_system(
                                s.cpu.rip,
                                context,
                                s.source_gpa,
                                cache::control().fetch_gen,
                                walked(s),
                                bytes,
                                &instruction,
                                placed_epoch,
                                missed,
                                &mut || {
                                    take_invalidations(s);
                                    s.generation
                                },
                            );
                            crate::perf::leave(p);
                            match outcome {
                                cache::PlaceOutcome::Ready(_) => {}
                                cache::PlaceOutcome::Stale | cache::PlaceOutcome::Flushed => {
                                    return None;
                                }
                                cache::PlaceOutcome::TooBig => halt(s, stop::BAD_REPLY),
                                cache::PlaceOutcome::Full => {
                                    if handle_store_full(s, &mut full_retries, 2) {
                                        continue;
                                    }
                                    match unsafe { step_here(s, false, false) } {
                                        Some(block) => return Some((block, 0)),
                                        None => {
                                            full_retries = 0;
                                            continue;
                                        }
                                    }
                                }
                            }
                        } else {
                            take_invalidations(s);
                            let fetch_gen = cache::control().fetch_gen;
                            if s.generation != missed
                                || cache::gen_wrapped() != 0
                                || s.source_gpa.iter().enumerate().any(|(k, &g)| {
                                    if g == u64::MAX {
                                        return false;
                                    }
                                    let cur = cache::page_gen(g)
                                        .load(core::sync::atomic::Ordering::Acquire);
                                    cur == area::store::GEN_ROLLED || cur != fetch_gen[k]
                                })
                            {
                                return None;
                            }
                        }
                        cache::control().guard_dead_stub = 0;
                        match unsafe { executed(s, instruction) } {
                            Some(block) => return Some((block, 0)),
                            None => continue,
                        }
                    }
                    ReuseOutcome::Ask(Reply::Fault(fault)) => {
                        cache::control().guard_dead_stub = 0;
                        deliver(s, Event::Exception(fault));
                        continue;
                    }
                }
            }
        };
        if block.flags & cache::STI_FIRST != 0
            && (s.cpu.mov_ss | s.sti_shadow != 0
                || s.cpu.rflags & RFLAGS_RF != 0
                || s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
        {
            cache::control().guard_dead_stub = 0;
            system(
                s,
                System {
                    kind: system::STI,
                    length: 1,
                    ..System::NONE
                },
            );
            continue;
        }
        let code_flags = cache::code_of(block).flags;
        let step_for_shadow = s.cpu.rflags & RFLAGS_RF != 0 || s.cpu.mov_ss != 0 || s.sti_shadow != 0;
        if (step_for_shadow && first_test_fires(block))
            || (region_needs_step(s) && code_flags & cache::REGION != 0)
        {
            match unsafe { step_here(s, true, true) } {
                Some(block) => return Some((block, 0)),
                None => continue,
            }
        }
        // U2 (shared-code plan section 4): a peer's block is cut at the peer's limits, not this vCPU's. One whose range
        // holds an armed instruction breakpoint, the stop RIP or a host fence of this vCPU is not used: the instruction
        // runs alone, in the step slot (debugging speed, by design). This vCPU's own are cut at its own already.
        if block.owner != s.vcpu as u32 && debug_refuses(s, s.cpu.rip, block, false) {
            cache::control().unified.refusals_debug += 1;
            match unsafe { step_here(s, false, true) } {
                Some(block) => return Some((block, 0)),
                None => continue,
            }
        }
        // S4: a block at an armed instruction breakpoint is entered only from here, after the check above.
        let id = cache::id_of(block);
        // U2: found or placed, by this vCPU or a peer: entered only once admitted (a write that raced it: the
        // instruction is stepped, as for a placement a write killed).
        match admit(s, id, s.cpu.rip, missed, true) {
            cache::Admit::Yes => {}
            cache::Admit::Flushed => continue,
            cache::Admit::Stale => return None,
        }
        if !at_breakpoint(&s.cpu, s.cpu.rip) {
            cache::fill_l1(s.cpu.rip, id, block_walked);
        }
        return Some((cache::block_by_id(id), block_walked));
    }
}
/// M2 (owner decision, November 2): uncached RAM keeps x86 strong ordering. UC reads and writes are made in program
/// order, none out of order or speculatively (SDM Vol.3 14.3, Table 14-2 "Strong Ordering"; 11.2.5): generated code
/// never reaches UC RAM through a shadow a block keeps running with. A walk finding UC RAM shadows it only for the step
/// block ([`translate`]), so an access to it in any other block runs its instruction alone ([`access_aborted`] steps it
/// from its start: every fault, permission, CPL and data-breakpoint check as for any access), behind a full barrier made
/// before the access is retried there. Generated code runs again from the resident only through [`enter`] (a retry,
/// [`resume`], continues the same instruction), which first ends it here: a second barrier makes the access globally
/// visible before any later one, and the pages so shadowed go. The resident's own accesses to UC RAM
/// (`segments::pages`, [`split`]) are made after a barrier and owe this one too (a split store makes its own).
/// (A page so shadowed writable keeps this vCPU's writable bit until its next shadow reset: a peer marking it as code
/// then asks this vCPU for a reset it need not make, which is conservative.)
fn uncached_end(s: &mut State) {
    let (n, pages, fence) = {
        let c = cache::control();
        (c.uncached_count as usize, c.uncached, c.uncached_fence)
    };
    if n == 0 && fence == 0 {
        return;
    }
    unsafe { asm!("dmb ish") };
    if n > pages.len() {
        reset_shadows(s);
    } else if pages[..n].iter().any(|&va| {
        crate::study::invalidated(va, false);
        tables::unmap(va).is_err()
    }) {
        halt(s, stop::SHADOW)
    }
    let c = cache::control();
    (c.uncached_count, c.uncached_fence) = (0, 0);
}
/// S4: whether `b` starts at an armed instruction breakpoint: it is never linked to nor put in L1 (every entry passes
/// [`find`]'s check).
fn at_breakpoint(c: &Cpu, rip: u64) -> bool {
    c.dr[5] & DR7_ENABLES != 0 && c.code_breakpoints().any(|a| a == rip)
}
/// S4: delivers the trap-class #DB pending at this boundary (`State::debug_trap`), unless a MOV SS shadow holds, which
/// discards a single-step trap (delivery_model A9). True when delivered, or (M2 Part 2) when the interpreter ran.
#[cold]
#[inline(never)]
fn trap_due(s: &mut State) -> bool {
    // M2 Part 2: first the boot-time interpreter, when a transaction left a state only it runs ([`debug::INTERPRET`]).
    if s.debug & debug::INTERPRET != 0 {
        // The re-armable mailbox: a Wakeup a halted AP saw is taken here, at the boundary ([`events::rewake_due`]).
        events::rewake_due(s);
        return interpret::boundary(s);
    }
    let hits = s.debug & debug::TRAP;
    // M2 Part 2: a pending INIT comes before a trap the last instruction owes (Table 7-2: class 3 before class 4) and
    // discards it: `events::take` takes the INIT next.
    if hits == 0 || startup::init_pending(s) {
        return false;
    }
    if s.cpu.mov_ss != 0 {
        s.debug &= !DR6_BS;
        return false;
    }
    cache::control().debug_traps += 1;
    s.debug &= !debug::TRAP;
    let mid_string = s.mid_string != 0;
    debug_exception(
        s,
        hits,
        Event::Debug {
            length: 0,
            mid_string,
        },
    );
    true
}
/// Whether a `cache::REGION` block must fall back to a 1-instruction `step_here` instead of entering directly.
/// Plain `RFLAGS.RF` (set on every `#PF` exception frame before `IRETQ`) with no armed breakpoints/TF/debug, and
/// `sti_shadow` (without `mov_ss`), can enter `REGION` directly; `doorbell` handles any interrupt at an entry
/// `RegionStop` while `shadow_entry`/`rf_entry_pc` is active.
#[inline(always)]
fn region_needs_step(s: &State) -> bool {
    s.cpu.mov_ss != 0
        || (s.cpu.rflags & RFLAGS_RF != 0
            && (s.cpu.dr[5] & DR7_ENABLES != 0
                || s.cpu.rflags & RFLAGS_TF != 0
                || s.debug != 0))
}
/// M2 task 4: whether `block`, entered now, would leave at its first instruction before anything ran: its test of the
/// x87 stack top and tags it was compiled for would miss (the pair in the guest-state page against the test's constant,
/// read from its `orr w0, w1, w0, lsl #8; sub w0, w0, #V`; not found: taken as a miss), or a denormal is pending for
/// its check. The resident does not enter such a block with RF set ([`find_from`]).
fn first_test_fires(block: &Block) -> bool {
    if block.flags & (cache::STEP | cache::SYSTEM) != 0 {
        return false;
    }
    let code = cache::code_of(block);
    let entry_goff = if code.flags & cache::REGION != 0 {
        (block.rip & 0xfff) as u32
    } else {
        0
    };
    let word = |o: u32| cache::logical_word(code, u64::from(o));
    cache::sites(code).iter().filter(|x| x.guest_offset == entry_goff).any(|x| match x.kind {
        // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; the byte lies inside it.
        object::kind::DENORM => unsafe { (FRAME_VA as *const u8).add(frame::DE_PENDING as usize).read_volatile() != 0 },
        object::kind::X87GUESS => {
            let guess = (0..12)
                .map(|k| x.insn_native_offset + 4 * k)
                .take_while(|&o| o + 4 < x.native_offset)
                .find(|&o| word(o) == 0x2a00_2020 && word(o + 4) & 0xffc0_03ff == 0x5100_0000)
                .map(|o| u64::from(word(o + 4) >> 10 & 0xfff));
            // (The two bytes as the test reads them.)
            let byte = |at: u32| unsafe { u64::from((FRAME_VA as *const u8).add(at as usize).read_volatile()) };
            guess != Some(byte(frame::X87_TOP) << 8 | byte(frame::X87_FTW))
        }
        _ => false,
    })
}
/// S4: an armed instruction breakpoint at RIP is a #DB fault before the instruction, unless RF is set or a MOV SS shadow
/// suppresses it (delivery_model A9), or the boundary is between two iterations of a REP string; its frame holds the
/// current RF, 0 (Vol.3 18.3.1.1). True when delivered.
#[cold]
#[inline(never)]
fn code_break(s: &mut State) -> bool {
    // Never between two iterations of a REP string: the instruction has begun (its start was checked, or a MOV SS shadow
    // suppressed the check there; RF may still be 0 after such a suppression or at a port string's element).
    if s.cpu.mov_ss != 0
        || s.mid_string != 0
        || s.cpu.rflags & RFLAGS_RF != 0
        || !s.cpu.code_breakpoints().any(|b| b == s.cpu.rip)
    {
        return false;
    }
    cache::control().code_breaks += 1;
    debug_exception(
        s,
        0,
        Event::Debug {
            length: 0,
            mid_string: false,
        },
    );
    true
}
/// S4: delivers a #DB (`event`) after setting DR6: `hits` (BS) or-ed in, B0..B3 replaced by the breakpoints whose
/// condition RIP meets (enabled or not: the SDM lets the processor report disabled ones, Vol.3 18.2.3, and clear B0..B3
/// at a #DB; pinned QEMU does both). BD, BS and BT stay as they were (sticky).
fn debug_exception(s: &mut State, hits: u64, event: Event) {
    let matched = (0..4)
        .filter(|&n| dr7_rw(s.cpu.dr[5], n) == 0 && s.cpu.dr[n] == s.cpu.rip)
        .fold(0, |m, n| m | 1 << n);
    // (M2 Part 2: `debug::INTERPRET` is the resident's, never DR6's; `trap_due` hands it to the interpreter before it gets
    // here, and this keeps it out of the guest's DR6 whatever a later path does.)
    s.cpu.dr[4] = s.cpu.dr[4] & !0xf | matched | hits & !debug::INTERPRET;
    deliver(s, event);
}

/// U2: whether `block`, placed by a peer, holds one of this vCPU's limits inside its guest range (after its first
/// byte: a limit at its start is taken before the lookup): an armed instruction breakpoint, the stop RIP, or a host
/// fence (any overlap: the host would have cut there).
fn debug_refuses(s: &State, rip: u64, block: &Block, at_start: bool) -> bool {
    crate::cache_s1::debug_refuses_in(
        rip,
        block,
        at_start,
        s.cpu.dr[5] & DR7_ENABLES != 0,
        s.cpu.code_breakpoints(),
        s.stop_at,
        &cache::control().reuse_fences,
    )
}
impl cache::PlaceHost for State {
    fn drain_epoch(&mut self) -> u64 {
        take_invalidations(self);
        self.generation
    }
    fn page_answer(&self, va: u64) -> Option<(u64, u32)> {
        page_record::answer_peek(self, va)
    }
    fn cr4_pge(&self) -> bool {
        self.cpu.cr4 & CR4_PGE != 0
    }
    fn record_links(&mut self, made: u64) {
        self.links += made;
    }
}
/// U2 (docs/restructure/u2-u3-impl.md, sequence A): whether this vCPU may enter record `id` and keep an L1 entry of it.
/// Every block a lookup or a placement hands to the dispatcher passes here first, whichever vCPU placed it.
///
/// 1. For each source frame this vCPU has no mark of: [`mark`] (its code bit, then no writable shadow left anywhere).
///    It may wait, and drain this vCPU's invalidations meanwhile. `may_mark` false (the fast paths, which must not
///    drain): an unmarked frame refuses, and the full path does it.
/// 2. A flush drained meanwhile (`missed`: the generation the lookup began under): [`cache::Admit::Flushed`].
/// 3. [`cache::admit`]: the record ready, its generations as read now (after the marks) the record's, the wrap latch
///    clear, and this vCPU's marks still set.
///
/// The caller fills its L1 at once: nothing drains between step 3 and the fill, so a write that clears the marks after
/// step 3 posts this vCPU, and its drain finds the entry on the frames' chains.
fn admit(s: &mut State, id: u32, rip: u64, missed: u64, may_mark: bool) -> cache::Admit {
    let block = cache::block_by_id(id);
    let frames = block.source_gpa;
    // (Review M8: the fast paths have no step to fall back to, and no look at the block's first byte: a peer's block
    // that holds one of this vCPU's limits is left to the full path, which runs the instruction alone.)
    if !may_mark && block.owner != s.vcpu as u32 && debug_refuses(s, rip, block, true) {
        return cache::Admit::Stale;
    }
    for g in frames {
        if g != u64::MAX && !cache::marked(g) {
            if !may_mark {
                // (Not a write that got in: the full path marks. Review M9: not counted as stale.)
                return cache::Admit::Stale;
            }
            mark(s, g);
        }
    }
    // (Review M1: while a flush barrier is asked for, a peer that has made its private state ready has dropped its code
    // marks, so a write no longer bumps for it; nothing is admitted until this vCPU has joined and the store is emptied.)
    let barrier = cache::store_barrier(s.vcpus as usize).pending(cache::control().barrier_epoch).is_some();
    let outcome = if s.generation != missed || barrier { cache::Admit::Flushed } else { cache::admit(id) };
    let c = cache::control();
    match outcome {
        cache::Admit::Yes => (c.admitted_id, c.admitted_serial) = (u64::from(id), c.drain_serial),
        cache::Admit::Stale => c.unified.admit_stale += 1,
        cache::Admit::Flushed => c.unified.admit_flushed += 1,
    }
    outcome
}

/// Slow-path Part B: when a newly placed non-PIC block replaces a dead `GUARDED | PIC` guard stub
/// (e.g. fresh `fexc` or `pooled()` after hot-page turnover retires a shared `PIC | TIER0` block),
/// immediately promote it to a shared `TRANSLATION | PIC` block before `fill_l1`/`ctlb_fill` so
/// `cache::forward` patches the dead `PIC` stub directly to the new `PIC` stub. Falls back cleanly
/// to `placed` (where Part A's `check_stub` eliminates repeated traps) on any ineligibility or refusal.
fn maybe_promote_placed_to_pic(
    s: &mut State,
    placed: &'static Block,
    block_walked: u32,
    missed: u64,
) -> Option<&'static Block> {
    if !cache::dead_stub_is_pic() || cache::control().reuse != area::REUSE_ON {
        return Some(placed);
    }
    let rip = s.cpu.rip;
    let reuse_fences = cache::control().reuse_fences;
    let page_fenced = |f| natemu_abi::execution::reuse_fenced(rip & !4095, true, f);
    let limited = s.cpu.dr[5] & DR7_ENABLES != 0
        || reuse_fences.iter().any(|&f| page_fenced(f))
        || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)]);
    let need_share = !limited
        && placed.flags
            & (cache::TRANSLATION
                | cache::INSTANCE
                | cache::STEP
                | cache::SYSTEM
                | cache::TAIL_FLAG)
            == 0
        && placed.flags & cache::RELOCATABLE != 0
        && !cache::is_unshareable(placed)
        && block_walked & cache::WALK_GLOBAL == 0
        && cache::shares(placed.context);
    if !need_share {
        return Some(placed);
    }
    match cache::share(s, None, cache::id_of(placed), false) {
        cache::ShareOutcome::Ready(t_id) => {
            if !entered_shared(s, t_id, missed) {
                unwalk(s);
                return None;
            }
            match cache::shared_at(cache::block_by_id(t_id), rip, block_walked) {
                Ok(shared) => Some(shared),
                Err(_) => Some(placed),
            }
        }
        cache::ShareOutcome::Stale | cache::ShareOutcome::Flushed => {
            unwalk(s);
            None
        }
        cache::ShareOutcome::Ineligible
        | cache::ShareOutcome::Full
        | cache::ShareOutcome::TooBig => Some(placed),
    }
}
/// Frame-keyed plan step 1b: shared translation `t_id` entered at `s.cpu.rip` with no record.
fn entered_shared(s: &mut State, t_id: u32, missed: u64) -> bool {
    take_invalidations(s);
    if s.generation != missed {
        return false;
    }
    let t = cache::block_by_id(t_id);
    let unmarked = |g: u64| g != u64::MAX && !cache::marked(g);
    cache::state_acquire(t) & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
        && cache::gens_live(t)
        && t.flags & cache::DEAD == 0
        && !t.source_gpa.iter().any(|&g| unmarked(g))
}
/// Executes the decoded system instruction `i` at `s.cpu.rip` ([`system`]); a BT* form found aligned under alignment
/// checking (X2) then runs alone, compiled without the cut: its step block.
unsafe fn executed(s: &mut State, i: System) -> Option<&'static Block> {
    system(s, i);
    if s.plain_step != 0 {
        unsafe { step_here(s, false, false) }
    } else {
        None
    }
}
/// K2: the decode kept for the system instruction at `s.cpu.rip` in this context, unless the instruction must be compiled
/// plain (`State::plain_step`).
fn kept_system(s: &mut State, walks: &mut WalkCache) -> Option<System> {
    let context = s.cpu.code_context();
    let found = if s.cpu.rip == s.stop_at {
        None
    } else {
        lookup_with_walks(s, s.cpu.rip, context, walks, true).map(|(b, _)| b)
    };
    let b = found.filter(|b| b.flags & cache::SYSTEM != 0)?;
    if s.plain_step != 0 {
        return None;
    }
    // (U2: any vCPU's decode, used only once admitted; else the host decodes the step.)
    let missed = s.generation;
    if admit(s, cache::id_of(b), s.cpu.rip, missed, true) != cache::Admit::Yes {
        return None;
    }
    // Perf chunk 12: a run of no-operation instructions is several instructions: a step runs the first alone (the host's).
    Some(cache::system_of(b)).filter(|i| i.kind != system::NOP_RUN)
}

/// Compiles one 64-bit guest RAM instruction via EL1 Tier-0 directly into the single-step slot (`area::SLOT`)
/// without marking any source page, avoiding a host `REQUEST_STEP` VM-exit on covered instructions.
#[inline(never)]
unsafe fn try_tier0_step(s: &mut State, walks: &mut WalkCache) -> Option<&'static Block> {
    if cfg!(feature = "io-test-hooks") || cache::control().tier0 == 0 {
        return None;
    }
    let rip = s.cpu.rip;
    let context = s.cpu.code_context();
    let bits32 = cache::bits32(context);
    let mode_ok = match s.cpu.code_mode() {
        Some(CodeMode::Bits64) => !bits32,
        Some(CodeMode::Compat32) => {
            bits32 && s.cpu.cpl == 3 && rip >> 32 == 0 && s.cpu.compat_refused().is_none()
        }
        _ => false,
    };
    if rip == s.stop_at
        || s.plain_step != 0
        || s.mid_string != 0
        || !mode_ok
        || s.cpu.alignment_check()
        || s.cpu.cr0 & (1 << 30) != 0
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || cache::control().uncached_count | cache::control().uncached_fence != 0
        || (cache::control().pic_test | cache::control().stop_test | cache::control().store_test) != 0
    {
        return None;
    }
    let (gpa0, _) = walks.get_first(s, rip, natemu_abi::page_study::PLACE).ok()?;
    if !mmio::ram(gpa0) {
        return None;
    }
    let ram_page = guest_ram().range(gpa0, 4096)?;
    let (ep0, inv0) = (cache::control().epoch, cache::control().invlpg_serial);
    split_wait(s, &[gpa0]);
    if (cache::control().epoch, cache::control().invlpg_serial) != (ep0, inv0) {
        *walks = WalkCache::new();
        return None;
    }
    let sg0 = cache::split_gen(gpa0);
    if sg0 & 1 != 0 {
        *walks = WalkCache::new();
        return None;
    }
    let page_off = (rip & 4095) as usize;
    let avail = (4096 - page_off).min(15);
    let mut bytes = [0u8; 15];
    unsafe {
        core::ptr::copy_nonoverlapping(ram_page.add(page_off), bytes.as_mut_ptr(), avail);
        asm!("dmb ish", options(nostack));
    }
    if cache::split_gen(gpa0) != sg0 {
        *walks = WalkCache::new();
        return None;
    }
    let cfg = natemu_abi::tier0::EmitConfig {
        sse_enabled: s.cpu.cr0 & (CR0_EM | CR0_TS) == 0 && s.cpu.cr4 & CR4_OSFXSR != 0,
        push_run_ok: false,
        pic: false,
        bits32,
        seg_null: if bits32 { ((context >> 5) & 0xf) as u8 } else { 0 },
        seg_limited: if bits32 { ((context >> 34) & 0x3) as u8 } else { 0 },
        max_insns: 1,
        ..natemu_abi::tier0::EmitConfig::default()
    };
    let scratch = unsafe { &mut *(STAGING_VA as *mut Tier0Scratch) };
    let header = natemu_abi::tier0::decode_block_into(rip, &bytes[..avail], &cfg, &mut scratch.insns).ok()?;
    if header.count != 1 || header.guest_bytes == 0 || header.guest_bytes > 15 {
        return None;
    }
    let end = rip.saturating_add(u64::from(header.guest_bytes));
    if (rip <= s.stop_at && s.stop_at < end)
        || cache::control()
            .reuse_fences
            .iter()
            .any(|&[start, stop]| start < end && rip < stop)
    {
        return None;
    }
    // SAFETY: `decode_block_into` initialized `scratch.insns[..1]`.
    let decoded = unsafe {
        core::slice::from_raw_parts(scratch.insns.as_ptr().cast::<natemu_abi::tier0::DecodedInsn>(), 1)
    };
    natemu_abi::tier0::liveness::analyze_decoded_into(decoded, &mut scratch.live[..1]);
    // SAFETY: `analyze_decoded_into` initialized `scratch.live[..1]`.
    let live_slice = unsafe {
        core::slice::from_raw_parts(
            scratch.live.as_ptr().cast::<natemu_abi::tier0::liveness::FlagInfo>(),
            1,
        )
    };
    let emitted = natemu_abi::tier0::emit::emit_block_parts(
        &header,
        decoded,
        live_slice,
        &cfg,
        &mut scratch.code_buf,
        &mut scratch.sites_buf,
        &mut scratch.links_buf,
        &mut scratch.relocs_buf,
    )
    .ok()?;
    cache::place_step_tier0(
        rip,
        &scratch.code_buf[..emitted.code_len as usize],
        &scratch.sites_buf[..emitted.sites_len],
        &scratch.links_buf[..emitted.links_len],
        emitted.dispatch_exit,
        emitted.guest_bytes,
        context,
        [gpa0, u64::MAX],
    )
}

/// Whether a `Reply::System` returned by `REQUEST_STEP` is safe to place in shared L2 without
/// shadowing instructions that `REQUEST_TRANSLATE` compiles inline (because `REQUEST_STEP` forces
/// `compiler.cpl0 = false` and `compiler.tsc = false` on the host).
fn step_system_cacheable(i: &System, cpu: &Cpu) -> bool {
    if matches!(i.kind, system::SET_CPL | system::EVENT_HOOK | system::NOP_RUN) {
        return false;
    }
    if cpu.code_mode() == Some(CodeMode::Bits64) {
        if cpu.cpl == 0 {
            if matches!(
                i.kind,
                system::CLI
                    | system::STI
                    | system::SWAPGS
                    | system::RDTSC
                    | system::RDTSCP
                    | system::VERW
            ) || (i.kind == system::MOV_FROM_CR && matches!(i.cr, 2 | 8))
                || (i.kind == system::MOV_TO_CR && i.cr == 8)
            {
                return false;
            }
        } else if cpu.cpl == 3 && cpu.cr4 & CR4_TSD == 0 && i.kind == system::RDTSC {
            return false;
        }
    }
    true
}

/// The instruction at `s.cpu.rip` alone, placed in the step slot (X2: after a shadow-setting instruction with an event
/// pending, or a BT* form under alignment checking, `State::plain_step`, which this request consumes); `None` when it was
/// a system instruction (executed) or its fetch faulted (delivered): the caller looks at the next boundary.
/// When `allow_cache_system` is true, an eligible host-decoded `Reply::System` is placed in L2 (at most one attempt so
/// forward progress is guaranteed under SMP write contention) so subsequent steps hit [`kept_system`] without a VM-exit.
unsafe fn step_here(
    s: &mut State,
    mut allow_cache_system: bool,
    allow_tier0_step: bool,
) -> Option<&'static Block> {
    let mut walks = WalkCache::new();
    // A system instruction whose decode is kept runs from it (K2): nothing to compile.
    if let Some(i) = kept_system(s, &mut walks) {
        system(s, i);
        if s.plain_step == 0 {
            return None;
        }
    }
    if allow_tier0_step && let Some(placed) = unsafe { try_tier0_step(s, &mut walks) } {
        return Some(placed);
    }
    loop {
        let cache_sys = allow_cache_system
            && s.plain_step == 0
            && s.cpu.rip != s.stop_at
            && cache::control().pages == natemu_abi::execution::cache::PAGES_ON
            && cache::control().uncached_count == 0;
        let context = s.cpu.code_context();
        let (reply, missed) = unsafe { request_step_with_walks(s, &mut walks, cache_sys) };
        s.plain_step = 0;
        return match reply {
            Reply::Block(h) => {
                let placed = cache::place_step(
                    &h,
                    STAGING_VA as *const u8,
                    context,
                    s.source_gpa,
                    s.link_points,
                    s.dispatch_exit,
                    s.rep_exits,
                );
                Some(placed.unwrap_or_else(|| halt(s, stop::BAD_REPLY)))
            }
            Reply::System(instruction) => {
                if cache_sys
                    && s.source_gpa[0] != u64::MAX
                    && step_system_cacheable(&instruction, &s.cpu)
                {
                    if s.generation != missed {
                        allow_cache_system = false;
                        walks = WalkCache::new();
                        continue;
                    }
                    let bytes = if s.source_gpa[1] == u64::MAX {
                        instruction.length
                    } else {
                        instruction.length.max(4097 - (s.cpu.rip & 4095) as u32)
                    };
                    let p = crate::perf::enter(crate::perf::PLACE);
                    let placed_epoch = s.generation;
                    let outcome = cache::place_system(
                        s.cpu.rip,
                        context,
                        s.source_gpa,
                        cache::control().fetch_gen,
                        walked(s),
                        bytes,
                        &instruction,
                        placed_epoch,
                        missed,
                        &mut || {
                            take_invalidations(s);
                            s.generation
                        },
                    );
                    crate::perf::leave(p);
                    match outcome {
                        cache::PlaceOutcome::Stale | cache::PlaceOutcome::Flushed => {
                            allow_cache_system = false;
                            walks = WalkCache::new();
                            continue;
                        }
                        cache::PlaceOutcome::Full => {
                            cache::control().reset_cause = 0;
                        }
                        cache::PlaceOutcome::Ready(_) | cache::PlaceOutcome::TooBig => {}
                    }
                }
                system(s, instruction);
                // A BT* form found aligned (X2) runs at once, compiled plain: no boundary lies between its check and it.
                if s.plain_step != 0 {
                    walks = WalkCache::new();
                    continue;
                }
                None
            }
            Reply::Fault(fault) => {
                deliver(s, Event::Exception(fault));
                None
            }
        };
    }
}

/// A literal exit (`svc #LINK` with the target RIP in x0, FEX's `ExitFunctionLink`), entered with the exit's state as
/// at a dispatcher exit. The `svc` names the block that ran it (ELR is the word after it): a live cache block with a
/// link point to the RIP, or the step block; anything else halts. The target is
/// found as by the dispatcher; the exit is linked to it unless the cache was flushed meanwhile (the source may be
/// gone: FEX re-checks the same way), then the target is entered. A block run from the
/// single-step slot is never linked. A target killed as it was placed ([`find`]) is stepped, not linked (`stale_links`).
#[inline(never)] // its frame stays out of `returned` (the nested-entry stack bound)
unsafe fn linker(frame: &NativeFrame, elr: u64) -> ! {
    unsafe {
        let mut s = load();
        bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
        s.cpu.rip = frame.x[0];
        s.linker += 1;
        // The block that ran the `svc` (one search: nothing below changes the cache before `find`).
        let ran = cache::block_at(elr.wrapping_sub(4));
        if let Some(b) = ran
            && natemu_abi::execution::cache::region(u64::from(b.code)) == 3
        {
            cache::control().r3_linker_traps += 1;
        }
        // (Split-check plan step A: an exit through a split block's cold code, its link made already.)
        if let Some(b) = ran
            && let Some(o) = link_point_of(b, elr.wrapping_sub(4))
            && cache::cold_exit(b, o)
        {
            cache::control().cold_exits += 1;
            // U6: with the `svc` word a link by now, a peer linked the exit after this vCPU passed its trampoline.
            let raced = cache::readable_word(elr.wrapping_sub(4)) != Some(natemu_abi::pic::SVC_LINK);
            cache::control().unified.cold_exits_by[usize::from(!raced)] += 1;
        }
        // PIC study stage 3: shared code runs for the address its page-base slot names ([`cache::running_rip`]); its link
        // points' targets are its translation's, moved there (x0, built from the same slot, is the same).
        let here = ran.map_or(0, |b| cache::running_rip(b));
        let moved = |b: &Block, p: &LinkPoint| natemu_abi::pic::moved(p.target, b.rip, here, cache::bits32(b.context));
        if let Some(b) = ran.filter(|b| b.flags & cache::PIC != 0) {
            let at = link_point_of(b, elr.wrapping_sub(4));
            if let Some(p) = b.links.iter().find(|p| at == Some(u64::from(p.offset))) {
                s.cpu.rip = moved(b, p);
            }
        }
        // A REP string's self-exit (X2): the boundary is between two of its iterations.
        let exit = s.cpu.rip;
        if let Some(b) =
            ran.filter(|b| link_point_of(b, elr.wrapping_sub(4)).is_some_and(|o| b.rep_exit(o)))
        {
            rep_exited(&mut s, b);
        }
        completed(&mut s);
        // The exit's RIP must be one of the block's link targets (its `svc #LINK` follows that target's move).
        let target = |b: &Block| b.links.iter().any(|p| p.offset != 0 && moved(b, p) == exit);
        #[cfg(feature = "io-test-hooks")]
        if ran.is_some() {
            crate::io_test::point(
                s.vcpu as usize,
                natemu_abi::execution::cache::io_test::BEFORE_LINKER_SOURCE,
            );
        }
        let source = match ran {
            Some(b) if b.flags & cache::STEP != 0 && target(b) => None,
            Some(b) if cache::state_acquire(b) & (cache::BLOCK_READY | cache::BLOCK_DEAD) != 0 && target(b) => {
                if s.cpu.rip != exit {
                    None
                } else if cache::is_dead(b) {
                    s.stale_links += 1;
                    None
                } else {
                    Some(cache::id_of(b))
                }
            }
            _ => {
                s.native = [0, 0, elr];
                halt(&s, stop::BAD_LINK)
            }
        };
        // U6: the links deferred at earlier trips, before anything of this one changes the cache.
        s.links += cache::drain_links(s.generation);
        let generation = s.generation;
        // A target killed as it was placed is neither linked to nor entered: its instruction is stepped.
        let Some((target, target_walked)) = find(&mut s) else {
            if source.is_some() {
                s.stale_links += 1;
            }
            step(&mut s)
        };
        let target_id = (target.flags & cache::STEP == 0).then(|| cache::id_of(target));
        // Flushed, or its page invalidated (queued), while the target was found.
        if let Some(src) = source
            && (s.generation != generation || cache::is_dead(cache::block_by_id(src)))
        {
            s.stale_links += 1;
        }
        cache::control().unified.link_trips += 1;
        // U3 (sequence G): the exit is linked, by this vCPU for every vCPU that runs the source. Not when the boundary
        // moved on (a system instruction ran, an event was delivered), into the step block, at an armed breakpoint, or
        // an STI-first block's exit to its own start (which must reach the resident to serve a held event).
        if let (Some(src), Some(tgt)) = (source, target_id)
            && s.generation == generation
            && s.cpu.rip == exit
            && !at_breakpoint(&s.cpu, s.cpu.rip)
            && !(target.flags & cache::block_by_id(src).flags & cache::STI_FIRST != 0 && s.cpu.rip == here)
        {
            let target_global = target_walked & cache::WALK_GLOBAL != 0;
            let p = crate::perf::enter(crate::perf::PATCH);
            match cache::link(src, tgt, here, exit, target_global) {
                cache::Linked::Made(n) => s.links += n,
                // (U6: kept, and made at a later trip of any exit.)
                cache::Linked::Deferred => cache::queue_link(src, tgt, here, exit, s.generation, target_global),
                _ => {}
            }
            crate::perf::leave(p);
        } else {
            // U6: why this trip links nothing ([`natemu_abi::execution::cache::unified::NO_LINK`]).
            use natemu_abi::execution::cache::unified::{NO_MOVED, NO_SOURCE, NO_TARGET};
            let cause = if s.generation != generation || s.cpu.rip != exit {
                NO_MOVED
            } else if source.is_none() {
                NO_SOURCE
            } else {
                NO_TARGET
            };
            cache::control().unified.link_none[cause] += 1;
        }
        try_enter(&mut s, target_id);
        dispatch(&mut s)
    }
}

/// The switch instructions need the bank, but can use the admitted decode directly. There is no returning
/// host request in the transaction. XSAVEC/XRSTOR use resident memory accesses (a device access stops).
/// A CR3 write goes through the full load and invalidation before looking for the successor.
#[inline(always)]
fn switch_system(i: &System) -> bool {
    matches!(i.kind, system::XSAVE | system::XSAVEC | system::XRSTOR)
        || (i.kind == system::MOV_TO_CR && i.cr == 3)
}
/// Perf chunk 22: the fast path of a literal exit to a kept SYSCALL or SYSRET (the two resident trips of a guest system
/// call). It works on the state record in place (no [`load`], no record copy in [`enter`]) and, where [`linker`] and
/// [`find`] would make two passes (the instruction, then its target), makes the one boundary check before the
/// instruction and only what the instruction can change after it. Taken only when, at the exit's boundary, `find`'s pass
/// would find nothing to do (no debug trap, step mark, TF, armed breakpoint or watchpoint (DR7), shadow, REP boundary,
/// plain step, wanted stop, posted invalidation, LAPIC expiry or backlog, takeable event), the exit is an ordinary one of
/// a live block, and the decode at its RIP is a kept SYSCALL or SYSRET that is current (looked up without a walk,
/// [`cache::current_at`]) and commits (EFER.SCE, no LOCK; SYSRET: CPL 0, REX.W, a canonical RCX: the transaction's own
/// checks, so it never faults here; SYSCALL from 64-bit code only: it is #UD from 32-bit code; M2 task 4: also SYSENTER,
/// which the kernel's helper page makes 32-bit programs' system calls with, and SYSRETL, the kernel's return to them). Else it returns
/// having changed only what `linker` then does again to the same effect (the bank from the same frame and page, RIP, RF
/// cleared): nothing before the commit walks or writes guest memory, so no A-bit write can kill the block that ran (the
/// linker would then find it dead). The instruction runs as [`system`] runs it ([`syscalls::execute`]). After it,
/// `find`'s next pass is replaced by what the instruction can change: the debug state (a TF it leaves: SYSRET from R11)
/// and the events now takeable (SYSRET may set IF); either, or a target that is not a kept block, continues as `find`
/// does after a system instruction ([`after_system`]). Its drain and LAPIC poll are not repeated: neither instruction
/// posts or arms anything, and a post or expiry since the check rings this vCPU's doorbell (a kick after each post, the
/// virtual timer at the deadline), masked here, so it stops the target block at its first word, as at any block entry
/// after `find`'s last look.
///
/// The decode is probed first, before anything else: every other literal exit (its target not a current SYSCALL or SYSRET
/// decode) leaves after that one probe and goes to the linker, which does all its own work. The probe's code context is the
/// bank's (generated code changes none of its inputs: CPL, the control registers, MXCSR's and FCW's masks, XCR0, RFLAGS.AC,
/// DR7), and nothing between the probe and the commit changes the cache (no walk, no write), so the decode is the one a
/// probe right before the commit would find.
///
/// In place: `s` is the record itself. Nothing called here may copy the record out and back around it (`ask`'s
/// `write_record(record(), s); ..; *s = load()`, a host exit): none does (no request, no device access; a halt copies
/// `s` once and never returns). SYSCALL, SYSRET and SYSENTER never fault here and deliver nothing. INT n and IRET (M2
/// task 4) walk and write guest memory and deliver their own faults, on `s` like the rest: a delivery is the resident's
/// own work on the state it is handed, with no host exit. The only other accesses to the record while `s` lives are volatile reads
/// of `State::vcpu` ([`cache`]'s `vcpu`, which nothing writes after the start).
/// U7: the kinds [`sys_fast`] runs: the system calls' (SYSCALL, SYSRET, SYSENTER; INT n and IRET, M2 task 4) and the
/// far transfers (JMP, CALL and RET far: a program that switches between 32-bit and 64-bit code makes two or more a
/// call, bench `mixed-far-natemu`). The far transfers are IRET's kind of instruction: they read their pointer or
/// frame and the descriptor through the resident's own walks, write CALL's frame and the accessed bit, and deliver
/// their own faults on the record ([`segments`]: `far_transfer` and `far_return`, the function IRET runs through), with
/// no host exit but a halt. What they leave for the boundary after them (a mode translated code cannot run, recorded
/// for the interpreter in `State::debug`; refused compatibility segments; a new code context) is what IRET leaves, and
/// [`sys_commit`] tests it the same way.
#[inline(always)]
fn sys_fast_kind(i: &System) -> bool {
    switch_system(i) || matches!(
        i.kind,
        system::SYSCALL
            | system::SYSRET
            | system::SYSENTER
            | system::RDMSR
            | system::WRMSR
            | system::INVLPG
            | system::INT
            | system::IRET
            | system::JMP_FAR
            | system::CALL_FAR
            | system::RET_FAR
    )
}
const FRAME_SYS_STEP1_KINDS: u128 = (1u128 << system::RDTSC)
    | (1u128 << system::RDTSCP)
    | (1u128 << system::RDPID)
    | (1u128 << system::CPUID)
    | (1u128 << system::XGETBV)
    | (1u128 << system::NOP_RUN)
    | (1u128 << system::SYSCALL)
    | (1u128 << system::SYSRET)
    | (1u128 << system::XSAVE)
    | (1u128 << system::XSAVEC)
    | (1u128 << system::XRSTOR)
    | (1u128 << system::UD);

const FRAME_SYS_UNCOND_KINDS: u128 = FRAME_SYS_STEP1_KINDS
    | (1u128 << system::LDMXCSR)
    | (1u128 << system::VLDMXCSR)
    | (1u128 << system::RDMSR)
    | (1u128 << system::WRMSR)
    | (1u128 << system::INVLPG);

const _: () = assert!(
    system::RDTSC < 128
        && system::RDTSCP < 128
        && system::RDPID < 128
        && system::CPUID < 128
        && system::XGETBV < 128
        && system::NOP_RUN < 128
        && system::SYSCALL < 128
        && system::SYSRET < 128
        && system::XSAVE < 128
        && system::XSAVEC < 128
        && system::XRSTOR < 128
        && system::UD < 128
        && system::LDMXCSR < 128
        && system::VLDMXCSR < 128
        && system::RDMSR < 128
        && system::WRMSR < 128
        && system::INVLPG < 128
);

#[inline(always)]
fn frame_sys_kind(i: &System) -> bool {
    if i.lock != 0 {
        return false;
    }
    if i.kind < 128 && (FRAME_SYS_UNCOND_KINDS >> i.kind) & 1 != 0 {
        return true;
    }
    match i.kind {
        system::RDFSBASE..=system::WRGSBASE => true,
        system::MOV_FROM_CR => matches!(i.cr, 0 | 2 | 3 | 4 | 8),
        system::MOV_TO_CR => i.cr == 8,
        system::MOV_FROM_SREG => i.memory == 0 && i.cr <= SREG_GS as u32,
        system::CLFLUSH => i.memory != 0,
        _ => false,
    }
}
#[inline(always)]
fn fast_sys_cacheable(i: &System) -> bool {
    sys_fast_kind(i) || frame_sys_kind(i)
}
/// Result passed from [`sys_fast`] to [`link_fast`] so a single `svc::LINK` exit never probes L1/L2 twice.
enum SysFastOutcome {
    SkipLinkFast,
    L1Hit {
        id: u32,
        global: bool,
        ran: Option<(&'static Block, u64)>,
    },
    PageKnown {
        gpa0: u64,
        flags0: u32,
        hit0: bool,
        ran: Option<(&'static Block, u64)>,
    },
    Found {
        id: u32,
        gpa0: u64,
        flags0: u32,
        f1: Option<u32>,
        hit0: bool,
        hit1: bool,
        ran: Option<(&'static Block, u64)>,
    },
    None,
}
enum FrameSysResult {
    Declined,
    Enter(u64, u64),
    Fallback(u64),
}
#[inline(always)]
fn sys_boundary_ok(s: &mut State) -> bool {
    let debugging = s.debug != 0 || s.cpu.rflags & RFLAGS_TF != 0 || s.cpu.dr[5] & DR7_ENABLES != 0;
    if debugging
        || s.cpu.mov_ss | s.sti_shadow | s.mid_string | s.plain_step | s.stop_wanted != 0
        || cache::pending_or_barrier(s.vcpus as usize)
        || io_pending(s)
        || lapic::due()
    {
        return false;
    }
    // The live IF and CR8 at CPL 0 are the frame page's bytes (what `bank` reads); `events::none` reads the record's,
    // stale since the last full entry (and rewritten by the next bank).
    let (prev_rflags, prev_cr8) = (s.cpu.rflags, s.cpu.cr8);
    let mut cr8_changed = false;
    if s.cpu.cpl == 0 {
        let live = unsafe { (FRAME_VA as *const u8).add(frame::IF as usize).read_volatile() } != 0;
        s.cpu.rflags = s.cpu.rflags & !RFLAGS_IF | if live { RFLAGS_IF } else { 0 };
        let live_cr8 = u64::from(unsafe { (FRAME_VA as *const u8).add(frame::CR8 as usize).read_volatile() });
        cr8_changed = live_cr8 != prev_cr8;
        s.cpu.cr8 = live_cr8;
    }
    if !events::none(s) {
        s.cpu.rflags = prev_rflags;
        s.cpu.cr8 = prev_cr8;
        return false;
    }
    if cr8_changed {
        post_pending(s, true);
    }
    true
}
/// Resolves `rip` in `context` from L1, L2 (`lookup_with_page_record`), or `shared_fast`, admits (`may_mark = false`),
/// fills L1 on a miss, and returns `(target, extra_page_hits)` ready for `prepare_fast_enter`.
unsafe fn resolve_fast_target(
    s: &mut State,
    rip: u64,
    context: u64,
    generation: u64,
) -> Option<(&'static Block, u64)> {
    if rip == s.stop_at
        || !natemu_abi::execution::canonical(rip)
        || (cache::bits32(context) && (rip >> 32 != 0 || s.cpu.compat_refused().is_some()))
    {
        return None;
    }
    cache::select_l1(context);
    let p = crate::perf::enter(crate::perf::LOOKUP);
    if let Some(id) = cache::l1_current(rip, context) {
        let b = cache::block_by_id(id);
        if cache::state_acquire(b) & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
            && b.flags & (cache::DEAD | cache::SYSTEM | cache::STEP | cache::TAIL_FLAG | area::INTERPRETED) == 0
            && b.context == context
            && cache::gens_live(b)
            && (b.spec == 0 || cache::spec_admits(b.spec, rip))
            && (b.owner == s.vcpu as u32 || !debug_refuses(s, rip, b, true))
            && !(b.flags & cache::STI_FIRST != 0 && s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
        {
            crate::perf::leave(p);
            return Some((b, 0));
        }
    }
    let remapped = cache::control().remapped;
    let prev_page_hits = cache::control().page_hits;
    let prev_reval = cache::control().revalidated;
    let mut unknown = false;
    let Some(((gpa0, flags0), hit0)) = page_record::answer_or_walk(s, rip & !4095) else {
        crate::perf::leave(p);
        return None;
    };
    let (found, used_hits) = lookup_with_page_record(s, rip, context, gpa0, flags0, hit0, &mut unknown);
    crate::perf::leave(p);
    let Some((target, target_walked)) = found else {
        cache::control().remapped = remapped;
        return None;
    };
    if target.flags & (cache::SYSTEM | cache::STEP | cache::DEAD | cache::TAIL_FLAG | area::INTERPRETED) != 0
        || (target.flags & cache::STI_FIRST != 0 && s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
    {
        cache::control().remapped = remapped;
        cache::control().page_hits = prev_page_hits;
        cache::control().revalidated = prev_reval;
        return None;
    }
    let target_id = cache::id_of(target);
    if admit(s, target_id, rip, generation, false) != cache::Admit::Yes
        || (target.flags & cache::TRANSLATION != 0 && cache::shared_at(target, rip, target_walked).is_err())
    {
        cache::control().remapped = remapped;
        cache::control().page_hits = prev_page_hits;
        cache::control().revalidated = prev_reval;
        return None;
    }
    cache::fill_l1(rip, target_id, target_walked);
    Some((target, used_hits))
}
#[inline(never)]
unsafe fn fallback_after_frame_commit(
    frame_ptr: *mut NativeFrame,
    next_rip: u64,
    ran_id: Option<u32>,
    generation: u64,
) -> ! {
    let s = unsafe { &mut *record() };
    let frame = unsafe { &*frame_ptr };
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    s.cpu.rip = next_rip;
    completed(s);
    unsafe { after_system(ran_id, generation, None) }
}
fn verw_gdt(cpu: &Cpu) -> (u64, u64) {
    let g = cpu.gdtr;
    let end = g.base.wrapping_add(g.limit);
    if cpu.cpl == 0
        && g.base & 7 == 0
        && g.limit >= 8
        && end >= g.base
        && paging::canonical(g.base)
        && paging::canonical(end)
    {
        (g.base, g.limit - 7)
    } else {
        (0, 0)
    }
}
/// As in `bank`, only CPL-0 GS is authoritative in the frame (inline SWAPGS).
/// Ignore stores through the guest-state alias to FS and user GS.
fn frame_segment_base(cpu: &Cpu, segment: usize) -> u64 {
    match segment {
        SREG_GS if cpu.cpl == 0 => unsafe {
            // SAFETY: GS_BASE is an aligned u64 in the EL1 mapping of this vCPU's frame.
            (FRAME_VA as *const u64)
                .byte_add(frame::GS_BASE as usize)
                .read_volatile()
        },
        SREG_FS | SREG_GS => cpu.seg[segment].base,
        _ => 0,
    }
}
/// Computes a 64-bit linear effective address from the live native frame and `FRAME_VA` segment base.
#[inline(always)]
pub(super) unsafe fn frame_ea(
    frame_ptr: *mut NativeFrame,
    s: &State,
    rip: u64,
    i: &System,
) -> Option<u64> {
    let reg_val = |r: u32| unsafe { (*frame_ptr).x[SRA[r as usize] as usize] };
    let base = match i.base {
        system::RIP => rip.wrapping_add(u64::from(i.length)),
        system::NO_REG => 0,
        r if r < 16 => reg_val(r),
        _ => return None,
    };
    let index = match i.index {
        system::NO_REG => 0,
        r if r < 16 && i.scale < 4 => reg_val(r).wrapping_shl(i.scale),
        _ => return None,
    };
    let mut ea = base.wrapping_add(index).wrapping_add(i.disp as u64);
    if i.prefixes & system::ADDRESS32 != 0 {
        ea = ea as u32 as u64;
    }
    Some(ea.wrapping_add(frame_segment_base(&s.cpu, i.segment as usize)))
}
/// Applies a validated MXCSR value (`val & !MXCSR_MASK == 0`) directly into `s.cpu.mxcsr`, the guest-state frame
/// mirrors, and `frame_ptr`'s `fpcr`/`fpsr`. Caller guarantees `X87_RUN == 0` and that `s.fp_trap_flags != 0` remains
/// valid for `val`.
#[inline(always)]
unsafe fn apply_mxcsr_in_frame(frame_ptr: *mut NativeFrame, s: &mut State, val: u64) {
    s.cpu.mxcsr = val;
    // SAFETY: FRAME_VA is mapped EL1 RW; MXCSR, SSE_FPCR_TARGET, CUR_FPCR, and SIMD_FLAGS lie inside it.
    unsafe {
        (FRAME_VA as *mut u32)
            .byte_add(frame::MXCSR as usize)
            .write_volatile(val as u32);
        (FRAME_VA as *mut u8)
            .add(frame::SIMD_FLAGS as usize)
            .write_volatile(0);
        (*frame_ptr).fpsr = 0;
        if s.fp_trap_flags != 0 {
            let sse_fpcr = u64::from(sse_fpcr_trap(val));
            (FRAME_VA as *mut u32)
                .byte_add(frame::SSE_FPCR_TARGET as usize)
                .write_volatile(sse_fpcr as u32);
            (FRAME_VA as *mut u32)
                .byte_add(frame::CUR_FPCR as usize)
                .write_volatile(sse_fpcr as u32);
            (*frame_ptr).fpcr = sse_fpcr;
        } else {
            (*frame_ptr).fpcr = fpcr_run(val, s.cpu.no_afp != 0, s.cpu.accurate_fp);
        }
    }
}
/// In-frame execution of 64-bit `(V)LDMXCSR` without banking: computes EA using current `rip` and live `GS_BASE`,
/// verifies shadow Normal WB guest RAM leaf with optional speculation barrier, validates `MXCSR_MASK`, and commits mirrors.
#[inline(never)]
unsafe fn try_frame_ldmxcsr(frame_ptr: *mut NativeFrame, s: &mut State, rip: u64, i: &System) -> bool {
    if i.memory == 0 || i.prefixes & system::ADDRESS16 != 0 {
        return false;
    }
    let gate_ok = if i.kind == system::VLDMXCSR {
        s.cpu.avx_enabled() && s.cpu.cr0 & CR0_TS == 0
    } else {
        s.cpu.cr0 & CR0_EM == 0 && s.cpu.cr4 & CR4_OSFXSR != 0 && s.cpu.cr0 & CR0_TS == 0
    };
    if !gate_ok || cache::control().ram_ipa == 0 {
        return false;
    }
    // SAFETY: FRAME_VA is mapped EL1 RW; X87_RUN is a 1-byte field inside it.
    if unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } != 0 {
        return false;
    }
    let Some(va) = (unsafe { frame_ea(frame_ptr, s, rip, i) }) else {
        return false;
    };
    if segments::outside(&s.cpu, va, 4)
        || (va & 4095) > 4092
        || (alignment_check(&s.cpu) != 0 && va & 3 != 0)
    {
        return false;
    }
    let desc = tables::descriptor(s.cpu.cpl, va);
    if (desc & (shadow::PAGE | (7 << 2))) != shadow::PAGE {
        return false;
    }
    let ipa = desc & 0x0000_ffff_ffff_f000;
    let Some(page_pa) = ipa.checked_sub(cache::control().ram_ipa) else {
        return false;
    };
    let Some(page_ptr) = guest_ram().range(page_pa, 4096) else {
        return false;
    };
    if cache::control().speculation_barriers != 0 {
        paging::speculation_barrier();
    }
    // SAFETY: `page_ptr..page_ptr+4096` is verified in guest RAM and `va & 4095 <= 4092`.
    let val = u64::from(unsafe { rotate::load(page_ptr.add((va & 4095) as usize), 4) } as u32);
    if val & !MXCSR_MASK != 0 {
        return false;
    }
    if s.fp_trap_flags != 0
        && (simd_unmasked(val) != 0 || daz_key(val, true) != 0 || ftz_key(val, true) != 0)
    {
        return false;
    }
    unsafe { apply_mxcsr_in_frame(frame_ptr, s, val) };
    true
}
/// In-frame execution of hot CPL-0 `RDMSR` without banking.
#[inline(never)]
unsafe fn try_frame_rdmsr(frame_ptr: *mut NativeFrame, s: &State) -> bool {
    if s.cpu.cpl != 0 {
        return false;
    }
    let index = unsafe { (*frame_ptr).x[SRA[1] as usize] as u32 };
    let v = match index {
        0x802 | 0x808 | 0x810..=0x817 => match lapic::rdmsr(s, index) {
            Ok(v) => v,
            Err(_) => return false,
        },
        cpu::MSR_FS_BASE => s.cpu.seg[SREG_FS].base,
        cpu::MSR_GS_BASE => frame_segment_base(&s.cpu, SREG_GS),
        cpu::MSR_KERNEL_GS_BASE => unsafe {
            (FRAME_VA as *const u64)
                .byte_add(frame::KERNEL_GS_BASE as usize)
                .read_volatile()
        },
        cpu::MSR_TSC => tsc(),
        cpu::MSR_HV_VP_INDEX | cpu::MSR_HV_TIME_REF_COUNT | cpu::MSR_HV_TPR
            if host_cpu().hyperv_enabled() =>
        {
            match hv::rdmsr(s, index) {
                Ok(v) => v,
                Err(_) => return false,
            }
        }
        _ => return false,
    };
    unsafe {
        (*frame_ptr).x[SRA[0] as usize] = v & 0xffff_ffff;
        (*frame_ptr).x[SRA[2] as usize] = v >> 32;
    }
    true
}
/// In-frame execution of hot CPL-0 `WRMSR` without banking.
#[inline(never)]
unsafe fn try_frame_wrmsr(
    frame_ptr: *mut NativeFrame,
    s: &mut State,
    cr8_old_tpr: &mut Option<u64>,
    force_fallback: &mut bool,
) -> bool {
    if s.cpu.cpl != 0 {
        return false;
    }
    let (index, lo, hi) = unsafe {
        (
            (*frame_ptr).x[SRA[1] as usize] as u32,
            (*frame_ptr).x[SRA[0] as usize],
            (*frame_ptr).x[SRA[2] as usize],
        )
    };
    let v = (hi << 32) | (lo & 0xffff_ffff);
    let prev_invalidations = s.invalidations;
    match index {
        0x80b if !lapic::eoi_is_level(s) => {
            if lapic::wrmsr(s, 0x80b, v).is_err() {
                return false;
            }
            post_pending(s, true);
            if !events::none(s) {
                *force_fallback = true;
            }
        }
        cpu::MSR_HV_EOI if host_cpu().hyperv_enabled() && !lapic::eoi_is_level(s) => {
            if hv::wrmsr(s, index, v).is_err() {
                return false;
            }
            post_pending(s, true);
            if !events::none(s) {
                *force_fallback = true;
            }
        }
        0x808 => {
            let old = s.cpu.cr8;
            if lapic::wrmsr(s, 0x808, v).is_err() {
                return false;
            }
            unsafe {
                (FRAME_VA as *mut u8)
                    .add(frame::CR8 as usize)
                    .write_volatile(s.cpu.cr8 as u8)
            };
            *cr8_old_tpr = Some(old);
        }
        cpu::MSR_HV_TPR if host_cpu().hyperv_enabled() => {
            let old = s.cpu.cr8;
            if hv::wrmsr(s, index, v).is_err() {
                return false;
            }
            unsafe {
                (FRAME_VA as *mut u8)
                    .add(frame::CR8 as usize)
                    .write_volatile(s.cpu.cr8 as u8)
            };
            *cr8_old_tpr = Some(old);
        }
        0x830 | 0x838 => {
            if lapic::wrmsr(s, index, v).is_err() {
                return false;
            }
            post_pending(s, true);
            if !events::none(s) || lapic::due() || io_pending(s) {
                *force_fallback = true;
            }
        }
        cpu::MSR_HV_ICR | cpu::MSR_HV_STIMER0_CONFIG..=cpu::MSR_HV_STIMER3_COUNT
            if host_cpu().hyperv_enabled() =>
        {
            if hv::wrmsr(s, index, v).is_err() {
                return false;
            }
            post_pending(s, true);
            if !events::none(s)
                || lapic::due()
                || io_pending(s)
                || s.invalidations != prev_invalidations
            {
                *force_fallback = true;
            }
        }
        cpu::MSR_FS_BASE => {
            if !paging::canonical(v) {
                return false;
            }
            s.cpu.seg[SREG_FS].base = v;
            unsafe {
                (FRAME_VA as *mut u64)
                    .byte_add(frame::FS_BASE as usize)
                    .write_volatile(v)
            };
        }
        cpu::MSR_GS_BASE => {
            if !paging::canonical(v) {
                return false;
            }
            s.cpu.seg[SREG_GS].base = v;
            unsafe {
                (FRAME_VA as *mut u64)
                    .byte_add(frame::GS_BASE as usize)
                    .write_volatile(v)
            };
        }
        cpu::MSR_KERNEL_GS_BASE => {
            if !paging::canonical(v) {
                return false;
            }
            msr_set(const { cpu::msr(cpu::MSR_KERNEL_GS_BASE).unwrap() }, v);
            unsafe {
                (FRAME_VA as *mut u64)
                    .byte_add(frame::KERNEL_GS_BASE as usize)
                    .write_volatile(v)
            };
        }
        _ => return false,
    }
    true
}
/// In-frame execution of 64-bit CPL-0 `INVLPG` without banking (drops segment overrides, matching `segments::offset`).
#[inline(never)]
unsafe fn try_frame_invlpg(frame_ptr: *mut NativeFrame, s: &mut State, rip: u64, i: &System) -> bool {
    if s.cpu.cpl != 0 || i.memory == 0 || i.prefixes & system::ADDRESS16 != 0 {
        return false;
    }
    let reg_val = |r: u32| unsafe { (*frame_ptr).x[SRA[r as usize] as usize] };
    let base = match i.base {
        system::RIP => rip.wrapping_add(u64::from(i.length)),
        system::NO_REG => 0,
        r if r < 16 => reg_val(r),
        _ => return false,
    };
    let index = match i.index {
        system::NO_REG => 0,
        r if r < 16 && i.scale < 4 => reg_val(r).wrapping_shl(i.scale),
        _ => return false,
    };
    let mut ea = base.wrapping_add(index).wrapping_add(i.disp as u64);
    if i.prefixes & system::ADDRESS32 != 0 {
        ea = ea as u32 as u64;
    }
    invlpg(s, ea);
    true
}
/// In-frame execution of 64-bit `CLFLUSH m8` without banking when the target page is already shadowed readable.
#[inline(never)]
unsafe fn try_frame_clflush(frame_ptr: *mut NativeFrame, s: &State, rip: u64, i: &System) -> bool {
    if i.memory == 0 || i.prefixes & system::ADDRESS16 != 0 {
        return false;
    }
    let Some(va) = (unsafe { frame_ea(frame_ptr, s, rip, i) }) else {
        return false;
    };
    if segments::outside(&s.cpu, va, 1) {
        return false;
    }
    tables::descriptor(s.cpu.cpl, va) & shadow::PAGE != 0
}
#[inline(never)]
unsafe fn try_frame_sys(
    frame_ptr: *mut NativeFrame,
    s: &mut State,
    mut rip: u64,
    first: &'static Block,
    first_pages: u64,
    ran_id: Option<u32>,
    generation: u64,
    svc_elr: Option<u64>,
    ran_tail: bool,
) -> FrameSysResult {
    if cfg!(feature = "io-test-hooks")
        || (cache::control().stop_test | cache::control().store_test) != 0
        || fast_boundary_decline(s).is_some()
    {
        return FrameSysResult::Declined;
    }
    let context = s.cpu.code_context();
    let compat = s.cpu.seg[SREG_CS].attributes & ATTR_L == 0;
    let entry_rip = rip;
    let entry_cpl = s.cpu.cpl;
    let entry_i = cache::system_of(first);
    let entry_global = svc_elr.is_some()
        && matches!(entry_i.kind, system::SYSCALL | system::SYSRET)
        && cache::sys_current_is_global(entry_rip, context, generation);
    let mut committed = false;
    let mut cur = (first, first_pages);
    for step_idx in 0..2 {
        let decline = if committed {
            FrameSysResult::Fallback(rip)
        } else {
            FrameSysResult::Declined
        };
        let (b, step_pages) = cur;
        let i = cache::system_of(b);
        if step_idx == 1 && !frame_sys_kind(&i) && sys_fast_kind(&i) {
            if ran_id.is_some() {
                s.linker = s.linker.saturating_sub(1);
            }
            unsafe { sys_commit(s, &*frame_ptr, rip, i, ran_id, Some(step_pages)) };
            if ran_id.is_some() {
                s.linker += 1;
            }
            return FrameSysResult::Fallback(rip);
        }
        if !frame_sys_kind(&i) {
            return decline;
        }
        if step_idx != 0 && (i.kind >= 128 || (FRAME_SYS_STEP1_KINDS >> i.kind) & 1 == 0) {
            return decline;
        }
        let mut cr8_old_tpr: Option<u64> = None;
        let mut recheck_context = false;
        let mut force_fallback = false;
        let mut next_rip_override: Option<u64> = None;
        match i.kind {
            system::RDTSC | system::RDTSCP => {
                if s.cpu.cpl != 0 && s.cpu.cr4 & CR4_TSD != 0 {
                    return decline;
                }
                let t = tsc();
                unsafe {
                    (*frame_ptr).x[SRA[0] as usize] = t & 0xffff_ffff;
                    (*frame_ptr).x[SRA[2] as usize] = t >> 32;
                    if i.kind == system::RDTSCP {
                        (*frame_ptr).x[SRA[1] as usize] =
                            msr_get(cpu::msr(cpu::MSR_TSC_AUX).unwrap()) & 0xffff_ffff;
                    }
                }
            }
            system::RDPID => {
                if i.reg >= if compat { 8 } else { 16 } {
                    return decline;
                }
                unsafe {
                    (*frame_ptr).x[SRA[i.reg as usize] as usize] =
                        msr_get(cpu::msr(cpu::MSR_TSC_AUX).unwrap()) & 0xffff_ffff;
                }
            }
            system::XGETBV => {
                if s.cpu.cr4 & CR4_OSXSAVE == 0
                    || unsafe { (*frame_ptr).x[SRA[1] as usize] } as u32 != 0
                {
                    return decline;
                }
                let xcr0 = s.cpu.xcr0;
                unsafe {
                    (*frame_ptr).x[SRA[0] as usize] = xcr0 & 0xffff_ffff;
                    (*frame_ptr).x[SRA[2] as usize] = xcr0 >> 32;
                }
            }
            system::CPUID => {
                let (eax_in, ecx_in) = unsafe {
                    (
                        (*frame_ptr).x[SRA[0] as usize] as u32,
                        (*frame_ptr).x[SRA[1] as usize] as u32,
                    )
                };
                let d = cpu::Dynamic {
                    vcpus: s.vcpus,
                    vcpu: s.vcpu,
                    cr4: s.cpu.cr4,
                    apic_base: msr_get(cpu::msr(cpu::MSR_APIC_BASE).unwrap()),
                    misc_enable: msr_get(cpu::msr(cpu::MSR_MISC_ENABLE).unwrap()),
                    xcr0: s.cpu.xcr0,
                };
                let [eax, ebx, ecx, edx] = cpu::cpuid_with_host(eax_in, ecx_in, &d, host_cpu());
                for (r, v) in [0, 3, 1, 2].into_iter().zip([eax, ebx, ecx, edx]) {
                    unsafe { (*frame_ptr).x[SRA[r] as usize] = u64::from(v) };
                }
                if eax_in == 1 {
                    msr_set(cpu::msr(cpu::MSR_UCODE_REV).unwrap(), 0);
                }
            }
            system::RDFSBASE..=system::WRGSBASE => {
                if compat || i.reg >= 16 {
                    return decline;
                }
                let reg = unsafe { &mut (*frame_ptr).x[SRA[i.reg as usize] as usize] };
                if syscalls::fsgsbase(&mut s.cpu, &i, Some(reg)).is_err() {
                    return decline;
                }
            }
            system::MOV_FROM_CR => {
                if compat || s.cpu.cpl != 0 || i.reg >= 16 {
                    return decline;
                }
                let val = match i.cr {
                    0 => s.cpu.cr0,
                    2 => s.cpu.cr2,
                    3 => s.cpu.cr3,
                    4 => s.cpu.cr4,
                    8 => s.cpu.cr8 >> 4,
                    _ => return decline,
                };
                unsafe { (*frame_ptr).x[SRA[i.reg as usize] as usize] = val };
            }
            system::MOV_TO_CR => {
                if compat || s.cpu.cpl != 0 || i.cr != 8 || i.reg >= 16 {
                    return decline;
                }
                let v = unsafe { (*frame_ptr).x[SRA[i.reg as usize] as usize] };
                if v >> 4 != 0 {
                    return decline;
                }
                cr8_old_tpr = Some(s.cpu.cr8);
                s.cpu.cr8 = v << 4;
                // SAFETY: FRAME_VA is mapped EL1 RW; CR8 is a 1-byte field inside it.
                unsafe {
                    (FRAME_VA as *mut u8)
                        .add(frame::CR8 as usize)
                        .write_volatile(s.cpu.cr8 as u8)
                };
            }
            system::LDMXCSR | system::VLDMXCSR => {
                if compat || !unsafe { try_frame_ldmxcsr(frame_ptr, s, rip, &i) } {
                    return decline;
                }
                recheck_context = true;
            }
            system::XSAVE | system::XSAVEC => {
                if compat
                    || !unsafe { xsave::try_frame_xsave(frame_ptr, s, rip, &i, i.kind == system::XSAVEC) }
                {
                    return decline;
                }
            }
            system::XRSTOR => {
                if compat || !unsafe { xsave::try_frame_xrstor(frame_ptr, s, rip, &i, &mut recheck_context) } {
                    return decline;
                }
            }
            system::MOV_FROM_SREG => {
                if i.memory != 0
                    || i.cr > SREG_GS as u32
                    || i.reg >= 16
                    || (compat && i.reg >= 8)
                {
                    return decline;
                }
                let v = u64::from(s.cpu.seg[i.cr as usize].selector);
                let r = SRA[i.reg as usize] as usize;
                unsafe {
                    if i.size == 2 {
                        (*frame_ptr).x[r] = ((*frame_ptr).x[r] & !0xffff) | v;
                    } else {
                        (*frame_ptr).x[r] = v;
                    }
                }
            }
            system::SYSCALL => {
                if compat || s.cpu.code_mode() != Some(CodeMode::Bits64) || s.cpu.efer & EFER_SCE == 0 {
                    return decline;
                }
                let prev_cpl = s.cpu.cpl;
                let (nzcv, pf, af) = unsafe {
                    (
                        (*frame_ptr).nzcv,
                        (*frame_ptr).x[SRA[16] as usize],
                        (*frame_ptr).x[SRA[17] as usize],
                    )
                };
                let frame_df = unsafe { (FRAME_VA as *const u8).add(frame::DF as usize).read_volatile() };
                let df = if frame::df(frame_df) { RFLAGS_DF } else { 0 };
                let old_rflags = (guest_flags(s.cpu.rflags, nzcv, pf, af, true) & !(RFLAGS_DF | RFLAGS_RF)) | df;
                let fmask = msr_get(const { cpu::msr(cpu::MSR_FMASK).unwrap() });
                let new_rflags = (old_rflags & !fmask) | 2;
                let lstar = msr_get(const { cpu::msr(cpu::MSR_LSTAR).unwrap() });
                let selector = (msr_get(const { cpu::msr(cpu::MSR_STAR).unwrap() }) >> 32) as u16;
                let (new_nzcv, new_pf, new_af) = native_flags(new_rflags);
                unsafe {
                    (*frame_ptr).x[SRA[1] as usize] = rip.wrapping_add(u64::from(i.length));
                    (*frame_ptr).x[SRA[11] as usize] = old_rflags;
                    (*frame_ptr).nzcv = new_nzcv;
                    (*frame_ptr).x[SRA[16] as usize] = new_pf;
                    (*frame_ptr).x[SRA[17] as usize] = new_af;
                }
                s.cpu.rflags = new_rflags;
                s.cpu.seg[SREG_CS] = syscalls::flat(selector & 0xfffc, syscalls::CS64);
                s.cpu.seg[SREG_SS] = syscalls::flat(selector.wrapping_add(8), syscalls::SS_FLAT);
                s.cpu.cpl = 0;
                let write8 = |at: u32, v: u8| unsafe { (FRAME_VA as *mut u8).add(at as usize).write_volatile(v) };
                let write64 = |at: u32, v: u64| unsafe { (FRAME_VA as *mut u64).byte_add(at as usize).write_volatile(v) };
                frame::flag_bytes(new_rflags, write8);
                if prev_cpl != 0 {
                    write64(frame::FS_BASE, s.cpu.seg[SREG_FS].base);
                    write64(frame::GS_BASE, s.cpu.seg[SREG_GS].base);
                    write64(
                        frame::KERNEL_GS_BASE,
                        msr_get(const { cpu::msr(cpu::MSR_KERNEL_GS_BASE).unwrap() }),
                    );
                    write64(frame::CR2, s.cpu.cr2);
                    write8(frame::CR8, s.cpu.cr8 as u8);
                    let (verw_base, verw_limit) = verw_gdt(&s.cpu);
                    write64(frame::VERW_GDT_BASE, verw_base);
                    write64(frame::VERW_GDT_LIMIT, verw_limit);
                }
                post_pending(s, true);
                next_rip_override = Some(lstar);
            }
            system::SYSRET => {
                if compat || i.size != 8 || s.cpu.efer & EFER_SCE == 0 || s.cpu.cpl != 0 {
                    return decline;
                }
                let (next_rip, r11) = unsafe {
                    (
                        (*frame_ptr).x[SRA[1] as usize],
                        (*frame_ptr).x[SRA[11] as usize],
                    )
                };
                let new_rflags = (r11 & syscalls::SYSRET_FLAGS) | 2;
                if !paging::canonical(next_rip)
                    || new_rflags & RFLAGS_TF != 0
                    || (new_rflags & RFLAGS_IF != 0 && events::held(s))
                {
                    return decline;
                }
                let read64 = |at: u32| unsafe { (FRAME_VA as *const u64).byte_add(at as usize).read_volatile() };
                let write8 = |at: u32, v: u8| unsafe { (FRAME_VA as *mut u8).add(at as usize).write_volatile(v) };
                let write64 = |at: u32, v: u64| unsafe { (FRAME_VA as *mut u64).byte_add(at as usize).write_volatile(v) };
                // Bank live CPL-0 GS_BASE and KERNEL_GS_BASE before zeroing CPL-0 secrets.
                s.cpu.seg[SREG_GS].base = read64(frame::GS_BASE);
                msr_set(
                    const { cpu::msr(cpu::MSR_KERNEL_GS_BASE).unwrap() },
                    read64(frame::KERNEL_GS_BASE),
                );
                write64(frame::KERNEL_GS_BASE, 0);
                write64(frame::CR2, 0);
                write8(frame::CR8, 0);
                write64(frame::VERW_GDT_BASE, 0);
                write64(frame::VERW_GDT_LIMIT, 0);
                let base = (msr_get(const { cpu::msr(cpu::MSR_STAR).unwrap() }) >> 48) as u16;
                let (new_nzcv, new_pf, new_af) = native_flags(new_rflags);
                unsafe {
                    (*frame_ptr).nzcv = new_nzcv;
                    (*frame_ptr).x[SRA[16] as usize] = new_pf;
                    (*frame_ptr).x[SRA[17] as usize] = new_af;
                }
                s.cpu.rflags = new_rflags;
                s.cpu.seg[SREG_SS] = syscalls::flat(base.wrapping_add(8) | 3, syscalls::SS_FLAT | syscalls::DPL3);
                s.cpu.seg[SREG_CS] = syscalls::flat(base.wrapping_add(16) | 3, syscalls::CS64 | syscalls::DPL3);
                s.cpu.cpl = 3;
                x87::bind_integer(next_rip, s.cpu.cr3 & !(1 << 63));
                frame::flag_bytes(new_rflags, write8);
                post_pending(s, true);
                next_rip_override = Some(next_rip);
            }
            system::UD => {
                if compat || s.cpu.cpl != 0 || i.length != 2 || (rip & 4095) != 0 || !host_cpu().hyperv_enabled() {
                    return decline;
                }
                let hc = hv::hypercall_msr();
                if hc & 1 == 0 || b.source_gpa[0] != (hc & !0xfff) {
                    return decline;
                }
                let prev_invalidations = s.invalidations;
                let (rcx, rdx, r8) = unsafe {
                    (
                        (*frame_ptr).x[SRA[1] as usize],
                        (*frame_ptr).x[SRA[2] as usize],
                        (*frame_ptr).x[SRA[8] as usize],
                    )
                };
                let status = hv::hypercall_regs(s, rcx, rdx, r8);
                unsafe { (*frame_ptr).x[SRA[0] as usize] = status };
                post_pending(s, true);
                if !events::none(s)
                    || lapic::due()
                    || io_pending(s)
                    || s.invalidations != prev_invalidations
                    || cache::pending_or_barrier(s.vcpus as usize)
                {
                    force_fallback = true;
                }
            }
            system::RDMSR => {
                if compat || !unsafe { try_frame_rdmsr(frame_ptr, s) } {
                    return decline;
                }
            }
            system::WRMSR => {
                if compat || !unsafe { try_frame_wrmsr(frame_ptr, s, &mut cr8_old_tpr, &mut force_fallback) } {
                    return decline;
                }
            }
            system::INVLPG => {
                let prev_invalidations = s.invalidations;
                if compat || !unsafe { try_frame_invlpg(frame_ptr, s, rip, &i) } {
                    return decline;
                }
                if s.invalidations != prev_invalidations {
                    force_fallback = true;
                }
            }
            system::CLFLUSH => {
                if compat || !unsafe { try_frame_clflush(frame_ptr, s, rip, &i) } {
                    return decline;
                }
            }
            system::NOP_RUN => {}
            _ => unreachable!(),
        }
        rip = match next_rip_override {
            Some(target_rip) => target_rip,
            None => {
                let next = rip.wrapping_add(u64::from(i.length));
                if compat { next & 0xffff_ffff } else { next }
            }
        };
        s.systems += 1;
        s.l2_hits += 1;
        if step_idx == 0 && ran_id.is_some() {
            s.linker += 1;
        }
        {
            let c = cache::control();
            c.system_counts[(i.kind & 127) as usize] += 1;
            c.page_hits += step_pages;
            c.rf_entry_pc = 0;
        }
        s.cpu.rflags &= !RFLAGS_RF;
        committed = true;
        if let Some(old_tpr) = cr8_old_tpr {
            if (s.cpu.cr8 ^ old_tpr) & 0xf0 != 0 {
                if s.cpu.rflags & RFLAGS_IF != 0 {
                    if (s.cpu.cr8 & 0xf0) < (old_tpr & 0xf0) && lapic::deliverable(s).is_some() {
                        return FrameSysResult::Fallback(rip);
                    }
                } else {
                    post_pending(s, false);
                }
            }
        }
        if recheck_context && s.cpu.code_context() != context {
            cache::control().fast_sys.armed = 0;
            return FrameSysResult::Fallback(rip);
        }
        if force_fallback {
            return FrameSysResult::Fallback(rip);
        }
        if i.kind != system::NOP_RUN {
            break;
        }
        if rip == s.stop_at {
            break;
        }
        let next = if let Some(b) = cache::sys_current(rip, context, generation)
            .filter(|b| b.owner == s.vcpu as u32 || !debug_refuses(s, rip, b, true))
        {
            Some((b, 1 + u64::from(b.source_gpa[1] != u64::MAX)))
        } else if let Some(((gpa0, flags0), hit0)) = page_record::answer_or_walk(s, rip & !4095) {
            let mut hit1 = false;
            let global = leaves(s, [flags0, cache::WALK_GLOBAL]) & cache::WALK_GLOBAL != 0;
            let found = cache::lookup_peek(rip, context, gpa0, false, None, |va| {
                let res = page_record::answer_or_walk(s, va)?;
                hit1 = res.1;
                Some(res.0)
            });
            found.and_then(|(b, f1)| {
                if b.flags & cache::SYSTEM != 0
                    && admit(s, cache::id_of(b), rip, generation, false) == cache::Admit::Yes
                {
                    if b.source_gpa[1] == u64::MAX && fast_sys_cacheable(&cache::system_of(b)) {
                        cache::sys_current_note(rip, context, b, global, generation);
                    }
                    Some((b, u64::from(hit0) + u64::from(f1.is_some() && hit1)))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let Some(next_pair) = next else {
            break;
        };
        cur = next_pair;
    }
    let target_context = s.cpu.code_context();
    unsafe { (*frame_ptr).x[0] = rip };
    let Some((target, used_hits)) = (unsafe { resolve_fast_target(s, rip, target_context, generation) }) else {
        return FrameSysResult::Fallback(rip);
    };
    if ran_id.is_some_and(|id| s.generation != generation || cache::block_by_id(id).flags & cache::DEAD != 0) {
        s.stale_links += 1;
    }
    let (target_entry, ac) = prepare_fast_enter(s, target, used_hits, true);
    if let Some(elr) = svc_elr
        && !ran_tail
    {
        if entry_i.kind == system::SYSCALL
            && entry_i.length == 2
            && entry_cpl == 3
            && target.spec == 0
        {
            let target_global = cache::l1_current_with_global(rip, target_context).is_some_and(|(_, g)| g);
            let fs = &mut cache::control().fast_sys;
            if fs.syscall_context != context {
                fs.syscall_sites = [[0; 2]; area::FAST_SYSCALL_SLOTS];
                fs.syscall_context = context;
            }
            let slot = ((elr >> 2) as usize) & (area::FAST_SYSCALL_SLOTS - 1);
            fs.syscall_sites[slot] = [elr, entry_rip];
            fs.lstar_entry = target_entry;
            fs.lstar = rip;
            fs.lstar_context = target_context;
            fs.lstar_global = u64::from(target_global);
            fs.armed = 0;
            refresh_fast_sys(s);
        } else if entry_i.kind == system::SYSRET && entry_i.size == 8 && entry_cpl == 0 {
            let fs = &mut cache::control().fast_sys;
            if fs.sysret_context != context {
                fs.sysret_sites = [[0; 2]; area::FAST_SYSRET_SLOTS];
                fs.sysret_global_mask = 0;
                fs.sysret_context = context;
            }
            let slot = ((elr >> 2) as usize) & (area::FAST_SYSRET_SLOTS - 1);
            fs.sysret_sites[slot] = [elr, entry_rip];
            if entry_global {
                fs.sysret_global_mask |= 1u64 << slot;
            } else {
                fs.sysret_global_mask &= !(1u64 << slot);
            }
            fs.armed = 0;
            refresh_fast_sys(s);
        }
    }
    FrameSysResult::Enter(target_entry, ac)
}
#[inline(never)]
unsafe fn try_rep_exit_zero(
    frame_ptr: *mut NativeFrame,
    s: &mut State,
    ran: &'static Block,
    point: u64,
    rip: u64,
    context: u64,
    generation: u64,
) -> FrameSysResult {
    if cfg!(feature = "io-test-hooks")
        || (cache::control().stop_test | cache::control().store_test) != 0
        || fast_boundary_decline(s).is_some()
        || ran.flags & (cache::STEP | cache::DEAD | cache::TAIL_FLAG) != 0
        || ran.context != context
        || cache::is_dead(ran)
    {
        return FrameSysResult::Declined;
    }
    let here = cache::running_rip(ran);
    let bits32 = cache::bits32(ran.context);
    if !ran
        .links
        .iter()
        .any(|p| u64::from(p.offset) == point && natemu_abi::pic::moved(p.target, ran.rip, here, bits32) == rip)
    {
        return FrameSysResult::Declined;
    }
    let raw_rcx = unsafe { (*frame_ptr).x[SRA[1] as usize] };
    let rcx = if bits32 { raw_rcx as u32 as u64 } else { raw_rcx };
    if rcx != 0 {
        return FrameSysResult::Declined;
    }
    let mut next_rip = here.wrapping_add(u64::from(ran.guest_bytes));
    if s.cpu.seg[SREG_CS].attributes & ATTR_L == 0 {
        next_rip &= 0xffff_ffff;
    }
    s.linker += 1;
    s.cpu.rflags &= !RFLAGS_RF;
    cache::control().rf_entry_pc = 0;
    unsafe { (*frame_ptr).x[0] = next_rip };
    let Some((target, used_hits)) = (unsafe { resolve_fast_target(s, next_rip, context, generation) }) else {
        return FrameSysResult::Fallback(next_rip);
    };
    let ran_id = cache::id_of(ran);
    if s.generation != generation || cache::block_by_id(ran_id).flags & cache::DEAD != 0 {
        s.stale_links += 1;
    }
    let (target_entry, ac) = prepare_fast_enter(s, target, used_hits, true);
    FrameSysResult::Enter(target_entry, ac)
}
#[inline(never)] // its frame stays out of `returned` (the nested-entry stack bound); it holds no state copy
unsafe fn sys_fast(frame_ptr: *mut NativeFrame, elr: u64) -> SysFastOutcome {
    // SAFETY: the record is this vCPU's (EL1-only); see the contract above.
    let s = unsafe { &mut *record() };
    let frame = unsafe { &*frame_ptr };
    let rip = frame.x[0];
    if rip == s.stop_at {
        return SysFastOutcome::SkipLinkFast;
    }
    let p = crate::perf::enter(crate::perf::LOOKUP);
    let generation = s.generation;
    let context = s.cpu.code_context();
    let svc = elr.wrapping_sub(4);
    let mut cached_exit = None;
    // U6: a decode this vCPU validated and nothing has invalidated since ([`cache::sys_current`]) is used as it is
    // (`main` took a current decode the same way): no page record, shared-table probe or `admit`. A peer's decode is
    // still held against this vCPU's limits (review M8), which may have moved.
    let current = cache::sys_current(rip, context, generation)
        .filter(|b| b.owner == s.vcpu as u32 || !debug_refuses(s, rip, b, true));
    let (sys_b, sys_pages, i) = if let Some(b) = current {
        crate::perf::leave(p);
        // Every sys_current_note admitted a one-page, fast_sys_cacheable SYSTEM record.
        let i = cache::system_of(b);
        debug_assert!(fast_sys_cacheable(&i));
        (b, 1, i)
    } else {
        cached_exit = cache::block_at(svc).and_then(|b| link_point_before(b, svc).map(|point| (b, point)));
        let cached_ran = cached_exit.map(|(b, point)| (b, u64::from(point.offset)));
        if let Some((b, o)) = cached_ran {
            if b.rep_exits != 0 && b.rep_exit(o) {
                crate::perf::leave(p);
                match unsafe { try_rep_exit_zero(frame_ptr, s, b, o, rip, context, generation) } {
                    FrameSysResult::Enter(entry, ac) => {
                        unsafe { resume_exception(frame_ptr, entry, BLOCK_SPSR | (*frame_ptr).nzcv, ac) }
                    }
                    FrameSysResult::Fallback(next_rip) => {
                        unsafe { fallback_after_frame_commit(frame_ptr, next_rip, Some(cache::id_of(b)), generation) }
                    }
                    FrameSysResult::Declined => return SysFastOutcome::SkipLinkFast,
                }
            }
        }
        if let Some((id, global)) = cache::l1_current_with_global(rip, context) {
            let b = cache::block_by_id(id);
            if cache::state_acquire(b) & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
                && b.flags & (cache::DEAD | cache::SYSTEM | cache::STEP | cache::TAIL_FLAG | area::INTERPRETED) == 0
                && b.context == context
                && cache::gens_live(b)
            {
                crate::perf::leave(p);
                return SysFastOutcome::L1Hit { id, global, ran: cached_ran };
            }
        }
        cache::control().unified.sys_current_misses += 1;
        let can_walk = sys_boundary_ok(s);
        let first_page = if can_walk {
            page_record::answer_or_walk(s, rip & !4095)
        } else {
            page_record::answer_peek(s, rip & !4095).map(|pair| (pair, true))
        };
        let Some(((gpa0, flags0), hit0)) = first_page else {
            crate::perf::leave(p);
            declined(s, rip, SysFastDecline::NotCurrent);
            return SysFastOutcome::None;
        };
        let global = leaves(s, [flags0, cache::WALK_GLOBAL]) & cache::WALK_GLOBAL != 0;
        let mut hit1 = false;
        let found = cache::lookup_peek(rip, context, gpa0, false, None, |va| {
            let res = if can_walk {
                page_record::answer_or_walk(s, va)?
            } else {
                (page_record::answer_peek(s, va)?, true)
            };
            hit1 = res.1;
            Some(res.0)
        });
        crate::perf::leave(p);
        let Some((b, f1)) = found else {
            declined(s, rip, SysFastDecline::NotCurrent);
            return SysFastOutcome::PageKnown { gpa0, flags0, hit0, ran: cached_ran };
        };
        if b.flags & cache::SYSTEM == 0 {
            return SysFastOutcome::Found {
                id: cache::id_of(b),
                gpa0,
                flags0,
                f1,
                hit0,
                hit1,
                ran: cached_ran,
            };
        }
        let i = cache::system_of(b);
        // A peer's decode of frames this vCPU has not marked goes the full way, which marks them.
        if !fast_sys_cacheable(&i) || admit(s, cache::id_of(b), rip, generation, false) != cache::Admit::Yes {
            declined(s, rip, SysFastDecline::NotCurrent);
            return SysFastOutcome::SkipLinkFast;
        }
        // One page only: a crossing decode's second leaf is not looked at here.
        if b.source_gpa[1] == u64::MAX {
            cache::sys_current_note(rip, context, b, global, generation);
        }
        (b, u64::from(hit0) + u64::from(f1.is_some() && hit1), i)
    };
    // The block that ran the exit and the exit's own link point (the one its `svc` follows), found once: its target (for
    // shared code its translation's, moved to the address it runs for, as in `linker`) must be x0.
    let (ran, point) = match cached_exit {
        Some(pair) => pair,
        None => {
            let Some(ran) = cache::block_at(svc) else {
                declined(s, rip, SysFastDecline::Boundary);
                return SysFastOutcome::SkipLinkFast;
            };
            let Some(point) = link_point_before(ran, svc) else {
                declined(s, rip, SysFastDecline::Other);
                return SysFastOutcome::SkipLinkFast;
            };
            (ran, point)
        }
    };
    let here = cache::running_rip(ran);
    if natemu_abi::pic::moved(point.target, ran.rip, here, cache::bits32(ran.context)) != rip {
        declined(s, rip, SysFastDecline::Other);
        return SysFastOutcome::SkipLinkFast;
    }
    if ran.flags & cache::STEP != 0
        || cache::is_dead(ran)
        || (ran.rep_exits != 0 && ran.rep_exit(u64::from(point.offset)))
    {
        declined(s, rip, SysFastDecline::Boundary);
        return SysFastOutcome::SkipLinkFast;
    }
    let ran_id = cache::id_of(ran);
    if frame_sys_kind(&i) {
        match unsafe {
            try_frame_sys(
                frame_ptr,
                s,
                rip,
                sys_b,
                sys_pages,
                Some(ran_id),
                generation,
                Some(elr),
                ran.flags & cache::TAIL_FLAG != 0,
            )
        } {
            FrameSysResult::Enter(entry, ac) => {
                unsafe { resume_exception(frame_ptr, entry, BLOCK_SPSR | (*frame_ptr).nzcv, ac) }
            }
            FrameSysResult::Fallback(next_rip) => {
                unsafe { fallback_after_frame_commit(frame_ptr, next_rip, Some(ran_id), generation) }
            }
            FrameSysResult::Declined => {
                if !sys_fast_kind(&i) {
                    return SysFastOutcome::SkipLinkFast;
                }
            }
        }
    }
    if !sys_boundary_ok(s) {
        declined(s, rip, SysFastDecline::Boundary);
        return SysFastOutcome::SkipLinkFast;
    }
    unsafe { sys_commit(s, &*frame_ptr, rip, i, Some(ran_id), Some(sys_pages)) };
    SysFastOutcome::SkipLinkFast
}
/// [`sys_fast`] from the bank on.
#[inline(always)]
unsafe fn sys_commit(
    s: &mut State,
    frame: &NativeFrame,
    rip: u64,
    i: System,
    ran: Option<u32>,
    sys_peek_pages: Option<u64>,
) {
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    s.cpu.rip = rip;
    completed(s);
    if !events::none(s) {
        return declined(s, rip, SysFastDecline::Boundary);
    }
    // (M2 task 4: SYSENTER, the kernel's 32-bit helper, commits with a non-null IA32_SYSENTER_CS, whatever EFER.SCE; SYSRETL,
    // without REX.W, returns to ECX, which is always canonical.)
    let sce = s.cpu.efer & EFER_SCE != 0;
    let commits = i.lock == 0
        && match i.kind {
            system::SYSCALL => sce && s.cpu.code_mode() == Some(CodeMode::Bits64),
            system::SYSRET => sce && s.cpu.cpl == 0 && (i.size != 8 || paging::canonical(s.cpu.gpr[1])),
            system::SYSENTER => msr_get(const { cpu::msr(cpu::MSR_SYSENTER_CS).unwrap() }) & 0xfffc != 0,
            // Resident-only MSR reads/writes and INVLPG (ECX is live on each visit; the resident
            // transaction still performs full architectural validation and delivers #GP if needed).
            system::RDMSR => {
                s.cpu.cpl == 0
                    && match s.cpu.gpr[1] as u32 {
                        0x802
                        | 0x808
                        | 0x810..=0x817
                        | cpu::MSR_FS_BASE
                        | cpu::MSR_GS_BASE
                        | cpu::MSR_KERNEL_GS_BASE => true,
                        cpu::MSR_HV_VP_INDEX | cpu::MSR_HV_TIME_REF_COUNT | cpu::MSR_HV_TPR => {
                            host_cpu().hyperv_enabled()
                        }
                        _ => false,
                    }
            }
            system::WRMSR => {
                s.cpu.cpl == 0
                    && match s.cpu.gpr[1] as u32 {
                        // Level-triggered EOI exits to the host (`REQUEST_IRQ` HVC); decline to `find`.
                        0x80b => !lapic::eoi_is_level(s),
                        cpu::MSR_HV_EOI => host_cpu().hyperv_enabled() && !lapic::eoi_is_level(s),
                        0x808
                        | 0x830
                        | 0x838
                        | cpu::MSR_FS_BASE
                        | cpu::MSR_GS_BASE
                        | cpu::MSR_KERNEL_GS_BASE => true,
                        cpu::MSR_HV_ICR
                        | cpu::MSR_HV_TPR
                        | cpu::MSR_HV_STIMER0_CONFIG..=cpu::MSR_HV_STIMER3_COUNT => {
                            host_cpu().hyperv_enabled()
                        }
                        _ => false,
                    }
            }
            system::INVLPG => s.cpu.cpl == 0,
            system::INT | system::IRET => true,
            // (U7, [`sys_fast_kind`]: the far transfers make their own checks and deliver their own faults, as IRET.)
            system::JMP_FAR | system::CALL_FAR | system::RET_FAR => true,
            _ => switch_system(&i),
        };
    if !commits {
        return declined(s, rip, SysFastDecline::Other);
    }
    if let Some(pages) = sys_peek_pages {
        let c = cache::control();
        c.revalidated += 1;
        c.page_hits += pages;
    }
    let generation = s.generation;
    let invalidations = s.invalidations;
    s.linker += u64::from(ran.is_some());
    s.l2_hits += 1;
    system(s, i);
    // (SYSRETL into 32-bit code whose segments translated code cannot run, `Cpu::compat_refused`: `find` raises its #GP.)
    if s.debug != 0
        || s.cpu.rflags & RFLAGS_TF != 0
        || !events::none(s)
        || s.invalidations != invalidations
        // Resume via find's drain if a peer requested work while switching roots or accessing memory.
        || (switch_system(&i) && cache::pending_or_barrier(s.vcpus as usize))
        || (s.cpu.seg[SREG_CS].attributes & ATTR_L == 0 && s.cpu.compat_refused().is_some())
    {
        declined(s, rip, SysFastDecline::After);
        unsafe { after_system(ran, generation, None) }
    }
    let context = s.cpu.code_context();
    cache::select_l1(context);
    // U6: the target as the dispatcher would find it. An L1 entry of this RIP in the context's table is a block this
    // vCPU admitted and has not drained since, under a mapping no TLB event has taken (a guard stub's entry: checked
    // against the code TLB here, as the stub would): generated code enters it from a computed exit with no further
    // check, and so does this. No shared-table lookup, no walk, no `admit`, no fill. (`main`'s `sys_fast` took a
    // current block the same way.) Anything else goes the long way below, which fills the entry.
    let rf = s.cpu.rflags & RFLAGS_RF != 0;
    let shadowed = s.cpu.mov_ss != 0 || s.sti_shadow != 0;
    let region_step = region_needs_step(s);
    let fast_declines = |b: &Block| {
        b.flags & cache::SYSTEM != 0
            || ((rf || shadowed) && (b.flags & cache::STI_FIRST != 0 || first_test_fires(b)))
            || (region_step
                && (b.flags & cache::REGION != 0 || cache::code_of(b).flags & cache::REGION != 0))
    };
    if s.cpu.rip != s.stop_at {
        let p = crate::perf::enter(crate::perf::LOOKUP);
        let hit = cache::l1_current(s.cpu.rip, context).filter(|&id| !fast_declines(cache::block_by_id(id)));
        crate::perf::leave(p);
        if let Some(target_id) = hit {
            s.l2_hits += 1;
            if ran.is_some_and(|id| s.generation != generation || cache::block_by_id(id).flags & cache::DEAD != 0) {
                s.stale_links += 1;
            }
            #[cfg(feature = "perf")]
            {
                cache::control().system_from[SYS_FAST] += 1;
            }
            unsafe {
                try_enter(s, Some(target_id));
                dispatch(s)
            }
        }
    }
    let p = crate::perf::enter(crate::perf::LOOKUP);
    let mut walks = WalkCache::new();
    let found = if s.cpu.rip == s.stop_at {
        None
    } else {
        match lookup_with_walks(s, s.cpu.rip, context, &mut walks, true) {
            Some(hit) => Some(hit),
            None => shared_fast(s, s.cpu.rip, context, None, Some(&mut walks), None, &mut false),
        }
    };
    crate::perf::leave(p);
    let Some((target, target_walked)) = found.filter(|(b, _)| !fast_declines(b))
    else {
        declined(s, rip, SysFastDecline::After);
        let (tlb_epoch, invlpg_serial) = {
            let c = cache::control();
            (c.epoch, c.invlpg_serial)
        };
        unsafe { after_system(ran, generation, Some((s.cpu.rip, context, s.cpu.cr3, s.generation, tlb_epoch, invlpg_serial, walks))) }
    };
    let target_id = cache::id_of(target);
    // (U2: a peer's block of frames this vCPU has not marked is entered the full way.)
    if admit(s, target_id, s.cpu.rip, s.generation, false) != cache::Admit::Yes
        || (target.flags & cache::TRANSLATION != 0 && cache::shared_at(target, s.cpu.rip, target_walked).is_err())
    {
        declined(s, rip, SysFastDecline::After);
        unsafe { after_system(ran, generation, None) }
    }
    s.l2_hits += 1;
    // As `linker` counts it: the exit's block killed meanwhile (an A write of the target's revalidation walk).
    if ran.is_some_and(|id| s.generation != generation || cache::block_by_id(id).flags & cache::DEAD != 0) {
        s.stale_links += 1;
    }
    // (DR7 arms nothing: no block is at a breakpoint.)
    cache::fill_l1(s.cpu.rip, target_id, target_walked);
    #[cfg(feature = "perf")]
    {
        cache::control().system_from[SYS_FAST] += 1;
    }
    unsafe {
        try_enter(s, Some(target_id));
        dispatch(s)
    }
}
/// Fast miss path (docs/restructure/fast-miss-plan.md): a dispatcher miss into a block that is current (or whose source pages the
/// page record says are mapped as the block's, [`page_record::revalidated_from_record`]) is served from the exit's frame, as
/// [`sys_fast`] serves a system call: no bank, no `find`, no state record written back, no new frame. Nothing in the guest's state
/// changes between the exit and the entry (no instruction runs), so the gate's frame already is the entry frame an L1 hit would
/// have entered with: x0 = the RIP, the static registers, the PF/AF registers, the Q registers, FPCR/FPSR and NZCV as the
/// exit left them, and the frame page's live bytes (DF, IF, the GS bases, the SIMD and x87 pending flags) are the page's own.
///
/// **The state record is authoritative only at a full entry, after [`bank`]; while generated code runs, the registers and the
/// frame page are** (the precedent is the L1 hit and the patched link). After a fast miss the record and the frame page are what
/// an L1 hit from the last full entry leaves them, plus RF cleared and `shadow_entry` 0. Every full entry banks before it reads
/// guest state and computes its RIP from the frame or the faulting site, never from the record, so a stale record is
/// never read for guest state (the readers reachable without a bank: `fp_exception`'s MXCSR/FPSR pairing, `bank_at`, `halt`'s
/// diagnostics and the resident-owned controls, none reads stale guest state).
///
/// Taken only where `find` would find nothing to do at this boundary: no debug trap, TF or armed breakpoint, no shadow, REP
/// boundary, plain step or wanted stop, no posted invalidation, I/O window, LAPIC expiry or backlog, no takeable event and no UC
/// shadow owing its barrier, and the target a live, current (or record-revalidated) block that is neither a system-instruction
/// decode nor the step block. Else it returns having written nothing but counters (and what `find` does again to the same
/// effect: the L1 table's selection, a block's revalidation), and [`missed`] runs as it always did. Each decline is counted by
/// reason (`Control::fast_declined`), a plain increment. Reads only resident memory (the record, `Control`, the L2 table, block
/// records, the L1 code through its write alias, the page record): no guest memory, no `hvc`, no walk.
///
/// In place like `sys_fast`: `s` is the record itself, no `State` copy on this frame (the nested-entry stack bound).
/// Checks every fast-path boundary invariant without mutating any state `linker`/`missed` rely on
/// (besides syncing CPL 0's live `IF` byte from `FRAME_VA`, which `bank` rewrites identically).
#[inline(always)]
fn fast_boundary_decline(s: &mut State) -> Option<usize> {
    if s.debug != 0 || s.cpu.rflags & RFLAGS_TF != 0 || s.cpu.dr[5] & DR7_ENABLES != 0 {
        return Some(fast_decline::DEBUG);
    }
    if s.cpu.mov_ss | s.sti_shadow | s.mid_string | s.plain_step | s.stop_wanted != 0 {
        return Some(fast_decline::BOUNDARY);
    }
    if cache::pending_or_barrier(s.vcpus as usize) {
        return Some(fast_decline::PENDING);
    }
    if io_pending(s) {
        return Some(fast_decline::IO);
    }
    if lapic::due() {
        return Some(fast_decline::LAPIC);
    }
    // The live IF and CR8 at CPL 0 are the frame page's bytes (what `bank` reads); `events::none` reads the record's, stale since the last
    // full entry (and rewritten by the next bank).
    let (prev_rflags, prev_cr8) = (s.cpu.rflags, s.cpu.cr8);
    let mut cr8_changed = false;
    if s.cpu.cpl == 0 {
        // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA.
        let live = unsafe { (FRAME_VA as *const u8).add(frame::IF as usize).read_volatile() } != 0;
        s.cpu.rflags = s.cpu.rflags & !RFLAGS_IF | if live { RFLAGS_IF } else { 0 };
        let live_cr8 = u64::from(unsafe { (FRAME_VA as *const u8).add(frame::CR8 as usize).read_volatile() });
        cr8_changed = live_cr8 != prev_cr8;
        s.cpu.cr8 = live_cr8;
    }
    if !events::none(s) {
        s.cpu.rflags = prev_rflags;
        s.cpu.cr8 = prev_cr8;
        return Some(fast_decline::EVENT);
    }
    if cr8_changed {
        post_pending(s, true);
    }
    if cache::control().uncached_count | cache::control().uncached_fence != 0 {
        return Some(fast_decline::UNCACHED);
    }
    // The PIC test modes perturb every miss: they take the full path.
    if cache::control().pic_test != 0 {
        return Some(fast_decline::STUDY);
    }
    None
}
/// Resolves an already-mapped block or shared translation from L2 using `page_record::answer_or_walk`,
/// caching any second-page walk in this call and returning `(found, page_hits_used)`.
fn lookup_with_page_record(
    s: &mut State,
    rip: u64,
    context: u64,
    gpa0: u64,
    flags0: u32,
    hit0: bool,
    unknown: &mut bool,
) -> (Option<(&'static Block, u32)>, u64) {
    let va1 = (rip & !4095).wrapping_add(4096);
    let va1_ok = natemu_abi::execution::canonical(va1) && !(cache::bits32(context) && va1 >> 32 != 0);
    let mut second: Option<(u64, u32, bool)> = None;
    let mut used_hits = u64::from(hit0);
    let has_trans = cache::has_translation(gpa0);
    let shared_first = has_trans
        && cache::control().reuse == area::REUSE_ON
        && cache::shares(context)
        && cache::user(context)
        && !cache::bits32(context)
        && flags0 & cache::WALK_GLOBAL == 0
        && cache::is_multi_va(gpa0);
    let mut sf_unknown = false;
    if shared_first {
        if let Some((b, walked)) = shared_fast(
            s,
            rip,
            context,
            Some((gpa0, flags0)),
            None,
            Some(&mut second),
            &mut sf_unknown,
        ) {
            if b.source_gpa[1] != u64::MAX && second.is_some_and(|s2| s2.2) {
                used_hits += 1;
            }
            return (Some((b, walked)), used_hits);
        }
    }
    let lookup_res = cache::lookup(rip, context, gpa0, false, &mut |snap| {
        // (U6: `execute_match` has just found the candidate's generations live; no second read here.)
        let f1 = if snap.paddr2 == u64::MAX {
            cache::WALK_GLOBAL
        } else if let Some((g1, f1, _)) = second {
            if g1 != snap.paddr2 {
                return cache::Mapped::No;
            }
            f1
        } else if !va1_ok {
            *unknown = true;
            return cache::Mapped::Unknown;
        } else {
            let Some(((g1, f1), h1)) = page_record::answer_or_walk(s, va1) else {
                *unknown = true;
                return cache::Mapped::Unknown;
            };
            second = Some((g1, f1, h1));
            if g1 != snap.paddr2 {
                return cache::Mapped::No;
            }
            f1
        };
        cache::Mapped::Yes(leaves(s, [flags0, f1]))
    });
    let found = match lookup_res {
        Err(cache::LookupBail) => {
            *unknown = true;
            None
        }
        Ok(Some((b, walked))) => {
            if b.source_gpa[1] != u64::MAX && second.is_some_and(|s2| s2.2) {
                used_hits += 1;
            }
            Some((b, walked))
        }
        Ok(None) if shared_first => {
            if sf_unknown {
                *unknown = true;
            }
            None
        }
        Ok(None) if !has_trans => None,
        Ok(None) => {
            let res = shared_fast(
                s,
                rip,
                context,
                Some((gpa0, flags0)),
                None,
                Some(&mut second),
                unknown,
            );
            if let Some((b, _)) = res {
                if b.source_gpa[1] != u64::MAX && second.is_some_and(|s2| s2.2) {
                    used_hits += 1;
                }
            }
            res
        }
    };
    (found, used_hits)
}

/// Common pre-`resume_exception` bookkeeping shared between [`miss_fast`], [`guard_miss_fast`], and [`link_fast`].
/// `resume_exception` itself stays directly inside each `ERET_CALLERS` function for stack/audit checking.
#[inline(always)]
fn prepare_fast_enter(s: &mut State, target: &'static Block, page_hits: u64, l2_hit: bool) -> (u64, u64) {
    // (U6: a position-independent translation, guarded or not, is entered at its full entry: x0 is its page base's
    // source.)
    let target_entry = if target.flags & (cache::GUARDED | cache::PIC) == cache::GUARDED {
        cache::block_entry(target)
    } else {
        cache::block_full_entry(cache::code_of(target))
    };
    s.cpu.rflags &= !RFLAGS_RF;
    let c = cache::control();
    c.rf_entry_pc = 0;
    c.page_hits += page_hits;
    s.shadow_entry = 0;
    s.blocks += 1;
    if l2_hit {
        s.l2_hits += 1;
    }
    select_guest_space(s);
    crate::perf::enter(crate::perf::GUEST);
    (target_entry, alignment_check(&s.cpu))
}
#[inline(never)]
unsafe fn miss_fast(frame_ptr: *mut NativeFrame) {
    // SAFETY: the record is this vCPU's (EL1-only); see [`sys_fast`].
    let s = unsafe { &mut *record() };
    let frame = unsafe { &*frame_ptr };
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(s.vcpu as usize, natemu_abi::execution::cache::io_test::MISS_FAST_CHECK);
    if cache::control().miss_fast_off != 0 {
        return;
    }
    if let Some(reason) = fast_boundary_decline(s) {
        return decline_fast(reason);
    }
    // The target (generated code changes none of the code context's inputs, as `sys_fast`'s contract states).
    let rip = frame.x[0];
    if rip == s.stop_at {
        return decline_fast(fast_decline::DEBUG);
    }
    let context = s.cpu.code_context();
    cache::select_l1(context);
    // U7: a system decode this vCPU validated and nothing has invalidated since ([`cache::sys_current`], as
    // [`sys_fast`] uses it) runs with no page record, lookup or `admit` when it is one of `sys_fast`'s kinds.
    {
        let p = crate::perf::enter(crate::perf::LOOKUP);
        let current = cache::sys_current(rip, context, s.generation)
            .filter(|b| b.owner == s.vcpu as u32 || !debug_refuses(s, rip, b, true));
        crate::perf::leave(p);
        if let Some(b) = current {
            let i = cache::system_of(b);
            if frame_sys_kind(&i) {
                match unsafe { try_frame_sys(frame_ptr, s, rip, b, 0, None, s.generation, None, false) } {
                    FrameSysResult::Enter(entry, ac) => {
                        cache::control().guard_dead_stub = 0;
                        unsafe { resume_exception(frame_ptr, entry, BLOCK_SPSR | (*frame_ptr).nzcv, ac) }
                    }
                    FrameSysResult::Fallback(next_rip) => {
                        cache::control().guard_dead_stub = 0;
                        unsafe { fallback_after_frame_commit(frame_ptr, next_rip, None, s.generation) }
                    }
                    FrameSysResult::Declined => {}
                }
            }
            if sys_fast_kind(&i) {
                cache::control().guard_dead_stub = 0;
                unsafe { sys_commit(s, &*frame_ptr, rip, i, None, None) };
            }
            return decline_fast(fast_decline::SYSTEM);
        }
    }
    if !natemu_abi::execution::canonical(rip) || (cache::bits32(context) && rip >> 32 != 0) {
        return decline_fast(fast_decline::NO_BLOCK);
    }
    let (remapped, mut unknown) = (cache::control().remapped, false);
    let p = crate::perf::enter(crate::perf::LOOKUP);
    let Some(((gpa0, flags0), hit0)) = page_record::answer_or_walk(s, rip & !4095) else {
        crate::perf::leave(p);
        return decline_fast(fast_decline::UNKNOWN);
    };
    let (found, used_hits) = lookup_with_page_record(s, rip, context, gpa0, flags0, hit0, &mut unknown);
    crate::perf::leave(p);
    let Some((target, target_walked)) = found else {
        // (A `No` the search passed over is counted again by the full path's walk.)
        cache::control().remapped = remapped;
        return decline_fast(if unknown { fast_decline::UNKNOWN } else { fast_decline::NO_BLOCK });
    };
    if target.flags & cache::SYSTEM != 0 {
        // M2 task 4: a kept IRET (U7: any of [`sys_fast_kind`]) runs from here in one pass ([`sys_commit`]); it returns
        // only having declined.
        let i = cache::system_of(target);
        if fast_sys_cacheable(&i) && admit(s, cache::id_of(target), rip, s.generation, false) == cache::Admit::Yes {
            if target.source_gpa[1] == u64::MAX {
                cache::sys_current_note(rip, context, target, target_walked & cache::WALK_GLOBAL != 0, s.generation);
            }
            if frame_sys_kind(&i) {
                match unsafe { try_frame_sys(frame_ptr, s, rip, target, used_hits, None, s.generation, None, false) } {
                    FrameSysResult::Enter(entry, ac) => {
                        cache::control().guard_dead_stub = 0;
                        unsafe { resume_exception(frame_ptr, entry, BLOCK_SPSR | (*frame_ptr).nzcv, ac) }
                    }
                    FrameSysResult::Fallback(next_rip) => {
                        cache::control().guard_dead_stub = 0;
                        unsafe { fallback_after_frame_commit(frame_ptr, next_rip, None, s.generation) }
                    }
                    FrameSysResult::Declined => {}
                }
            }
            if sys_fast_kind(&i) {
                cache::control().guard_dead_stub = 0;
                cache::control().page_hits += used_hits;
                unsafe { sys_commit(s, &*frame_ptr, rip, i, None, None) };
            }
        }
        cache::control().remapped = remapped;
        return decline_fast(fast_decline::SYSTEM);
    }
    if target.flags & cache::STEP != 0 {
        cache::control().remapped = remapped;
        return decline_fast(fast_decline::STEP);
    }
    let target_id = cache::id_of(target);
    // (U2: a peer's block of frames this vCPU has not marked is entered the full way.)
    if admit(s, target_id, rip, s.generation, false) != cache::Admit::Yes
        || (target.flags & cache::TRANSLATION != 0 && cache::shared_at(target, rip, target_walked).is_err())
    {
        cache::control().remapped = remapped;
        return decline_fast(fast_decline::NO_BLOCK);
    }
    cache::control().fast_taken += 1;
    cache::fill_l1(rip, target_id, target_walked);
    let (target_entry, ac) = prepare_fast_enter(s, target, used_hits, true);
    unsafe { resume_exception(frame, target_entry, BLOCK_SPSR | frame.nzcv, ac) }
}

/// Fast path for `svc::MISS` from a guard stub (`head == guard_miss`): validates `b` directly from `frame.x[1]`, checks
/// its RIP/context/fences and guest-physical mappings via `page_record` (or in-place `fetch_walk`), admits `b` without
/// touching L2 or L1, fills CTLB/GTLB directly, and resumes straight into `b`'s body. Returns `false` when a non-block
/// refusal or fault already settled the fast decline (`missed` runs without retrying `miss_fast`); returns `true` when
/// `b` did not match, was stale/unmarked, or its GPA remapped (`miss_fast` may still find the active block).
#[inline(never)]
unsafe fn guard_miss_fast(
    frame: &NativeFrame,
    b: &'static Block,
) -> bool {
    let s = unsafe { &mut *record() };
    if cache::control().miss_fast_off != 0 {
        return false;
    }
    if let Some(reason) = fast_boundary_decline(s) {
        decline_fast(reason);
        return false;
    }
    if !cache::guards_on() {
        return true;
    }
    let rip = frame.x[0];
    if rip == s.stop_at {
        decline_fast(fast_decline::DEBUG);
        return false;
    }
    let context = s.cpu.code_context();
    if !natemu_abi::execution::canonical(rip) || (cache::bits32(context) && rip >> 32 != 0) {
        decline_fast(fast_decline::NO_BLOCK);
        return false;
    }
    let pic = b.flags & cache::PIC != 0;
    let want_flags = cache::GUARDED | if pic { cache::PIC | cache::TRANSLATION } else { 0 };
    if b.flags
        & (cache::GUARDED
            | cache::DEAD
            | cache::TAIL_FLAG
            | cache::SYSTEM
            | cache::STEP
            | cache::INSTANCE
            | cache::PIC
            | cache::TRANSLATION)
        != want_flags
        || b.context != context
        || frame.x[1] != cache::block_guard_entry(b) + b.guard_miss_adr()
        || (!pic && b.rip != rip)
        || (pic && ((b.rip ^ rip) & ((1 << 63) | 0xfff) != 0 || cache::control().pic_test != 0))
    {
        return true;
    }
    if pic {
        let reuse = cache::control().reuse;
        let reuse_ok = reuse == natemu_abi::execution::cache::REUSE_ON
            || (reuse == natemu_abi::execution::cache::REUSE_CHECK
                && (b.flags & cache::TIER0 != 0 || cache::entry_checked(b, rip)));
        let page_fenced = |f| natemu_abi::execution::reuse_fenced(rip & !4095, true, f);
        if !reuse_ok
            || !cache::shares(context)
            || cache::control().reuse_fences.iter().any(|&f| page_fenced(f))
            || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)])
        {
            return true;
        }
    }
    let p = crate::perf::enter(crate::perf::LOOKUP);
    if !cache::spec_admits(b.spec, rip) {
        crate::perf::leave(p);
        return true;
    }
    let missed_gen = s.generation;
    let Some(((gpa0, flags0), hit0)) = page_record::answer_or_walk(s, rip & !4095) else {
        crate::perf::leave(p);
        decline_fast(fast_decline::UNKNOWN);
        return false;
    };
    if gpa0 != b.source_gpa[0] {
        if cache::l1_holds_other(context, rip, cache::id_of(b)) {
            cache::check_live_stub(b);
        }
        crate::perf::leave(p);
        return true;
    }
    let (flags1, hit1, gpa1) = if b.source_gpa[1] != u64::MAX {
        let va1 = (rip & !4095).wrapping_add(4096);
        if !natemu_abi::execution::canonical(va1) || (cache::bits32(context) && va1 >> 32 != 0) {
            crate::perf::leave(p);
            decline_fast(fast_decline::UNKNOWN);
            return false;
        }
        let Some(((g1, f1), h1)) = page_record::answer_or_walk(s, va1) else {
            crate::perf::leave(p);
            decline_fast(fast_decline::UNKNOWN);
            return false;
        };
        if g1 != b.source_gpa[1] {
            crate::perf::leave(p);
            return true;
        }
        (f1, h1, Some(g1))
    } else {
        (cache::WALK_GLOBAL, false, None)
    };
    let w = leaves(s, [flags0, flags1]);
    if pic
        && (cache::entered_moved(rip, gpa0, gpa1, w & cache::WALK_GLOBAL != 0, false)
            || !crate::cache_s1::shared_at_ok(b, rip, w))
    {
        crate::perf::leave(p);
        return true;
    }
    let walk_compat =
        crate::cache_s1::guard_walk_compatible(b.flags, cache::user(b.context), w & cache::WALK_GLOBAL != 0);
    if !walk_compat {
        cache::check_live_stub(b);
    }
    let target_id = cache::id_of(b);
    if admit(s, target_id, rip, missed_gen, false) != cache::Admit::Yes {
        crate::perf::leave(p);
        return true;
    }
    if pic && cache::shared_at(b, rip, w).is_err() {
        crate::perf::leave(p);
        return true;
    }
    crate::perf::leave(p);
    cache::control().fast_taken += 1;
    if !walk_compat {
        // Guard stub cannot be satisfied under this walk (e.g. supervisor `PTE.G` flipped 0 -> 1); overwrite any
        // unlisted guard-stub `DL1` entry with a body entry (`L1_GLOBAL` / `L1_LISTED`) so subsequent `DL1` calls
        // stop guard-missing.
        cache::select_l1(context);
        cache::fill_l1(rip, target_id, w);
    } else {
        cache::ctlb_fill(b, rip, w);
    }
    let (target_entry, ac) = prepare_fast_enter(s, b, u64::from(hit0) + u64::from(hit1), false);
    unsafe { resume_exception(frame, target_entry, BLOCK_SPSR | frame.nzcv, ac) }
}

/// Task C1: in-place `NativeFrame`-only fast path for literal `svc::LINK` exits before `linker`'s 800-byte `bank()` +
/// `find()`. Uses the block already resolved (or page record entry discovered) by `sys_fast`, verifies all boundary,
/// event, debug, source-block, and target `admit`/L1 invariants, patches the exit via `cache::link`, updates exact
/// bookkeeping, and resumes straight into the target via `resume_exception` — or declines untouched to `linker`.
#[inline(never)]
unsafe fn link_fast(frame: &NativeFrame, elr: u64, prefound: SysFastOutcome) {
    if matches!(prefound, SysFastOutcome::SkipLinkFast | SysFastOutcome::None) {
        return;
    }
    if cfg!(feature = "io-test-hooks") || (cache::control().stop_test | cache::control().store_test) != 0 {
        return;
    }
    // SAFETY: the record is this vCPU's (EL1-only); see [`sys_fast`].
    let s = unsafe { &mut *record() };
    if fast_boundary_decline(s).is_some() {
        return;
    }
    let rip = frame.x[0];
    let context = s.cpu.code_context();
    if rip == s.stop_at
        || (s.cpu.seg[SREG_CS].attributes & ATTR_L == 0 && (rip >> 32 != 0 || s.cpu.compat_refused().is_some()))
    {
        return;
    }
    let svc = elr.wrapping_sub(4);
    let ran_pair = match prefound {
        SysFastOutcome::L1Hit { ran, .. }
        | SysFastOutcome::Found { ran, .. }
        | SysFastOutcome::PageKnown { ran, .. } => ran,
        SysFastOutcome::SkipLinkFast | SysFastOutcome::None => return,
    };
    let Some((ran, at)) = ran_pair else {
        return;
    };
    if ran.flags & (cache::STEP | cache::DEAD | cache::TAIL_FLAG) != 0
        || ran.rep_exit(at)
        || ran.context != context
        || cache::is_dead(ran)
    {
        return;
    }
    let here = cache::running_rip(ran);
    let bits32 = cache::bits32(ran.context);
    if !ran
        .links
        .iter()
        .any(|p| u64::from(p.offset) == at && natemu_abi::pic::moved(p.target, ran.rip, here, bits32) == rip)
    {
        return;
    }
    let ran_id = cache::id_of(ran);
    let generation = s.generation;
    let remapped = cache::control().remapped;
    let prev_page_hits = cache::control().page_hits;
    let prev_reval = cache::control().revalidated;
    let (target, target_id, target_walked, from_l1, add_reval, add_page_hits) = match prefound {
        SysFastOutcome::SkipLinkFast | SysFastOutcome::None => return,
        SysFastOutcome::L1Hit { id, global, .. } => {
            let b = cache::block_by_id(id);
            if cache::state_acquire(b) & (cache::BLOCK_READY | cache::BLOCK_DEAD) != cache::BLOCK_READY
                || b.flags & (cache::DEAD | cache::SYSTEM | cache::STEP | cache::TAIL_FLAG | area::INTERPRETED) != 0
                || b.context != context
                || !cache::gens_live(b)
                || (b.spec != 0 && !cache::spec_admits(b.spec, rip))
                || (b.owner != s.vcpu as u32 && debug_refuses(s, rip, b, true))
                || (b.flags & cache::STI_FIRST != 0 && s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
            {
                return;
            }
            (b, id, if global { cache::WALK_GLOBAL } else { 0 }, true, false, 0)
        }
        SysFastOutcome::Found { id, gpa0, flags0, f1, hit0, hit1, .. } => {
            let cand = cache::block_by_id(id);
            let (b, walked, add_reval, add_hits) = if cand.spec != 0 && !cache::spec_admits(cand.spec, rip) {
                let p = crate::perf::enter(crate::perf::LOOKUP);
                let mut unknown = false;
                let (found, used_hits) = lookup_with_page_record(s, rip, context, gpa0, flags0, hit0, &mut unknown);
                crate::perf::leave(p);
                let Some((b, w)) = found else {
                    cache::control().remapped = remapped;
                    cache::control().page_hits = prev_page_hits;
                    cache::control().revalidated = prev_reval;
                    return;
                };
                // `cache::lookup` already counted `revalidated`.
                (b, w, false, used_hits)
            } else {
                let w = leaves(s, [flags0, f1.unwrap_or(cache::WALK_GLOBAL)]);
                (cand, w, true, u64::from(hit0) + u64::from(f1.is_some() && hit1))
            };
            if b.flags & (cache::SYSTEM | cache::STEP | cache::DEAD | cache::TAIL_FLAG | area::INTERPRETED) != 0
                || (b.flags & cache::STI_FIRST != 0 && s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
            {
                cache::control().remapped = remapped;
                cache::control().page_hits = prev_page_hits;
                cache::control().revalidated = prev_reval;
                return;
            }
            let tid = cache::id_of(b);
            if admit(s, tid, rip, generation, false) != cache::Admit::Yes {
                cache::control().remapped = remapped;
                cache::control().page_hits = prev_page_hits;
                cache::control().revalidated = prev_reval;
                return;
            }
            (b, tid, walked, false, add_reval, add_hits)
        }
        SysFastOutcome::PageKnown { gpa0, flags0, hit0, .. } => {
            let p = crate::perf::enter(crate::perf::LOOKUP);
            let mut unknown = false;
            let mut second: Option<(u64, u32, bool)> = None;
            let found = shared_fast(s, rip, context, Some((gpa0, flags0)), None, Some(&mut second), &mut unknown);
            crate::perf::leave(p);
            let Some((b, walked)) = found else {
                return;
            };
            if b.flags & (cache::SYSTEM | cache::STEP | cache::DEAD | cache::TAIL_FLAG | area::INTERPRETED) != 0
                || (b.flags & cache::STI_FIRST != 0 && s.cpu.rflags & RFLAGS_IF == 0 && events::held(s))
            {
                cache::control().page_hits = prev_page_hits;
                return;
            }
            let tid = cache::id_of(b);
            if admit(s, tid, rip, generation, false) != cache::Admit::Yes {
                cache::control().page_hits = prev_page_hits;
                return;
            }
            let hits = u64::from(hit0) + u64::from(b.source_gpa[1] != u64::MAX && second.is_some_and(|s2| s2.2));
            (b, tid, walked, false, false, hits)
        }
    };
    if cache::is_dead(ran)
        || (!from_l1 && target.flags & cache::TRANSLATION != 0 && cache::shared_at(target, rip, target_walked).is_err())
    {
        cache::control().remapped = remapped;
        cache::control().page_hits = prev_page_hits;
        cache::control().revalidated = prev_reval;
        return;
    }
    if add_reval {
        cache::control().revalidated += 1;
    }
    if add_page_hits != 0 {
        cache::control().page_hits += add_page_hits;
    }
    if natemu_abi::execution::cache::region(u64::from(ran.code)) == 3 {
        cache::control().r3_linker_traps += 1;
    }
    if cache::cold_exit(ran, at) {
        cache::control().cold_exits += 1;
        let raced = cache::readable_word(svc) != Some(natemu_abi::pic::SVC_LINK);
        cache::control().unified.cold_exits_by[usize::from(!raced)] += 1;
    }
    s.linker += 1;
    s.links += cache::drain_links(generation);
    cache::control().unified.link_trips += 1;
    if !(target.flags & ran.flags & cache::STI_FIRST != 0 && rip == here) {
        let target_global = target_walked & cache::WALK_GLOBAL != 0;
        let p = crate::perf::enter(crate::perf::PATCH);
        match cache::link(ran_id, target_id, here, rip, target_global) {
            cache::Linked::Made(n) => s.links += n,
            cache::Linked::Deferred => cache::queue_link(ran_id, target_id, here, rip, generation, target_global),
            _ => {}
        }
        crate::perf::leave(p);
    } else {
        cache::control().unified.link_none[natemu_abi::execution::cache::unified::NO_TARGET] += 1;
    }
    if !from_l1 {
        cache::select_l1(context);
        cache::fill_l1(rip, target_id, target_walked);
    }
    #[cfg(feature = "link-check")]
    cache::check_entry(cache::code_of(target));
    let (target_entry, ac) = prepare_fast_enter(s, target, 0, true);
    unsafe { resume_exception(frame, target_entry, BLOCK_SPSR | frame.nzcv, ac) }
}
fn shared_fast(
    s: &mut State,
    rip: u64,
    context: u64,
    pre_first: Option<(u64, u32)>,
    mut walks: Option<&mut WalkCache>,
    mut pre_second: Option<&mut Option<(u64, u32, bool)>>,
    unknown: &mut bool,
) -> Option<(&'static Block, u32)> {
    let (reuse, reuse_fences) = {
        let c = cache::control();
        (c.reuse, c.reuse_fences)
    };
    let check = reuse == natemu_abi::execution::cache::REUSE_CHECK;
    if !(reuse == natemu_abi::execution::cache::REUSE_ON || check) || !cache::shares(context) {
        return None;
    }
    let page_fenced = |f| natemu_abi::execution::reuse_fenced(rip & !4095, true, f);
    if reuse_fences.iter().any(|&f| page_fenced(f))
        || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)])
        || !natemu_abi::execution::canonical(rip)
        || cache::bits32(context) && rip >> 32 != 0
    {
        return None;
    }
    let (page, first) = match pre_first {
        Some(pair) => pair,
        None => match walks.as_deref_mut() {
            Some(w) => match w.get_first(s, rip, natemu_abi::page_study::REVAL) {
                Ok(pair) => pair,
                Err(_) => return None,
            },
            None => match page_record::answer_or_walk(s, rip & !4095) {
                Some((pair, _)) => pair,
                None => {
                    *unknown = true;
                    return None;
                }
            },
        },
    };
    if !cache::has_translation(page) {
        return None;
    }
    if cache::entered_moved(rip, page, None, false, false) {
        *unknown = true;
        return None;
    }
    let region_mode = if cache::multiblock_enabled() {
        cache::page_region_mode_live(page)
    } else {
        cache::HotPageRegionMode::None
    };
    if region_mode == cache::HotPageRegionMode::Claimed {
        return None;
    }
    let allow_tier0 = region_mode == cache::HotPageRegionMode::None;
    let mut local_second: Option<(u64, u32, bool)> = pre_second.as_deref().and_then(|o| *o);
    let mut cached_second: Option<(u64, u32)> = local_second.map(|(g, f, _)| (g, f));
    let mut resolve_second = |va: u64, walks: &mut Option<&mut WalkCache>, unknown: &mut bool| -> cache::MappedPage {
        if let Some(pair) = cached_second {
            return cache::MappedPage::Ok(pair.0, pair.1);
        }
        match walks.as_deref_mut() {
            Some(w) => match w.get_second(s, va, natemu_abi::page_study::REVAL) {
                Ok(pair) => {
                    cached_second = Some(pair);
                    cache::MappedPage::Ok(pair.0, pair.1)
                }
                Err(_) => cache::MappedPage::No,
            },
            None => {
                if !natemu_abi::execution::canonical(va) || (cache::bits32(context) && va >> 32 != 0) {
                    *unknown = true;
                    return cache::MappedPage::Unknown;
                }
                match page_record::answer_or_walk(s, va) {
                    Some(((g, f), hit)) => {
                        cached_second = Some((g, f));
                        local_second = Some((g, f, hit));
                        cache::MappedPage::Ok(g, f)
                    }
                    None => {
                        *unknown = true;
                        cache::MappedPage::Unknown
                    }
                }
            }
        }
    };
    let t = cache::translation_filtered(rip, page, context, allow_tier0, |va| {
        resolve_second(va, &mut walks, unknown)
    })
    .0;
    let Some(t) = t else {
        if let Some(slot) = pre_second.as_deref_mut() {
            *slot = local_second;
        }
        return None;
    };
    if (t.rip ^ rip) >> 12 != 0 && cache::user(context) && !cache::bits32(context) {
        cache::mark_multi_va(page);
    }
    let crosses = t.flags & cache::REGION == 0 && (rip & 4095) + u64::from(t.guest_bytes) > 4096;
    let second = if crosses {
        let va1 = (rip & !4095).wrapping_add(4096);
        let mapped = match resolve_second(va1, &mut walks, unknown) {
            cache::MappedPage::Ok(g, f) => Some((g, f)),
            _ => None,
        };
        if let Some(slot) = pre_second.as_deref_mut() {
            *slot = local_second;
        }
        let Some((next, flags)) = mapped else {
            return None;
        };
        if next != t.source_gpa[1] {
            return None;
        }
        flags
    } else {
        if let Some(slot) = pre_second.as_deref_mut() {
            *slot = local_second;
        }
        cache::WALK_GLOBAL
    };
    if cache::state_acquire(t) & (cache::BLOCK_READY | cache::BLOCK_DEAD) != cache::BLOCK_READY
        || !cache::gens_live(t)
        || t.flags & cache::DEAD != 0
        || check && t.flags & cache::TIER0 == 0 && !cache::entry_checked(t, rip)
    {
        return None;
    }
    let w = leaves(s, [first, second]);
    crate::cache_s1::shared_at_ok(t, rip, w).then_some((t, w))
}
/// One more decline of [`miss_fast`] for `reason` (`fast_decline`): a plain increment.
#[inline(always)]
fn decline_fast(reason: usize) {
    cache::control().fast_declined[reason] += 1;
}
/// Perf chunk 22, `perf` resident: [`Control::system_from`]'s slot (past the buckets) counting the system calls'
/// SYSCALLs and SYSRETs [`sys_fast`] ran to the end (the host reports it as `"?"`).
#[cfg(feature = "perf")]
const SYS_FAST: usize = crate::perf::FROM_SYS_FAST;
/// Why a literal exit to a kept SYSCALL or SYSRET did not run `sys_fast` to the end: no current decode (a CR3
/// load or TLB flush since it was last used); the boundary before it had something to do, or the exit was not an
/// ordinary one; the decode current but not committing; after the instruction, a trap or event to take or a target not
/// kept (`after_system`). An exit whose target holds no kept SYSCALL or SYSRET decode is not counted.
/// Counts a decline (`perf` resident only); before the instruction, only when the exit's RIP holds a kept SYSCALL or
/// SYSRET decode (current or not; looked up without a walk). The default resident does nothing here.
#[inline(always)]
fn declined(s: &State, rip: u64, reason: SysFastDecline) {
    #[cfg(feature = "perf")]
    {
        let syscall = |b: &Block| {
            b.flags & cache::SYSTEM != 0
                && sys_fast_kind(&cache::system_of(b))
        };
        if reason == SysFastDecline::After
            || cache::kept_at(rip, s.cpu.code_context()).is_some_and(syscall)
        {
            cache::control().record_sys_fast_decline(reason);
        }
    }
    #[cfg(not(feature = "perf"))]
    let _ = (s, rip, reason);
}
/// [`sys_fast`] after its instruction committed: the state is in the record; `find` goes on from its next boundary, and
/// the rest is the linker's (`ran`, the block whose exit it was; `generation`, the cache's before the instruction).
#[inline(never)]
unsafe fn after_system(
    ran: Option<u32>,
    generation: u64,
    walks: Option<(u64, u64, u64, u64, u64, u64, WalkCache)>,
) -> ! {
    let mut s = unsafe { load() };
    let found = unsafe { find_from(&mut s, true, walks) };
    // As `linker` counts them: a target killed as it was placed (stepped), or the exit's block gone meanwhile.
    if ran.is_some_and(|id| found.is_none() || s.generation != generation || cache::is_dead(cache::block_by_id(id))) {
        s.stale_links += 1;
    }
    match found {
        Some((target, _)) => {
            let id = (target.flags & cache::STEP == 0).then(|| cache::id_of(target));
            unsafe {
                try_enter(&mut s, id);
                dispatch(&mut s)
            }
        }
        None => step(&mut s),
    }
}

struct WalkCache {
    #[cfg(feature = "page-study")]
    first_sample: Option<page_study::WalkSample>,
    #[cfg(feature = "page-study")]
    second_sample: Option<page_study::WalkSample>,
    first: [Option<Result<(u64, u32), [u64; 3]>>; 2],
    second: [Option<Result<(u64, u32), [u64; 3]>>; 2],
}
impl WalkCache {
    const fn new() -> Self {
        Self {
            #[cfg(feature = "page-study")]
            first_sample: None,
            #[cfg(feature = "page-study")]
            second_sample: None,
            first: [None, None],
            second: [None, None],
        }
    }
    const fn slot(who: usize) -> usize {
        if cfg!(feature = "page-study") { who } else { 0 }
    }
    #[cfg(feature = "page-study")]
    fn sample_with<T>(who: usize, f: impl FnOnce() -> T) -> T {
        if who == natemu_abi::page_study::REVAL {
            let p = crate::perf::enter(crate::perf::REVALIDATE);
            let r = f();
            crate::perf::leave(p);
            r
        } else {
            f()
        }
    }
    #[cfg(feature = "page-study")]
    fn peek_first_study(&mut self, s: &mut State, va: u64) -> Result<(u64, u32), [u64; 3]> {
        self.first_sample
            .get_or_insert_with(|| {
                Self::sample_with(natemu_abi::page_study::REVAL, || {
                    page_study::walk_once(s, va, natemu_abi::page_study::REVAL)
                })
            })
            .result
    }
    fn get_first(&mut self, s: &mut State, va: u64, who: usize) -> Result<(u64, u32), [u64; 3]> {
        #[cfg(feature = "page-study")]
        {
            let slot = Self::slot(who);
            if let Some(r) = self.first[slot] {
                return r;
            }
            let sample = self.first_sample.get_or_insert_with(|| {
                Self::sample_with(who, || page_study::walk_once(s, va, who))
            });
            let r = page_study::commit_walk(s, sample, who);
            self.first[slot] = Some(r);
            return r;
        }
        #[cfg(not(feature = "page-study"))]
        {
            let slot = Self::slot(who);
            if let Some(r) = self.first[slot] {
                return r;
            }
            let p = (who == natemu_abi::page_study::REVAL)
                .then(|| crate::perf::enter(crate::perf::REVALIDATE));
            let r = page_translation(s, va, who);
            if let Some(p) = p {
                crate::perf::leave(p);
            }
            self.first[slot] = Some(r);
            r
        }
    }
    fn get_second(&mut self, s: &mut State, va: u64, who: usize) -> Result<(u64, u32), [u64; 3]> {
        #[cfg(feature = "page-study")]
        {
            let slot = Self::slot(who);
            if let Some(r) = self.second[slot] {
                return r;
            }
            let sample = self.second_sample.get_or_insert_with(|| {
                Self::sample_with(who, || page_study::walk_once(s, va, who))
            });
            let r = page_study::commit_walk(s, sample, who);
            self.second[slot] = Some(r);
            return r;
        }
        #[cfg(not(feature = "page-study"))]
        {
            let slot = Self::slot(who);
            if let Some(r) = self.second[slot] {
                return r;
            }
            let p = (who == natemu_abi::page_study::REVAL)
                .then(|| crate::perf::enter(crate::perf::REVALIDATE));
            let r = page_translation(s, va, who);
            if let Some(p) = p {
                crate::perf::leave(p);
            }
            self.second[slot] = Some(r);
            r
        }
    }
    fn reval_first(&mut self, s: &mut State, va: u64) -> Result<(u64, u32), [u64; 3]> {
        self.get_first(s, va, natemu_abi::page_study::REVAL)
    }
    fn reval_second(&mut self, s: &mut State, va: u64) -> Result<(u64, u32), [u64; 3]> {
        self.get_second(s, va, natemu_abi::page_study::REVAL)
    }
    fn cached_second(&self) -> Option<Result<(u64, u32), [u64; 3]>> {
        self.second[Self::slot(natemu_abi::page_study::REVAL)]
    }
}

enum ReuseOutcome {
    Ready(&'static Block),
    Stale,
    Flushed,
    Full,
    TooBig,
    Ask(Reply),
}

/// What the host answered a request with.
enum Reply {
    /// A block staged (its header).
    Block(Header),
    /// The system instruction at `s.cpu.rip`, decoded (translate requests only).
    System(System),
    /// The instruction fetch at `s.cpu.rip` faults ([`REPLY_FETCH_FAULT`]): the exception to deliver.
    Fault([u64; 3]),
}
unsafe fn request_with_walks(s: &mut State, kind: u64, walks: &mut WalkCache) -> Reply {
    let block = matches!(kind, REQUEST_TRANSLATE | REQUEST_CHECK_TRANSLATE);
    loop {
        let sg = [apply_first_opts(s, block, block, walks), 0];
        if let Some(reply) = unsafe { try_ask_opts(s, kind, block, walks, sg) } {
            return reply;
        }
        *walks = WalkCache::new();
    }
}
unsafe fn request_step_with_walks(s: &mut State, walks: &mut WalkCache, mark_pages: bool) -> (Reply, u64) {
    loop {
        let missed = s.generation;
        let sg = [apply_first_opts(s, false, mark_pages, walks), 0];
        if let Some(reply) = unsafe { try_ask_opts(s, REQUEST_STEP, mark_pages, walks, sg) } {
            return (reply, missed);
        }
        *walks = WalkCache::new();
    }
}
fn sample_fetch_gen(s: &mut State, gpa: u64, is_second: bool) -> u32 {
    use core::sync::atomic::Ordering::SeqCst;
    let mut g = cache::page_gen(gpa).load(SeqCst);
    while g == area::store::GEN_ROLLED {
        cache::control().reset_cause = area::unified::RESET_WRAP as u64 + 1;
        flush(s);
        if is_second && s.fetch[0] != u64::MAX {
            let mut g0 = cache::page_gen(s.fetch[0]).load(SeqCst);
            while g0 == area::store::GEN_ROLLED {
                flush(s);
                g0 = cache::page_gen(s.fetch[0]).load(SeqCst);
            }
            cache::control().fetch_gen[0] = g0;
            mark(s, s.fetch[0]);
        }
        g = cache::page_gen(gpa).load(SeqCst);
    }
    g
}
fn apply_first(s: &mut State, block: bool, walks: &mut WalkCache) -> u64 {
    apply_first_opts(s, block, block, walks)
}
fn apply_first_opts(s: &mut State, block: bool, mark_pages: bool, walks: &mut WalkCache) -> u64 {
    (s.fetch, s.fetch_fault) = ([u64::MAX; 2], [fetch::NONE; 3]);
    {
        let c = cache::control();
        c.fetched = 0;
        c.fetch_gen = [0; 2];
    }
    let mut sg0 = 0;
    if s.cpu.rip != s.stop_at {
        let p = crate::perf::enter(crate::perf::FETCH);
        match walks.get_first(s, s.cpu.rip, natemu_abi::page_study::PLACE) {
            Ok((gpa, flags)) => {
                cache::control().fetched |= u64::from(flags);
                s.fetch[0] = gpa;
                if mark_pages {
                    cache::control().fetch_gen[0] = sample_fetch_gen(s, gpa, false);
                    mark(s, gpa);
                }
                split_wait(s, &[gpa]);
                if !block {
                    sg0 = cache::split_gen(gpa);
                }
            }
            Err(fault) => s.fetch_fault = fault,
        }
        crate::perf::leave(p);
    }
    sg0
}
fn apply_second(s: &mut State, va: u64, block: bool, walks: &mut WalkCache) -> u64 {
    apply_second_opts(s, va, block, block, walks)
}
fn apply_second_opts(s: &mut State, va: u64, block: bool, mark_pages: bool, walks: &mut WalkCache) -> u64 {
    let mut sg1 = 0;
    let p = crate::perf::enter(crate::perf::FETCH);
    match walks.get_second(s, va, natemu_abi::page_study::PLACE) {
        Ok((gpa, flags)) => {
            cache::control().fetched |= u64::from(flags) << 8;
            s.fetch[1] = gpa;
            if mark_pages {
                cache::control().fetch_gen[1] = sample_fetch_gen(s, gpa, true);
                mark(s, gpa);
            }
            split_wait(s, &[gpa]);
            if !block {
                sg1 = cache::split_gen(gpa);
            }
        }
        Err(fault) => s.fetch_fault = fault,
    }
    crate::perf::leave(p);
    sg1
}
/// [`request`] after [`apply_first`] (and the next page's walk, if made). For uncached step requests (`!block`),
/// returns `None` if a peer split lock on a fetched page's `SPLIT_GEN` stripe was active or moved across
/// `TRANSLATE_HVC` on a `REPLY_ADMITTED` or `REPLY_SYSTEM` reply, so the caller retries cleanly.
unsafe fn try_ask_with_walks(
    s: &mut State,
    kind: u64,
    walks: &mut WalkCache,
    sg: [u64; 2],
) -> Option<Reply> {
    let block = matches!(kind, REQUEST_TRANSLATE | REQUEST_CHECK_TRANSLATE);
    unsafe { try_ask_opts(s, kind, block, walks, sg) }
}
unsafe fn try_ask_opts(
    s: &mut State,
    kind: u64,
    mark_pages: bool,
    walks: &mut WalkCache,
    mut sg: [u64; 2],
) -> Option<Reply> {
    let block = matches!(kind, REQUEST_TRANSLATE | REQUEST_CHECK_TRANSLATE);
    let bits32 = s.cpu.code_mode() != Some(CodeMode::Bits64);
    let page = s.cpu.rip & !4095;
    s.x87_guess = 0;
    s.region_request = if kind == REQUEST_TRANSLATE
        && !bits32
        && s.fetch[0] != u64::MAX
        && cache::page_prefers_region(s.fetch[0], cache::control().fetch_gen[0])
    {
        1
    } else if kind == REQUEST_CHECK_TRANSLATE && !bits32 && s.fetch[0] != u64::MAX {
        s.region_request
    } else {
        0
    };
    if block && s.cpu.code_mode() == Some(CodeMode::Compat32) {
        let (word, bit) = natemu_abi::execution::cache::x87_varied_bit(s.cpu.rip);
        if cache::control().x87_varied[word] & bit == 0 {
            let byte = |at: u32| u64::from(unsafe { (FRAME_VA as *const u8).add(at as usize).read_volatile() });
            s.x87_guess = 0x1000 | (byte(frame::X87_TOP) & 7) << 8 | byte(frame::X87_FTW);
        }
    }
    loop {
        let prev = cache::barrier_leave_host(s);
        unsafe {
            s.request = kind;
            s.reply = NONE;
            write_record(record(), s);
            let p = crate::perf::enter(crate::perf::HOST);
            asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
            crate::perf::leave(p);
            *s = load();
        }
        cache::barrier_return_host(s, prev);
        if s.reply != REPLY_NEXT_PAGE {
            break;
        }
        if s.fetch[0] == u64::MAX || s.fetch[1] != u64::MAX || s.fetch_fault[0] != fetch::NONE {
            halt(s, stop::BAD_REPLY)
        }
        if s.cpu.code_mode() != Some(CodeMode::Bits64) && page == 0xffff_f000 {
            s.fetch_fault = fetch::encode(Fault::Noncanonical);
        } else {
            sg[1] = apply_second_opts(s, page.wrapping_add(4096), block, mark_pages, walks);
        }
    }
    if matches!(s.reply, REPLY_ADMITTED | REPLY_SYSTEM) {
        let mut pages = [0u64; 2];
        let mut n = 0;
        for &g in &s.fetch {
            if g != u64::MAX {
                pages[n] = g;
                n += 1;
            }
        }
        if n != 0 {
            split_wait(s, &pages[..n]);
        }
        if !block {
            for (k, &g) in s.fetch.iter().enumerate() {
                if g != u64::MAX && (sg[k] & 1 != 0 || cache::split_gen(g) != sg[k]) {
                    s.request = NONE;
                    s.region_request = 0;
                    return None;
                }
            }
        }
    }
    if s.reply == REPLY_PARK {
        halt(s, stop::PARKED)
    }
    if s.reply == REPLY_FETCH_FAULT {
        s.request = NONE;
        s.region_request = 0;
        return Some(Reply::Fault(match fetch::decode(s.fetch_fault) {
            Some(Fault::Page { address, error }) => [14, error, address],
            Some(Fault::Noncanonical) => [13, 0, 0],
            _ => halt(s, stop::BAD_REPLY),
        }));
    }
    // (A step request may be answered with a decode too: X2's step after a shadow-setting instruction.)
    if s.reply == REPLY_SYSTEM {
        if !s.system.well_formed() {
            halt(s, stop::BAD_REPLY)
        }
        // The pages its bytes came from (the next one only when the decode needed it, [`REPLY_NEXT_PAGE`]).
        s.source_gpa = s.fetch;
        s.request = NONE;
        s.region_request = 0;
        return Some(Reply::System(s.system));
    }
    let h = staged();
    let table_end =
        (h.sites_offset as usize).checked_add(h.sites_count as usize * size_of::<Site>());
    // (Perf chunk 10: a template's relocations are read from the staged table too.)
    let relocs_end = (h.relocs_offset as usize)
        .checked_add(h.relocs_count as usize * size_of::<object::Reloc>());
    let is_region = h.settings & object::SETTING_REGION != 0;
    let region_ok = if is_region {
        let stops_bytes = (h.stops_count as usize).checked_mul(size_of::<object::RegionStop>());
        let stops_end = stops_bytes.and_then(|n| (h.stops_offset as usize).checked_add(n));
        block
            && !bits32
            && u64::from(h.span_lo) <= (s.cpu.rip & 4095)
            && usize::from(h.span_lo) + h.guest_bytes as usize <= 4096
            && h.stops_count > 0
            && h.stops_count <= u32::from(u16::MAX)
            && h.stops_offset % 4 == 0
            && stops_end.is_some_and(|end| end <= STAGING_BYTES)
    } else {
        true
    };
    let crosses = if is_region {
        false
    } else {
        (s.cpu.rip & 4095) + u64::from(h.guest_bytes) > 4096
    };
    s.source_gpa = [s.fetch[0], if crosses { s.fetch[1] } else { u64::MAX }];
    if s.reply != REPLY_ADMITTED
        || !region_ok
        || h.guest_rip != s.cpu.rip
        || h.guest_bytes == 0
        || s.source_gpa[0] == u64::MAX
        || (crosses && s.source_gpa[1] == u64::MAX)
        || h.code_size as usize > natemu_abi::execution::cache::MAX_BLOCK_BYTES
        || h.code_offset as usize + h.code_size as usize > STAGING_BYTES
        || table_end.is_none_or(|end| end > STAGING_BYTES)
        || (s.relocatable != 0 && relocs_end.is_none_or(|end| end > STAGING_BYTES))
        // Host-supplied link points name words the linker may rewrite: each whole exit inside the code, as admitted (a
        // move of the point's target into x0 starting with the point's word, `svc #LINK` right after it).
        || s.link_points.iter().any(|p| p.offset != 0 && !link_point(&h, p))
        // The placeholder the resident relocates ([`cache::place`]).
        || (s.dispatch_exit != 0
            && (s.dispatch_exit % 4 != 0
                || s.dispatch_exit + 4 > u64::from(cache::placed_size(&h))
                || staged_word(&h, s.dispatch_exit) != DISPATCH_PLACEHOLDER))
    {
        halt(s, stop::BAD_REPLY)
    }
    s.request = NONE;
    s.region_request = 0;
    Some(Reply::Block(h))
}
/// Perf chunk 10, reuse inside the resident: after RIP's page is walked and marked (as for a request), the block for
/// `s.cpu.rip` copied from a template found by the hint table: a live block of this vCPU from the same frame at the same
/// page offset and half, in the same context ([`cache::template`]), which the host found a template (its answer depended
/// only on bytes of its pages before their end, nothing cut it). For a template crossing into a second page that page is
/// walked and marked too, and its frame must be the template's. Then pending invalidations are taken: a template still
/// live after its pages were marked again holds the bytes those frames hold now (any write since it was placed killed it,
/// or was posted and is drained here). The copy is rewritten for the RIP by the re-check every RIP-dependent admission
/// rule needs ([`cache::copy`]) and is then an ordinary block (the caller keeps it as a host-placed one, [`kept`]).
/// Not when the vCPU's stop RIP or one of the host's fences ([`cache::Control::reuse_fences`]) lies in the bytes the host
/// would fetch, or an instruction breakpoint is armed (blocks start at each). `Err(Some)`: the copy; `Err(None)`: full
/// (the caller flushes); `Ok`: the host's reply to the request ([`ask`], with the walk already made).
unsafe fn reused(
    s: &mut State,
    context: u64,
    missed: u64,
    walks: &mut WalkCache,
) -> ReuseOutcome {
    apply_first(s, true, walks);
    if s.generation != missed {
        unwalk(s);
        return ReuseOutcome::Flushed;
    }
    let rip = s.cpu.rip;
    let (fetched, reuse_fences, reuse_mode) = {
        let c = cache::control();
        (c.fetched, c.reuse_fences, c.reuse)
    };
    let global = leaves(s, [fetched as u32 & 0xff, cache::WALK_GLOBAL]) & cache::WALK_GLOBAL != 0;
    if cache::entered_moved(rip, s.fetch[0], None, s.fetch[0] != u64::MAX && global, true) {
        cache::control().remapped += 1;
    }
    let region_mode = if s.fetch[0] != u64::MAX {
        cache::page_region_mode(s.fetch[0], cache::control().fetch_gen[0])
    } else {
        cache::HotPageRegionMode::None
    };
    if region_mode == cache::HotPageRegionMode::Claimed {
        return ReuseOutcome::Ask(
            match unsafe { try_ask_with_walks(s, REQUEST_TRANSLATE, walks, [0; 2]) } {
                Some(reply) => reply,
                None => {
                    *walks = WalkCache::new();
                    unsafe { request_with_walks(s, REQUEST_TRANSLATE, walks) }
                }
            },
        );
    }
    let cross_fenced = reuse_fences
        .iter()
        .any(|&f| natemu_abi::execution::reuse_fenced(rip, true, f))
        || natemu_abi::execution::reuse_fenced(rip, true, [s.stop_at, s.stop_at.wrapping_add(1)]);
    let allow_tier0 = region_mode == cache::HotPageRegionMode::None
        && (s.fetch[0] == u64::MAX
            || !cache::page_prefers_fexc(s.fetch[0], cache::control().fetch_gen[0]));
    let (template, wrong_page1) =
        if reuse_mode != cache::REUSE_OFF && s.fetch[0] != u64::MAX && s.cpu.dr[5] & DR7_ENABLES == 0 {
            cache::template_filtered(rip, s.fetch[0], context, allow_tier0, |va| {
                if cross_fenced {
                    return cache::MappedPage::No;
                }
                match walks.get_second(s, va, natemu_abi::page_study::REVAL) {
                    Ok((g, f)) => cache::MappedPage::Ok(g, f),
                    Err(_) => cache::MappedPage::No,
                }
            })
        } else {
            (None, false)
        };
    if template.is_none() && wrong_page1 {
        cache::control().reuse_refused[0] += 1;
        if let Some(Ok((gpa1, _))) = walks.cached_second()
            && cache::entered_moved(rip, s.fetch[0], Some(gpa1), false, true)
        {
            cache::control().remapped += 1;
        }
    }
    // (U2, D11: a template compiled for an x87 guess whose test fired here is no template for this vCPU.)
    if let Some(b) = template.filter(|b| cache::spec_admits(b.spec, rip)) {
        let b_id = cache::id_of(b);
        let guest_bytes = b.guest_bytes;
        cache::control().fkey_found += 1;
        if !cache::hinted(rip, s.fetch[0], context) {
            cache::control().fkey_lost += 1;
        }
        let p = crate::perf::enter(crate::perf::REUSE);
        let crosses = b.flags & cache::REGION == 0 && (rip & 4095) + u64::from(guest_bytes) > 4096;
        let fenced = |fence| natemu_abi::execution::reuse_fenced(rip, crosses, fence);
        let mut refused = reuse_fences.iter().any(|&f| fenced(f))
            || fenced([s.stop_at, s.stop_at.wrapping_add(1)]);
        let generation = s.generation;
        if !refused && crosses {
            apply_second(s, (rip & !4095).wrapping_add(4096), true, walks);
        }
        if !refused {
            take_invalidations(s);
        }
        if crosses && cache::entered_moved(rip, s.fetch[0], Some(s.fetch[1]), false, true) {
            cache::control().remapped += 1;
        }
        if s.generation != generation || s.generation != missed {
            unwalk(s);
            crate::perf::leave(p);
            return ReuseOutcome::Flushed;
        }
        let b = cache::block_by_id(b_id);
        let b_live = cache::state_acquire(b) & (cache::BLOCK_READY | cache::BLOCK_DEAD)
            == cache::BLOCK_READY
            && cache::gens_live(b)
            && b.flags & cache::DEAD == 0;
        refused |= !b_live || (crosses && s.fetch[1] != b.source_gpa[1]);
        let kind = if refused {
            Some(0)
        } else {
            s.source_gpa = [s.fetch[0], if crosses { s.fetch[1] } else { u64::MAX }];
            let fetch_gen = cache::control().fetch_gen;
            let walk = walked(s);
            let page_fenced = |f| natemu_abi::execution::reuse_fenced(rip & !4095, true, f);
            let reuse_fences = cache::control().reuse_fences;
            let limited = reuse_fences.iter().any(|&f| page_fenced(f))
                || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)]);
            if (b.rip ^ rip) >> 12 != 0 && cache::user(context) && !cache::bits32(context) {
                cache::mark_multi_va(s.fetch[0]);
            }
            let upgrade_tier0_pic = !limited
                && !crosses
                && b.flags & (cache::TIER0 | cache::TRANSLATION | cache::PIC) == cache::TIER0
                && cache::is_multi_va(s.fetch[0])
                && cache::control().tier0 != 0
                && cache::control().reuse == area::REUSE_ON
                && cache::shares(context)
                && cache::user(context)
                && !cache::bits32(context)
                && walk & cache::WALK_GLOBAL == 0
                && rip >> 63 == 0
                && natemu_abi::pic::reaches(rip & !0xfff)
                && (cache::control().pic_test | cache::control().stop_test | cache::control().store_test) == 0
                && !cache::page_prefers_fexc(s.fetch[0], fetch_gen[0]);
            if upgrade_tier0_pic {
                None
            } else {
            let need_share = !limited
                && b.flags & cache::TRANSLATION == 0
                && !cache::is_unshareable(b)
                && walk & cache::WALK_GLOBAL == 0
                && cache::shares(b.context);
            let already_translation = !limited && b.flags & cache::TRANSLATION != 0;
            let shared_id = if already_translation {
                Some(b_id)
            } else if need_share {
                match cache::share(s, None, b_id, walk & cache::WALK_GLOBAL != 0) {
                    cache::ShareOutcome::Ready(t_id) => Some(t_id),
                    cache::ShareOutcome::Ineligible
                    | cache::ShareOutcome::Full
                    | cache::ShareOutcome::TooBig => None,
                    cache::ShareOutcome::Stale => {
                        unwalk(s);
                        crate::perf::leave(p);
                        return ReuseOutcome::Stale;
                    }
                    cache::ShareOutcome::Flushed => {
                        unwalk(s);
                        crate::perf::leave(p);
                        return ReuseOutcome::Flushed;
                    }
                }
            } else {
                None
            };
            let made = match shared_id {
                Some(t_id) => cache::shared_at(cache::block_by_id(t_id), rip, walk)
                    .map(cache::PlaceOutcome::Ready),
                None => cache::copy(
                    b_id,
                    rip,
                    s.source_gpa,
                    fetch_gen,
                    walk,
                    s.generation,
                    missed,
                    s,
                ),
            };
            match made {
                Ok(cache::PlaceOutcome::Ready(placed)) => {
                    crate::perf::leave(p);
                    cache::control().reuse_copies += 1;
                    return ReuseOutcome::Ready(placed);
                }
                Ok(cache::PlaceOutcome::Stale) => {
                    unwalk(s);
                    crate::perf::leave(p);
                    return ReuseOutcome::Stale;
                }
                Ok(cache::PlaceOutcome::Flushed) => {
                    unwalk(s);
                    crate::perf::leave(p);
                    return ReuseOutcome::Flushed;
                }
                Ok(cache::PlaceOutcome::Full) => {
                    crate::perf::leave(p);
                    return ReuseOutcome::Full;
                }
                Ok(cache::PlaceOutcome::TooBig) => {
                    crate::perf::leave(p);
                    return ReuseOutcome::TooBig;
                }
                Err(kind) => Some(kind),
            }
            }
        };
        if let Some(k) = kind {
            cache::control().reuse_refused[k] += 1;
        }
        unwalk(s);
        crate::perf::leave(p);
    }
    if region_mode == cache::HotPageRegionMode::Active {
        return ReuseOutcome::Ask(
            match unsafe { try_ask_with_walks(s, REQUEST_TRANSLATE, walks, [0; 2]) } {
                Some(reply) => reply,
                None => {
                    *walks = WalkCache::new();
                    unsafe { request_with_walks(s, REQUEST_TRANSLATE, walks) }
                }
            },
        );
    }
    if let Some(outcome) = unsafe { try_tier0(s, context, missed) } {
        return outcome;
    }
    match unsafe { pooled(s, context, missed, walks) } {
        Some(cache::PlaceOutcome::Ready(placed)) => ReuseOutcome::Ready(placed),
        Some(cache::PlaceOutcome::Stale) => ReuseOutcome::Stale,
        Some(cache::PlaceOutcome::Flushed) => ReuseOutcome::Flushed,
        Some(cache::PlaceOutcome::Full) => ReuseOutcome::Full,
        Some(cache::PlaceOutcome::TooBig) => ReuseOutcome::TooBig,
        None => ReuseOutcome::Ask(
            match unsafe { try_ask_with_walks(s, REQUEST_TRANSLATE, walks, [0; 2]) } {
                Some(reply) => reply,
                None => {
                    *walks = WalkCache::new();
                    unsafe { request_with_walks(s, REQUEST_TRANSLATE, walks) }
                }
            },
        ),
    }
}
#[repr(C)]
struct Tier0Scratch {
    insns: [core::mem::MaybeUninit<natemu_abi::tier0::DecodedInsn>; natemu_abi::tier0::MAX_INSNS],
    live: [core::mem::MaybeUninit<natemu_abi::tier0::liveness::FlagInfo>; natemu_abi::tier0::MAX_INSNS],
    code_buf: [u8; 8192],
    sites_buf: [Site; natemu_abi::tier0::MAX_SITES],
    links_buf: [LinkPoint; MAX_LINK_POINTS],
    relocs_buf: [u32; natemu_abi::execution::cache::MAX_RELOCS as usize],
}
const _: () = assert!(core::mem::size_of::<Tier0Scratch>() <= STAGING_BYTES);

#[inline(never)]
unsafe fn try_tier0(
    s: &mut State,
    context: u64,
    missed: u64,
) -> Option<ReuseOutcome> {
    if cache::control().tier0 == 0 {
        return None;
    }
    let rip = s.cpu.rip;
    let gpa0 = s.fetch[0];
    let bits32 = cache::bits32(context);
    let mode_ok = match s.cpu.code_mode() {
        Some(CodeMode::Bits64) => !bits32,
        Some(CodeMode::Compat32) => {
            bits32 && s.cpu.cpl == 3 && rip >> 32 == 0 && s.cpu.compat_refused().is_none()
        }
        _ => false,
    };
    // Admit all 64-bit privilege levels (CPL-0 and CPL-3) and 32-bit user compatibility mode (CPL-3).
    // `find_from` skips `REUSE_CHECK` byte-comparison against FEX for `TIER0` blocks.
    if gpa0 == u64::MAX
        || !mode_ok
        || cache::control().pages != natemu_abi::execution::cache::PAGES_ON
        || cache::control().reuse == cache::REUSE_OFF
        || s.debug != 0
        || s.cpu.rflags & (RFLAGS_TF | RFLAGS_RF) != 0
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || s.cpu.alignment_check()
        || s.cpu.cr0 & (1 << 30) != 0
        || s.cpu.mov_ss != 0
        || s.sti_shadow != 0
        || s.mid_string != 0
        || cache::control().uncached_count | cache::control().uncached_fence != 0
        || rip == s.stop_at
    {
        return None;
    }
    let ram_page = guest_ram().range(gpa0, 4096)?;
    if !mmio::ram(gpa0) {
        return None;
    }
    let t_mark0 = cache::tier0_tick();
    if !cache::marked(gpa0) {
        cache::control().fetch_gen[0] = sample_fetch_gen(s, gpa0, false);
        mark(s, gpa0);
        split_wait(s, &[gpa0]);
    } else if cache::page_prefers_fexc(gpa0, cache::control().fetch_gen[0]) {
        return None;
    }
    unsafe { asm!("dmb ish", options(nostack)) };
    let t_mark = cache::tier0_tick().wrapping_sub(t_mark0);
    if s.generation != missed {
        unwalk(s);
        return Some(ReuseOutcome::Flushed);
    }
    if !cache::marked(gpa0) {
        unwalk(s);
        return Some(ReuseOutcome::Stale);
    }
    if cache::page_prefers_fexc(gpa0, cache::control().fetch_gen[0]) {
        return None;
    }
    let page_off = (rip & 4095) as usize;
    let avail = (4096 - page_off).min(natemu_abi::tier0::MAX_GUEST_BYTES);
    let scratch = unsafe { &mut *(STAGING_VA as *mut Tier0Scratch) };
    // SAFETY: `ram_page` covers 4096 bytes of guest RAM and `page_off + avail <= 4096`.
    let page = unsafe { core::slice::from_raw_parts(ram_page, 4096) };
    let guest_bytes = &page[page_off..page_off + avail];
    let reuse_fences = cache::control().reuse_fences;
    let page_fenced = |f| natemu_abi::execution::reuse_fenced(rip & !4095, true, f);
    let can_pic = cache::shares(context)
        && !cache::bits32(context)
        && cache::user(context)
        && walked(s) & cache::WALK_GLOBAL == 0
        && rip >> 63 == 0
        && natemu_abi::pic::reaches(rip & !0xfff)
        && cache::control().reuse == area::REUSE_ON
        && !page_fenced([s.stop_at, s.stop_at.wrapping_add(1)])
        && !reuse_fences.iter().any(|&f| page_fenced(f))
        && (cache::control().pic_test | cache::control().stop_test | cache::control().store_test) == 0
        && cache::is_multi_va(gpa0);
    let mut cfg = natemu_abi::tier0::EmitConfig {
        sse_enabled: s.cpu.cr0 & (CR0_EM | CR0_TS) == 0 && s.cpu.cr4 & CR4_OSFXSR != 0,
        push_run_ok: s.cpu.stack_traps < natemu_abi::execution::STACK_TRAP_LIMIT,
        pic: can_pic,
        bits32,
        seg_null: if bits32 { ((context >> 5) & 0xf) as u8 } else { 0 },
        seg_limited: if bits32 { ((context >> 34) & 0x3) as u8 } else { 0 },
        ..natemu_abi::tier0::EmitConfig::default()
    };

    let t_dec0 = cache::tier0_tick();
    let header_res = natemu_abi::tier0::decode_block_into(rip, guest_bytes, &cfg, &mut scratch.insns);
    let t_dec = cache::tier0_tick().wrapping_sub(t_dec0);
    let header = match header_res {
        Ok(h) => h,
        Err(stop) => {
            let stats = &mut cache::control().tier0_stats;
            match stop.reason {
                natemu_abi::tier0::StopReason::System => stats.blocks_system += 1,
                natemu_abi::tier0::StopReason::CrossPage => stats.blocks_cross_page += 1,
                _ => {
                    stats.blocks_cut += 1;
                    let idx = usize::from(stop.stop_index).min(stats.stop_index.len() - 1);
                    stats.stop_index[idx] += 1;
                }
            }
            return None;
        }
    };
    let end = rip.saturating_add(u64::from(header.guest_bytes).max(1));
    let inside = |a: u64| a >= rip && a < end;
    if inside(s.stop_at)
        || (s.cpu.dr[5] & DR7_ENABLES != 0 && s.cpu.code_breakpoints().any(inside))
        || cache::control()
            .reuse_fences
            .iter()
            .any(|&[start, stop]| start < end && rip < stop)
    {
        return None;
    }

    let t_emit0 = cache::tier0_tick();
    // SAFETY: `decode_block_into` initialized `scratch.insns[..header.count]`.
    let decoded = unsafe {
        core::slice::from_raw_parts(
            scratch.insns.as_ptr().cast::<natemu_abi::tier0::DecodedInsn>(),
            header.count,
        )
    };
    let lookahead_blocked = cfg.max_insns == 1
        || cache::control().flag_lookahead_off != 0
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || page_fenced([s.stop_at, s.stop_at.wrapping_add(1)])
        || reuse_fences.iter().any(|&f| page_fenced(f));
    if lookahead_blocked {
        natemu_abi::tier0::liveness::analyze_decoded_into(decoded, &mut scratch.live[..header.count]);
    } else {
        natemu_abi::tier0::liveness::analyze_decoded_into_in_page(
            rip,
            header.guest_bytes,
            page,
            0,
            cfg.bits32,
            false,
            decoded,
            &mut scratch.live[..header.count],
        );
    }
    // SAFETY: `analyze_decoded_into` initialized `scratch.live[..header.count]`.
    let live_slice = unsafe {
        core::slice::from_raw_parts(
            scratch.live.as_ptr().cast::<natemu_abi::tier0::liveness::FlagInfo>(),
            header.count,
        )
    };
    let emitted = match natemu_abi::tier0::emit::emit_block_parts(
        &header,
        decoded,
        live_slice,
        &cfg,
        &mut scratch.code_buf,
        &mut scratch.sites_buf,
        &mut scratch.links_buf,
        &mut scratch.relocs_buf,
    ) {
        Ok(e) => e,
        Err(stop) if stop.reason == natemu_abi::tier0::StopReason::PicReach && cfg.pic => {
            cache::control().pic_counts[natemu_abi::pic::count::REACH] += 1;
            cfg.pic = false;
            match natemu_abi::tier0::emit::emit_block_parts(
                &header,
                decoded,
                live_slice,
                &cfg,
                &mut scratch.code_buf,
                &mut scratch.sites_buf,
                &mut scratch.links_buf,
                &mut scratch.relocs_buf,
            ) {
                Ok(e) => e,
                Err(stop) => {
                    let stats = &mut cache::control().tier0_stats;
                    stats.blocks_cut += 1;
                    let idx = usize::from(stop.stop_index).min(stats.stop_index.len() - 1);
                    stats.stop_index[idx] += 1;
                    return None;
                }
            }
        }
        Err(stop) => {
            let stats = &mut cache::control().tier0_stats;
            stats.blocks_cut += 1;
            let idx = usize::from(stop.stop_index).min(stats.stop_index.len() - 1);
            stats.stop_index[idx] += 1;
            return None;
        }
    };
    let t_emit = cache::tier0_tick().wrapping_sub(t_emit0);

    s.source_gpa = [gpa0, u64::MAX];
    let (fetch_gen, block_walked, placed_epoch) =
        (cache::control().fetch_gen, walked(s), s.generation);
    let (mut t_icache, mut t_publish) = (0u64, 0u64);
    let relocs_slice: &[u32] = if emitted.relocatable {
        &scratch.relocs_buf[..emitted.relocs_len]
    } else {
        &[]
    };
    let out = cache::place_tier0(
        rip,
        &scratch.code_buf[..emitted.code_len as usize],
        &scratch.sites_buf[..emitted.sites_len],
        &scratch.links_buf[..emitted.links_len],
        relocs_slice,
        &emitted,
        context,
        s.source_gpa,
        fetch_gen,
        block_walked,
        placed_epoch,
        missed,
        s,
        &mut t_icache,
        &mut t_publish,
    );
    match out {
        cache::PlaceOutcome::Ready(placed) => {
            let placed = if placed.flags & cache::TRANSLATION != 0 {
                match cache::shared_at(placed, rip, block_walked) {
                    Ok(shared) => shared,
                    Err(_) => {
                        unwalk(s);
                        return Some(ReuseOutcome::Stale);
                    }
                }
            } else {
                placed
            };
            let stats = &mut cache::control().tier0_stats;
            stats.blocks_compiled += 1;
            stats.code_bytes += u64::from(emitted.code_len);
            stats.guest_bytes += u64::from(emitted.guest_bytes);
            stats.guest_insns += u64::from(emitted.guest_insns);
            stats.mark_ticks += t_mark;
            stats.decode_ticks += t_dec;
            stats.emit_ticks += t_emit;
            stats.icache_ticks += t_icache;
            stats.publish_ticks += t_publish;
            if let Some(si) = emitted.next_stop_index {
                let idx = usize::from(si).min(stats.stop_index.len() - 1);
                stats.stop_index[idx] += 1;
            }
            Some(ReuseOutcome::Ready(placed))
        }
        cache::PlaceOutcome::Stale => {
            unwalk(s);
            Some(ReuseOutcome::Stale)
        }
        cache::PlaceOutcome::Flushed => {
            unwalk(s);
            Some(ReuseOutcome::Flushed)
        }
        cache::PlaceOutcome::Full => {
            cache::control().tier0_stats.blocks_full += 1;
            Some(ReuseOutcome::Full)
        }
        cache::PlaceOutcome::TooBig => None,
    }
}

fn unwalk(s: &mut State) {
    if s.fetch_fault[0] != fetch::NONE && s.fetch[0] != u64::MAX {
        s.fetch_fault = [fetch::NONE; 3];
    }
    s.fetch[1] = u64::MAX;
    let c = cache::control();
    c.fetched &= 0xff;
    c.fetch_gen[1] = 0;
}
unsafe fn pooled(
    s: &mut State,
    context: u64,
    missed: u64,
    walks: &mut WalkCache,
) -> Option<cache::PlaceOutcome> {
    let (pool_mode, reuse_mode) = {
        let c = cache::control();
        (c.pool, c.reuse)
    };
    if pool_mode == natemu_abi::execution::cache::POOL_OFF || reuse_mode == cache::REUSE_OFF || s.fetch[0] == u64::MAX {
        return None;
    }
    if s.cpu.dr[5] & DR7_ENABLES != 0 {
        cache::control().pool_refused[natemu_abi::execution::cache::pool_refusal::FENCED] += 1;
        return None;
    }
    let p = crate::perf::enter(crate::perf::POOL);
    let placed = unsafe { pool_lookup(s, context, missed, walks) };
    crate::perf::leave(p);
    placed
}
unsafe fn pool_lookup(
    s: &mut State,
    context: u64,
    missed: u64,
    walks: &mut WalkCache,
) -> Option<cache::PlaceOutcome> {
    use natemu_abi::execution::cache::pool_refusal as why;
    use natemu_abi::pool::{Key, LEAD, Layout, Pool};
    let rip = s.cpu.rip;
    let [index_slots, ring_bytes, control_bytes] = cache::control().pool_layout;
    let pool = unsafe {
        Pool::new(
            natemu_abi::execution::cache::POOL_VA as *mut u8,
            Layout {
                index_slots: index_slots as usize,
                ring_bytes: ring_bytes as usize,
                control_bytes: control_bytes as usize,
            },
        )
    };
    if !pool.enabled() {
        cache::control().pool_refused[why::OFF] += 1;
        return None;
    }
    {
        // U2: pool calls, and those within a second of this vCPU's last cache reset (the refill it costs).
        let c = cache::control();
        c.pool_probes += 1;
        c.unified.pool_calls += 1;
        let hz: u64;
        unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nomem, nostack)) };
        if c.reset_at != 0 && ticks().wrapping_sub(c.reset_at) < hz {
            c.unified.pool_calls_after_reset += 1;
        }
    }
    let page_off = (rip & 4095) as usize;
    let avail = (4096 - page_off).min(LEAD);
    let mut lead = [0u8; LEAD];
    if !guest_ram().copy_out(s.fetch[0] | page_off as u64, &mut lead[..avail]) {
        return None;
    }
    let generation = s.generation;
    let staging = unsafe { core::slice::from_raw_parts_mut(STAGING_VA as *mut u8, STAGING_BYTES) };
    let (mut found, mut placed) = (false, None);
    'lengths: for len in (1..=avail).rev() {
        let key = Key::new(context, rip, &lead, len);
        for position in pool.probe(&key) {
            if position == 0 {
                continue;
            }
            found = true;
            match unsafe { pooled_entry(s, &pool, position, &key, context, generation, missed, walks, staging) } {
                Ok(outcome) => {
                    placed = Some(outcome);
                    break 'lengths;
                }
                Err(reason) => {
                    cache::control().pool_refused[reason] += 1;
                    unwalk(s);
                    if reason == why::STALE {
                        break 'lengths;
                    }
                }
            }
        }
    }
    if !found {
        cache::control().pool_refused[why::NO_SLOT] += 1;
    }
    if matches!(placed, Some(cache::PlaceOutcome::Ready(_))) {
        cache::control().pool_hits += 1;
    } else {
        unwalk(s);
    }
    placed
}
#[allow(clippy::too_many_arguments)]
unsafe fn pooled_entry(
    s: &mut State,
    pool: &natemu_abi::pool::Pool,
    position: u64,
    key: &natemu_abi::pool::Key,
    context: u64,
    generation: u64,
    missed: u64,
    walks: &mut WalkCache,
    staging: &mut [u8],
) -> Result<cache::PlaceOutcome, usize> {
    use natemu_abi::execution::cache::pool_refusal as why;
    use natemu_abi::pool::Refusal;
    let rip = s.cpu.rip;
    cache::control().pool_candidates += 1;
    let e = match pool.fetch(position, staging) {
        Ok(e) => e,
        Err(Refusal::Overwritten) => return Err(why::OVERWRITTEN),
        Err(_) => return Err(why::MALFORMED),
    };
    if e.context != context || (e.rip ^ rip) & (1 << 63 | 0xfff) != 0 || e.key() != *key {
        return Err(why::KEY);
    }
    let page_off = (rip & 4095) as usize;
    let crosses = page_off + e.guest_bytes as usize > 4096;
    if (page_off + e.prefix.len() > 4096) != crosses || page_off + e.prefix.len() > 8192 {
        return Err(why::MALFORMED);
    }
    let reuse_fences = cache::control().reuse_fences;
    let fenced = |fence| natemu_abi::execution::reuse_fenced(rip, crosses, fence);
    if reuse_fences.iter().any(|&f| fenced(f)) || fenced([s.stop_at, s.stop_at.wrapping_add(1)]) {
        return Err(why::FENCED);
    }
    let fetch1_unmapped = s.fetch[1] == u64::MAX;
    let fetch_fault0_set = s.fetch_fault[0] != fetch::NONE;
    let mut ctx = (s, walks);
    let outcome = crate::cache_s1::verify_pooled_bytes_and_currency(
        &mut ctx,
        crosses,
        fetch1_unmapped,
        fetch_fault0_set,
        generation,
        missed,
        |(s, walks)| {
            apply_second(s, (rip & !4095).wrapping_add(4096), true, walks);
            (s.generation, s.fetch[1] == u64::MAX)
        },
        |(s, _)| {
            let pages = [s.fetch[0], s.fetch[1]];
            split_wait(s, &pages[..1 + usize::from(crosses)]);
            unsafe { core::arch::asm!("dmb ish", options(nostack, preserves_flags)) };
            let ram = guest_ram();
            let first = e.prefix.len().min(4096 - page_off);
            same_bytes(&ram, s.fetch[0] | page_off as u64, &e.prefix[..first])
                && (!crosses || same_bytes(&ram, s.fetch[1], &e.prefix[first..]))
        },
        |(s, _)| {
            #[cfg(feature = "io-test-hooks")]
            crate::io_test::point(
                s.vcpu as usize,
                natemu_abi::execution::cache::io_test::POOLED_BEFORE_DRAIN,
            );
            take_invalidations(s);
            s.generation
        },
    );
    let s = ctx.0;
    match outcome {
        crate::cache_s1::PooledCurrency::Proceed => {}
        crate::cache_s1::PooledCurrency::Flushed => {
            cache::control().pool_refused[why::STALE] += 1;
            return Ok(cache::PlaceOutcome::Flushed);
        }
        crate::cache_s1::PooledCurrency::Refused(reason) => return Err(reason),
    }
    let code = e.code;
    let word = |at: u64| {
        code.get(at as usize..at as usize + 4)
            .map_or(0, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
    };
    let recheck = |reason: usize| {
        cache::control().pool_recheck[reason * 4 + 2 * usize::from(e.rip == rip) + usize::from(context & 3 == 3)] += 1;
        why::RECHECK
    };
    use natemu_abi::execution::cache::pool_recheck as how;
    if e.links
        .iter()
        .any(|p| p.offset != 0 && !natemu_abi::execution::link_point(word, code.len() as u32, p, cache::bits32(context)))
    {
        return Err(recheck(how::LINK_POINT));
    }
    if e.dispatch_exit != 0 && word(u64::from(e.dispatch_exit)) != DISPATCH_PLACEHOLDER {
        return Err(recheck(how::PLACEHOLDER));
    }
    s.source_gpa = [s.fetch[0], if crosses { s.fetch[1] } else { u64::MAX }];
    let fetch_gen = cache::control().fetch_gen;
    let walk = walked(s);
    cache::copy_pooled(
        &e,
        rip,
        context,
        s.source_gpa,
        fetch_gen,
        walk,
        s.generation,
        missed,
        s,
    )
    .map_err(|kind| {
        use natemu_abi::execution::refusal;
        recheck(match kind {
            refusal::LITERAL => how::LITERAL,
            refusal::MOVE => how::MOVE,
            refusal::LINK => how::LINK,
            _ => how::PLACE,
        })
    })
}
/// Whether guest RAM at `gpa` holds `expect`.
fn same_bytes(ram: &GuestRam, gpa: u64, expect: &[u8]) -> bool {
    let Some(p) = ram.range(gpa, expect.len() as u64) else {
        return false;
    };
    // SAFETY: `range` gives `expect.len()` bytes of the alias (volatile: other vCPUs may write them).
    expect
        .iter()
        .enumerate()
        .all(|(i, &b)| unsafe { p.add(i).read_volatile() } == b)
}
enum CheckedTarget {
    Arena(u32),
    Virtual(Block),
}
/// Perf chunk 10, the check of reuse inside the resident ([`cache::REUSE_CHECK`]): the host is asked for the block at the
/// copy's RIP (through the walks the copy was made from) and its answer must be the copy: the same code (the computed exit's
/// word `b` to the dispatcher from the copy), sites, link points, exits, pages, relocations and template bit. Halts [`stop::REUSE_MISMATCH`] otherwise. A write posted
/// meanwhile (the host may have copied the new bytes) kills the copy: it is not compared, and `false` says to step (as for
/// [`kept`]).
unsafe fn checked(s: &mut State, target: CheckedTarget) -> bool {
    let p = crate::perf::enter(crate::perf::REUSE);
    cache::control().reuse_checks += 1;
    let generation = s.generation;
    let check_region = cache::code_of(match &target {
        CheckedTarget::Arena(id) => cache::block_by_id(*id),
        CheckedTarget::Virtual(v) => v,
    })
    .flags
        & cache::REGION
        != 0;
    let mut walks = WalkCache::new();
    let reply = loop {
        s.region_request = u64::from(check_region);
        if let Some(reply) = unsafe { try_ask_with_walks(s, REQUEST_CHECK_TRANSLATE, &mut walks, [0; 2]) } {
            break reply;
        }
    };
    take_invalidations(s);
    if s.generation != generation {
        crate::perf::leave(p);
        return false;
    }
    let copy: &Block = match &target {
        CheckedTarget::Arena(id) => cache::block_by_id(*id),
        CheckedTarget::Virtual(v) => v,
    };
    // PIC study stage 3: an instance's code, sites, relocations and computed exit are its translation's.
    let t = cache::code_of(copy);
    if copy.flags & cache::DEAD != 0
        || t.flags & cache::DEAD != 0
        || cache::state_acquire(t) & (cache::BLOCK_READY | cache::BLOCK_DEAD) != cache::BLOCK_READY
        || !cache::gens_live(t)
        || (copy.flags & cache::INSTANCE == 0
            && (cache::state_acquire(copy) & (cache::BLOCK_READY | cache::BLOCK_DEAD) != cache::BLOCK_READY
                || !cache::gens_live(copy)))
    {
        crate::perf::leave(p);
        return false;
    }
    let same = match reply {
        Reply::Block(h) => {
            let code = |k: u64| cache::logical_word(t, 4 * k);
            let staged = |k: u64| staged_word(&h, 4 * k);
            let sites = cache::sites(t);
            // The computed exit's word is `b` to its context's dispatcher slot from the copy's place (perf chunk 12), in the
            // head alias of the copy's region.
            let at = u64::from(t.code) + u64::from(t.dispatch_exit);
            let slot = natemu_abi::execution::cache::head_at(at, cache::dispatcher_for(copy.context));
            let dispatch = t.dispatch_exit == 0
                || code(u64::from(t.dispatch_exit) / 4) == 0x1400_0000 | (slot.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff;
            // The template's relocations it carries are the host's answer's (each packable one of the staged table is among
            // them, as many), and the host found its answer a template too.
            let reloc = |i: u32| unsafe {
                ((STAGING_VA + u64::from(h.relocs_offset)) as *const object::Reloc)
                    .add(i as usize)
                    .read_unaligned()
            };
            let packed = (0..h.relocs_count).filter_map(|i| {
                cache::pack_placed(&reloc(i), cache::placed_size(&h)).flatten()
            });
            let relocs = cache::relocs(t);
            let inherited = s.relocatable == 1
                && packed.clone().count() == relocs.len()
                && packed.clone().all(|r| relocs.binary_search(&r).is_ok());
            let staged_sites = unsafe {
                core::slice::from_raw_parts(
                    (STAGING_VA + u64::from(h.sites_offset)) as *const Site,
                    h.sites_count as usize,
                )
            };
            let pic = t.flags & cache::PIC != 0;
            // PIC study: a shared translation's instance (its code) is the host's answer at its RIP rewritten ([`natemu_abi::pic::
            // proved`] of the copy against it: literal slots, the tail's RIP, not compared; the full entry's `and` before
            // it) when fexc chose the same move lengths there. Where it chose others (a move of another length shifts what
            // follows: the code size, site, exit, `svc` and relocation offsets; alignment padding may hide it from the code
            // size) the two cannot be compared word for word: counted ([`natemu_abi::pic::count::CHECK_SHAPE`]), not a
            // mismatch, but only if all that move lengths do not change is equal: the host's template bit, as many
            // relocations, sites (each one's guest offset, kind and width) and link points (each one's target), the guest
            // bytes, pages, REP exits, STI-first bit and whether there is a computed exit.
            let same_shape = || {
                let staged_at = |o: u64| staged_word(&h, o);
                let copy_at = |o: u64| code(o / 4);
                cache::placed_size(&h) == t.code_size
                    && inherited
                    && sites.iter().zip(staged_sites).all(|(a, b)| {
                        (a.native_offset, a.insn_native_offset)
                            == (b.native_offset, b.insn_native_offset)
                    })
                    && s.dispatch_exit == u64::from(t.dispatch_exit)
                    && s.link_points.iter().zip(&copy.links).all(|(a, b)| {
                        a.offset == b.offset
                            && (a.offset == 0
                                || natemu_abi::pic::svc_slot(staged_at, a)
                                    == natemu_abi::pic::svc_slot(copy_at, b))
                    })
            };
            let invariant = || {
                s.relocatable == 1
                    && packed.clone().count() == relocs.len()
                    && (h.sites_count, h.guest_bytes) == (t.sites_count, copy.guest_bytes)
                    && sites.iter().zip(staged_sites).all(|(a, b)| {
                        (a.guest_offset, a.kind, a.width) == (b.guest_offset, b.kind, b.width)
                    })
                    && s.link_points
                        .iter()
                        .zip(&copy.links)
                        .all(|(a, b)| (a.offset == 0, a.target) == (b.offset == 0, b.target))
                    && (s.rep_exits, s.source_gpa, s.dispatch_exit == 0)
                        == (
                            u64::from(copy.rep_exits),
                            copy.source_gpa,
                            t.dispatch_exit == 0,
                        )
                    && (s.sti_first != 0) == (copy.flags & cache::STI_FIRST != 0)
            };
            // (Review of stage 3, finding 4a: then the moves' values are compared, in order.)
            if pic
                && !same_shape()
                && invariant()
                && natemu_abi::pic::moves_agree(
                    |o| staged_word(&h, o as u64),
                    cache::placed_size(&h) as usize,
                    packed.clone(),
                    |o| cache::unlinked_word(t, o),
                    t.code_size as usize,
                    relocs,
                    copy.rip,
                    cache::bits32(t.context),
                )
            {
                cache::control().pic_counts[natemu_abi::pic::count::CHECK_SHAPE] += 1;
                crate::perf::leave(p);
                return true;
            }
            let code_same = if pic {
                // (The translation's code as its link points were admitted: links may have patched it since.)
                let and = unsafe {
                    ((cache::code_write_va() + t.full_entry_at(0)) as *const u32).read_volatile()
                };
                and == natemu_abi::pic::AND_PAGE
                    && cache::placed_size(&h) == t.code_size
                    && natemu_abi::pic::proved(
                        |o| staged_word(&h, o as u64),
                        |o| cache::unlinked_word(t, o),
                        t.code_size as usize,
                        relocs,
                        &copy.links,
                        copy.rip,
                        t.dispatch_exit,
                        cache::bits32(t.context),
                    )
            } else {
                // (M2 reuse: a split block's run end returns to its hot copy, [`cache::run_return`]: the one word the
                // resident changed, compared as the word it stands for.)
                let run = cache::run_return(t);
                (0..u64::from(cache::placed_size(&h)) / 4).all(|k| {
                    (t.dispatch_exit != 0 && 4 * k == u64::from(t.dispatch_exit))
                        || code(k) == staged(k)
                        // (a probing split stub's branch, pointed at its shared probe: admitted as the placeholder)
                        || (staged(k) == DISPATCH_PLACEHOLDER
                            && 4 * k >= u64::from(t.hot_size)
                            && cache::probe_branch(u64::from(t.code) + 4 * k))
                        || run.is_some_and(|(o, admitted, split)| 4 * k == o && staged(k) == admitted && Some(code(k)) == split)
                        // (split-check plan step A: a probing stub's `adr` re-pointed at the hot copy, as the word it stands for)
                        || cache::admitted_adr(t, 4 * k) == Some(staged(k))
                        // (U3: a link point's `svc` word a link was patched into, as the word it was admitted as)
                        || cache::unlinked_word(t, 4 * k as usize) == staged(k)
                })
            };
            // (A shared translation's link points hold the rewritten moves' first word.)
            let links_same = s.link_points.iter().zip(&copy.links).all(|(a, b)| {
                (a.offset, a.target) == (b.offset, b.target)
                    && (a.word == b.word || pic && b.word == natemu_abi::pic::load_base(0))
            });
            // Each failed condition's bit, for the halt's record.
            [
                (cache::placed_size(&h), h.sites_count, h.guest_bytes)
                    == (t.code_size, t.sites_count, copy.guest_bytes),
                code_same,
                sites == staged_sites,
                links_same,
                (s.dispatch_exit, s.rep_exits, s.source_gpa)
                    == (
                        u64::from(t.dispatch_exit),
                        u64::from(copy.rep_exits),
                        copy.source_gpa,
                    ),
                (s.sti_first != 0) == (copy.flags & cache::STI_FIRST != 0),
                dispatch,
                inherited,
            ]
            .iter()
            .enumerate()
            .fold(0u64, |m, (i, &ok)| m | u64::from(!ok) << i)
        }
        _ => 1 << 63,
    };
    crate::perf::leave(p);
    if same != 0 {
        s.native = [copy.rip, u64::from(t.code), same];
        halt(s, stop::REUSE_MISMATCH)
    }
    true
}
/// The staged block's code word at `offset` (inside its code).
fn staged_word(h: &Header, offset: u64) -> u32 {
    unsafe { ((STAGING_VA + u64::from(h.code_offset) + offset) as *const u32).read_unaligned() }
}
/// `p` names an exit of the staged block as admission returns it ([`natemu_abi::execution::link_point`]; the code mode
/// the object says, which admission held to the request's).
fn link_point(h: &Header, p: &LinkPoint) -> bool {
    natemu_abi::execution::link_point(|at| staged_word(h, at), cache::placed_size(h), p, h.guest_bitness == 32)
}
/// The guest-physical page `va` is fetched from and its leaf's [`cache::GLOBAL`] (its G bit), [`cache::LARGE`] (a
/// 2 MiB leaf) and [`cache::LEAF_DIRTY`] (its D bit) (the walk sets A bits like the CPU's), or why not ([`fetch`]). A walk
/// losing its A/D races to peers walks again, as x86 does (the watchdog contains a livelock). No block of this vCPU runs
/// now (a step's source block is abandoned, and the linker checks that its source is not dead after finding the
/// target), so an A write into a page holding translations just invalidates it ([`cache::written`]).
fn fetch_walk(s: &mut State, va: u64) -> Result<(u64, u32), [u64; 3]> {
    let control = controls(s);
    loop {
        let mut tables = GuestTables::observed(guest_ram(), WalkRecorder::new(CodeWrites(FetchWrites(s))));
        let walk = paging::walk(
            &mut tables,
            control,
            va,
            Access::Fetch,
            cache::control().speculation_barriers != 0,
        );
        let (steps, steps_len) = (tables.observer.steps, tables.observer.len as usize);
        match walk {
            // M2: guest RAM of any memory type (code may run from UC memory, SDM Vol.3 14.3.3); M2 Part 2: or the firmware
            // image (docs/restructure/firmware-mode.md), asked out of line only for a page that is not RAM.
            Ok(t) if guest_ram().range(t.gpa & !4095, 4096).is_some() || rom_page(t.gpa & !4095) => {
                let global = t.global && s.cpu.cr4 & CR4_PGE != 0;
                if !global || control.cpl == 3 || va >> 47 == 0 {
                    root_cache::record_walk(s, &steps[..steps_len], va);
                }
                let flags = if t.global { cache::WALK_GLOBAL } else { 0 }
                    | if t.leaf_bytes > 4096 { cache::WALK_LARGE } else { 0 }
                    | if t.dirty { cache::LEAF_DIRTY } else { 0 };
                return Ok((t.gpa & !4095, flags));
            }
            Ok(_) => return Err([fetch::NOT_RAM, 0, 0]),
            Err(Fault::Contended) => {}
            Err(f) => return Err(fetch::encode(f)),
        }
    }
}
/// [`fetch_walk`]: page `gpa`, which is not RAM, is in the firmware image ([`mmio::image`]; the legacy ROM range is never
/// fetched from). Out of line, so the RAM path is as without a firmware. The image's pages lie past the per-page tables
/// below 3 GiB of RAM, which the cache reads as holding no code to invalidate: the image is never written.
#[cold]
#[inline(never)]
fn rom_page(gpa: u64) -> bool {
    mmio::image(gpa)
}
/// The fetch translation of `va` for `who` ([`natemu_abi::page_study::REVAL`], `PLACE`): a fetch walk, or the page record's answer
/// where it holds one ([`page_record`], `Control::pages`). A `page-study` build (page-currency chunk 0) is the shadow instead:
/// the walk is always made and returned, the record probed before it and its answer compared and counted ([`page_study`]).
#[cfg(not(feature = "page-study"))]
#[inline(always)]
fn page_translation(s: &mut State, va: u64, _who: usize) -> Result<(u64, u32), [u64; 3]> {
    page_record::translation(s, va)
}
/// A translation's flags from its source pages' leaves (`WALK_GLOBAL`, `WALK_LARGE` each; an unused page `WALK_GLOBAL` alone):
/// global when every leaf is and `CR4.PGE` is set (SDM Vol.3 4.10.2.4), large when any leaf is.
fn leaves(s: &State, [a, b]: [u32; 2]) -> u32 {
    crate::cache_s1::leaves(s.cpu.cr4, [a, b])
}
/// The flags of the translation the last request's fetch walks made for `s.source_gpa` ([`fetch_page`]): a placement
/// is a TLB fill, as a revalidation.
fn walked(s: &State) -> u32 {
    let f = cache::control().fetched;
    let second = if s.source_gpa[1] == u64::MAX {
        cache::WALK_GLOBAL
    } else {
        (f >> 8) as u32 & 0xff
    };
    leaves(s, [f as u32 & 0xff, second])
}
/// The fetch walk's code-page writes (see [`fetch_walk`]).
struct FetchWrites<'a>(&'a mut State);
impl CodePages for FetchWrites<'_> {
    fn translated(&mut self, gpa: u64) -> bool {
        cache::translated(gpa)
    }
    fn code_write(&mut self, gpa: u64) {
        let s = &mut *self.0;
        cache::written(gpa);
        s.invalidations += 1;
    }
    fn rechecked(&mut self, gpa: u64) {
        cache::rechecked(gpa)
    }
}

/// Marks `gpa`'s page as holding this vCPU's translations before the host copies its bytes, then makes sure no vCPU
/// keeps a writable shadow of it (the one synchronous shootdown; docs/writable-drop.md): this vCPU drops its own writable
/// shadows of the page ([`drop_writable`]: all its shadows when its reverse map does not know them all); each peer with a
/// writable bit is asked to drop the page's ([`cache::DROPS`], a kick; a full reset, `SHADOWS`, when its slots are
/// taken) and waited for until it empties the slot or its reset counter moves (not until its bit clears: it may set it
/// again, but then it sees this mark and takes the code-write path). The counter is read before the bit is checked again,
/// so a reset in between is never waited for twice (a vCPU that has stopped for good reset its shadows first). While
/// waiting, this vCPU serves its own record, so two vCPUs waiting for each other both progress; a write to the page that
/// clears this vCPU's mark ends the wait (the block placed from it is stepped, see [`find`]).
fn mark(s: &mut State, gpa: u64) {
    let writers = cache::mark(gpa);
    let own = (1 as natemu_abi::execution::cache::CpuMask) << s.vcpu;
    // docs/writable-drop.md: this vCPU's writable shadows of the page go alone when its reverse map knows them all.
    if writers & own != 0 {
        drop_writable(s, gpa);
    }
    for p in (0..cache::MAX_VCPUS).filter(|&p| writers & !own & 1 << p != 0) {
        let count = cache::resets_of(p);
        if cache::writable(gpa) & 1 << p == 0 {
            continue;
        }
        s.shootdowns += 1;
        // docs/writable-drop.md (stage 2): the peer is asked to drop this page's writable shadows ([`cache::DROPS`]); a full
        // reset only when its slots are taken. Either way the wait ends at its reset, or when it empties the slot.
        let asked = cache::ask_drop(p, gpa);
        if asked.is_none() {
            cache::ask_shadows(p);
        }
        let from = crate::perf::enter(crate::perf::SHOOTDOWN);
        let away = cache::is_away();
        if away {
            while cache::resets_of(p) == count
                && cache::marked(gpa)
                && asked.is_none_or(|a| cache::drop_waiting(p, a))
                && !cache::host_away_of(p)
            {
                serve_in_barrier(s);
                #[cfg(feature = "io-test-hooks")]
                crate::io_test::mark_away_wait(s.vcpu as usize);
                core::hint::spin_loop();
            }
        } else {
            while cache::resets_of(p) == count
                && cache::marked(gpa)
                && asked.is_none_or(|a| cache::drop_waiting(p, a))
                && !cache::host_away_of(p)
            {
                take_invalidations(s);
                core::hint::spin_loop();
            }
        }
        crate::perf::leave(from);
    }
}
/// docs/writable-drop.md: removes this vCPU's writable shadows of `gpa`'s page (and its writable bit of it) when the reverse
/// map knows them all, else every shadow. `shadow_generation` moves either way: [`install`] reads an unmoved generation as
/// "this vCPU's writable bit of the page it installs is still set".
fn drop_writable(s: &mut State, gpa: u64) {
    match cache::drop_writable(gpa) {
        Ok(true) => {
            s.shadow_generation += 1;
            cache::control().shadow_generation += 1;
        }
        Ok(false) => reset_shadows(s),
        Err(_) => halt(s, stop::SHADOW),
    }
}
/// Serves peers' shadow requests taken from the record (`bits`): [`cache::SHADOWS`] by a full reset, [`cache::DROPS`] slot by
/// slot (a slot is emptied once this vCPU holds no writable shadow of its page: after the reset, or its own drop). A slot
/// claimed after `bits` were taken is served here or at the next take (its asker posts the bit after claiming it).
fn serve_peers(s: &mut State, bits: u64) {
    let mut reset = false;
    if bits & cache::SHADOWS != 0 {
        reset_shadows(s);
        reset = true;
    }
    if bits & cache::DROPS != 0 {
        #[cfg(feature = "io-test-hooks")]
        crate::io_test::point(
            s.vcpu as usize,
            natemu_abi::execution::cache::io_test::BEFORE_SERVE_DROPS,
        );
        for i in 0..cache::DROP_SLOTS {
            let Some((value, gpa)) = cache::drop_asked(i) else {
                continue;
            };
            if !reset {
                let before = cache::resets_of(s.vcpu as usize);
                drop_writable(s, gpa);
                reset = cache::resets_of(s.vcpu as usize) != before;
            }
            cache::drop_served(i, value);
        }
    }
}
/// Services only `SHADOWS | DROPS` (plus any pending Hyper-V TLB request) from `GLOBAL_VA` `Record[v]`
/// without draining `FLUSH` or `PAGES` (used inside barrier spin loops and `split_wait`).
fn serve_in_barrier(s: &mut State) {
    let bits = cache::take_shadows();
    if bits != 0 {
        serve_peers(s, bits);
    }
    if cache::take_hv_tlb() || hv::has_pending_tlb(s.vcpu) {
        hv::serve_tlb(s);
    }
}
/// Drains any pending `SHADOWS | DROPS` in `GLOBAL_VA` `Record[v]` after `HOST_AWAY = 0` or on `barrier_return`.
pub(crate) fn serve_pending_shadows(s: &mut State) {
    serve_in_barrier(s);
}

/// Applies this vCPU's pending invalidations (listed pages drop their blocks; host writes to guest RAM while it was
/// stopped flush) and resets its shadows when a peer asks.
pub(crate) fn take_invalidations(s: &mut State) {
    let pending = cache::drain();
    let (barrier_e, wrapped) = if cache::is_away() {
        (None, 0)
    } else {
        let vcpus = s.vcpus as usize;
        let seen = cache::control().barrier_epoch;
        (
            cache::store_barrier(vcpus).pending(seen),
            cache::gen_wrapped(),
        )
    };
    let force_flush = pending & cache::FLUSH != 0 || wrapped != 0;
    if wrapped != 0 {
        cache::control().reset_cause = area::unified::RESET_WRAP as u64 + 1;
    }
    finish_invalidations(s, pending, barrier_e, force_flush);
}
/// The page cuts in `cache::drain` leave records in place. A full flush here retires them.
/// Serves already-drained `SHADOWS | DROPS` first, then `PAGES`, then barrier/flush.
fn finish_invalidations(s: &mut State, pending: u64, barrier_e: Option<u64>, force_flush: bool) {
    serve_peers(s, pending & (cache::SHADOWS | cache::DROPS));
    if pending & cache::HV_TLB != 0 || hv::has_pending_tlb(s.vcpu) {
        hv::serve_tlb(s);
    }
    if pending & cache::PAGES != 0 {
        s.invalidations += 1;
    }
    if cache::is_away() {
        if force_flush {
            local_flush(s);
        }
    } else if force_flush {
        flush(s);
    } else if let Some(e) = barrier_e {
        peer_flush(s, e);
    }
}

/// Drops this vCPU's private state of the cache (its L1, its lookup tables, its claims on the store).
fn local_flush(s: &mut State) {
    let t0 = ticks();
    cache::reset();
    let c = cache::control();
    c.flushes += 1;
    c.flush_ticks += ticks() - t0;
    // U2: resets by cause (the host's request unless a caller named another), and when, for the pool calls that follow.
    let cause = match c.reset_cause as usize {
        n @ 1..=7 => n - 1,
        _ => area::unified::RESET_HOST,
    };
    c.unified.resets[cause] += 1;
    c.reset_cause = 0;
    c.reset_at = t0.max(1);
    s.generation += 1;
    s.shadow_generation += 1;
    c.shadow_generation += 1;
}
/// Joins a VM-wide flush barrier at epoch `e` as an active or catching-up peer.
pub(crate) fn peer_flush(s: &mut State, e: u64) {
    cache::control().reset_cause = area::unified::RESET_PEER as u64 + 1;
    local_flush(s);
    let v = s.vcpu as usize;
    let vcpus = s.vcpus as usize;
    let b = cache::store_barrier(vcpus);
    b.acknowledge(v, e);
    while !b.over(e) {
        serve_in_barrier(s);
        core::hint::spin_loop();
    }
    let c = cache::control();
    c.barrier_epoch = e;
    c.barrier_joins += 1;
}
/// Drops every block (capacity, or an invalidation request), coordinating across active vCPUs via `Barrier`.
fn flush(s: &mut State) {
    flush_with_preclaim(s, 0);
}
/// Drops every block (`preclaim`: 0 = none, 1 = code+record, 2 = sys record on barrier win).
fn flush_with_preclaim(s: &mut State, preclaim: u8) {
    let vcpus = s.vcpus as usize;
    if cache::is_away() {
        local_flush(s);
        return;
    }
    let me = s.vcpu as usize;
    loop {
        let seen = cache::control().barrier_epoch;
        let b = cache::store_barrier(vcpus);
        if let Some(e) = b.pending(seen) {
            peer_flush(s, e);
            return;
        }
        if b.ask(seen) {
            let e = seen + 1;
            for p in (0..vcpus).filter(|&p| p != me) {
                if b.away[p].load(SeqCst) == 0 && b.ack[p].load(SeqCst) != e {
                    cache::kick(p);
                }
            }
            local_flush(s);
            {
                let c = cache::control();
                c.barrier_epoch = e;
                c.barrier_requests += 1;
            }
            while !b.stopped(me, e) {
                serve_in_barrier(s);
                core::hint::spin_loop();
            }
            cache::reclaim_store_stopped(preclaim);
            b.release(e);
            return;
        }
        serve_in_barrier(s);
        core::hint::spin_loop();
    }
}
/// K1: a TLB flush (a CR3 load; `global`: a paging control change or an MTRR write, global entries too): every shadow
/// goes (the data TLB) and blocks no longer current leave L1 and their links ([`cache::tlb`]); no translation is dropped.
/// Perf chunk 14: a CR3 load keeps the supervisor space's upper-half shadows of global translations (as the TLB keeps
/// global entries, SDM Vol.3 4.10.4.1; [`tables::switch`]: the non-global ones there go, listed). This vCPU's writable bits
/// then stay as they were (a superset of its writable shadows; a peer's mark may ask it for a full reset it did not need)
/// and its reset counter does not move (a peer waiting for its writable shadows to go waits for a full reset).
#[inline(always)]
fn slot_key(cr3: u64, cr4: u64) -> u64 {
    if cr4 & CR4_PCIDE != 0 {
        current_pcid(cr3, cr4)
    } else {
        (cr3 & paging::PA_MASK) | (1 << 62)
    }
}

pub(super) fn tlb(s: &mut State, global: bool) {
    if !global {
        let key = slot_key(s.cpu.cr3, s.cpu.cr4);
        return tlb_load(s, key, false, &[]);
    }
    let p = crate::perf::enter(crate::perf::TLB);
    let t0 = ticks();
    pcid_forget(s, None);
    page_record::flush_global();
    cache::tlb(true);
    reset_shadows(s);
    cache::control().tlb_ticks += ticks() - t0;
    crate::study::flushed(true, ticks() - t0);
    crate::perf::leave(p);
}
/// Global TLB flush that preserves inactive non-PCID slots (used for Hyper-V global flushes
/// `HvCallFlushVirtualAddressSpace` / `req_global` and architectural `CR4.PGE`-only toggles):
/// under `CR4.PCIDE == 0` with paging enabled, an upper half (`TCR_EL1.EPD1 == 0`), and multiple
/// slots, clears only the kept supervisor upper half, the current slot, `system_tlb`, `page_record`
/// (`GLOBAL_SLOT` + current), and live `DL1`/`GTLB`/`CTLB`, preserving inactive slots' saved
/// tables, `CODE_SAVE`, `page_record` epochs, and `root_cache` entries (each validates controls and
/// recorded PTEs top-down on the next `MOV CR3`). Falls back to a full [`tlb`]`(s, true)` reset
/// under PCID, single-slot, legacy no-upper-half, or unpaged modes.
pub(super) fn tlb_global_keep_slots(s: &mut State) {
    if s.cpu.cr4 & CR4_PCIDE != 0
        || s.cpu.paging().is_none()
        || tables::slots() <= 1
        || !tables::has_upper()
    {
        return tlb(s, true);
    }
    let p = crate::perf::enter(crate::perf::TLB);
    let t0 = ticks();
    uncached_end(s);
    cache::control().invalidate_system_tlb();
    let key = slot_key(s.cpu.cr3, s.cpu.cr4);
    let current = tables::reset_current_and_kept(key);
    let mask = 1u64 << current;
    page_record::flush_global_and_slot(current);
    cache::tlb(true);
    root_cache::drop_slots(mask);
    root_cache::init_slot(current, root_cache::slot_controls(s));
    cache::writers_dropped(mask);
    s.shadow_generation += 1;
    let c = cache::control();
    c.shadow_generation += 1;
    c.pc_hints[1] = 0;
    c.tlb_ticks += ticks() - t0;
    crate::study::flushed(true, ticks() - t0);
    crate::perf::leave(p);
}
/// PCID stage 2 (docs/restructure/pcid-design.md section 2, the one-ASID form): a CR3 load of PCID `pcid` (0 without
/// PCIDE), or an invalidation of the current PCID's non-global entries as one (INVPCID types 1 and 3), `keep` when
/// its entries may stay (bit 63 set). The code side goes as at every CR3 load ([`cache::tlb`]: the listed L1 entries,
/// the user code TLB; design stage 2 keeps it so). The shadows ([`tables::switch`]): the kept half's non-global ones
/// go; with `keep` and a slot holding `pcid`, that slot's stay (current, or restored); else `pcid`'s slot starts empty
/// (bit 63 clear, a PCID no slot holds: a free slot or the least recently used other's). A slot not current keeps its
/// tables unlinked and walked by nothing (every switch invalidates the vCPU's ASIDs after), so every invalidation that
/// applies to its PCID while it waits (INVPCID naming it, types 2 and 3, a global flush, natemu's own resets, a
/// writable shadow of a frame turned code, an INVLPG of a region holding a global translation in a slot) drops it
/// whole. The writable-shadow map's entries of the slots whose shadows went die ([`cache::writers_dropped`]); this
/// vCPU's writable bits stay (a superset) and its reset counter does not move. One slot: every load empties it, the
/// layout before PCID.
fn tlb_load(s: &mut State, pcid: u64, keep: bool, repaired: &[u64]) {
    use area::pcid_switch::*;
    let p = crate::perf::enter(crate::perf::TLB);
    let t0 = ticks();
    // A UC page shadowed for the step block before this instruction is in the outgoing slot: it goes now, not at the
    // next entry (which would look for it in the incoming slot).
    uncached_end(s);
    // Move the code TLB into the outgoing slot when it can be retained by PCID or by root validation.
    let outgoing = tables::current_slot();
    if (keep || tables::current_label() != pcid + 1)
        && let Some((save, cap)) = tables::code_save(outgoing).filter(|_| {
            s.cpu.cr4 & CR4_PCIDE != 0 || (s.cpu.paging().is_some() && root_cache::is_retainable(outgoing))
        })
    {
        cache::ctlb_save(save, cap, code_tags(outgoing));
    }
    cache::tlb(false);
    // System accesses cache only the active address space. Even NOFLUSH can select a different root.
    cache::control().invalidate_system_tlb();
    let switch = tables::switch(pcid, keep);
    let kind = match switch {
        shadow::Switch::Reset => RESET,
        shadow::Switch::Kept { .. } => KEPT,
        shadow::Switch::Restored { .. } => RESTORED,
        shadow::Switch::Emptied { .. } => EMPTIED,
        shadow::Switch::New { evicted: false, .. } => NEW,
        shadow::Switch::New { evicted: true, .. } => EVICTED,
    };
    cache::control().pcid_switch[kind] += 1;
    if switch == shadow::Switch::Reset {
        crate::study::holding(true); // a CR3 load's own full reset is what the study asks about
        reset_shadows(s);
        crate::study::holding(false);
    } else {
        if matches!(switch, shadow::Switch::Emptied { .. } | shadow::Switch::New { .. }) {
            cache::control().pc_hints[1] = 0;
        }
        let dropped = switch.dropped();
        page_record::drop_slots(dropped);
        root_cache::drop_slots(dropped);
        if matches!(switch, shadow::Switch::Emptied { .. } | shadow::Switch::New { .. })
            && s.cpu.cr4 & CR4_PCIDE == 0
            && s.cpu.paging().is_some()
            && tables::slots() > 1
        {
            root_cache::init_slot(tables::current_slot(), root_cache::slot_controls(s));
        }
        let unsaved = match switch {
            shadow::Switch::Restored { dropped, slot } | shadow::Switch::New { dropped, slot, .. }
            | shadow::Switch::Emptied { dropped, slot } => dropped & !(1 << slot) != 0,
            _ => false,
        };
        cache::control().pcid_switch[UNSAVED] += u64::from(unsaved);
        cache::control().kept_resets += 1;
        cache::writers_dropped(dropped);
        s.shadow_generation += 1;
        cache::control().shadow_generation += 1;
        // PCID stage 3: a slot whose entries stayed gets its code TLB back (unless its tags moved since its save).
        if let shadow::Switch::Restored { slot, .. } | shadow::Switch::Kept { slot } = switch {
            if let Some((save, cap)) = tables::code_save(slot) {
                cache::ctlb_restore(save, cap, code_tags(slot));
            }
            for &va in repaired {
                if tables::unmap_invlpg(va).is_err() {
                    halt(s, stop::SHADOW);
                }
                // `cache::tlb(false)` above already flushed all non-global L1 entries; only clear
                // `page_record` and the just-restored CTLB (never `cache::invlpg`, which flushes global L1).
                page_record::invalidated(va);
                cache::ctlb_invalidate(va);
            }
            if cache::control().pcid_check != 0 {
                pcid_check_slot(s);
            }
        }
    }
    if cache::control().pcid_check != 0 || cfg!(debug_assertions) {
        pcid_check_label(pcid);
    }
    cache::control().tlb_ticks += ticks() - t0;
    crate::study::flushed(false, ticks() - t0);
    crate::perf::leave(p);
}
/// PCID stage 3: the tags of slot `slot`'s saved code TLB: the full shadow epoch and the slot's (they move whenever the
/// slot's PCID loses entries: every drop and empty of it, every reset), and the code side's reset count.
fn code_tags(slot: usize) -> [u64; 3] {
    let c = cache::control();
    [c.writer_epochs[0], c.writer_slots[slot % c.writer_slots.len()], c.ctlb_gen]
}
/// PCID stage 2: slots `dropped` (bit per slot) went outside a switch (INVPCID, an INVLPG of a region with global
/// translations in slots): their writable-shadow entries die; counted under `cause`.
fn slots_dropped(dropped: u64, cause: usize) {
    if dropped != 0 {
        cache::writers_dropped(dropped);
        page_record::drop_slots(dropped);
        root_cache::drop_slots(dropped);
        cache::control().pcid_switch[cause] += u64::from(dropped.count_ones());
    }
}
/// Drops all inactive PCID shadow/code slots and forgets cached PCID residency.
pub(super) fn drop_other_slots(s: &State) {
    slots_dropped(tables::drop_others(), area::pcid_switch::DROP_INVPCID);
    if s.cpu.cr4 & CR4_PCIDE != 0 {
        pcid_forget(s, None);
    }
}
pub(super) fn ticks() -> u64 {
    let t: u64;
    unsafe { asm!("isb", "mrs {0}, cntvct_el0", out(reg) t) };
    t
}
/// A MOV to CR3 that passed its checks ([`cr3_write`]; the 64-bit transaction's and the boot-time interpreter's): CR3
/// := `v` (bit 63 clear) and a CR3 load's flush ([`tlb`]: the non-global entries go) whatever bit 63 asked (`noflush`).
/// PCID stage 1 (docs/restructure/pcid-design.md section 5): every load does a flushing load's work, which the SDM
/// allows (a processor may invalidate any entry at any time, Vol.3A 5.10.4.1's end), so no entry of any PCID outlives a
/// load. The load is counted by its form ([`area::pcid`]) for stage 2's decision: a no-flush load to a PCID made current
/// since its last invalidation is one whose entries a resident keeping them would still have; the demand installs up
/// to the next load are charged to its form.
fn load_cr3(s: &mut State, v: u64, noflush: bool) {
    use area::pcid::*;
    let p = current_pcid(v, s.cpu.cr4);
    let (w, bit) = ((p >> 6) as usize, 1u64 << (p & 63));
    let old = s.cpu.cr3;
    {
        let c = cache::control();
        let form = match (noflush, c.pcid_held[w] & bit != 0) {
            (true, true) => HELD,
            (true, false) => COLD,
            _ if v == old => SAME,
            _ => FLUSH,
        };
        c.pcid[LOADS + form] += 1;
        c.pcid[LAST] = form as u64 + 1;
    }
    s.cpu.cr3 = v;
    x87::address_space(old, v); // M2 task 4: the integer kept for a FISTP m64 is one address space's
    // A new address space starts with the shared stack check again: the count and so code context bit 33 clear (the
    // next dispatch recomputes the context and selects its table; both variants stay in the pool). A process that
    // trips the check `STACK_TRAP_LIMIT` times costs only its own space, not the vCPU's later code, kernel included.
    s.cpu.stack_traps = 0;
    let key = slot_key(v, s.cpu.cr4);
    let mut repaired_buf = [0u64; natemu_abi::root_cache::REPAIR_MAX];
    let mut repaired_len = 0usize;
    let keep = if s.cpu.cr4 & CR4_PCIDE != 0 {
        noflush
    } else if s.cpu.paging().is_some() && tables::slots() > 1 {
        if let Some(slot) = tables::find_slot(key) {
            if let Some(n) = root_cache::validate_slot(s, slot, &mut repaired_buf) {
                repaired_len = n;
                true
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    tlb_load(s, key, keep, &repaired_buf[..repaired_len]); // a load of the same value too
    let c = cache::control();
    if c.pcid_seen[w] & bit == 0 {
        c.pcid[DISTINCT] += 1;
    }
    c.pcid_seen[w] |= bit;
    c.pcid_held[w] |= bit; // current: made current after its last invalidation
}
/// PCID stage 1's count ([`load_cr3`]): the PCIDs whose entries an invalidation took (`Some(p)`: INVPCID type 1's; `None`:
/// every PCID's, at INVPCID types 2 and 3, a global flush, a full shadow reset) are no longer held, but for the current
/// one, which is in use again at once.
fn pcid_forget(s: &State, pcid: Option<u64>) {
    let c = cache::control();
    let now = current_pcid(s.cpu.cr3, s.cpu.cr4);
    match pcid {
        Some(p) => c.pcid_held[(p >> 6) as usize] &= !(1u64 << (p & 63)),
        None => c.pcid_held = [0; 64],
    }
    c.pcid_held[(now >> 6) as usize] |= 1u64 << (now & 63);
}
/// INVLPG's work at `address` (SDM Vol.3A 5.10.4.1: the page's entries under the current PCID and its global ones): the
/// shadows of its 2 MiB region (both spaces) and the blocks fetched through it ([`cache::invlpg`]). A non-canonical
/// address invalidates nothing.
pub(super) fn invlpg(s: &mut State, address: u64) {
    if paging::canonical(address) {
        let t0 = ticks();
        if tables::unmap_invlpg(address).is_err() {
            halt(s, stop::SHADOW)
        }
        root_cache::invalidate_va(s, address, true);
        // Under CR4.PCIDE == 0, every lower-half and user translation (including G = 1 pages such as
        // Windows' KUSER_SHARED_DATA) is recorded in `root_cache` and validated top-down on the next
        // `MOV CR3`, so inactive slots do not need eager hash-bucket drops here.
        if s.cpu.cr4 & CR4_PCIDE != 0 {
            slots_dropped(tables::drop_globals_elsewhere(address), area::pcid_switch::DROP_GLOBAL);
        }
        cache::control().invlpgs += 1;
        crate::study::invalidated(address, true);
        cache::invlpg(address, false);
        cache::control().invlpg_ticks += ticks() - t0;
    }
}
/// K1: a #PF invalidates the TLB entries of its linear address (SDM Vol.3 4.10.4.1): the blocks with bytes on `cr2`'s
/// page, or in its 2 MiB page, stop being current, as for INVLPG ([`cache::invlpg`]), and its shadow goes from both
/// spaces (perf chunk 14: a read-only shadow a write faulted through; a kept global one outlives CR3 loads).
pub(super) fn page_faulted(s: &mut State, cr2: u64) {
    let t0 = ticks();
    crate::study::invalidated(cr2, false);
    #[cfg(feature = "perf")]
    let scanned = cache::control().scanned;
    cache::invlpg(cr2, true);
    if tables::unmap(cr2).is_err() {
        halt(s, stop::SHADOW)
    }
    root_cache::invalidate_va(s, cr2, false);
    // Under CR4.PCIDE == 0, inactive slots validate all lower-half and user entries (including G = 1)
    // via `root_cache` on return, so only PCID slots need eager hash-bucket drops here.
    if s.cpu.cr4 & CR4_PCIDE != 0 {
        slots_dropped(tables::drop_globals_elsewhere(cr2), area::pcid_switch::DROP_GLOBAL);
    }
    let c = cache::control();
    c.page_faults += 1;
    c.page_fault_ticks += ticks() - t0;
    #[cfg(feature = "perf")]
    {
        c.page_fault_scanned += c.scanned - scanned;
    }
}
/// Removes every shadow of this vCPU (both spaces) and its writable bits, and counts the reset.
fn reset_shadows(s: &mut State) {
    cache::control().invalidate_system_tlb();
    crate::study::reset();
    pcid_forget(s, None); // (stage 2's reset-all reaches every slot)
    page_record::drop_slots(u64::MAX);
    tables::reset(slot_key(s.cpu.cr3, s.cpu.cr4)); // (the current slot's label is the current slot key after it)
    root_cache::reset_all();
    if s.cpu.cr4 & CR4_PCIDE == 0 && s.cpu.paging().is_some() && tables::slots() > 1 {
        root_cache::init_slot(tables::current_slot(), root_cache::slot_controls(s));
    }
    cache::writers_reset();
    cache::shadows_reset();
    s.shadow_generation += 1;
    let c = cache::control();
    c.shadow_generation += 1;
    c.pc_hints[1] = 0;
}

fn io_word(offset: usize) -> &'static core::sync::atomic::AtomicU64 {
    use natemu_abi::execution::cache::{GLOBAL_VA, IO_WINDOW};
    // SAFETY: the shared private mapping is live and each field is an aligned atomic word.
    unsafe {
        core::sync::atomic::AtomicU64::from_ptr(
            (GLOBAL_VA + (IO_WINDOW + offset) as u64) as *mut u64,
        )
    }
}
fn io_pending(s: &State) -> bool {
    use natemu_abi::execution::cache::IoWindow;
    io_word(core::mem::offset_of!(IoWindow, request)).load(SeqCst)
        > io_word(core::mem::offset_of!(IoWindow, acknowledged) + s.vcpu as usize * 8).load(SeqCst)
}
/// HLT's private-only wait (`window`, its result: [`lapic::wait`]'s). Its loop drains doorbells and checkpoints on return, before any
/// guest access. AP mailbox, compiler and other waits do not publish this admission state.
fn io_halt_wait(s: &State, window: u64) -> bool {
    use natemu_abi::execution::cache::IoWindow;
    let quiet = io_word(core::mem::offset_of!(IoWindow, quiescent) + s.vcpu as usize * 8);
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(
        s.vcpu as usize,
        natemu_abi::execution::cache::io_test::BEFORE_QUIET,
    );
    quiet.store(1, SeqCst);
    let caught = lapic::wait(s, window);
    quiet.store(0, SeqCst);
    // A host that saw quiet=1 must have published its request before our next checkpoint.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(
        s.vcpu as usize,
        natemu_abi::execution::cache::io_test::AFTER_WITHDRAW,
    );
    caught
}
/// A banked boundary with no guest access or generated-code continuation live. Never call from a
/// split-atomic/shadow wait or with a selected Block to enter: release may invalidate every cached block.
/// Compiler requests finish before reaching this point, including their step/system instruction, so
/// host source copies and publication cannot overlap an acknowledged window.
fn io_checkpoint(s: &mut State) {
    use natemu_abi::execution::cache::IoWindow;
    let request = io_word(core::mem::offset_of!(IoWindow, request));
    let ack = io_word(core::mem::offset_of!(IoWindow, acknowledged) + s.vcpu as usize * 8);
    let mut prev_away = None;
    loop {
        let epoch = request.load(SeqCst);
        let previous = ack.load(SeqCst);
        if epoch <= previous {
            if let Some(prev) = prev_away {
                cache::barrier_return_wait(s, prev);
            }
            return;
        }
        if prev_away.is_none() {
            prev_away = Some(cache::barrier_leave_wait(s));
        }
        // Parking stops guest accesses, not mappings. Keep ordinary data shadows; physical DMA
        // does not change their routes. Holding/writable bits stay accurate until a real reset.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        ack.store(epoch, SeqCst);
        #[cfg(feature = "io-test-hooks")]
        crate::io_test::point(
            s.vcpu as usize,
            natemu_abi::execution::cache::io_test::AFTER_ACK,
        );
        while io_word(core::mem::offset_of!(IoWindow, released)).load(SeqCst) < epoch {
            // A peer may ask AFTER our acknowledgement while finishing a split atomic or code
            // mark. It cannot acknowledge until we release its shadow dependency. This touches
            // only resident mappings/metadata, never guest RAM, and is safe during the host copy.
            let bits = cache::take_shadows();
            if bits != 0 {
                serve_peers(s, bits);
                #[cfg(feature = "io-test-hooks")]
                crate::io_test::late_shadows(s.vcpu as usize);
            }
            if cache::take_hv_tlb() || hv::has_pending_tlb(s.vcpu) {
                hv::serve_tlb(s);
            }
            core::hint::spin_loop();
        }
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        // Include peer posts racing release and canceled/read-only windows, and older code
        // invalidations whose marks were already cleared. Drain before even another acknowledgement.
        take_invalidations(s);
        // A new request may already be present. It needs a new acknowledgement, even when this
        // vCPU did not execute a guest instruction between windows. Canceled late arrivals also pass here.
    }
}

/// Enters `target_id` (`Some(id)` for a placed block in `META`, `None` for the step block) from the bank: GPRs and PF/AF in their static registers, NZCV with C = !CF, the guest-state page in
/// x28 with its flag bytes (TF, IF, DF, IOPL, NT, AC, VIF, VIP, ID; RF and VM as 0) and the FS/GS bases (FEX's
/// `fs_cached`/`gs_cached`, which every FS-/GS-prefixed access adds) written from the bank. The bases are rewritten at
/// every entry, so a guest store into the page (the documented deviation) changes only what that vCPU's own prefixed
/// accesses use until the next `try_enter`; the FS base is never read back, and the GS base (with IA32_KERNEL_GS_BASE, perf
/// chunk 17) only after CPL-0 code, whose inline SWAPGS exchanges them ([`bank`]), so a CPL-0 store into either acts as
/// SWAPGS's writes would.
///
/// Under `io-test-hooks`, returns without entering EL0 if [`guard_stop::entry`] retired the target block so the caller
/// can re-dispatch or step.
#[inline(never)]
unsafe fn try_enter(s: &mut State, target_id: Option<u32>) {
    cache::control().guard_dead_stub = 0;
    crate::perf::enter(crate::perf::ENTER);
    uncached_end(s);
    served(s);
    // Every change to a compatibility segment view comes through full entry, including a fast
    // SYSRET. In 64-bit code neither view is published, even across inline SWAPGS or in-frame
    // WRFSBASE/WRGSBASE. The bases are not part of the 64-bit code context.
    cache::publish_segment_view(s.cpu.compat_segment_records());
    let was_mid_string = s.mid_string != 0;
    s.mid_string = 0; // the next resident entry is at another boundary
    // X2: a shadow still set here covers the block's first instruction with no event pending (else `find` stepped it).
    // Every later resident entry follows a completed instruction but a stop at this block's first word, which arms
    // instead ([`interrupted`]): the shadow ends here, exactly.
    let saved_shadows = (s.cpu.mov_ss, s.sti_shadow);
    let shadowed = s.cpu.mov_ss != 0 || s.sti_shadow != 0;
    let (is_step, code_id, mut pc) = {
        let block = cache::block_or_step(target_id.unwrap_or(u32::MAX));
        let is_step = block.flags & cache::STEP != 0;
        let code = cache::code_of(block);
        let code_id = (!is_step).then(|| cache::id_of(code));
        // U4 rung 2: every entry is into a ready record, and a guarded one's stub is its record's.
        #[cfg(feature = "link-check")]
        if !is_step {
            cache::check_entry(code);
        }
        assert!(is_step || !(region_needs_step(s) && code.flags & cache::REGION != 0));
        (is_step, code_id, cache::block_entry(code))
    };
    s.shadow_entry = if shadowed { pc } else { 0 };
    (s.cpu.mov_ss, s.sti_shadow) = (0, 0);
    // SAFETY: FRAME_VA is mapped EL1 read/write. All offsets below are in the frame
    // and the 64-bit fields are aligned (abi `guest_state_page_layout`).
    let write8 = |at: u32, value| unsafe { (FRAME_VA as *mut u8).add(at as usize).write_volatile(value) };
    let write64 = |at: u32, value| unsafe { (FRAME_VA as *mut u64).byte_add(at as usize).write_volatile(value) };
    frame::flag_bytes(s.cpu.rflags, write8);
    write64(frame::FS_BASE, s.cpu.seg[SREG_FS].base);
    write64(frame::GS_BASE, s.cpu.seg[SREG_GS].base);
    // Perf chunk 17: IA32_KERNEL_GS_BASE, which a CPL-0 block's inline SWAPGS exchanges with GS.base (both banked back after
    // CPL-0 code, [`bank`]); 0 at CPL > 0, so a CPL-3 block never finds the kernel's value in the page.
    let kernel_gs = if s.cpu.cpl == 0 {
        msr_get(const { cpu::msr(cpu::MSR_KERNEL_GS_BASE).unwrap() })
    } else {
        0
    };
    write64(frame::KERNEL_GS_BASE, kernel_gs);
    // Perf chunk 26: CR2 and CPL-0 CR8 cached in the frame page for inline MOV r64, CR2 / MOV CR8; 0 at CPL > 0.
    let cr2 = if s.cpu.cpl == 0 { s.cpu.cr2 } else { 0 };
    let cr8 = if s.cpu.cpl == 0 { s.cpu.cr8 as u8 } else { 0 };
    write64(frame::CR2, cr2);
    write8(frame::CR8, cr8);
    // Perf P2: the GDT a CPL-0 block's inline VERW reads: base and limit less 7 when every whole descriptor inside the limit
    // lies in one page at a canonical address (base 8-aligned, [base, base + limit] canonical without wrapping), else 0 and
    // 0, as at CPL > 0 (every inline VERW then exits to the resident's). Never read back: GDTR changes only in the resident
    // (LGDT), an entry follows.
    let (verw_base, verw_limit) = verw_gdt(&s.cpu);
    write64(frame::VERW_GDT_BASE, verw_base);
    write64(frame::VERW_GDT_LIMIT, verw_limit);
    // Perf chunk 26: IA32_MISC_ENABLE's fast-string bit, which a bulk REP STOS tests (WRMSR is a transaction: an entry follows).
    let fast = (msr_get(const { cpu::msr(cpu::MSR_MISC_ENABLE).unwrap() }) & 1) as u8;
    write8(frame::FAST_STRINGS, fast);
    // I6: FCW, which FNSTCW reads there; like the FS base, never read back.
    unsafe {
        (FRAME_VA as *mut u16)
            .byte_add(frame::X87_FCW as usize)
            .write_volatile(s.cpu.fcw as u16)
    };
    // Perf chunk 25: MXCSR, which a translated STMXCSR reads there with the flags raised since (FPSR is cleared and the SIMD
    // flag byte emptied below, so the two together are what the next bank ORs in); likewise never read back.
    unsafe {
        (FRAME_VA as *mut u32)
            .byte_add(frame::MXCSR as usize)
            .write_volatile(s.cpu.mxcsr as u32)
    };
    // Perf chunk 15 / RDTSCP: TSC offset and low 32 bits of MSR_TSC_AUX; never read back (WRMSR is a transaction).
    write64(frame::TSC_OFFSET, msr_get(const { cpu::msr(cpu::MSR_TSC).unwrap() }));
    unsafe {
        (FRAME_VA as *mut u32)
            .byte_add(frame::TSC_AUX as usize)
            .write_volatile(msr_get(const { cpu::msr(cpu::MSR_TSC_AUX).unwrap() }) as u32);
    };
    // I5c: the SIMD flag byte (banked into MXCSR at every resident entry) and the x87 instruction's pending flags (an
    // instruction that did not complete leaves its own there) start empty.
    write8(frame::SIMD_FLAGS, 0);
    write8(frame::X87_PENDING, 0);
    write8(frame::X87_RUN, 0);
    post_pending(s, true);
    // The frame generated code is entered with, built in place: these fields are written unconditionally at every
    // entry (never on some paths only: the zero check cannot see a stale one), and nothing writes the others, so they stay zero (zeroed at `start`; the host checks it at every stop, `entry_frame_rest_zero`).
    let f = unsafe { &mut (*shared()).initial };
    // M2 task 3a: 32-bit code has EAX..EDI zero-extended (FEX uses the whole register as an address); the registers
    // R8..R15 live in are its compiler's scratch registers ([`SRA32`]): zero, and never banked ([`bank`]).
    let compat = s.cpu.code_mode() != Some(CodeMode::Bits64);
    each_register(|i| {
        let value = s.cpu.gpr[i];
        f.x[SRA[i] as usize] = match (compat, i < 8) {
            (false, _) => value,
            (true, true) => value as u32 as u64,
            (true, false) => 0,
        };
    });
    let (nzcv, pf, af) = native_flags(s.cpu.rflags);
    f.x[SRA[16] as usize] = pf;
    f.x[SRA[17] as usize] = af;
    f.x[28] = cache::control().guest_state_va;
    // PIC study: a shared translation's instance is entered at its translation's body: its page base is written here, the
    // slot's only writer but the code's own full entry (`pic::STORE_BASE`).
    #[cfg(feature = "io-test-hooks")]
    {
        if let Some(test_entry) = guard_stop::entry(s, f, code_id) {
            pc = test_entry;
        }
        if let Some(id) = target_id {
            let block = cache::block_by_id(id);
            let code = match code_id {
                Some(cid) => cache::block_by_id(cid),
                None => cache::code_of(block),
            };
            if cache::state_acquire(block) & (cache::BLOCK_READY | cache::BLOCK_DEAD)
                != cache::BLOCK_READY
                || block.flags & cache::DEAD != 0
                || cache::state_acquire(code) & (cache::BLOCK_READY | cache::BLOCK_DEAD)
                    != cache::BLOCK_READY
                || code.flags & cache::DEAD != 0
            {
                s.shadow_entry = 0;
                (s.cpu.mov_ss, s.sti_shadow) = saved_shadows;
                return;
            }
        }
    }
    #[cfg(not(feature = "io-test-hooks"))]
    let _ = saved_shadows;
    let code = match code_id {
        Some(cid) => cache::block_by_id(cid),
        None => cache::code_of(cache::block_or_step(target_id.unwrap_or(u32::MAX))),
    };
    if code.flags & cache::PIC != 0 {
        let (pic_test, stop_test) = {
            let c = cache::control();
            (c.pic_test, c.stop_test)
        };
        let test = match pic_test {
            _ if stop_test == area::STOP_TEST_REP_ENTRY && code.starts_with_rep() => cache::PIC_TEST_AND,
            t if s.blocks % 2 == 0 => t,
            _ => 0,
        };
        // (Forged in the run's first entries only: the programs then run clean, their values exact again.)
        let test = match test {
            cache::PIC_TEST_FORGE
            | cache::PIC_TEST_FORGE_NONCANONICAL
            | cache::PIC_TEST_FORGE_HALF => {
                let c = cache::control();
                if c.pic_forged >= natemu_abi::execution::cache::PIC_FORGES {
                    0
                } else {
                    c.pic_forged += 1;
                    test
                }
            }
            t => t,
        };
        let forged = match test {
            cache::PIC_TEST_FORGE => 0x1000,
            cache::PIC_TEST_FORGE_NONCANONICAL => 1 << 47,
            cache::PIC_TEST_FORGE_HALF => 0xffff_8000_0000_0000,
            _ => 0,
        };
        unsafe {
            (FRAME_VA as *mut u64)
                .byte_add(frame::PAGE_BASE as usize)
                .write_volatile(s.cpu.rip & !0xfff ^ forged)
        };
        // The tests' entries ([`cache::Control::pic_test`]): x0 as an L1 entry or the full entry's `and` leaves it (the
        // next resident entry zeroes it again, [`returned`]). (Frame-keyed plan step 1b: the RIP entered at, `find`'s: a
        // shared translation entered with no record does not say it.)
        match test {
            cache::PIC_TEST_AND => (f.x[0], pc) = (s.cpu.rip, cache::block_full_entry(code)),
            cache::PIC_TEST_STR => (f.x[0], pc) = (s.cpu.rip & !0xfff, cache::block_store_base_va(code)),
            _ => {}
        }
        if matches!(
            test,
            cache::PIC_TEST_AND | cache::PIC_TEST_STR | cache::PIC_TEST_BODY
        ) {
            cache::kick(s.vcpu as usize);
        }
    }
    // (And the `svc`-word links of any block, absolute ones' into position-independent targets included: entered in a tail
    // whose `svc` words alone stop, [`cache::tail`].)
    if cache::control().pic_test == cache::PIC_TEST_SVC && s.blocks % 2 == 0 {
        if let Some(t) = cache::tail(code, false) {
            pc = cache::block_code_va(t) + cache::native_offset(code, pc);
            s.stop_wanted = 1;
        }
    }
    if matches!(cache::control().stop_test, area::STOP_TEST_FP | area::STOP_TEST_SPURIOUS) {
        s.stop_wanted = 1;
        cache::control().step_stop_wanted = 1;
    }
    // (The shadow's first word is the one entered: a test entry's too.)
    if s.shadow_entry != 0 {
        s.shadow_entry = pc;
    }
    // The store's test hook (`Control::store_test`): every other entry goes in through the store's trampoline, which
    // reaches this vCPU's dispatcher's miss with the RIP in x0 (and the vCPU's mark, `cache::store_test_missed`);
    // interrupts masked for its three words, which are no block's. Excluded during mid-REP and RFLAGS.RF.
    let mut spsr = BLOCK_SPSR;
    if !was_mid_string
        && s.shadow_entry == 0
        && s.stop_wanted == 0
        && cache::control().pic_test == 0
        && !is_step
        && s.cpu.rflags & RFLAGS_RF == 0
    {
        if let Some(at) = cache::store_test_entry(s.cpu.rip, code.rip, u64::from(code.flags), s.blocks) {
            (f.x[0], pc, spsr) = (s.cpu.rip, at, BLOCK_SPSR | 0x80);
        }
    }
    f.sp = STACK_TOP;
    s.fp_trap_flags = u64::from(!is_step && trap_flags_mode(&s.cpu));
    sse::fill(f, &s.cpu, is_step);
    s.blocks += 1;
    unsafe {
        // Perf chunk 22: [`sys_fast`] works on the record itself (no copy, none charged).
        if !core::ptr::eq(s, record()) {
            let c = crate::perf::enter(crate::perf::ENTER_COPY);
            write_record(record(), s);
            crate::perf::leave(c);
        }
        select_guest_space(s);
        // Shared-code plan chunk 3, the stop tests ([`area::STOP_TEST_TAIL`]): this round's steps before its doorbell.
        let c = cache::control();
        c.rf_entry_pc = if s.cpu.rflags & RFLAGS_RF != 0 && s.mid_string == 0 { pc } else { 0 };
        if is_step || c.rf_entry_pc != 0 {
            c.fast_sys.armed = 0;
        }
        let scheduled = match c.stop_test {
            area::STOP_TEST_TAIL
            | area::STOP_TEST_STEP
            | area::STOP_TEST_X87
            | area::STOP_TEST_TAIL_X87 => true,
            area::STOP_TEST_FLUSH => c.tails[tail::FLUSH_AT_ABORT] == 0,
            _ => false,
        };
        let step = if scheduled {
            c.stop_rounds += 1;
            (c.stepping, c.step_left) = (area::STEPPING_TEST, 1 + c.stop_rounds % area::STOP_TEST_STEPS);
            step_ss(true);
            SPSR_SS | SPSR_I
        } else {
            0
        };
        crate::perf::enter(crate::perf::GUEST);
        enter_allocated(f, pc, spsr | nzcv | step, alignment_check(&s.cpu))
    }
}

/// Exception capture (`kind` 1: an `svc` entry, a check stub, a stop, an abort or a trap from generated code) and the
/// IRQ gate (3) end here. An exception from EL1 (the resident's own fault) halts at once (`unknown_abort`). A software
/// step of the resident's own ([`step_taken`]) is served first; any other entry ends one in flight. The `svc` entries come from EL0: a literal exit (the linker), the
/// dispatcher's miss (only from its own `svc`), a division and the helpers (`X87`, `STRING`); any other `svc` is an unknown
/// abort.
pub unsafe fn returned(frame_ptr: *mut NativeFrame, kind: u64, esr: u64, far: u64, elr: u64) -> ! {
    unsafe {
        let frame = &*frame_ptr;
        // Trip-cost plan step 1.2: ESR, FAR and ELR as the gate read them; SPSR read here, after `fp_cancel` (`fp::abandon`
        // rewrites it without SS and I).
        let spsr: u64;
        asm!("mrs {0}, spsr_el1", out(reg) spsr);
        // The performance log: this entry's kind, charged from here (a watch step included).
        #[cfg(feature = "perf")]
        crate::perf::enter(match (kind, esr >> 26, (esr & 0xffff) as u16) {
            (3, ..) => crate::perf::IRQ,
            (_, 0x3c, imm) if imm == STOP_IMM as u16 => crate::perf::STOP,
            (_, 0x15, svc::LINK) => crate::perf::LINK,
            (_, 0x15, svc::MISS)
                if cache::head_pc(elr) == cache::CODE_VA + cache::DISPATCH_MISS as u64 + 4
                    || cache::head_pc(elr) == cache::CODE_VA + natemu_abi::execution::cache::GUARD_MISS as u64 + 4 =>
            {
                crate::perf::MISS
            }
            (_, 0x15, svc::DIV_U | svc::DIV_S) => crate::perf::DIVISION,
            (_, 0x15, svc::X87 | svc::STRING) => crate::perf::HELPER,
            _ => crate::perf::ABORT,
        });
        if !from_el0(spsr) {
            resident_fault([esr, far, elr])
        }
        // Shared-code plan chunk 3: a stop test's steps, or a stop's fallback ([`step_taken`]); any other entry ends them (its
        // SPSR without the step and the IRQ mask, so a watch step is not taken for one in flight).
        let spsr = if cache::control().stepping != 0 {
            if esr >> 26 == fp::EC_STEP && kind != 3 {
                step_taken(frame, elr, spsr)
            }
            step_end(spsr)
        } else {
            spsr
        };
        // PIC study stage 2 tests and the store's test hook: the entry frame's x0 is zero again ([`enter`]).
        if (cache::control().pic_test | cache::control().store_test) != 0
            || cache::control().stop_test == area::STOP_TEST_REP_ENTRY
        {
            (*shared()).initial.x[0] = 0;
        }
        // S4: a watched access's software step completed; any other entry abandons a step in flight. AFP accurate chunk 3: the
        // step of an FP trap's re-run is told apart by its marker (`fp::cancel` abandoned one that is not this step, in `finish`).
        if esr >> 26 == fp::EC_STEP && kind != 3 {
            if fp::active() {
                fp::stepped(elr, spsr)
            }
            watch::stepped(elr, spsr)
        }
        let spsr = watch::cancel(spsr);
        // A trapped FP exception (UFE in accurate mode without AFP): the word is re-run in place and its flags patched.
        if esr >> 26 == fp::EC_FP_TRAP && kind != 3 {
            fp::trap(frame_ptr, esr, elr, spsr)
        }
        if kind == 3 {
            interrupted(frame)
        }
        #[cfg(feature = "io-test-hooks")]
        if esr >> 26 == 0x3c && esr & 0xffff == guard_stop::BRK_IMM {
            guard_stop::breakpoint(frame, elr, spsr)
        }
        if esr >> 26 == 0x3c && esr & 0xffff == u64::from(STOP_IMM) {
            stopped(frame, elr, spsr)
        }
        if esr >> 26 != 0x15 {
            aborted(frame_ptr)
        }
        // (The dispatcher runs at the head alias of the region the block exited from: its miss by its head offset.)
        let miss = cache::CODE_VA + cache::DISPATCH_MISS as u64 + 4;
        let guard_miss = cache::CODE_VA + natemu_abi::execution::cache::GUARD_MISS as u64 + 4;
        let head = cache::head_pc(elr);
        match (esr & 0xffff) as u16 {
            svc::LINK => {
                if matches!(cache::control().stop_test, area::STOP_TEST_REP_MOVE | area::STOP_TEST_REP_SVC) {
                    ring_rep_exit(&*frame_ptr, elr, spsr);
                }
                let prefound = sys_fast(frame_ptr, elr);
                let frame = &*frame_ptr;
                link_fast(frame, elr, prefound);
                linker(frame, elr)
            }
            svc::MISS if head == miss => {
                cache::control().guard_dead_stub = 0;
                if cache::control().store_test_armed != 0 {
                    cache::store_test_missed(elr, &mut (*frame_ptr).x[0]);
                }
                miss_fast(frame_ptr);
                missed(&*frame_ptr)
            }
            // (Frame-keyed plan 8.2: a guard stub's miss, x0 = the RIP as at the dispatcher's.)
            svc::MISS if head == guard_miss => {
                let candidate = cache::guard_missed(frame.x[1]);
                cache::control().guard_miss_elr = elr;
                if candidate.is_none_or(|b| guard_miss_fast(frame, b)) {
                    miss_fast(frame_ptr);
                }
                missed(&*frame_ptr)
            }
            // (Trip-cost step 2: `frame_ptr` itself, which they write; `frame` is not used after these calls.)
            imm @ (svc::DIV_U | svc::DIV_S) => division(imm == svc::DIV_S, frame_ptr, elr, spsr),
            svc::X87 => {
                // Trip-cost plan step 0: the `helper` bucket's entries by kind (`perf` resident only).
                #[cfg(feature = "perf")]
                {
                    cache::control().system_from[crate::perf::FROM_X87] += 1;
                }
                helpers::x87(frame_ptr, elr, spsr)
            }
            svc::STRING => {
                #[cfg(feature = "perf")]
                {
                    cache::control().system_from[crate::perf::FROM_STRING] += 1;
                }
                helpers::string(frame_ptr, elr, spsr)
            }
            _ => {}
        }
        halt_native([esr, 0, elr], stop::UNKNOWN_ABORT)
    }
}
/// AFP accurate chunk 3: at every exception entry before the frame is copied; abandons an FP re-run in flight that this entry is not
/// the step of ([`fp::cancel`]).
#[inline(always)]
pub unsafe fn fp_cancel(frame: *mut NativeFrame, kind: u64) {
    unsafe { fp::cancel(frame, kind) }
}
/// Perf chunk 22: the synchronous exception being taken is an `svc #LINK` or `svc #MISS` (ESR_EL1: EC 0x15 and its
/// immediate), whose service ([`linker`], [`missed`], or a halt) reads only the gate's frame, never `Shared::captured`. AFP accurate chunk
/// 6b: also a trapped FP exception (EC 0x2C): [`fp::trap`] works on the gate's frame in place, and copies it only for its step fallback.
/// Trip-cost plan step 2: and the division and helper `svc`s ([`division`], [`helpers::x87`], [`helpers::string`]), which
/// read their inputs from the gate's frame, write their results into it and resume from it.
pub fn frame_only(esr: u64) -> bool {
    esr >> 26 == fp::EC_FP_TRAP
        || esr >> 26 == 0x15
            && matches!((esr & 0xffff) as u16, svc::LINK | svc::MISS | svc::DIV_U | svc::DIV_S | svc::X87 | svc::STRING)
}
/// A block exit to the dispatcher's miss: guest state is in the static registers, NZCV (CF inverted) and PF/AF registers.
/// Not inlined, as [`halt_native`]: `returned` holds no state copy (the nested-entry stack bound).
#[inline(never)]
unsafe fn missed(frame: &NativeFrame) -> ! {
    let mut s = unsafe { load() };
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    completed(&mut s);
    s.cpu.rip = frame.x[0];
    // U6: the links deferred at earlier trips.
    s.links += cache::drain_links(s.generation);
    unsafe { dispatch(&mut s) }
}
/// Halts with `native` in the record.
#[inline(never)]
pub(crate) fn halt_native(native: [u64; 3], reason: u64) -> ! {
    let mut s = unsafe { load() };
    s.native = native;
    halt(&s, reason)
}

/// An exception taken from EL1: the resident's own fault (`native` = ESR, FAR, ELR), never a guest's.
#[inline(never)]
fn resident_fault(native: [u64; 3]) -> ! {
    let mut s = unsafe { load() };
    s.native = native;
    // AFP accurate chunk 3: an FP trap at EL1 means the resident ran with trap enables (it runs with FPCR = 0: `save_native`).
    halt(&s, if native[0] >> 26 == fp::EC_FP_TRAP { stop::FP_TRAP } else { stop::UNKNOWN_ABORT })
}

/// The 128/64 division (`svc #DIV_U/DIV_S` from a block, FEX's LUDIV/LDIV): x0 high, x1 low, x2 divisor in; x0
/// quotient, x1 remainder and x2 = 0 out, or x2 = 1 for #DE (the block then branches to its divide stub). Nothing else
/// changes; the block resumes after the `svc`. Trip-cost plan step 2: `f` is the gate's frame (no copy into
/// `Shared::captured`), its inputs read before the results are written into it and the block resumed from it; the record is
/// read in place, as [`sys_fast`] does (nothing here copies it out and back; a halt copies).
#[inline(never)] // its frame stays out of `returned` (the nested-entry stack bound)
unsafe fn division(signed: bool, f: *mut NativeFrame, elr: u64, spsr: u64) -> ! {
    unsafe {
        if cache::block_at(elr.wrapping_sub(4)).is_none() {
            halt_native([0, 0, elr], stop::UNKNOWN_ABORT)
        }
        let (high, low, divisor) = ((*f).x[0], (*f).x[1], (*f).x[2]);
        let (quotient, remainder, de) = match divide(signed, high, low, divisor) {
            Some((q, r)) => (q, r, 0),
            None => (high, low, 1),
        };
        ((*f).x[0], (*f).x[1], (*f).x[2]) = (quotient, remainder, de);
        self::resume(&*record(), f, elr, spsr)
    }
}

/// Fast-path guard for `Control::fast_sys` on every [`select_guest_space`]: returns in a few
/// register checks when already armed (or when no SYSCALL/SYSRET site has been cached yet),
/// deferring all `mrs`/MSR/L1/deadline refreshes to cold [`arm_fast_sys`].
#[inline(always)]
fn refresh_fast_sys(s: &State) {
    if cfg!(any(feature = "perf", feature = "profile", feature = "io-test-hooks")) {
        cache::control().fast_sys.armed = 0;
        return;
    }
    let c = cache::control();
    let ineligible = (c.stop_test | c.store_test | c.pic_test | c.stepping) != 0
        || (c.uncached_count | c.uncached_fence) != 0
        || s.debug != 0
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || (s.cpu.mov_ss | s.sti_shadow | s.mid_string | s.plain_step | s.stop_wanted) != 0
        || s.cpu.rflags & (RFLAGS_TF | RFLAGS_RF) != 0
        || s.cpu.efer & EFER_SCE == 0
        || s.cpu.code_mode() != Some(CodeMode::Bits64)
        || alignment_check(&s.cpu) != 0
        || fp::active();
    if ineligible {
        c.fast_sys.armed = 0;
        return;
    }
    if c.fast_sys.armed != 0 {
        return;
    }
    if c.fast_sys.lstar_entry == 0 && !c.fast_sys.sysret_sites.iter().any(|&[e, _]| e != 0) {
        return;
    }
    arm_fast_sys(s);
}

#[cold]
#[inline(never)]
fn arm_fast_sys(s: &State) {
    let Some((ttbr0_cpl0, ttbr1_cpl0, ttbr0_cpl3, ttbr1_cpl3, tcr_epd1_off, tcr_epd1_on)) =
        tables::fast_cpl_roots()
    else {
        cache::control().fast_sys.armed = 0;
        return;
    };
    let base_ctx = s.cpu.code_context() & !3u64 & !(1u64 << 36);
    let cpl0_ctx = base_ctx;
    let cpl3_ctx = base_ctx | 3u64 | (u64::from(s.cpu.cr4 & CR4_TSD != 0) << 36);
    let l1_cpl0 = cache::l1_table_for(cpl0_ctx);
    let l1_cpl3 = cache::l1_table_for(cpl3_ctx);
    let lstar = msr_get(const { cpu::msr(cpu::MSR_LSTAR).unwrap() });
    let star = msr_get(const { cpu::msr(cpu::MSR_STAR).unwrap() });
    let fmask = msr_get(const { cpu::msr(cpu::MSR_FMASK).unwrap() });
    let sel_sys = (star >> 32) as u16;
    let sel_ret = (star >> 48) as u16;
    let seg_lo = |sel: u16, attr: u16| u64::from(sel) | (u64::from(attr) << 16) | (0xffff_ffffu64 << 32);
    let (verw_base, verw_limit) = {
        let g = s.cpu.gdtr;
        let end = g.base.wrapping_add(g.limit);
        if g.base & 7 == 0 && g.limit >= 8 && end >= g.base && paging::canonical(g.base) && paging::canonical(end) {
            (g.base, g.limit - 7)
        } else {
            (0, 0)
        }
    };
    let (pending_ptr, barrier_req_ptr) = cache::fast_sys_ptrs(s.vcpus as usize);
    let events_ptr = lapic::event_word(s.vcpu, 0) as *const _ as u64;
    let io_req_ptr = io_word(core::mem::offset_of!(area::IoWindow, request)) as *const _ as u64;
    let io_ack_ptr = io_word(core::mem::offset_of!(area::IoWindow, acknowledged) + s.vcpu as usize * 8) as *const _ as u64;
    let dispatch_miss_va = cache::exec_code_va() + area::DISPATCH_MISS as u64;
    let fs = &mut cache::control().fast_sys;
    if fs.lstar != lstar || fs.lstar_context != cpl0_ctx {
        fs.lstar_entry = 0;
        fs.lstar_global = 0;
    }
    if fs.syscall_context != cpl3_ctx {
        fs.syscall_sites = [[0; 2]; area::FAST_SYSCALL_SLOTS];
        fs.syscall_context = cpl3_ctx;
    }
    if fs.sysret_context != cpl0_ctx {
        fs.sysret_sites = [[0; 2]; area::FAST_SYSRET_SLOTS];
        fs.sysret_global_mask = 0;
        fs.sysret_context = cpl0_ctx;
    }
    let has_sysret = fs.sysret_sites.iter().any(|&[e, _]| e != 0);
    if fs.lstar_entry == 0 && !has_sysret {
        fs.armed = 0;
        return;
    }
    fs.lstar = lstar;
    fs.fmask = fmask;
    fs.cs_cpl0_lo = seg_lo(sel_sys & 0xfffc, syscalls::CS64);
    fs.ss_cpl0_lo = seg_lo(sel_sys.wrapping_add(8), syscalls::SS_FLAT);
    fs.cs_cpl3_lo = seg_lo(sel_ret.wrapping_add(16) | 3, syscalls::CS64 | syscalls::DPL3);
    fs.ss_cpl3_lo = seg_lo(sel_ret.wrapping_add(8) | 3, syscalls::SS_FLAT | syscalls::DPL3);
    fs.verw_gdt_base = verw_base;
    fs.verw_gdt_limit = verw_limit;
    fs.ttbr0_cpl0 = ttbr0_cpl0;
    fs.ttbr1_cpl0 = ttbr1_cpl0;
    fs.ttbr0_cpl3 = ttbr0_cpl3;
    fs.ttbr1_cpl3 = ttbr1_cpl3;
    fs.tcr_epd1_off = tcr_epd1_off;
    fs.tcr_epd1_on = tcr_epd1_on;
    fs.l1_table_cpl0 = l1_cpl0.map_or(u64::MAX, |t| t as u64);
    fs.l1_table_cpl3 = l1_cpl3.map_or(u64::MAX, |t| t as u64);
    fs.dl1_cpl3 = l1_cpl3.map_or(0, cache::dl1_va_of);
    fs.dispatch_miss_va = dispatch_miss_va;
    fs.cr0_am = u64::from(s.cpu.cr0 & (1 << 18) != 0);
    fs.stop_at = s.stop_at;
    fs.deadline = lapic::effective_deadline();
    fs.pending_ptr = pending_ptr;
    fs.barrier_req_ptr = barrier_req_ptr;
    fs.events_ptr = events_ptr;
    fs.io_req_ptr = io_req_ptr;
    fs.io_ack_ptr = io_ack_ptr;
    fs.armed = 1;
}

/// Every entry or resume selects the roots of the current privilege and code mode ([`tables::select`]): user code that
/// is not 64-bit code, the condition under which [`access_aborted`] wraps an address, runs under the compat root.
fn select_guest_space(s: &State) {
    tables::select(s.cpu.cpl, s.cpu.code_mode() != Some(CodeMode::Bits64));
    refresh_fast_sys(s);
}

/// Resumes generated code mid-block at `pc` (a division, a retried access, a split store): with a stop still wanted, in
/// the tail (shared-code plan section 5): where `pc` is already, else built from the block holding `pc` and entered at the
/// same word; without one (no moved form) the stop's software step runs from `pc` ([`step_stop`]).
unsafe fn resume(s: &State, frame: *mut NativeFrame, pc: u64, spsr: u64) -> ! {
    let mut pc = pc;
    // A watchpoint or FP handler owns its one-word re-run. It calls resume again once it has banked that step.
    if s.stop_wanted != 0 && spsr & SPSR_SS != 0 && fp::active() {
        cache::control().tails[tail::FP_RERUN] += 1;
    }
    if s.stop_wanted != 0 && spsr & SPSR_SS == 0 {
        let Some(b) = cache::block_at(pc) else { halt(s, stop::BAD_STOP) };
        cache::control().rearms += 1;
        if b.flags & (cache::TAIL_FLAG | cache::STEP) == 0 {
            match cache::tail(b, true) {
                Some(t) => {
                    cache::control().tails[tail::AT_RESUME] += 1;
                    pc = unsafe { into_tail(frame, pc, pc, b, t) };
                }
                None => unsafe { step_stop(s, frame, pc, spsr) },
            }
        }
    }
    post_pending(s, false);
    select_guest_space(s);
    crate::perf::enter(crate::perf::GUEST);
    unsafe { resume_exception(frame, pc, spsr, alignment_check(&s.cpu)) }
}
/// Completes a boundary stop at `DISPATCH` (`is_dispatch`) or at a block guard/entry (`!is_dispatch`), clearing
/// `STEPPING_*` debug step state, banking `frame`, retiring `RF`, and taking any wanted stop before `dispatch`.
unsafe fn resume_boundary(
    mut s: State,
    frame: &NativeFrame,
    elr: u64,
    rip: u64,
    is_dispatch: bool,
) -> ! {
    let c = cache::control();
    (c.stepping, c.step_left) = (0, 0);
    step_ss(false);
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    s.cpu.rip = rip;
    completed(&mut s);
    if s.stop_wanted != 0 {
        s.stop_wanted = 0;
        taken(&mut s);
        if is_dispatch {
            s.stops_dispatch += 1;
            if elr >= cache::exec_code_va() + area::REGION_BYTES {
                cache::control().irq_dispatch_sample = [elr, s.cpu.rip, s.stops_dispatch];
            }
        } else {
            s.stops_entry += 1;
        }
    }
    unsafe { dispatch(&mut s) }
}
/// Frame-keyed plan 8.2, D5: `elr` is in guarded block `b`'s stub (its 16 words; a position-independent translation's
/// own lead lies between its stub and its code).
fn in_stub(b: &Block, elr: u64) -> bool {
    let stub = cache::block_guard_entry(b);
    b.flags & cache::GUARDED != 0 && elr >= stub && elr < stub + u64::from(natemu_abi::execution::cache::GUARD_LEAD)
}
type EntryClass = crate::cache_s1::EntryClass;

/// Shared entry classification for `entered_rip` and `doorbell`, using `running_rip` and PIC body bucket `ENTRY_STOPS + 2`.
fn classify_entry(frame: &NativeFrame, b: &Block, elr: u64) -> Option<EntryClass> {
    crate::cache_s1::classify_entry_in(
        b,
        elr,
        frame.x[0],
        cache::block_full_entry(b),
        cache::block_store_base_va(b),
        cache::block_entry(b),
        cache::running_rip(b),
        in_stub(b, elr),
    )
}

/// Target guest RIP for an entry stop at `elr` in `b`, plus the PIC entry slot index (`0..=2`) if `b` is shared.
fn entered_rip(frame: &NativeFrame, b: &Block, elr: u64) -> (u64, Option<usize>) {
    classify_entry(frame, b, elr).map_or((b.rip, None), |e| (e.rip, e.pic_word))
}
/// Native offset of `b`'s entry `RegionStop` (`stops[0]` at `PrivateAOffset` when `b` is a loop-header `REGION`).
#[inline]
fn region_entry_stop_offset(b: &Block) -> Option<u64> {
    if b.flags & cache::REGION == 0 || b.flags & cache::TAIL_FLAG != 0 {
        return None;
    }
    let entry_goff = (b.rip & 0xfff) as u32;
    cache::region_stops(b)
        .first()
        .filter(|st| st.guest_offset == entry_goff)
        .map(|st| u64::from(st.native_offset))
}
/// If `b` is a Variant C loop-header `REGION` entered under `sti_shadow` (`shadow_entry`) or `RFLAGS.RF`
/// (`rf_entry_pc`) and interrupted in `[ENTRY_OFFSET..=stops[0].native_offset]` (where `cache::tail(b, true)`
/// would patch `stops[0]` to `STOP_WORD` and trap before guest instruction 0 executes), banks canonical state
/// at `b.rip`, clears `stepping`/`shadow_entry`/`rf_entry_pc`, restores `sti_shadow` if active, and steps 1
/// instruction via `step_here` (never returning). Returns normally if the condition does not hold.
unsafe fn try_step_region_entry_shadow(
    s: &State,
    frame: &NativeFrame,
    b: &Block,
    pc: u64,
    elr: u64,
    count_merged: bool,
) {
    let Some(stop_off) = region_entry_stop_offset(b) else {
        return;
    };
    if pc != elr {
        return;
    }
    let offset = cache::native_offset(b, pc);
    if offset < u64::from(ENTRY_OFFSET) || offset > stop_off {
        return;
    }
    let entry_va = cache::block_entry(b);
    let had_sti_shadow = s.shadow_entry == entry_va;
    let had_rf_entry = s.mid_string == 0
        && s.cpu.rflags & RFLAGS_RF != 0
        && cache::control().rf_entry_pc == entry_va;
    if !had_sti_shadow && !had_rf_entry {
        return;
    }
    let c = cache::control();
    (c.stepping, c.step_left) = (0, 0);
    step_ss(false);
    c.rf_entry_pc = 0;
    let mut s = *s;
    if count_merged && s.stop_wanted != 0 {
        s.merged += 1;
    }
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    // At `stops[0]` (`offset == stop_off`), the entry prologue has already loaded pinned `avx_high` halves
    // (on iteration 0 they equal guest-state memory; on iteration N >= 1 they hold live loop-carried writes).
    // Apply the stop's AVXHIGHMAP so loop-carried `ymm[255:128]` updates are preserved before stepping.
    if offset == stop_off
        && let Ok(off) = u32::try_from(offset)
    {
        let sites = cache::sites(b);
        if let Some(map) = sites
            .binary_search_by_key(&(off | 2), |m| m.native_offset)
            .ok()
            .and_then(|i| object::avx_high_map(&sites[i]))
        {
            apply_avx_high_map(frame, &map);
        }
    }
    s.cpu.rip = cache::running_rip(b);
    s.shadow_entry = 0;
    if had_sti_shadow {
        s.sti_shadow = 1;
    }
    s.stop_wanted = 0;
    taken(&mut s);
    s.stops_entry += 1;
    take_invalidations(&mut s);
    match unsafe { step_here(&mut s, true, true) } {
        Some(_) => unsafe {
            try_enter(&mut s, None);
            dispatch(&mut s)
        },
        None => unsafe { dispatch(&mut s) },
    }
}
/// Resumes generated code at `elr` after an interrupt that asks nothing of it (a spurious INTID, a sample bell), from the
/// captured frame. A stop still wanted is kept as [`resume`] keeps it: dispatcher and guard-stub boundaries stop at once
/// (just as in `doorbell`, without counting `merged` since no IRQ was counted); otherwise the block at `probe_returns_to`
/// moves into the tail (a probe's return in x0/d0 moves into the tail while `elr` stays in `PROBES`).
unsafe fn resume_interrupted(s: &State, frame: &NativeFrame, elr: u64, spsr: u64) -> ! {
    let mut elr = elr;
    if s.stop_wanted != 0 {
        if cache::is_dispatch_pc(elr) {
            unsafe { resume_boundary(*s, frame, elr, frame.x[0], true) }
        }
        let pc = probe_returns_to(frame, elr);
        let Some(b) = cache::block_at(pc) else { halt(s, stop::BAD_STOP) };
        if pc == elr && in_stub(b, elr) {
            unsafe { resume_boundary(*s, frame, elr, entered_rip(frame, b, elr).0, false) }
        }
        unsafe { try_step_region_entry_shadow(s, frame, b, pc, elr, false) };
        cache::control().rearms += 1;
        if b.flags & (cache::TAIL_FLAG | cache::STEP) == 0 {
            match cache::tail(b, true) {
                Some(t) => {
                    cache::control().tails[tail::AT_RESUME] += 1;
                    elr = unsafe { into_tail(&raw mut (*shared()).captured, elr, pc, b, t) };
                }
                None => unsafe { step_stop(s, &raw const (*shared()).captured, elr, spsr) },
            }
        }
    }
    post_pending(s, false);
    select_guest_space(s);
    crate::perf::enter(crate::perf::GUEST);
    unsafe { resume_exception(&raw const (*shared()).captured, elr, spsr, alignment_check(&s.cpu)) }
}
/// Where generated code interrupted at `elr` (`pc` the word of block `b` it runs on to) resumes in `b`'s tail `t`: at
/// that word, or (`elr` in a shared probe, `pc` its return) where it was, the probe's return moved into the tail in `f`
/// (the frame it resumes from): x0 at its first word, d0 after it, both at its last two words (`fmov x0, d0; br x0`;
/// [`natemu_abi::execution::probe::words`]). At a probing split stub's second word (`b` to its probe), x0 holds the
/// return its `adr` made: moved too ([`cache::stub_return`]).
unsafe fn into_tail(f: *mut NativeFrame, elr: u64, pc: u64, b: &Block, t: &Block) -> u64 {
    let t_code = cache::block_code_va(t);
    // A deferred stop can reach the full PIC entry before its page-base AND. That word precedes
    // the copied code. Perform its non-flag-setting AND and resume at the copied STORE_BASE.
    if b.flags & cache::PIC != 0 && elr == pc && pc == cache::block_full_entry(b) {
        unsafe { (*f).x[0] &= !0xfff };
        if cache::control().stop_test == area::STOP_TEST_REP_ENTRY && b.starts_with_rep() {
            cache::control().tails[tail::REP_SCHEDULE] += 1;
        }
        return t_code;
    }
    let to = t_code + cache::native_offset(b, pc);
    use natemu_abi::execution::probe;
    if pc == elr {
        if let Some(r) = cache::stub_return(b, cache::native_offset(b, pc)) {
            // SAFETY: `f` is this vCPU's frame, resumed from below.
            unsafe { (*f).x[0] = t_code + r };
            cache::control().tails[tail::PROBE] += 1;
        }
        return to;
    }
    let at = probe::at(elr).map_or(0, |(_, o)| o);
    // SAFETY: as above.
    unsafe {
        if at == 0 || (at >= probe::BRK - 8 && at < probe::BRK) {
            (*f).x[0] = to;
        }
        if at != 0 {
            (&mut (*f).q[0])[..8].copy_from_slice(&to.to_le_bytes());
            if area::region(elr - cache::exec_code_va()) == 3 {
                let c = cache::control();
                if c.probe_return_sample[0] == 0 {
                    c.probe_return_sample = [elr, to, t_code, t_code + u64::from(t.code_size), 0, 0, b.rip];
                }
            }
        }
    }
    cache::control().tails[tail::PROBE] += 1;
    elr
}
/// Replay an actual unlinked REP self-exit's RIP move for the two focused schedules. The move only writes x0;
/// its first word defines x0 from scratch. Replaying it leaves the guest, flags and every other native register as
/// the real SVC saw them. Ring directly at the SVC, or single-step the move's first word and ring after it.
///
/// Not at the self-exit of a block that starts with its REP (to its own RIP): the linker links that one to the block's
/// body at its first trip (U3, a local link), so later passes stay in generated code; a ring's step never reaches the
/// linker, so ringing there would keep it unlinked and ring at every pass, which no run without the hook does.
unsafe fn ring_rep_exit(frame: &NativeFrame, next: u64, spsr: u64) {
    let svc = next - 4;
    let Some(b) = cache::block_at(svc) else { return };
    let Some(point) = link_point_of(b, svc).filter(|&p| b.rep_exit(p)) else { return };
    let at = cache::block_code_va(b) + point;
    if b.flags & (cache::STEP | cache::TAIL_FLAG) != 0 || svc <= at + 4 {
        return;
    }
    let Some(p) = b.links.iter().find(|p| u64::from(p.offset) == point) else { return };
    if p.target == b.rip {
        return;
    }
    if unsafe { (cache::write_ptr_for_offset(u64::from(b.code) + point) as *const u32).read_volatile() } != p.word {
        return;
    }
    let mut s = unsafe { load() };
    s.cpu.rflags |= RFLAGS_RF;
    let f = unsafe { &raw mut (*shared()).captured };
    unsafe { crate::record::copy_frame(f, frame) };
    if cache::control().stop_test == area::STOP_TEST_REP_SVC {
        unsafe { doorbell(s, frame, svc, spsr, Ring::Test) }
    }
    let c = cache::control();
    (c.stepping, c.step_left) = (area::STEPPING_TEST, 1);
    unsafe { step_from_frame(&s, f, at, spsr) }
}
/// The fallback of a stop whose block has no tail (a word with no moved form, or the stop test's `step`): generated code
/// runs on from `pc` by software step, IRQs masked, and each step's word is a doorbell's place again ([`step_taken`],
/// [`doorbell`]), until one is a boundary: an exit word of the block, its entry into the resident, a block's first word or
/// the dispatcher.
unsafe fn step_stop(s: &State, frame: *const NativeFrame, pc: u64, spsr: u64) -> ! {
    let c = cache::control();
    c.stepping = area::STEPPING_STOP;
    c.tails[tail::STEPS] += 1;
    post_pending(s, false);
    unsafe { step_from_frame(s, frame, pc, spsr) }
}
/// Resumes generated code at `pc` from `frame` for one software step ([`step_taken`] follows).
unsafe fn step_from_frame(s: &State, frame: *const NativeFrame, pc: u64, spsr: u64) -> ! {
    step_ss(true);
    if !core::ptr::eq(s, record()) {
        unsafe { write_record(record(), s) };
    }
    select_guest_space(s);
    crate::perf::enter(crate::perf::GUEST);
    unsafe { resume_exception(frame, pc, spsr | SPSR_SS | SPSR_I, alignment_check(&s.cpu)) }
}
const MDSCR_SS: u64 = 1;
const SPSR_SS: u64 = 1 << 21;
const SPSR_I: u64 = 1 << 7;
/// MDSCR_EL1.SS on or off (MDE untouched).
fn step_ss(on: bool) {
    // SAFETY: debug control of this PE.
    unsafe {
        asm!("mrs {t}, mdscr_el1", "bic {t}, {t}, #{ss}", "orr {t}, {t}, {on}", "msr mdscr_el1, {t}", "isb",
             t = out(reg) _, ss = const MDSCR_SS, on = in(reg) u64::from(on));
    }
}
/// A resident entry other than its step while one of [`step_taken`]'s is in flight: the step ends, and the entry's saved
/// SPSR loses the step bit and the IRQ mask the step set.
fn step_end(spsr: u64) -> u64 {
    cache::control().stepping = 0;
    step_ss(false);
    let spsr = spsr & !(SPSR_SS | SPSR_I);
    // SAFETY: the exception being served returns through SPSR_EL1, which its handler may read again.
    unsafe { asm!("msr spsr_el1, {0}", in(reg) spsr) };
    spsr
}
/// A software step of the resident's own completed (EC 0x32 from EL0, [`cache::Control::stepping`]; `elr` the next word,
/// the state in the captured frame): a stop test's next step, or its doorbell once its steps are done; after a test's
/// doorbell, the check that the vCPU is still in the tail (or a probe returning into it) until the stop is taken, and the
/// second doorbell; the stop's fallback's doorbell at that word ([`step_stop`]).
#[inline(never)]
unsafe fn step_taken(frame: &NativeFrame, elr: u64, spsr: u64) -> ! {
    let (prev_rf_pc, stepping, test, left) = {
        let c = cache::control();
        let prev = c.rf_entry_pc;
        c.rf_entry_pc = 0;
        (prev, c.stepping, c.stop_test, c.step_left)
    };
    if prev_rf_pc != 0 {
        if let Some(b) = cache::block_at(elr) {
            let full = cache::block_full_entry(b);
            let entry = cache::block_entry(b);
            let in_pic_prologue = b.flags & cache::PIC != 0
                && prev_rf_pc >= full
                && prev_rf_pc < elr
                && elr <= entry;
            let in_first_guest_insn = stepping == area::STEPPING_STOP
                && b.flags & cache::REGION == 0
                && elr > entry
                && (prev_rf_pc == entry
                    || (b.flags & cache::PIC != 0
                        && prev_rf_pc >= full
                        && prev_rf_pc <= entry))
                && cache::sites(b)
                    .iter()
                    .any(|s| s.guest_offset == 0 && u64::from(s.native_offset) >= cache::native_offset(b, elr));
            let in_region_entry = prev_rf_pc == entry
                && region_entry_stop_offset(b).is_some_and(|stop_off| {
                    let off = cache::native_offset(b, elr);
                    off >= u64::from(ENTRY_OFFSET) && off <= stop_off
                });
            if in_pic_prologue {
                cache::control().rf_entry_pc = elr;
            } else if in_first_guest_insn || in_region_entry {
                cache::control().rf_entry_pc = prev_rf_pc;
            }
        }
    }
    let spsr = spsr & !(SPSR_SS | SPSR_I);
    let s = unsafe { load() };
    let again = || -> ! { unsafe { step_from_frame(&s, &raw const (*shared()).captured, elr, spsr) } };
    match stepping {
        area::STEPPING_TEST if test == area::STOP_TEST_X87 => {
            // Ring only at the return whose original target is in a different (hot) copy.
            let at_return = cache::block_at(elr).is_some_and(|b| {
                cache::run_return(b)
                    .is_some_and(|(offset, _, hot)| hot.is_some() && elr == cache::block_code_va(b) + offset)
            });
            if !at_return {
                again()
            }
        }
        area::STEPPING_TEST if test == area::STOP_TEST_FLUSH => {
            let target = cache::block_at(elr)
                .filter(|b| {
                    b.flags & cache::PIC != 0
                        && cache::running_rip(b) != b.rip
                        && cache::sites(b)
                            .iter()
                            .any(|s| u64::from(s.native_offset) == cache::native_offset(b, elr))
                })
                .map(|b| [u64::from(cache::id_of(b)), cache::running_rip(b)]);
            match target {
                Some(t) => cache::control().flush_target = t,
                None => again(),
            }
        }
        area::STEPPING_TEST if left > 1 => {
            cache::control().step_left -= 1;
            again()
        }
        area::STEPPING_CHECK => {
            // A stop lost: the vCPU ran on out of the tail before its stop (a stop word missing, a return not moved).
            if !cache::in_tail(probe_returns_to(frame, elr)) {
                let mut s = s;
                s.native = [elr, probe_returns_to(frame, elr), 1];
                halt(&s, stop::BAD_STOP)
            }
            let c = cache::control();
            if c.probe_return_sample[2] != 0
                && c.probe_return_sample[4] == 0
                && elr >= c.probe_return_sample[2]
                && elr < c.probe_return_sample[3]
            {
                c.probe_return_sample[4] = elr;
            }
            match left {
                0 => again(),
                1 => {}
                _ => {
                    cache::control().step_left -= 1;
                    again()
                }
            }
        }
        _ => {}
    }
    let ring = match stepping {
        area::STEPPING_TEST => Ring::Test,
        area::STEPPING_CHECK => Ring::Second,
        _ => Ring::Step,
    };
    let c = cache::control();
    (c.stepping, c.step_left) = (0, 0);
    if ring != Ring::Step {
        c.tails[tail::TEST] += 1;
    }
    step_ss(false);
    unsafe { doorbell(s, frame, elr, spsr, ring) }
}
/// [`natemu_abi::execution::probe::returns_to`] of an interrupted `elr` with its frame's x0 and d0.
fn probe_returns_to(frame: &NativeFrame, elr: u64) -> u64 {
    let d0 = u64::from_le_bytes(frame.q[0][..8].try_into().unwrap_or([0; 8]));
    natemu_abi::execution::probe::returns_to(elr, frame.x[0], d0)
}
/// A wanted stop is served by a resident entry at a block boundary (the resident drained or will drain before the
/// next block runs; [`enter`], [`halt`]).
fn served(s: &mut State) {
    if s.stop_wanted != 0 {
        s.stop_wanted = 0;
        s.stops_resident += 1;
        taken(s);
    }
}
fn taken(s: &mut State) {
    s.stops += 1;
    let c = cache::control();
    c.step_stop_wanted = 0;
    c.rf_entry_pc = 0;
    unsafe { asm!("mrs {0}, cntvct_el0", out(reg) s.stop_ticks) };
}

/// A doorbell (the IRQ gate, `gates.S` `irq_gate`; the resident runs with interrupts masked, so only generated code at
/// EL0 is interrupted, at an instruction boundary with ELR = the next instruction): acknowledged and ended at once (one
/// INTID per IRQ; more pending ones are taken in turn), then served where it landed ([`doorbell`]).
#[inline(never)] // its frame stays out of `returned` (the nested-entry stack bound)
unsafe fn interrupted(frame: &NativeFrame) -> ! {
    let (intid, t0, elr, spsr): (u64, u64, u64, u64);
    unsafe {
        asm!("isb", "mrs {t0}, cntvct_el0", "mrs {i}, S3_0_C12_C12_0", "mrs {elr}, elr_el1", "mrs {spsr}, spsr_el1", // ICC_IAR1_EL1
             i = out(reg) intid, t0 = out(reg) t0, elr = out(reg) elr, spsr = out(reg) spsr);
    }
    let mut s = unsafe { load() };
    #[cfg(feature = "io-test-hooks")]
    let intid = if intid < 16 && cache::control().stop_test == area::STOP_TEST_SPURIOUS {
        // Test-only hook: exercise `resume_interrupted` on spurious INTID >= 1020 with a pending stop.
        unsafe { asm!("msr S3_0_C12_C12_1, {i}", "isb", i = in(reg) intid) }; // ICC_EOIR1_EL1
        1023
    } else {
        intid
    };
    // A spurious INTID (1020-1023) is neither ended nor counted: generated code resumes (a stop still wanted is kept).
    if intid >= 1020 {
        unsafe { resume_interrupted(&s, frame, elr, spsr) }
    }
    // EL0 sampler / Tier-0 promotion bell: record profile sample (if `profile` build) and update promotion selection.
    // Ordinary samples resume generated code intact (`resume_interrupted`); only when a sample crosses the promotion
    // threshold does it coalesce with an already-pending stop or enter `doorbell(..., Ring::Promote)` cleanly.
    if crate::bell::is(intid) {
        let promote = crate::bell::sample(frame, elr, t0);
        unsafe { asm!("msr S3_0_C12_C12_1, {i}", "isb", i = in(reg) intid) }; // ICC_EOIR1_EL1
        if promote && s.stop_wanted == 0 && from_el0(spsr) {
            unsafe { doorbell(s, frame, elr, spsr, Ring::Promote) }
        }
        unsafe { resume_interrupted(&s, frame, elr, spsr) }
    }
    if intid == lapic::TIMER_PPI {
        lapic::timer_irq();
    }
    let t1: u64;
    unsafe {
        asm!("msr S3_0_C12_C12_1, {i}", "isb", "mrs {t1}, cntvct_el0", i = in(reg) intid, t1 = out(reg) t1)
    }; // ICC_EOIR1_EL1
    let c = cache::control();
    c.irqs += 1;
    c.irq_sgis += u64::from(intid < 16);
    c.irq_ticks += t1 - t0;
    s.native = [intid, 0, elr];
    unsafe { doorbell(s, frame, elr, spsr, Ring::Irq) }
}
/// What rang a [`doorbell`]: an IRQ; a promotion threshold bell; a stop test's doorbell, or its second (in the tail); a step of a stop's fallback.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ring {
    Irq,
    Promote,
    Test,
    Second,
    Step,
}
/// A doorbell served at `elr` (`ring` says what rang it).
/// Interrupted in the dispatcher or L1 code (the next RIP in x0, guest state in the static registers: they write only x1,
/// x2) or at a block's first word (its entry state), the vCPU stops there at once; at an exit word of a block, there too.
/// Inside a block (dead ones too: a writer's kill does not wait for the blocks running its page's code) the stop is
/// wanted, and the vCPU resumes at the same word of the block's tail ([`cache::tail`]), whose exits trap ([`stopped`]),
/// or runs on into the resident, which serves the stop at its next block boundary; a block without a tail is stepped
/// ([`step_stop`]). In the tail already, or in the step block (whose exits all enter the resident), it only resumes.
/// Anything else halts.
#[inline(never)]
unsafe fn doorbell(mut s: State, frame: &NativeFrame, elr: u64, spsr: u64, ring: Ring) -> ! {
    cache::control().fast_sys.armed = 0;
    let test = matches!(ring, Ring::Test | Ring::Second);
    let bad = |mut s: State| -> ! {
        s.native[2] = elr;
        halt(&s, stop::BAD_STOP)
    };
    if !from_el0(spsr) {
        bad(s)
    }
    let at_once = |mut s: State, rip: u64| -> State {
        if ring == Ring::Irq && s.stop_wanted != 0 {
            s.merged += 1;
        }
        bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
        s.cpu.rip = rip;
        s.stop_wanted = 0;
        taken(&mut s);
        s
    };
    #[cfg(feature = "io-test-hooks")]
    let guard_test = ring == Ring::Irq && guard_stop::interrupt(&s, s.native[0], elr);
    if cache::is_dispatch_pc(elr) {
        if ring == Ring::Irq && s.stop_wanted != 0 && cache::control().step_stop_wanted != 0 {
            cache::control().dispatch_merged += 1;
        }
        let mut s = at_once(s, frame.x[0]);
        completed(&mut s); // a block exited into the dispatcher
        s.stops_dispatch += 1;
        if elr >= cache::exec_code_va() + natemu_abi::execution::cache::REGION_BYTES {
            cache::control().irq_dispatch_sample = [elr, s.cpu.rip, s.stops_dispatch];
        }
        unsafe { dispatch(&mut s) }
    }
    // In a page-crossing store's shared probe (`natemu_abi::execution::probe`): the block it returns to (the word after
    // the stub's split check: in x0 at the probe's first word, in d0 after it) runs on to an exit, as from inside a block.
    let pc = probe_returns_to(frame, elr);
    let Some(mut b) = cache::block_at(pc) else {
        bad(s)
    };
    let resume = |s: &State, elr: u64| -> ! {
        // Perf chunk 15: an inline STI later in this block sees the event and lets the resident run it (its shadow).
        post_pending(s, false);
        select_guest_space(s);
        unsafe {
            write_record(record(), s);
            crate::perf::enter(crate::perf::GUEST);
            resume_exception(&raw const (*shared()).captured, elr, spsr, alignment_check(&s.cpu))
        }
    };
    let want = |s: &mut State, step_block: bool| {
        if s.stop_wanted != 0 {
            s.merged += 1;
        } else {
            s.arms += 1;
            s.stop_wanted = 1;
            if ring == Ring::Irq && step_block {
                cache::control().step_stop_wanted = 1;
            }
        }
    };
    // A second doorbell in the tail (shared-code plan section 5): the PC is already in it; nothing is built. (The stop
    // test checks every word on to the stop.)
    if b.flags & cache::TAIL_FLAG != 0 {
        cache::control().tails[tail::IN_TAIL] += 1;
        want(&mut s, false);
        if test {
            let c = cache::control();
            (c.stepping, c.step_left) = (area::STEPPING_CHECK, 0);
            unsafe { step_from_frame(&s, &raw const (*shared()).captured, elr, spsr) }
        }
        resume(&s, elr)
    }
    // The stop test: every eighth round, the block is killed just before, as a peer's write to its first page kills it
    // here (its drain: every block of the page, [`cache::invalidate`]).
    let random_stop = ring == Ring::Test && matches!(cache::control().stop_test, area::STOP_TEST_TAIL | area::STOP_TEST_STEP);
    if random_stop && cache::control().stop_rounds % 8 == 0 && b.flags & (cache::DEAD | cache::STEP) == 0 {
        cache::invalidate_stop_test(b.source_gpa[0]);
        s.invalidations += 1;
        b = cache::block_at(pc).unwrap_or_else(|| bad(s));
    }
    s.irqs_step += u64::from(b.flags & cache::STEP != 0);
    // At a block's first word the vCPU stops at once, except in a block that starts with a REP string (X2): it may have
    // been entered by its own self-link between iterations, so the stop is taken at an exit, where the kind of boundary is
    // known.
    // Likewise at the first word of the block entered right after a shadow-setting instruction (`State::shadow_entry`):
    // the shadow was cleared at that entry, so the event is taken after at least one more instruction.
    // PIC study: a shared translation's full entry (its `and`, x0 = the address; its `str`, x0 = the page base) is its first
    // word too, and at its body entry the page base is in the slot: the stop is at the address entered.
    let entry_cls = classify_entry(frame, b, elr);
    if let Some(word) = entry_cls.and_then(|e| e.pic_word) {
        cache::control().pic_counts[natemu_abi::pic::count::ENTRY_STOPS + word] += 1;
    }
    // D6: an interrupt shadow blocks stops across every word of a shared PIC entry (`full_entry()..=entry_end`),
    // not only the exact `shadow_entry` word the block was entered at.
    let (entered, in_guard, at_entry, shadowed_entry, rf_entry) = match entry_cls {
        Some(e) => {
            let shadowed = s.shadow_entry != 0
                && s.shadow_entry >= e.entry_start
                && s.shadow_entry <= e.entry_end
                && elr >= s.shadow_entry
                && elr <= e.entry_end;
            let rf_pc = cache::control().rf_entry_pc;
            let rf = !e.in_guard
                && s.mid_string == 0
                && s.cpu.rflags & RFLAGS_RF != 0
                && rf_pc != 0
                && rf_pc >= e.entry_start
                && rf_pc <= e.entry_end
                && elr >= rf_pc
                && elr <= e.entry_end;
            (e.rip, e.in_guard, !e.in_guard, shadowed, rf)
        }
        None => (b.rip, false, false, false, false),
    };
    let linked_entry = at_entry
        && s.mid_string == 0
        && s.cpu.rflags & RFLAGS_RF != 0
        && !rf_entry;
    if in_guard
        || (at_entry
            && (b.flags & cache::STEP != 0
                || (!b.starts_with_rep() && !shadowed_entry && !rf_entry)))
    {
        let mut s = at_once(s, entered);
        if in_guard || linked_entry {
            // A cross-page link, L1/self-link, or PIC entry after predecessor retirement: clear stale RF.
            completed(&mut s);
        }
        s.stops_entry += 1;
        #[cfg(feature = "io-test-hooks")]
        if guard_test {
            s.native = [s.native[0], pc, elr];
            halt(&s, stop::GUARD_TEST)
        }
        // The step block is entered again (see [`stopped`]).
        if b.flags & cache::STEP != 0 {
            take_invalidations(&mut s);
            unsafe {
                try_enter(&mut s, None);
                dispatch(&mut s)
            }
        }
        unsafe { dispatch(&mut s) }
    }
    unsafe { try_step_region_entry_shadow(&s, frame, b, pc, elr, ring == Ring::Irq) };
    let offset = cache::native_offset(b, pc);
    // (A fallback step's stop is wanted already: its first doorbell's.)
    if ring != Ring::Step {
        want(&mut s, b.flags & cache::STEP != 0);
    }
    // The step block: its every exit enters the resident ([`cache::place_step`]), which serves the stop.
    if b.flags & cache::STEP != 0 {
        resume(&s, elr)
    }
    // The stop test: every eighth round (the fourth) the stop is left wanted outside a tail, as the PIC study's `svc` test
    // leaves it when the vCPU leaves its tail through another exit: the next resume mid-block builds the tail ([`resume`]),
    // else the next resident entry serves it.
    if random_stop && cache::control().stop_rounds % 8 == 4 {
        resume(&s, elr)
    }
    // At an exit word or a Variant C canonical `RegionStop` (not from a probe): stop at once.
    if pc == elr {
        if exit_boundary(b, offset, frame).is_some() {
            cache::control().tails[tail::AT_EXIT] += 1;
            unsafe { stop_at_exit(s, frame, b, offset) }
        }
        if let Some(rip) = region_stop_boundary(b, offset) {
            cache::control().tails[tail::AT_EXIT] += 1;
            unsafe { stop_at_region(s, frame, b, offset, rip) }
        }
    }
    let Some(t) = cache::tail(b, true) else {
        unsafe { step_stop(&s, &raw const (*shared()).captured, elr, spsr) }
    };
    let elr = unsafe { into_tail(&raw mut (*shared()).captured, elr, pc, b, t) };
    // The stop test: every word on to the stop is checked to be the tail's; on odd rounds a second doorbell a few steps
    // later, in the tail.
    if test {
        let c = cache::control();
        let second = if c.stop_rounds % 2 == 1 { 1 + c.stop_rounds / 2 % 3 } else { 0 };
        (c.stepping, c.step_left) = (area::STEPPING_CHECK, second);
        unsafe { step_from_frame(&s, &raw const (*shared()).captured, elr, spsr) }
    }
    resume(&s, elr)
}
/// x86 alignment checking is on (SDM Vol.3 7.15 #AC: CR0.AM, RFLAGS.AC and CPL 3), as a flag for the gates: generated
/// code then runs with SCTLR_EL1.A, so a misaligned data access at any site takes an alignment fault before any
/// translation ([`access_aborted`] makes it #AC(0)); the resident's own explicit accesses at CPL 3 check it in
/// `segments::linear`.
fn alignment_check(c: &Cpu) -> u64 {
    u64::from(c.alignment_check())
}

/// The RIP a stop at native offset `offset` of `b` takes, if that word is one of its exits' (each link point's first word
/// and its `svc` word, the computed exit's `b`), with the exit's state in `frame`: the link point's target at its first
/// word; x0 at its `svc` word (the move ran) and at the computed exit.
fn exit_boundary(b: &Block, offset: u64, frame: &NativeFrame) -> Option<(u64, bool)> {
    for (i, p) in b.links.iter().enumerate().filter(|(_, p)| p.offset != 0) {
        let rep = b.rep_exits >> i & 1 != 0;
        if offset == u64::from(p.offset) {
            return Some((natemu_abi::pic::moved(p.target, b.rip, cache::running_rip(b), cache::bits32(b.context)), rep));
        }
        if offset == cache::svc_slot(b, p) {
            return Some((frame.x[0], rep));
        }
    }
    (b.dispatch_exit != 0 && offset == u64::from(b.dispatch_exit)).then_some((frame.x[0], false))
}
/// Stage 2 Variant C: if `b` is a `REGION` block (or its `TAIL_FLAG` copy) and `offset` matches one of its
/// sorted [`object::RegionStop`] entries, returns the canonical guest RIP `(b.rip & !0xfff) + stop.guest_offset`.
fn region_stop_boundary(b: &Block, offset: u64) -> Option<u64> {
    if b.flags & cache::REGION == 0 {
        return None;
    }
    let off = u32::try_from(offset).ok()?;
    let stops = cache::region_stops(b);
    let idx = stops.binary_search_by_key(&off, |s| s.native_offset).ok()?;
    Some(guest_rip_at(b, stops[idx].guest_offset))
}
/// A precise stop at a tail's exit or a Variant C `RegionStop`: a [`STOP_WORD`] trap in the tail ([`cache::tail`])
/// from EL0. Banks canonical state (`cf_inverted = true`), drains and re-dispatches. Anything else halts.
#[inline(never)] // its frame stays out of `returned` (the nested-entry stack bound)
unsafe fn stopped(frame: &NativeFrame, elr: u64, spsr: u64) -> ! {
    let mut s = unsafe { load() };
    let Some(b) = cache::block_at(elr).filter(|b| b.flags & cache::TAIL_FLAG != 0 && from_el0(spsr)) else {
        s.native = [0, 0, elr];
        halt(&s, stop::BAD_STOP)
    };
    let offset = cache::native_offset(b, elr);
    if exit_boundary(b, offset, frame).is_some() {
        cache::control().tails[tail::STOPS] += 1;
        // (PIC study: a stop at the `svc` word of a link point linked there, checked.)
        let origin = cache::tail_origin(b);
        if b.links.iter().any(|p| p.offset != 0 && cache::svc_slot(b, p) == offset && cache::linked_svc(origin, p)) {
            cache::control().pic_counts[natemu_abi::pic::count::SVC_STOPS] += 1;
        }
        unsafe { stop_at_exit(s, frame, b, offset) }
    }
    if let Some(rip) = region_stop_boundary(b, offset) {
        cache::control().tails[tail::STOPS] += 1;
        unsafe { stop_at_region(s, frame, b, offset, rip) }
    }
    s.native = [0, 0, elr];
    halt(&s, stop::BAD_STOP)
}
/// Applies a deferred/pinned `AVXHIGHMAP` side-table entry into the guest-state page's `avx_high` area.
fn apply_avx_high_map(f: &NativeFrame, map: &object::AvxHighMap) {
    for (i, &r) in map.reg.iter().enumerate() {
        if r == object::AVX_HIGH_ZERO {
            xsave::set_ymm_hi(2 * i, 0);
            xsave::set_ymm_hi(2 * i + 1, 0);
        } else if r < 32 {
            let b = f.q[r as usize];
            xsave::set_ymm_hi(2 * i, u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]));
            xsave::set_ymm_hi(2 * i + 1, u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]));
        }
    }
}
/// Stops at a Variant C `RegionStop` canonical boundary (directly from `doorbell` or via `STOP_WORD` in the tail).
unsafe fn stop_at_region(mut s: State, frame: &NativeFrame, b: &Block, offset: u64, rip: u64) -> ! {
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    if let Ok(off) = u32::try_from(offset) {
        let sites = cache::sites(b);
        if let Some(map) = sites
            .binary_search_by_key(&(off | 2), |m| m.native_offset)
            .ok()
            .and_then(|i| object::avx_high_map(&sites[i]))
        {
            apply_avx_high_map(frame, &map);
        }
    }
    s.cpu.rip = rip;
    completed(&mut s);
    s.stop_wanted = 0;
    s.stops_exit += 1;
    taken(&mut s);
    unsafe { dispatch(&mut s) }
}
/// The stop at exit word `offset` of `b` ([`exit_boundary`]): banks the exit's state, the REP string's boundary at its
/// self-exit (X2: between two of its iterations), and re-dispatches.
unsafe fn stop_at_exit(mut s: State, frame: &NativeFrame, b: &Block, offset: u64) -> ! {
    let Some((rip, rep)) = exit_boundary(b, offset, frame) else { halt(&s, stop::BAD_STOP) };
    // U3: a stop at an exit is a sample of the transfers between blocks, by the exit's form.
    cache::sample_transfer(b, offset);
    bank(&mut s.cpu, frame, frame.nzcv, true, s.fp_trap_flags != 0);
    s.cpu.rip = rip;
    if rep {
        rep_exited(&mut s, b);
    }
    completed(&mut s);
    let test = cache::control().stop_test;
    if matches!(test, area::STOP_TEST_REP_MOVE | area::STOP_TEST_REP_SVC)
        && let Some(point) = link_point_of(b, cache::block_code_va(b) + offset)
        && b.rep_exit(point)
    {
        // Both test schedules land at the original unlinked SVC or its tail trap. Its x86 boundary
        // is the next instruction when RCX is zero, otherwise another iteration with RF preserved.
        let done = s.cpu.gpr[1] == 0;
        let expected = if done { cache::running_rip(b) + u64::from(b.guest_bytes) } else { frame.x[0] };
        if s.cpu.rip != expected || (s.mid_string != 0) == done || (s.cpu.rflags & RFLAGS_RF != 0) == done {
            halt(&s, stop::BAD_STOP)
        }
        let c = cache::control();
        c.tails[tail::REP_SCHEDULE] += 1;
        c.tails[tail::REP_LAST] += u64::from(done);
    }
    let b_code = cache::block_code_va(b);
    let c = cache::control();
    if b.flags & cache::TAIL_FLAG != 0
        && b_code == c.probe_return_sample[2]
        && b.rip == c.probe_return_sample[6]
        && c.probe_return_sample[4] != 0
        && c.probe_return_sample[5] == 0
    {
        c.probe_return_sample[5] = b_code + offset;
    }
    s.stop_wanted = 0;
    s.stops_exit += 1;
    taken(&mut s);
    unsafe { dispatch(&mut s) }
}

/// CR0 bits (SDM vol. 3 §2.5): those defined; the others in 31:0 are reserved and ignored on a load (they stay clear),
/// those in 63:32 raise #GP. Every defined bit is accepted (PG, PE are fixed in 64-bit code: clearing either raises
/// #GP; ET is hard-wired). WP is the walker's. MP, EM, TS, NE are recorded: they gate x87/MMX/SSE forms (#NM with TS
/// or EM, #UD for SSE with EM; NE selects native x87 error reporting); MP, EM, TS are in a block's context
/// ([`Cpu::code_context`]), so a block never runs under other gating than it was made under (K1). CD and NW are recorded: they change no memory type or ordering (Table 14-5: CD stops cache fills, not the types or orderings, M2). AM with
/// RFLAGS.AC at CPL 3 turns alignment checking on (X2, [`alignment_check`]); translations depend on it only through the
/// BT* cut, and it is part of [`Cpu::code_context`].
const CR0_DEFINED: u64 = cpu_profile::CR0_VALID;
const CR0_CD: u64 = 1 << 30;
const CR0_NW: u64 = 1 << 29;
/// CR4: a bit outside the presented CPU's valid set (`cpu_profile::CR4_VALID`: its CPUID feature is advertised, SDM
/// Vol.3 2.5; and MCE, which CPUID does not present, a recorded deviation: it enables nothing, natemu raising no machine
/// check) is reserved (#GP); every valid bit is accepted. PAE is fixed in long mode; PGE, SMEP are the walker's; PSE
/// has no effect with 4-level paging (SDM Vol.3 4.1); UMIP makes SGDT/SIDT/SLDT/SMSW/STR #GP at CPL > 0; TSD makes RDTSC/RDTSCP #GP at CPL > 0, PCE allows RDPMC there
/// (which then #GPs for want of counters), DE makes DR4/DR5 #UD. OSFXSR, OSXMMEXCPT, OSXSAVE (CPUID.1:ECX.OSXSAVE
/// follows it) gate SSE and XSAVE forms (I5); FSGSBASE gates RDFSBASE..WRGSBASE ([`syscalls`]).
/// K1: the CR4 bits a walk depends on (a change flushes the TLBs, global entries too; SDM Vol.3 4.10.4.1).
const CR4_PAGING: u64 = CR4_PGE | CR4_PAE | CR4_SMEP | CR4_SMAP | CR4_PCIDE | CR4_LA57;
const UD: [u64; 3] = [6, 0, 0];
const DB: [u64; 3] = [1, 0, 0];
const GP: [u64; 3] = [13, 0, 0];

/// Executes the system instruction at `s.cpu.rip` (`i`, the host's decode, checked by [`request`]) as a transaction
/// with x86 semantics in 64-bit mode: its checks raise their exception (#UD, then #GP) with the state unchanged;
/// otherwise its effect commits, RIP moves past it and RFLAGS stay. K1: a CR3 load, a change of a paging control bit
/// (CR0.PG/WP, CR4's [`CR4_PAGING`], EFER.NXE/LME/LMA) and an MTRR write are TLB flushes ([`tlb`]): this vCPU's shadows
/// (both privilege spaces, its data TLB) go, and its blocks (its instruction TLB entries) stop being current, but for
/// global ones at a CR3 load; a block is run again only after a fetch walk finds its source pages where its RIP is
/// fetched from ([`cache::lookup`]), so no translation is dropped. Other control bits change no walk; those a
/// translation depends on are in its context ([`Cpu::code_context`]). INVLPG drops the shadows (both spaces) of the 2
/// MiB-aligned range holding the address (a superset of its page in either page size) and makes not current the blocks
/// with bytes on its 4 KiB page and the blocks translated through a 2 MiB leaf covering it. Only this vCPU's state, cache and shadows change. Forms and operand values the resident does not
/// implement stop it (`unsupported_system`) before any effect. A test driver's [`system::SET_CPL`] changes the CPL
/// ([`set_cpl`]) at any CPL. CPUID, RDMSR/WRMSR, RDTSC and RDTSCP answer from the presented CPU ([`natemu_abi::cpu`]).
/// CPUID is serialising: like every system instruction it is a draining entry, since [`find`] drains this vCPU's
/// invalidations before the request and again before the next instruction is looked up.
/// An exception a check raises is delivered through the IDT ([`deliver`], X1a) from the state at the instruction (DR6.BD
/// set for a general-detect #DB); INT n and INT3 are delivered as software interrupts, INTO (64-bit mode) and UD0/1/2
/// raise #UD. IRET releases NMI blocking once past the LOCK #UD check, even when it then faults (SDM Vol.3 7.7.2).
fn system(s: &mut State, i: System) {
    let p = crate::perf::enter(crate::perf::SYSTEM);
    s.systems += 1;
    // A shadow covers this instruction and ends with it (X2: MOV SS and STI set theirs again in the transaction); the
    // boundary is not between REP iterations. A BT* form under alignment checking does not complete here (it is stepped).
    if i.kind != system::BT_ALIGNED {
        (s.cpu.mov_ss, s.sti_shadow) = (0, 0);
        if i.kind != system::CMPS {
            s.mid_string = 0;
        }
    }
    #[cfg(feature = "perf")]
    let t0 = perf_ticks();
    let cpl = s.cpu.cpl;
    if let Err(e) = transaction(s, i) {
        deliver(s, Event::Exception(e))
    }
    if i.kind != system::IRET {
        cache::control().fast_sys.armed = 0;
    }
    // M2 task 4: a return to CPL 3 (IRET, SYSRET, SYSEXIT) is what an integer kept by a restore of the x87 registers is for.
    if cpl != 3 && s.cpu.cpl == 3 {
        x87::bind_integer(s.cpu.rip, s.cpu.cr3 & !(1 << 63));
    }
    cache::control().system_counts[(i.kind & 127) as usize] += 1;
    #[cfg(feature = "perf")]
    {
        let c = cache::control();
        c.system_ticks[(i.kind & 127) as usize] += perf_ticks().wrapping_sub(t0);
        c.system_from[(p & 31) as usize] += 1;
    }
    crate::perf::leave(p);
}
/// CNTVCT without a barrier (accounting only).
#[cfg(feature = "perf")]
fn perf_ticks() -> u64 {
    let t: u64;
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack)) };
    t
}
/// [`system`]'s checks and effect: `Err` with the exception due at the instruction. Inlined: M2 Part 2's interpreter calls
/// it too (CPUID, RDMSR, WRMSR, WBINVD), and out of line it would put a call on the fast system-call path
/// (`sys_commit` → [`system`]).
#[inline(always)]
fn transaction(s: &mut State, i: System) -> Result<(), [u64; 3]> {
    if i.kind == system::SET_CPL {
        // The test hook owns the rest of the transition: the flat CS and SS of the new CPL (RPL = CPL).
        let flat = flat_segments(u64::from(i.cr));
        (s.cpu.seg[SREG_CS], s.cpu.seg[SREG_SS]) = (flat[SREG_CS], flat[SREG_SS]);
        set_cpl(s, u64::from(i.cr));
        return Ok(commit(s, i, false));
    }
    let unsupported = |s: &State| -> ! { halt(s, stop::UNSUPPORTED_SYSTEM) };
    let moves = matches!(i.kind, system::MOV_TO_CR | system::MOV_FROM_CR);
    let debug = matches!(i.kind, system::MOV_TO_DR | system::MOV_FROM_DR);
    // MOV to/from Sreg: ModRM.reg 6, 7 name no segment register; CS cannot be loaded.
    let sreg = matches!(i.kind, system::MOV_TO_SREG | system::MOV_FROM_SREG)
        && (i.cr as usize > SREG_GS || (i.kind == system::MOV_TO_SREG && i.cr as usize == SREG_CS));
    // (LOCK BTS/BTR/BTC are valid: BT_ALIGNED checks LOCK itself.)
    if (i.lock != 0 && !(i.kind == system::BT_ALIGNED && i.cr != 0))
        || (moves && !matches!(i.cr, 0 | 2 | 3 | 4 | 8))
        || (debug && i.cr > 7)
        || sreg
    {
        return Err(UD);
    }
    // IRET (past its #UD checks) releases NMI blocking before anything else, even when it then faults.
    if i.kind == system::IRET {
        s.nmi_blocked = 0;
    }
    match i.kind {
        system::INT | system::INT3 => {
            let vector = if i.kind == system::INT3 {
                3
            } else {
                u64::from(i.cr)
            };
            deliver(
                s,
                Event::Software {
                    vector,
                    length: u64::from(i.length),
                },
            );
            return Ok(());
        }
        // S4: INT1 delivers #DB as a trap (RIP past it, the current RF; model A12), DR6 unchanged.
        system::INT1 => {
            // ICEBP consumes a deferred MOV SS data trap: unlike INT n/INT3 it does not owe another #DB
            // at the handler boundary (Linux x86 mov_ss_trap). Keeping it would overwrite the first
            // frame on an IST stack before the handler can run. INT1 itself leaves DR6 unchanged.
            s.debug &= !debug::TRAP;
            deliver(
                s,
                Event::Debug {
                    length: u64::from(i.length),
                    mid_string: false,
                },
            );
            return Ok(());
        }
        // REFUSED: a form natemu cannot run yet, delivered as #UD (the recorded deviation; the host logged it).
        // M2 task 3b: INTO (32- and 16-bit code; the host decodes `ce` as #UD in 64-bit mode): with OF set, #OF delivered as
        // INT 4 is (a trap, the gate's DPL checked); else it completes.
        system::INTO if s.cpu.code_mode() != Some(CodeMode::Bits64) => {
            if s.cpu.rflags >> 11 & 1 == 0 {
                return Ok(commit(s, i, false));
            }
            deliver(
                s,
                Event::Software {
                    vector: 4,
                    length: u64::from(i.length),
                },
            );
            return Ok(());
        }
        system::UD if s.cpu.cpl == 0 && host_cpu().hyperv_enabled() && hv::try_hypercall(s) => {
            return Ok(commit(s, System { length: 2, ..i }, false));
        }
        system::INTO | system::UD | system::REFUSED => return Err(UD),
        system::ARPL..=system::AAM => {
            compat::execute(s, i)?;
            return Ok(commit(s, i, false));
        }
        // X1c: a Reserved-NOP cell: completes, nothing accessed (LOCK was #UD above).
        system::RESERVED_NOP => return Ok(commit(s, i, false)),
        // Perf chunk 12: no-operation instructions before a system instruction, completed at once (`find` goes on at it).
        system::NOP_RUN => return Ok(commit(s, i, false)),
        system::TOO_LONG => return Err(GP),
        // A REP string instruction (`cr` 1) with a zero count makes no access: it completes.
        system::NULL_SEGMENT if i.cr == 1 && s.cpu.gpr[1] as u32 == 0 => return Ok(commit(s, i, false)),
        system::NULL_SEGMENT => return Err(GP),
        // X1c: a direct branch to a non-canonical target (host `system::branch`): #GP(0) when taken, with nothing changed
        // (a fault, SDM Vol.3 7.5: LOOP's count is not decremented; CALL checks before its push); not taken, it completes
        // (LOOPcc decrements its count; with 0x67 ECX, written zero-extended as every 32-bit register result).
        system::BRANCH => {
            let flag = |b: u32| s.cpu.rflags >> b & 1 != 0;
            let (cf, pf, zf, sf, of) = (flag(0), flag(2), flag(6), flag(7), flag(11));
            let mask = if i.size == 4 { 0xffff_ffff } else { u64::MAX };
            let count = s.cpu.gpr[1] & mask;
            let c = i.cr as usize;
            let taken = match c {
                0..=15 => {
                    [of, cf, zf, cf || zf, sf, pf, sf != of, zf || sf != of][c >> 1] != (c & 1 != 0)
                }
                16 | 17 => true,
                18 => count != 1 && !zf,
                19 => count != 1 && zf,
                20 => count != 1,
                _ => count == 0,
            };
            if paging::canonical(
                s.cpu
                    .rip
                    .wrapping_add(u64::from(i.length))
                    .wrapping_add(i.disp as u64),
            ) {
                halt(s, stop::BAD_REPLY)
            }
            if taken {
                return Err(GP);
            }
            if (18..=20).contains(&c) {
                s.cpu.gpr[1] = count.wrapping_sub(1) & mask;
            }
            return Ok(commit(s, i, false));
        }
        // X2: interrupt-flag control, HLT (it parks after its commit) and the test drivers' event hook.
        // X2: a BT* memory form under alignment checking: #AC(0) when misaligned, else it is stepped (`find`), RIP kept.
        system::BT_ALIGNED => {
            events::bit_test(s, i)?;
            s.plain_step = 1;
            return Ok(());
        }
        system::ROTATE | system::DOUBLE_SHIFT16 => {
            rotate::execute(s, i)?;
            return Ok(commit(s, i, false));
        }
        system::ENTER => {
            stack::enter(s, i)?;
            return Ok(commit(s, i, false));
        }
        system::CVTPS2PH => {
            half::store(s, i)?;
            return Ok(commit(s, i, false));
        }
        system::CLI | system::STI | system::POPF | system::HLT | system::EVENT_HOOK => {
            events::transaction(s, i)?;
            commit(s, i, false);
            // S4: a pending single-step trap wakes a HLT at once (delivery_model A10): no park.
            if i.kind == system::HLT && s.debug & debug::TRAP == 0 {
                events::park(s);
            }
            return Ok(());
        }
        system::LDMXCSR
        | system::STMXCSR
        | system::SSE_GATED
        | system::VLDMXCSR
        | system::VSTMXCSR => {
            sse::transaction(s, i)?;
            return Ok(commit(s, i, false));
        }
        // I8: a VEX AVX form under its gating: #UD without CR4.OSXSAVE or with XCR0[2:1] != 11b, else #NM with CR0.TS (SDM
        // Vol.2 2.8, Vol.1 14.3: the XCR0/OSXSAVE checks come before CR0.TS; CR0.EM and CR4.OSFXSR do not gate VEX forms).
        system::AVX_GATED => {
            if !s.cpu.avx_enabled() {
                return Err(UD);
            }
            if s.cpu.cr0 & CR0_TS != 0 {
                return Err([7, 0, 0]);
            }
            halt(s, stop::BAD_REPLY) // the host cut it as gated under these very controls
        }
        // The AVX2 gathers, element by element ([`gather`]; any CPL); each commits itself.
        system::GATHER => return gather::transaction(s, i),
        // The masked moves ([`maskmov`]; any CPL), all or nothing; each commits itself.
        system::MASKMOV => return maskmov::transaction(s, i),
        // I9: an MMX form under its gating: #UD with CR0.EM, else #NM with CR0.TS (SDM Vol.3 Table 12-1).
        system::MMX_GATED => {
            if s.cpu.cr0 & CR0_EM != 0 {
                return Err(UD);
            }
            if s.cpu.cr0 & CR0_TS != 0 {
                return Err([7, 0, 0]);
            }
            halt(s, stop::BAD_REPLY) // the host cut it as gated under these very controls
        }
        // I6: the resident's x87 forms and a gated x87 form or WAIT (#NM).
        system::X87_GATED..=system::FSTP80 | system::FBLD | system::FBSTP | system::X87_NOP => {
            x87::transaction(s, i)?;
            return Ok(commit(s, i, false));
        }
        // I5b: FXSAVE/FXRSTOR, XSAVE/XRSTOR, XGETBV/XSETBV, XSAVEC ([`xsave`]; XSETBV checks its CPL). No flush: FCW and MXCSR
        // are keyed in `Cpu::code_context`, and XCR0 gates no admitted form.
        system::FXSAVE..=system::XSAVEC => {
            xsave::transaction(s, i)?;
            return Ok(commit(s, i, false));
        }
        // L3: port I/O ([`ports`]): each checks its own privilege (IOPL, the TSS I/O bitmap) and commits itself (a REP
        // INS/OUTS stays at the instruction between elements).
        system::IN..=system::OUTS => return ports::transaction(s, i),
        system::MOVS | system::CMPS | system::LODS => return strings::transaction(s, i),
        // S3: each checks its own privilege ([`syscalls`]); SYSCALL/SYSRET commit to their target RIP. Perf chunk 12: each
        // makes every check before its first write, so an exception leaves the bank as it was, but LAR..VERW, which
        // `segments::inspect` may fail after a write: only they keep a copy of the bank to restore.
        system::SWAPGS..=system::CLFLUSH | system::RDSEED | system::SYSENTER | system::SYSEXIT => {
            let saved = matches!(i.kind, system::LAR..=system::VERW).then_some(s.cpu);
            return match syscalls::execute(s, i) {
                Ok(None) => Ok(commit(s, i, false)),
                Ok(Some(rip)) => {
                    s.cpu.rip = rip;
                    Ok(commit(s, System { length: 0, ..i }, false))
                }
                Err(e) => {
                    if let Some(c) = saved {
                        s.cpu = c;
                    }
                    Err(e)
                }
            };
        }
        // Perf chunk 12: before the bank's copy below (none needed: nothing is written before the check). CR4.TSD makes
        // them #GP at CPL > 0 (SDM Vol.2 RDTSC, RDTSCP).
        system::RDTSC | system::RDTSCP => {
            if s.cpu.cpl != 0 && s.cpu.cr4 & CR4_TSD != 0 {
                return Err(GP);
            }
            let t = tsc();
            (s.cpu.gpr[0], s.cpu.gpr[2]) = (t & 0xffff_ffff, t >> 32);
            if i.kind == system::RDTSCP {
                s.cpu.gpr[1] = msr_get(cpu::msr(cpu::MSR_TSC_AUX).unwrap()) & 0xffff_ffff;
            }
            return Ok(commit(s, i, false));
        }
        // RDPID reads IA32_TSC_AUX[31:0] zero-extended to 64 bits at any CPL, ignoring CR4.TSD (SDM Vol.2B RDPID).
        system::RDPID => {
            s.cpu.gpr[i.reg as usize] = msr_get(cpu::msr(cpu::MSR_TSC_AUX).unwrap()) & 0xffff_ffff;
            return Ok(commit(s, i, false));
        }
        _ => {}
    }
    // The bank before the instruction (the checks below compare against it; the segment forms restore it on a fault).
    let c = s.cpu;
    // CPUID runs at any CPL; RDTSC/RDTSCP at CPL > 0 unless CR4.TSD, RDPMC with CR4.PCE; SGDT/SIDT/SLDT/SMSW/STR, every
    // form, unless CR4.UMIP (SDM Vol.2 each, "#GP(0) If CR4.UMIP = 1 and CPL > 0": before any operand access); segment
    // register moves and far transfers at any CPL; the rest at CPL 0 only.
    let unprivileged = match i.kind {
        system::CPUID => true,
        system::SGDT | system::SIDT | system::SLDT | system::SMSW | system::STR => {
            c.cr4 & CR4_UMIP == 0
        }
        system::MOV_TO_SREG
        | system::MOV_FROM_SREG
        | system::JMP_FAR
        | system::CALL_FAR
        | system::RET_FAR
        | system::IRET => true,
        system::PUSH_SREG | system::POP_SREG | system::LOAD_FAR => true,
        system::RDPMC => c.cr4 & CR4_PCE != 0,
        _ => false,
    };
    if c.cpl != 0 && !unprivileged {
        return Err(GP);
    }
    let gpr = |r: u32| c.gpr[r as usize];
    let slot = |index: u32| cpu::msr(index).unwrap();
    // Whether the vCPU's translations must go.
    let changed = match i.kind {
        system::MOV_FROM_CR => {
            s.cpu.gpr[i.reg as usize] = match i.cr {
                0 => c.cr0,
                2 => c.cr2,
                3 => c.cr3,
                4 => c.cr4,
                // X3: CR8 is TPR[7:4] (SDM Vol.3 11.8.6.1); the bank's `cr8` holds the whole TPR.
                _ => c.cr8 >> 4,
            };
            false
        }
        system::MOV_TO_CR => {
            let v = gpr(i.reg);
            match i.cr {
                0 => {
                    let new = v & CR0_DEFINED | CR0_ET;
                    if v >> 32 != 0
                        || new & CR0_PG == 0
                        || new & CR0_PE == 0
                        || new & (CR0_NW | CR0_CD) == CR0_NW
                    {
                        return Err(GP);
                    }
                    s.cpu.cr0 = new;
                }
                3 => {
                    // Bits 63:MAXPHYADDR are reserved, bit 63 too without PCIDE; with it bit 63 asks for no invalidation
                    // and is not stored ([`cr3_write`]). Bits 11:0 are kept: PWT/PCD and ignored bits, or the PCID.
                    let Some((v, noflush)) = cr3_write(c.cr4, v) else {
                        return Err(GP);
                    };
                    crate::study::cr3(s.cpu.cr3 & paging::PA_MASK, v & paging::PA_MASK, || {
                        // No user half: a kernel-only root (Linux's init_mm).
                        guest_ram().range(v & paging::PA_MASK, 2048).is_some_and(|p| {
                            (0..256).all(|i| unsafe { p.cast::<u64>().add(i).read() } == 0)
                        })
                    });
                    load_cr3(s, v, noflush);
                    return Ok(commit(s, i, false));
                }
                4 => {
                    // [`cr4_write_ok`]: the profile's bits, PAE and LA57 fixed in IA-32e mode, PCIDE set only with
                    // CR3[11:0] = 0 (SDM Vol.3A 5.10.1). A PCIDE change is in [`CR4_PAGING`]: everything is dropped.
                    // A CR4.PGE-only toggle under CR4.PCIDE == 0 flushes global entries and the current slot while
                    // preserving inactive non-PCID slots, which validate `CR4_PAGING` (including PGE) and recorded
                    // PTEs top-down via `root_cache` on return.
                    if !cr4_write_ok(c.cr3, c.cr4, c.efer, v) {
                        return Err(GP);
                    }
                    s.cpu.cr4 = v;
                    if (s.cpu.cr4 ^ c.cr4) & CR4_PAGING == CR4_PGE {
                        return Ok(commit_flush(s, i, SystemFlush::GlobalKeepSlots));
                    }
                }
                // CR2 takes any value (no canonical check, SDM Vol.2 MOV CR); CR8 bits 63:4 are reserved. Neither
                // touches a translation.
                2 => {
                    s.cpu.cr2 = v;
                    return Ok(commit(s, i, false));
                }
                _ => {
                    if v >> 4 != 0 {
                        return Err(GP);
                    }
                    s.cpu.cr8 = v << 4; // TPR[3:0] cleared (11.8.6.1)
                    return Ok(commit(s, i, false));
                }
            }
            // K1: a change of a bit the walks depend on flushes the TLBs; the gating and rounding bits are in the context.
            (s.cpu.cr0 ^ c.cr0) & (CR0_PG | CR0_WP) != 0 || (s.cpu.cr4 ^ c.cr4) & CR4_PAGING != 0
        }
        // X1c (SDM Vol.2 CLTS, SMSW, LMSW; CLTS and LMSW at CPL 0 only, above, SMSW at any CPL unless CR4.UMIP): CLTS clears CR0.TS; SMSW stores CR0[15:0] to m16, or CR0 into a register at its operand size (16 bits
        // merge, 32 and 64 zero-extend, "defined by the following examples" for 64-bit mode); LMSW loads CR0[3:0] from the
        // source's low 4 bits, except that it never clears PE. TS, EM and MP are in the code context (no flush).
        system::CLTS => {
            s.cpu.cr0 = c.cr0 & !CR0_TS;
            false
        }
        system::SMSW if i.memory == 1 => {
            let mut buf = (c.cr0 as u16).to_le_bytes();
            segments::linear(
                s,
                segments::address(&c, &i, 2, true)?,
                &mut buf,
                true,
                false,
                segments::operand_range(&i),
            )?;
            false
        }
        system::SMSW => {
            let r = &mut s.cpu.gpr[i.reg as usize];
            *r = match i.size {
                2 => *r & !0xffff | c.cr0 & 0xffff,
                4 => c.cr0 & 0xffff_ffff,
                _ => c.cr0,
            };
            false
        }
        system::LMSW => {
            let source = if i.memory == 1 {
                let mut buf = [0u8; 2];
                segments::linear(
                    s,
                    segments::address(&c, &i, 2, false)?,
                    &mut buf,
                    false,
                    false,
                    segments::operand_range(&i),
                )?;
                u64::from(u16::from_le_bytes(buf))
            } else {
                gpr(i.reg)
            };
            s.cpu.cr0 =
                c.cr0 & !(CR0_MP | CR0_EM | CR0_TS) | source & (CR0_PE | CR0_MP | CR0_EM | CR0_TS);
            false
        }
        // SDM Vol.2 MOV DR, Vol.3 17.2: (DR8..DR15 #UD and CPL > 0 #GP above) DR4/DR5 #UD with CR4.DE, else DR6/DR7;
        // general detect (DR7.GD): #DB, a fault before the MOV, with DR6.BD set (B0..B3 kept: the SDM lets the CPU
        // clear them or not); delivering it clears DR7.GD (X1/S4). Then a write of 1 to bits 63:32 of DR6/DR7 is #GP.
        // DR0..DR3 take any value. S4: DR7 arms instruction breakpoints (R/W = 00); a write that arms an address not armed
        // before drops this vCPU's translations (blocks are cut before the armed ones, [`Cpu::code_breakpoints`]). Data
        // breakpoints (R/W 01, 11) arm watchpoints ([`watch::program`], after every write); I/O breakpoints (R/W 10) need
        // CR4.DE (without it the SDM leaves R/W 10 undefined: refused, `unsupported_system`).
        system::MOV_FROM_DR | system::MOV_TO_DR => {
            if i.cr & 6 == 4 && c.cr4 & CR4_DE != 0 {
                return Err(UD);
            }
            if c.dr[5] & DR7_GD != 0 {
                s.cpu.dr[4] |= DR6_BD;
                return Err(DB);
            }
            let n = if i.cr < 4 {
                i.cr as usize
            } else {
                4 + (i.cr & 1) as usize
            };
            if i.kind == system::MOV_FROM_DR {
                s.cpu.gpr[i.reg as usize] = c.dr[n];
            } else {
                let v = gpr(i.reg);
                s.cpu.dr[n] = match n {
                    0..=3 => v,
                    _ if v >> 32 != 0 => return Err(GP),
                    4 => v & DR6_WRITABLE | DR6_FIXED,
                    _ if (0..4).any(|n| dr7_enabled(v, n) && dr7_rw(v, n) == 2)
                        && c.cr4 & CR4_DE == 0 =>
                    {
                        unsupported(s)
                    }
                    _ => v & DR7_WRITABLE | DR7_FIXED,
                };
                if s.cpu
                    .code_breakpoints()
                    .any(|b| !c.code_breakpoints().any(|a| a == b))
                {
                    // Code breakpoints in DR0..3/DR7 are per-vCPU architectural state,
                    // requiring a store-epoch flush when shared-store is enabled.
                    // U2: this vCPU's share of the armed count goes up first (no direct link is made from here on),
                    // then the flush takes every link made before.
                    cache::set_armed(true);
                    cache::control().reset_cause = area::unified::RESET_BREAKPOINT as u64 + 1;
                    flush(s);
                }
                cache::set_armed(s.cpu.code_breakpoints().next().is_some());
                watch::program(s);
            }
            false
        }
        // The profile has no performance counters (CPUID.0AH = 0): every ECX names an invalid counter (SDM Vol.2 RDPMC).
        system::RDPMC => return Err(GP),
        system::INVLPG => {
            invlpg(s, segments::offset(&c, &i)); // INVLPG drops segment overrides (system::decode)
            false
        }
        // PCID stage 1 (docs/restructure/pcid-design.md section 5; SDM Vol.2A INVPCID, Vol.3A 5.10.4.1): in the order of
        // the SDM's pseudocode (pcid-plan 2.3; #UD, LOCK's included, and CPL > 0 above): the descriptor's read (#GP or
        // #SS for a non-canonical operand, #PF), then the type (the whole register: > 3 is #GP), then the descriptor:
        // bits 63:12 reserved for every type, a non-zero PCID with PCIDE = 0 for types 0 and 1, a non-canonical address
        // for type 0. PCID stage 2: type 0 for the current PCID does INVLPG's work on the address (its non-global and
        // the global entries), for another its slot goes whole; type 1 for the current PCID empties its slot (as a CR3
        // load without bit 63, [`tlb_load`]), for another its slot goes; type 3 both, every other slot going; type 2 the
        // global flush. Global entries stay at types 0, 1 and 3 but where INVLPG's work drops them too (allowed).
        system::INVPCID => {
            let mut d = [0u8; 16];
            segments::linear(
                s,
                segments::address(&c, &i, 16, false)?,
                &mut d,
                false,
                false,
                segments::operand_range(&i),
            )?;
            let kind = if i.size == 4 { gpr(i.reg) & 0xffff_ffff } else { gpr(i.reg) };
            let pcid = u64::from_le_bytes(d[..8].try_into().unwrap());
            let address = u64::from_le_bytes(d[8..].try_into().unwrap());
            if kind > 3
                || pcid >> 12 != 0
                || (kind <= 1 && pcid != 0 && c.cr4 & CR4_PCIDE == 0)
                || (kind == 0 && !paging::canonical(address))
            {
                return Err(GP);
            }
            cache::control().pcid[area::pcid::INVPCID + kind as usize] += 1;
            let now = current_pcid(c.cr3, c.cr4);
            match kind {
                0 if pcid == now => {
                    invlpg(s, address);
                    false
                }
                0 | 1 if pcid != now => {
                    slots_dropped(tables::drop_pcid(pcid), area::pcid_switch::DROP_INVPCID);
                    if kind == 0 {
                        cache::control().invalidate_system_page(address);
                        page_record::invalidated_global(address);
                    }
                    pcid_forget(s, Some(pcid));
                    false
                }
                1 | 3 => {
                    tlb_load(s, slot_key(c.cr3, c.cr4), false, &[]);
                    if kind == 3 {
                        slots_dropped(tables::drop_others(), area::pcid_switch::DROP_INVPCID);
                    }
                    pcid_forget(s, if kind == 1 { Some(pcid) } else { None });
                    false
                }
                _ => true, // [`tlb`]`(s, true)` at the commit, which forgets every PCID
            }
        }
        system::CPUID => {
            let d = cpu::Dynamic {
                vcpus: s.vcpus,
                vcpu: s.vcpu,
                cr4: c.cr4,
                apic_base: msr_get(slot(cpu::MSR_APIC_BASE)),
                misc_enable: msr_get(slot(cpu::MSR_MISC_ENABLE)),
                xcr0: c.xcr0,
            };
            let [eax, ebx, ecx, edx] = cpu::cpuid_with_host(gpr(0) as u32, gpr(1) as u32, &d, host_cpu());
            [0, 3, 1, 2]
                .into_iter()
                .zip([eax, ebx, ecx, edx])
                .for_each(|(r, v)| s.cpu.gpr[r] = u64::from(v));
            if gpr(0) as u32 == 1 {
                msr_set(slot(cpu::MSR_UCODE_REV), 0); // CPUID.1 reloads the latch with virtual revision 0 (CPU 17)
            }
            false
        }
        system::RDMSR | system::WRMSR => {
            // ECX selects; the profile's checks (cpu::read_ok/write_ok) decide #GP(0) before any effect.
            let index = gpr(1) as u32;
            // X3: the x2APIC registers are the local APIC's ([`lapic`]).
            if (0x800..=0x8ff).contains(&index) {
                if i.kind == system::RDMSR {
                    let v = lapic::rdmsr(s, index)?;
                    (s.cpu.gpr[0], s.cpu.gpr[2]) = (v & 0xffff_ffff, v >> 32);
                } else {
                    lapic::wrmsr(s, index, gpr(2) << 32 | gpr(0) & 0xffff_ffff)?;
                }
                return Ok(commit(s, i, false));
            }
            if (0x4000_0000..=0x4000_ffff).contains(&index) && host_cpu().hyperv_enabled() {
                if i.kind == system::RDMSR {
                    let v = hv::rdmsr(s, index)?;
                    (s.cpu.gpr[0], s.cpu.gpr[2]) = (v & 0xffff_ffff, v >> 32);
                } else {
                    hv::wrmsr(s, index, gpr(2) << 32 | gpr(0) & 0xffff_ffff)?;
                }
                return Ok(commit(s, i, false));
            }
            let Some(at) = cpu::msr(index) else {
                return Err(GP);
            };
            let m = cpu_profile::MSRS[at];
            if i.kind == system::RDMSR {
                if !cpu::read_ok(&m) {
                    return Err(GP);
                }
                let v = match index {
                    cpu::MSR_EFER => c.efer,
                    cpu::MSR_FS_BASE => c.seg[SREG_FS].base,
                    cpu::MSR_GS_BASE => c.seg[SREG_GS].base,
                    cpu::MSR_TSC => tsc(),
                    _ => msr_get(at),
                };
                (s.cpu.gpr[0], s.cpu.gpr[2]) = (v & 0xffff_ffff, v >> 32);
                false
            } else {
                let v = gpr(2) << 32 | gpr(0) & 0xffff_ffff;
                // IA32_FEATURE_CONTROL once its Lock is set: every write (`cpu::locked`).
                if !cpu::write_ok(&m, v, c.cr0, c.efer) || cpu::locked(&m, msr_get(at)) {
                    return Err(GP);
                }
                match index {
                    cpu::MSR_EFER => s.cpu.efer = v & !EFER_LMA | c.efer & EFER_LMA, // LMA writes are ignored
                    // The bank's bases, which every block entry writes into the guest-state page (I7): no flush.
                    cpu::MSR_FS_BASE => s.cpu.seg[SREG_FS].base = v,
                    cpu::MSR_GS_BASE => s.cpu.seg[SREG_GS].base = v,
                    // The vCPU's TSC offset and IA32_TSC_ADJUST move together (SDM Vol.3 17.17.3, `cpu::tsc_write`).
                    cpu::MSR_TSC | cpu::MSR_TSC_ADJUST => {
                        let (t, a) = (slot(cpu::MSR_TSC), slot(cpu::MSR_TSC_ADJUST));
                        let (offset, adjust) = cpu::tsc_write(index, v, tsc(), msr_get(t), msr_get(a));
                        msr_set(t, offset);
                        msr_set(a, adjust);
                    }
                    cpu::MSR_MISC_ENABLE => msr_set(at, cpu::misc_enable_after_write(v)),
                    // EN/EXTD and the base select the LAPIC's mode and page (X3: its transitions, [`lapic::set_base`]).
                    cpu::MSR_APIC_BASE => lapic::set_base(s, v)?,
                    // UCODE_REV keeps the high half (the low is 0 by the mask); KERNEL_GS_BASE is SWAPGS's ([`syscalls`]);
                    // PAT and the MTRRs are recorded: the walker's memory types read them ([`cpu::memory_type`], M2).
                    cpu::MSR_PAT => {
                        msr_set(at, v);
                        cache::control().invalidate_system_tlb();
                        root_cache::mark_unretainable(tables::current_slot());
                    }
                    _ => msr_set(at, v),
                }
                let mtrr = cpu::is_mtrr(index);
                if mtrr {
                    cache::control().mtrr_gen += 1;
                }
                // A change of EFER's paging bits flushes the TLBs (SCE gates only SYSCALL/SYSRET, checked as they run);
                // an MTRR write invalidates TLBs including global entries (CPU 9; the SDM allows it, Vol.3 5.10.4.1).
                // PAT needs only the private WB classification discarded above (Vol.3 14.12.4 leaves flushing to software).
                (s.cpu.efer ^ c.efer) & (EFER_NXE | EFER_LME | EFER_LMA) != 0 || mtrr
            }
        }
        // Descriptor tables, segment registers and far transfers ([`segments`]). The resident has no jump tables (an
        // unlisted `br` fails tests/static/check_resident_stack.py; the runtime target builds with `-C jump-tables=no`), and
        // the kinds are grouped in ranges besides.
        system::LGDT..=system::IRET | system::PUSH_SREG | system::POP_SREG | system::LOAD_FAR => {
            match segments::execute(s, i) {
                Ok(None) => false,
                // A far transfer: RIP is the target (nothing to add), and the mode check of [`commit`] applies.
                Ok(Some(rip)) => {
                    s.cpu.rip = rip;
                    return Ok(commit(s, System { length: 0, ..i }, false));
                }
                Err(e) => {
                    s.cpu = c;
                    return Err(e);
                }
            }
        }
        _ => halt(s, stop::BAD_REPLY),
    };
    Ok(commit(s, i, changed))
}
#[derive(Clone, Copy)]
enum SystemFlush {
    None,
    Global,
    GlobalKeepSlots,
}
/// Ends a system transaction: RIP past the instruction (it completed: RF ends, except the RF an IRET just loaded); with
/// `flush_all`, a global TLB flush ([`tlb`]: shadows go, translations stay). M2 Part 2: a state the boot-time interpreter
/// runs ([`ends_in_mode`]) completes the same way, and the next boundary enters it: none of this needs walk controls (the
/// flush drops shadows, which the interpreter never uses; the interpreter applies its own IP width to RIP).
fn commit(s: &mut State, i: System, flush_all: bool) {
    commit_flush(s, i, if flush_all { SystemFlush::Global } else { SystemFlush::None });
}
fn commit_flush(s: &mut State, i: System, flush: SystemFlush) {
    ends_in_mode(s);
    if i.kind != system::IRET {
        completed(s);
    } else {
        stepped(s); // an IRET with TF at its start traps after it, whatever TF it loads
    }
    match flush {
        SystemFlush::None => {}
        SystemFlush::Global => tlb(s, true),
        SystemFlush::GlobalKeepSlots => tlb_global_keep_slots(s),
    }
    s.cpu.rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(i.length)));
}

/// MSR slot `at` of the vCPU's MSR record (`MSRS_VA`, its own; the host wrote the reset values), read and written.
fn msr_get(at: usize) -> u64 {
    assert!(at < cpu_profile::MSRS.len());
    // SAFETY: the record is mapped EL1 read/write in this vCPU's window and only this vCPU's resident uses it.
    unsafe { (MSRS_VA as *const u64).add(at).read_volatile() }
}
/// The vCPU's MSR record (see [`msr_get`]).
fn msrs() -> &'static cpu::Msrs {
    // SAFETY: as in msr_get; only this vCPU's resident writes it, never while a reference is held.
    unsafe { &*(MSRS_VA as *const cpu::Msrs) }
}
fn msr_set(at: usize, value: u64) {
    assert!(at < cpu_profile::MSRS.len());
    // SAFETY: as in msr_get.
    unsafe { (MSRS_VA as *mut u64).add(at).write_volatile(value) }
}
/// The vCPU's TSC (L5, `natemu_abi::clock`): the profile's rate (`cpu_profile::TSC_HZ`, 1 GHz = the 24 MHz crystal x
/// 125 / 3, CPUID.15H) from V = CNTVCT_EL0 at CNTFRQ_EL0, exactly, plus the vCPU's offset (the TSC MSR's slot: the host
/// sets it from one CNTVCT sample shared by all vCPUs, so every TSC starts near 0 at VM creation and the vCPUs agree; a
/// WRMSR of the TSC moves it). Perf chunk 15: a CPL-0 translation's inline RDTSC computes the same value at a 24 MHz count
/// (fexc patch 0032; the offset from [`frame::TSC_OFFSET`], which [`enter`] writes).
pub(super) fn tsc() -> u64 {
    let (count, hz): (u64, u64);
    unsafe {
        asm!("isb", "mrs {c}, cntvct_el0", "mrs {f}, cntfrq_el0", c = out(reg) count, f = out(reg) hz)
    };
    natemu_abi::clock::tsc(count, hz.max(1)).wrapping_add(msr_get(cpu::msr(cpu::MSR_TSC).unwrap()))
}

/// Changes the vCPU's CPL (0..=3), at a block boundary with the state banked: the one place a CPL changes (exception
/// delivery, SYSCALL/SYSRET, IRET and RET far call it, and the test drivers' [`system::SET_CPL`]). Nothing is flushed
/// or reset: blocks are keyed by CPL ([`Cpu::code_context`]: a fetch's U/S and SMEP checks were made at the CPL it was
/// translated at), and shadows live in one space per privilege class, the CPL's loaded at every entry into generated
/// code ([`tables::select`]), so a supervisor shadow never serves a CPL3 access. Implicit supervisor accesses
/// (descriptor tables, the delivery frame) are the resident's, through the walker, never shadows. A CPL the bank cannot
/// run at ([`Cpu::paging`]: 1, 2 or above 3) stops `unsupported_mode` here, a CS it cannot run ([`Cpu::code_mode`]:
/// e.g. a compatibility-mode one) `unsupported_code_mode` ([`controls`]), with the new CPL in the stop record and RIP
/// still at the instruction; M2 Part 2: unless the boot-time interpreter runs the state ([`ends_in_mode`]: recorded,
/// and entered when the transaction has completed).
pub fn set_cpl(s: &mut State, cpl: u64) {
    s.cpu.cpl = cpl;
    ends_in_mode(s);
}

/// Expose constant register numbers at the four hot frame transfers. The size-optimized
/// resident otherwise indexes SRA and branches on the code mode for every register.
#[inline(always)]
fn each_register(mut transfer: impl FnMut(usize)) {
    transfer(0);
    transfer(1);
    transfer(2);
    transfer(3);
    transfer(4);
    transfer(5);
    transfer(6);
    transfer(7);
    transfer(8);
    transfer(9);
    transfer(10);
    transfer(11);
    transfer(12);
    transfer(13);
    transfer(14);
    transfer(15);
}

/// Guest GPRs and arithmetic flags from the native state: the static-register map,
/// PF/AF registers and `nzcv` (PSTATE layout) with the given CF inversion.
/// DF and IF from the guest-state page (`cld`/`std` write DF; perf chunk 15: a CPL-0 block's inline CLI and STI write IF, any
/// value but 0 being set; the other flag bytes are the bank's own, never written by code). Every exit and fault banks
/// through here, and every entry ([`enter`]) writes both bytes from the bank, so the page holds the instruction stream's IF.
/// IF only at CPL 0 (the CPL of the code that ran: no CPL changes inside a block): only CPL-0 blocks may write it, and a
/// CPL-3 store into the page (the recorded deviation at the per-VM alias) must not change IF, which CPL 3 may not.
/// M2 task 3a, after 32-bit code (the bank's code segment: no mode changes inside a block): EAX..EDI and XMM0..XMM7
/// only, the general registers zero-extended (decided: the upper halves of RAX..RDI are zero after 32-bit code, which the
/// SDM leaves undefined); R8..R15 and XMM8..XMM15 keep the bank's values, since their native registers are scratch
/// registers of 32-bit code ([`SRA32`]).
fn bank(cpu: &mut Cpu, f: &NativeFrame, nzcv: u64, cf_inverted: bool, fp_trap_flags: bool) {
    let reg = |i: usize| f.x[SRA[i] as usize];
    let compat = cpu.code_mode() != Some(CodeMode::Bits64);
    each_register(|i| {
        if !compat || i < 8 {
            cpu.gpr[i] = if compat { reg(i) as u32 as u64 } else { reg(i) };
        }
    });
    // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA.
    let byte = |at: u32| unsafe { (FRAME_VA as *const u8).add(at as usize).read_volatile() };
    let df = if frame::df(byte(frame::DF)) {
        RFLAGS_DF
    } else {
        0
    };
    let interrupts = if cpu.cpl != 0 {
        cpu.rflags & RFLAGS_IF
    } else if byte(frame::IF) != 0 {
        RFLAGS_IF
    } else {
        0
    };
    cpu.rflags = guest_flags(cpu.rflags, nzcv, reg(16), reg(17), cf_inverted)
        & !(RFLAGS_DF | RFLAGS_IF)
        | df
        | interrupts;
    // Perf chunk 17: GS.base and IA32_KERNEL_GS_BASE, which a CPL-0 block's inline SWAPGS exchanges, likewise only after CPL-0
    // code ([`enter`] writes both; a CPL-3 store into the page changes neither).
    if cpu.cpl == 0 {
        let base = |at: u32| unsafe {
            (FRAME_VA as *const u64)
                .byte_add(at as usize)
                .read_volatile()
        };
        cpu.seg[SREG_GS].base = base(frame::GS_BASE);
        msr_set(
            const { cpu::msr(cpu::MSR_KERNEL_GS_BASE).unwrap() },
            base(frame::KERNEL_GS_BASE),
        );
        cpu.cr8 = u64::from(byte(frame::CR8));
    }
    // M2 task 4: FCW's rounding and precision controls, which a translated FLDCW writes in the page; the exception masks
    // are the bank's (a FLDCW changing them is the resident's, and a CPL-3 store into the page must not change the identity).
    // SAFETY: as `byte`.
    let fcw = unsafe { (FRAME_VA as *const u16).byte_add(frame::X87_FCW as usize).read_volatile() };
    let old_fcw = cpu.fcw;
    cpu.fcw = cpu.fcw & FCW_MASKS | u64::from(fcw) & !FCW_MASKS;
    if cpu.fcw != old_fcw {
        cache::control().fast_sys.armed = 0;
    }
    sse::bank(cpu, f, fp_trap_flags);
}
const RFLAGS_DF: u64 = 1 << 10;
const RFLAGS_IF: u64 = 1 << 9;
/// Perf chunk 15: writes the event-pending byte ([`frame::EVENT_PENDING`], which an inline STI reads) before generated code
/// runs: at every entry, resume and doorbell's return ([`enter`], [`resume`], [`interrupted`]). An event posted after it rings
/// this vCPU's doorbell, which writes it again (or, past the STI, arms a stop at the block's next exit as for any event).
/// `entry`: at [`enter`], whose bank is current: with IF set nothing is held, since every event a boundary with IF set may
/// take was taken by [`find`]'s look at this boundary (the step block, entered with an event a shadow holds, has no inline
/// STI: steps are compiled without `--cpl0`).
fn post_pending(s: &State, entry: bool) {
    let irr = s.cpu.cpl == 0 && events::irr_any(s);
    let held_if = if !entry && s.cpu.cpl == 0 {
        let live_cr8 = unsafe { (FRAME_VA as *const u8).add(frame::CR8 as usize).read_volatile() };
        events::held(s) || (irr && live_cr8 != s.cpu.cr8 as u8)
    } else {
        events::held(s)
    };
    let pending = u8::from(!(entry && s.cpu.rflags & RFLAGS_IF != 0) && held_if);
    // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; these bytes lie inside it.
    unsafe {
        (FRAME_VA as *mut u8)
            .add(frame::EVENT_PENDING as usize)
            .write_volatile(pending);
        (FRAME_VA as *mut u8)
            .add(frame::IRR_ANY as usize)
            .write_volatile(u8::from(irr));
        // M2 task 4: with a breakpoint armed, a store that crosses a page takes its stub's `brk` ([`frame::WATCH_ARMED`]).
        (FRAME_VA as *mut u8)
            .add(frame::WATCH_ARMED as usize)
            .write_volatile(u8::from(s.cpu.dr[5] & DR7_ENABLES != 0));
    };
}
/// An instruction completed: RF (an IRET's frame may set it) ends (SDM Vol.3 "RF": cleared after every instruction but
/// IRET). Applied where the resident sees an instruction complete: a block's exit (linker, dispatcher miss or a stop in the
/// dispatcher or L1, an exit) and a committed system instruction; a stop at a block's entry or a fault at its first
/// instruction keeps it.
/// S4: between two iterations of a REP string (`mid_string`) the instruction has not completed: RF stays (x86 clears it
/// only when the REP completes), while an iteration under TF owes its single-step trap ([`step_taken`]).
fn completed(s: &mut State) {
    if s.mid_string == 0 {
        s.cpu.rflags &= !RFLAGS_RF;
        cache::control().rf_entry_pc = 0;
    }
    stepped(s);
}
/// S4: the instruction run alone under TF (`State::debug_step`) completed (or did one REP iteration): a single-step trap
/// is pending at the next boundary.
#[inline(always)]
fn stepped(s: &mut State) {
    if s.debug & !debug::TRAP != 0 {
        // The data and I/O breakpoints it met (or this REP iteration met) trap after it, with a single step's BS.
        let bs = if s.debug & debug::STEP != 0 {
            DR6_BS
        } else {
            0
        };
        s.debug = s.debug & debug::TRAP | bs | s.debug >> debug::HITS & 0xf;
    }
}
const RFLAGS_RF: u64 = 1 << 16;
const RFLAGS_TF: u64 = 1 << 8;
/// The vCPU left `b` by its REP string's self-exit (X2), with RIP the REP's: between two iterations (`mid_string`), or,
/// after its last element (RCX = 0: I2's pass exits to its own RIP whatever the count left), past the instruction, the
/// boundary x86 has there (the REP ends `b`; a REP with RCX = 0 changes nothing).
fn rep_exited(s: &mut State, b: &Block) {
    if s.cpu.gpr[1] == 0 {
        s.cpu.rip = cache::running_rip(b).wrapping_add(u64::from(b.guest_bytes));
    } else {
        s.mid_string = 1;
    }
}
/// The link point whose `svc #LINK` is at native `svc` in `b`: the last one before the `svc` (each
/// is a move of its target into x0 followed by its `svc`, admission).
fn link_point_before(b: &Block, svc: u64) -> Option<&LinkPoint> {
    let at = cache::native_offset(b, svc);
    b.links
        .iter()
        .rev() // max_by_key takes the last equal item. Keep the first match in record order.
        .filter(|p| p.offset != 0 && u64::from(p.offset) < at)
        .max_by_key(|p| p.offset)
}
fn link_point_of(b: &Block, svc: u64) -> Option<u64> {
    link_point_before(b, svc).map(|p| u64::from(p.offset))
}

/// An x86 exception due at `site`'s guest instruction in `b` (`vector`,
/// CR2, error code): the bank holds the exact state at that instruction's
/// start, which the precision guarantee places at the site (or its stub):
/// GPRs and PF/AF in their static registers, NZCV in PSTATE or, for
/// `nzcv=saved` sites, in [`PRE_NZCV_REG`]. The exception is delivered through the IDT ([`deliver`], X1a) and the
/// handler dispatched.
fn guest_fault(
    mut s: State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    [vector, cr2, error]: [u64; 3],
) -> ! {
    // Gather plan (2.4): a guest fault at an inline gather's element load (the state is the state before the gather: none
    // of it is written before its last element's load) runs the gather alone, through the resident's transaction, which
    // completes the elements below the faulting one before the fault is delivered (SDM VPGATHERDD and the like). A step block
    // never holds such a site (admission's bulk rule; `aborted` halts at one).
    if (object::gather_element(site) || object::maskmov_element(site)) && b.flags & cache::STEP == 0 {
        step_from(s, f, b, site)
    }
    bank_at(&mut s, f, b, site);
    // The crash tripwire: a user-mode fault in generated code that looks like a crash, noted with its block.
    if s.cpu.cpl == 3 && (vector == 6 || vector == 13 || (vector == 14 && cr2 < 0x1_0000)) {
        cache::trip(b, s.cpu.rip, vector | error << 8, cr2, s.cpu.cr3);
    }
    deliver(&mut s, Event::Exception([vector, error, cr2]));
    unsafe { dispatch(&mut s) }
}
/// Converts a `Site` / `RegionStop` `guest_offset` in `b` to its exact guest RIP:
/// page-relative (`(b.rip & !0xfff) + guest_offset`) for `REGION` blocks, else `running_rip(b) + guest_offset`.
#[inline(always)]
fn guest_rip_at(b: &Block, guest_offset: u32) -> u64 {
    if b.flags & cache::REGION != 0 {
        (cache::running_rip(b) & !0xfff) + u64::from(guest_offset)
    } else {
        cache::running_rip(b).wrapping_add(u64::from(guest_offset))
    }
}

/// Owned recovery information for one native site. The frame belongs to this vCPU, but
/// the placed record and its x87 companion sites may be retired during a host exit.
struct BankSite {
    rip: u64,
    saved_nzcv: bool,
    cf_inverted: bool,
    deferred_flags: u16,
    x87: Option<object::X87Map>,
    avx_high: Option<object::AvxHighMap>,
    integer_reg: Option<u8>,
}

impl BankSite {
    fn at(b: &Block, site: &Site) -> Self {
        let sites = cache::sites(b);
        let x87 = sites.binary_search_by_key(&(site.insn_native_offset | 1), |m| m.native_offset)
            .ok().and_then(|i| object::x87_map(&sites[i]));
        let avx_high = sites.binary_search_by_key(&(site.insn_native_offset | 2), |m| m.native_offset)
            .ok().and_then(|i| object::avx_high_map(&sites[i]));
        // A FISTP m64 may still hold the integer from its block's FILD. Its split or
        // operand-check stub uses the paired store's register when the instruction reruns.
        let store = if site.kind == object::kind::SPLIT {
            sites.binary_search_by_key(&site.guest_offset2, |a| a.native_offset).ok().map(|i| &sites[i])
        } else if site.kind == object::kind::SEGMENT {
            sites.iter().find(|a| a.guest_offset == site.guest_offset && a.guest_offset2 == object::X87_INT64 && a.kind == object::kind::STORE)
        } else {
            Some(site)
        };
        Self {
            rip: guest_rip_at(b, site.guest_offset),
            saved_nzcv: site.nzcv == object::NZCV_SAVED,
            cf_inverted: site.cf_inverted != 0,
            deferred_flags: if b.flags & cache::TIER0 != 0 {
                u16::from(site.flags_written_before) | (u16::from(site.completed_effects) << 8)
            } else {
                0
            },
            x87,
            avx_high,
            integer_reg: store.filter(|a| a.guest_offset2 == object::X87_INT64 && a.kind == object::kind::STORE)
                .map(|a| a.data_reg[0]),
        }
    }

    fn bank(self, s: &mut State, f: &NativeFrame) {
        let nzcv = if self.saved_nzcv { f.x[PRE_NZCV_REG as usize] & 0xf000_0000 } else { f.nzcv };
        bank(&mut s.cpu, f, nzcv, self.cf_inverted, s.fp_trap_flags != 0);
        if self.deferred_flags != 0 {
            let d = natemu_abi::tier0::flags::DeferredFlags::decode(self.deferred_flags);
            s.cpu.rflags = d.apply(s.cpu.rflags, &s.cpu.gpr, f.x[SRA[16] as usize]);
        }
        s.cpu.rip = self.rip;
        if let Some(map) = self.x87 {
            x87::rebuild(&map, f);
        }
        if let Some(map) = self.avx_high {
            apply_avx_high_map(f, &map);
        }
        if let Some(reg) = self.integer_reg && s.cpu.code_mode() == Some(CodeMode::Compat32) {
            x87::keep_integer(self.rip, f.x[reg as usize & 31], s.cpu.cr3 & !(1 << 63));
        }
    }
}

/// Banks the exact state at the start of `site`'s guest instruction in `b` (see [`guest_fault`]).
fn bank_at(s: &mut State, f: &NativeFrame, b: &Block, site: &Site) {
    BankSite::at(b, site).bank(s, f);
}

/// Self-modifying code: the instruction at `site` of `b` writes `gpa`'s page (a store, a split store or its walk's
/// A/D update), which holds translations. If `b` was translated from that page it must not run past the instruction
/// (whose store may change bytes after it in `b`): the instruction is stepped ([`step_from`]) instead. Otherwise the
/// page's blocks are invalidated (none of them is running) and the write proceeds. The step block itself never
/// steps: it holds one instruction, already fetched, so its own writes simply invalidate (this ends the step: no loop).
fn code_written(s: &mut State, f: &NativeFrame, b: &Block, site: &Site, gpa: u64) {
    if b.flags & cache::STEP == 0
        && b.source_gpa
            .iter()
            .any(|&g| g != u64::MAX && g >> 12 == gpa >> 12)
    {
        step_from(*s, f, b, site)
    }
    cache::written(gpa);
    s.invalidations += 1;
}
/// Steps the instruction at `site` of `b` ([`step`]) from the exact state at its start (a split store in progress is
/// dropped: it wrote nothing yet).
fn step_from(mut s: State, f: &NativeFrame, b: &Block, site: &Site) -> ! {
    bank_at(&mut s, f, b, site);
    step(&mut s)
}
/// Fix 2: steps the guest instruction owning `site` when an FP trap occurred before that instruction's memory access.
pub(super) unsafe fn step_fp_site(f: *const NativeFrame, elr: u64, b: &'static Block, site: Site) -> ! {
    let captured = unsafe { &raw mut (*shared()).captured };
    unsafe { crate::record::copy_frame(captured, f) };
    let mut s = unsafe { load() };
    let pending = cache::drain();
    let barrier_e = if cache::is_away() {
        None
    } else {
        let vcpus = s.vcpus as usize;
        let seen = cache::control().barrier_epoch;
        cache::store_barrier(vcpus).pending(seen)
    };
    let b = if pending & cache::PAGES == 0 {
        b
    } else {
        cache::block_at(elr).unwrap_or_else(|| halt(&s, stop::BAD_LINK))
    };
    let origin = if b.flags & cache::TAIL_FLAG != 0 {
        cache::tail_origin(b)
    } else {
        b
    };
    let rf_pc = cache::control().rf_entry_pc;
    let rf_owns = s.mid_string != 0
        || (origin.flags & cache::REGION == 0
            && site.guest_offset == 0
            && (origin.flags & cache::STEP != 0
                || (rf_pc != 0
                    && (rf_pc == cache::block_entry(origin)
                        || (origin.flags & cache::PIC != 0
                            && rf_pc >= cache::block_full_entry(origin)
                            && rf_pc <= cache::block_entry(origin))
                        || (b.flags & cache::TAIL_FLAG != 0
                            && rf_pc >= cache::block_code_va(b)
                            && rf_pc < cache::block_code_va(b) + u64::from(b.code_size))))));
    if s.cpu.rflags & RFLAGS_RF != 0 && !rf_owns {
        s.cpu.rflags &= !RFLAGS_RF;
        cache::control().rf_entry_pc = 0;
    }
    let force_flush = pending & cache::FLUSH != 0 || cache::gen_wrapped() != 0;
    BankSite::at(origin, &site).bank(&mut s, unsafe { &*captured });
    finish_invalidations(&mut s, pending, barrier_e, force_flush);
    s.debug &= !(0xf << debug::HITS);
    step(&mut s)
}
/// Runs the instruction at `s.cpu.rip` (the bank holds the state at its start) alone, as an uncached one-instruction
/// block in the slot, which marks no source page. A write it makes to a page holding translations takes
/// [`code_written`]'s invalidation path and completes; its exit goes to the next instruction, which the next miss
/// compiles from the new bytes (SDM vol. 3, "Handling Self- and Cross-Modifying Code").
fn step(s: &mut State) -> ! {
    loop {
        s.steps += 1;
        let mut walks = WalkCache::new();
        // A system instruction whose decode is kept runs from it (K2), as a decoded reply below does.
        let reply = match kept_system(s, &mut walks) {
            Some(i) => Reply::System(i),
            None => {
                if unsafe { try_tier0_step(s, &mut walks) }.is_some() {
                    unsafe {
                        try_enter(s, None);
                        unreachable!()
                    }
                }
                unsafe { request_with_walks(s, REQUEST_STEP, &mut walks) }
            }
        };
        s.plain_step = 0;
        let h = match reply {
            Reply::Block(h) => h,
            // Its fetch faults (a peer changed the tables): delivered, and the handler's first instruction is stepped.
            // (Then the handler's first instruction is a boundary like any: `find`'s checks, breakpoints included.)
            Reply::Fault(fault) => {
                deliver(s, Event::Exception(fault));
                match unsafe { find(s) } {
                    Some((block, _)) => {
                        let id = (block.flags & cache::STEP == 0).then(|| cache::id_of(block));
                        unsafe { try_enter(s, id) };
                        continue;
                    }
                    None => continue,
                }
            }
            // A system instruction (a peer replaced the instruction, e.g. by an INT3 as Linux's text_poke_bp does): executed
            // as `find` executes it, then the next boundary is `find`'s (events a POPF, IRET or STI made eligible, invalidations),
            // unless a BT* form found aligned must run itself, compiled plain.
            Reply::System(instruction) => {
                system(s, instruction);
                if s.plain_step != 0 {
                    continue;
                }
                // (In this loop, not through `dispatch`, which would recurse into `step`: `None` steps the next instruction.)
                match unsafe { find(s) } {
                    Some((block, _)) => {
                        let id = (block.flags & cache::STEP == 0).then(|| cache::id_of(block));
                        unsafe { try_enter(s, id) };
                        continue;
                    }
                    None => continue,
                }
            }
        };
        let context = s.cpu.code_context();
        match cache::place_step(
            &h,
            STAGING_VA as *const u8,
            context,
            s.source_gpa,
            s.link_points,
            s.dispatch_exit,
            s.rep_exits,
        ) {
            Some(_) => unsafe {
                try_enter(s, None);
                unreachable!()
            },
            None => halt(s, stop::BAD_REPLY),
        }
    }
}
/// #GP(0), or #SS(0) for a stack-segment access: a non-canonical address.
fn noncanonical(site: &Site) -> [u64; 3] {
    [
        if site.segment == object::SEG_SS {
            12
        } else {
            13
        },
        0,
        0,
    ]
}

/// The address a site accesses, from the registers before the access.
fn site_address(site: &Site, f: &NativeFrame) -> u64 {
    let reg = |n: u8| if n == 31 { f.sp } else { f.x[n as usize] };
    let mut address = reg(site.base_reg).wrapping_add(site.imm as i64 as u64);
    if site.index_reg != object::NO_REG {
        let index = reg(site.index_reg);
        let index = match site.extend {
            object::EXT_UXTW => index as u32 as u64,
            object::EXT_SXTW => index as u32 as i32 as i64 as u64,
            _ => index,
        };
        address = address.wrapping_add(index << site.shift);
    }
    address
}
/// The linear pages `[address, address + width)` touches, in address order (the second is `None` if
/// it stays in one page). x86 checks the whole access is canonical before any walk.
fn pages(address: u64, width: u64) -> Option<[Option<u64>; 2]> {
    let last = address.wrapping_add(width - 1);
    (paging::canonical(address) && paging::canonical(last)).then(|| {
        [
            Some(address),
            ((last ^ address) >> 12 != 0).then_some(last & !4095),
        ]
    })
}

/// A data walk's code-page writes: an A/D write into a page holding translations is a write by the guest instruction
/// at `site` of `b` ([`code_written`], which may step it instead of returning).
struct DataWrites<'a> {
    s: &'a mut State,
    f: &'a NativeFrame,
    b: &'a Block,
    site: &'a Site,
}
impl CodePages for DataWrites<'_> {
    fn translated(&mut self, gpa: u64) -> bool {
        cache::translated(gpa)
    }
    fn code_write(&mut self, gpa: u64) {
        code_written(self.s, self.f, self.b, self.site, gpa)
    }
    fn rechecked(&mut self, gpa: u64) {
        cache::rechecked(gpa)
    }
}

/// What [`translate`] found at a page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Guest RAM; whether of type UC (or a write to WT/WP RAM), whose access runs its instruction alone.
    Ram(bool),
    /// A page of this mapped region, shadowed onto it.
    Mapped(mmio::Region),
    /// Anything else: a device's page, an unassigned page, ROM (not shadowed here: the device path).
    Other,
}
impl Class {
    /// The memory of an access whose pages are `classes`: RAM (`guest_ram`) with at most one mapped region, `None` when a
    /// page is neither or the pages lie in two regions.
    fn memory(classes: &[Class]) -> Option<GuestRam> {
        let mut region = None;
        for c in classes {
            match *c {
                Class::Ram(_) => {}
                Class::Mapped(r) if region.is_none_or(|q| q == r) => region = Some(r),
                _ => return None,
            }
        }
        Some(region.map_or_else(guest_ram, mmio::Region::memory))
    }
    fn uncached(self) -> bool {
        self == Class::Ram(true)
    }
}

/// Walks `va` with `access` for the guest instruction at `site` of `b` and shadows the page; a guest
/// fault stops with the precise state. Returns the guest-physical address of `va` and its [`Class`] (RAM: whether UC), or `None`
/// when the walk kept losing A/D races to peers (nothing installed: the caller resumes the instruction, which
/// faults and walks again, as x86 re-walks). A device page (not guest RAM) is walked but not shadowed: its address is
/// returned for the device path (L3: an unassigned one may then be shadowed onto the all-ones page, `mmio::ones`). Translated pages are shadowed read-only whatever the
/// walk grants; a write to one, or an A/D update in one, takes [`code_written`] first (which may step
/// the instruction instead of returning), and each A/D update is re-checked after it is made. M2 (owner decision,
/// November 2): a page of UC RAM is shadowed only for the step block, whose one instruction it serves until the next
/// boundary ([`uncached_end`]); for any other block it is walked (its faults and A/D updates, the code-write protocol for
/// a write) but not shadowed, and the caller runs the instruction alone ([`access_aborted`]) or completes it ([`split`]).
/// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): a page that is not RAM, not this vCPU's APIC
/// page and not ROM, but in an enabled region of the host's table, is shadowed onto the region ([`install_mapped`]) and
/// found [`Class::Mapped`]: native whatever its memory type, writable as RAM is, never code- or table-marked.
fn translate(
    s: &mut State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    va: u64,
    access: Access,
) -> Option<(u64, Class)> {
    let control = controls(s);
    let mut tables = GuestTables::observed(
        guest_ram(),
        WalkRecorder::new(CodeWrites(DataWrites {
            s: &mut *s,
            f,
            b,
            site,
        })),
    );
    let walk = paging::walk(
        &mut tables,
        control,
        va,
        access,
        cache::control().speculation_barriers != 0,
    );
    let (steps, steps_len) = (tables.observer.steps, tables.observer.len as usize);
    match walk {
        // M3: a page that is not guest RAM is a device page whatever its memory type (device ranges are uncached): never
        // shadowed; the caller completes the access through the device path ([`mmio::device`]). (M2 Part 2: the firmware
        // image too, whose reads [`mmio::ones`] then shadows and whose stores [`mmio::device`] drops.)
        Ok(t) if !mmio::ram(t.gpa) => {
            let class = match (!lapic::claims(t.gpa) && !mmio::rom(t.gpa))
                .then(|| install_mapped(s, va, &t, access))
                .flatten()
            {
                Some(region) => Class::Mapped(region),
                None => Class::Other,
            };
            if s.cpu.cpl == 3 || va >> 47 == 0 {
                root_cache::record_walk(s, &steps[..steps_len], va);
            }
            Some((t.gpa, class))
        }
        // M2: WB, WT, WP and WC RAM run natively under TSO (Apple silicon is coherent, and HVF's stage 2 maps RAM Normal
        // write-back): WT, WP and WB have x86's processor ordering (SDM Vol.3 Table 14-2), and WC's weak ordering allows
        // every TSO outcome. UC is strongly ordered (a UC- PAT entry gives UC unless the MTRRs say WC, Table 14-7): see above.
        Ok(t) => {
            let kind = cpu::memory_type(msrs(), t.gpa, t.pat);
            // Perf chunk 26: and a write to WT or WP RAM, which REP STOS must also make element by element (SDM Vol.1 7.3.9.3,
            // Vol.3 11.2.4.1: fast strings, which group iterations, only on WB and WC memory): its page is shadowed for reads
            // only, and each write runs its instruction alone, as for UC (an ordering at least as strong as WT's and WP's).
            let uncached = kind == cpu::memory_type::UC
                || (access == Access::Write
                    && matches!(kind, cpu::memory_type::WT | cpu::memory_type::WP));
            let shadow = !uncached || b.flags & cache::STEP != 0;
            let writable = access == Access::Write && t.writable && t.dirty;
            // Fault-around plan chunk 1 (3.7): a demand READ installs the shadow writable too when the leaf has D = 1 and the walk
            // grants the write, on WB or WC memory, and no vCPU holds translations from the frame, by the read-side protocol of
            // [`cpu::writable_on_read`] (not this path's: nothing is written here, so [`code_written`] is never called for a read).
            let on_read = access == Access::Read
                && cpu::writable_on_read(
                    cache::control().writable_on_read_off == 0,
                    t.writable,
                    t.dirty,
                    kind,
                    || cache::translated(t.gpa),
                    || cache::shadowed_writable(t.gpa),
                );
            if writable {
                if shadow {
                    cache::shadowed_writable(t.gpa);
                }
                if cache::translated(t.gpa) {
                    code_written(s, f, b, site, t.gpa);
                }
            }
            if !shadow {
                return Some((t.gpa, Class::Ram(true)));
            }
            cache::control().memory_types[kind as usize] += 1;
            let old = tables::descriptor(s.cpu.cpl, va);
            let global = t.global && s.cpu.cr4 & CR4_PGE != 0;
            crate::study::missed(s.cpu.cpl == 3, va, access == Access::Write, global, old);
            let writable = writable || on_read;
            if writable && old & 1 != 0 && old & READ_ONLY != 0 {
                s.upgrades += 1;
            }
            install(s, va, t.gpa, writable, t.global && s.cpu.cr4 & CR4_PGE != 0, t.leaf_bytes != 4096);
            if s.cpu.cpl == 3 || va >> 47 == 0 {
                root_cache::record_walk(s, &steps[..steps_len], va);
            }
            {
                let c = cache::control();
                c.pcid[area::pcid::INSTALLS + c.pcid[area::pcid::LAST] as usize] += 1; // PCID stage 1: by the last load's form
            }
            // Fault-around plan chunk 2: the window's neighbours the guest's leaf already justifies (not for a UC page,
            // shadowed only for its step block).
            if !uncached {
                fault_around::fill(s, b, va, &t);
            }
            // Recorded once per page (an upgrade to writable or a re-install after a reset installs it again).
            let c = cache::control();
            let recorded = c.uncached_count.min(c.uncached.len() as u64) as usize;
            if uncached && !c.uncached[..recorded].contains(&(va & !4095)) {
                if let Some(slot) = c.uncached.get_mut(c.uncached_count as usize) {
                    *slot = va & !4095;
                }
                c.uncached_count += 1;
            }
            Some((t.gpa, Class::Ram(uncached)))
        }
        Err(Fault::Page { address, error }) => guest_fault(*s, f, b, site, [14, address, error]),
        Err(Fault::Noncanonical) => guest_fault(*s, f, b, site, noncanonical(site)),
        Err(Fault::Contended) => None,
        Err(Fault::Unsupported) => halt(s, stop::UNSUPPORTED_MODE),
    }
}

/// In-place `NativeFrame`-only fast path for plain single-page 64-bit RAM demand shadow misses before `aborted_slow`'s
/// 800-byte `State` `load()`/`write_record()`, avoiding redundant shadow-table walks. Returns untouched on any fault,
/// crossing access, MMIO/UC/mapped page, pending invalidation, barrier, debug trap, or stop.
#[inline(never)]
unsafe fn abort_fast(frame_ptr: *mut NativeFrame, esr: u64, far: u64, elr: u64, spsr: u64) {
    if cfg!(feature = "io-test-hooks")
        || !from_el0(spsr)
        || esr >> 26 != 0x24
        || !matches!(esr & 63, 4..=7 | 12..=15)
        || natemu_abi::execution::probe::at(elr).is_some()
    {
        return;
    }
    let c = cache::control();
    if (c.stop_test | c.store_test) != 0 {
        return;
    }
    // SAFETY: `record()` is this vCPU's EL1-only state record.
    let s = unsafe { &mut *record() };
    if s.stop_wanted != 0
        || s.cpu.rflags & RFLAGS_RF != 0
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || s.debug & debug::TRAP != 0
        || s.cpu.code_mode() != Some(CodeMode::Bits64)
    {
        return;
    }
    let Some(control) = s.cpu.paging() else {
        return;
    };
    let Some(b) = cache::block_at(elr) else {
        return;
    };
    if b.flags & (cache::STEP | cache::TAIL_FLAG) != 0 {
        return;
    }
    let at = cache::native_offset(b, elr);
    let all = cache::sites(b);
    let Ok(idx) = all.binary_search_by_key(&at, |site| site.native_offset as u64) else {
        return;
    };
    let site = all[idx];
    let store = matches!(
        site.kind,
        object::kind::STORE | object::kind::PUSH | object::kind::STORE_PAIR
    );
    let swap = matches!(site.kind, object::kind::SWAP | object::kind::ATOMIC);
    if !store
        && !swap
        && !matches!(
            site.kind,
            object::kind::LOAD | object::kind::LOAD_PAIR | object::kind::POP
        )
    {
        return;
    }
    let f = unsafe { &*frame_ptr };
    let address = site_address(&site, f);
    let width = u64::from(site.width);
    let write_abort = (esr >> 6) & 1 != 0;
    let write = site.intent == object::INTENT_WRITE;
    if (write_abort != store && !swap)
        || (write_abort && !write)
        || far.wrapping_sub(address) >= width
    {
        return;
    }
    let last = address.wrapping_add(width - 1);
    if !paging::canonical(address) || (last ^ address) >> 12 != 0 {
        return;
    }
    if cache::pending() || cache::gen_wrapped() != 0 || cache::is_dead(b) {
        return;
    }
    if !cache::is_away()
        && cache::store_barrier(s.vcpus as usize)
            .pending(cache::control().barrier_epoch)
            .is_some()
    {
        return;
    }
    if s.last_retry[0] == elr
        && s.last_retry[1] == far
        && s.last_retry[3] == s.shadow_generation
        && s.last_retry[2] == tables::descriptor(s.cpu.cpl, far)
    {
        return;
    }
    let access = if write { Access::Write } else { Access::Read };
    let p = crate::perf::enter(crate::perf::SHADOW);
    let mut tables = GuestTables::observed(
        guest_ram(),
        WalkRecorder::new(CodeWrites(DataWrites {
            s: &mut *s,
            f,
            b,
            site: &site,
        })),
    );
    let walk = paging::walk(
        &mut tables,
        control,
        address,
        access,
        cache::control().speculation_barriers != 0,
    );
    let (steps, steps_len) = (tables.observer.steps, tables.observer.len as usize);
    let Ok(t) = walk else {
        crate::perf::leave(p);
        return;
    };
    if !mmio::ram(t.gpa) {
        crate::perf::leave(p);
        return;
    }
    let kind = cpu::memory_type(msrs(), t.gpa, t.pat);
    let uncached = kind == cpu::memory_type::UC
        || (access == Access::Write
            && matches!(kind, cpu::memory_type::WT | cpu::memory_type::WP));
    if uncached {
        crate::perf::leave(p);
        return;
    }
    let writable_write = access == Access::Write && t.writable && t.dirty;
    let on_read = access == Access::Read
        && cpu::writable_on_read(
            cache::control().writable_on_read_off == 0,
            t.writable,
            t.dirty,
            kind,
            || cache::translated(t.gpa),
            || cache::shadowed_writable(t.gpa),
        );
    if writable_write {
        cache::shadowed_writable(t.gpa);
        if cache::translated(t.gpa) {
            code_written(s, f, b, &site, t.gpa);
        }
    }
    cache::control().memory_types[kind as usize] += 1;
    let writable = writable_write || on_read;
    let global = t.global && s.cpu.cr4 & CR4_PGE != 0;
    let new_desc = install_with_old(s, address, t.gpa, writable, global, t.leaf_bytes != 4096, |s, old| {
        if writable && old & 1 != 0 && old & READ_ONLY != 0 {
            s.upgrades += 1;
        }
        crate::study::missed(s.cpu.cpl == 3, address, access == Access::Write, global, old);
    });
    {
        let c = cache::control();
        c.pcid[area::pcid::INSTALLS + c.pcid[area::pcid::LAST] as usize] += 1;
    }
    if s.cpu.cpl == 3 || address >> 47 == 0 {
        root_cache::record_walk(s, &steps[..steps_len], address);
    }
    fault_around::fill(s, b, address, &t);
    crate::perf::leave(p);
    s.last_retry = [elr, far, new_desc, s.shadow_generation];
    s.retries += 1;
    unsafe { resume(s, frame_ptr, elr, spsr) }
}

/// In-place `NativeFrame`-only fast path for inline `(V)LDMXCSR` (`brk #15`) when `code_context` and
/// `trap_flags_mode` do not change: updates `s.cpu.mxcsr`, frame mirrors, and `fpcr`/`fpsr` directly on `record()`
/// and `frame_ptr`, then resumes at the continuation word without `State` load/write_record or host trips.
#[inline(never)]
unsafe fn ldmxcsr_fast(frame_ptr: *mut NativeFrame, elr: u64, spsr: u64) {
    if cfg!(feature = "io-test-hooks")
        || !from_el0(spsr)
        || (cache::control().stop_test | cache::control().store_test) != 0
    {
        return;
    }
    // SAFETY: `record()` is this vCPU's EL1-only state record.
    let s = unsafe { &mut *record() };
    if s.stop_wanted != 0 || s.cpu.rflags & RFLAGS_RF != 0 || s.debug & debug::TRAP != 0 {
        return;
    }
    let Some(b) = cache::block_at(elr) else {
        return;
    };
    if b.flags & (cache::STEP | cache::TAIL_FLAG) != 0
        || cache::pending()
        || cache::gen_wrapped() != 0
        || cache::is_dead(b)
    {
        return;
    }
    if !cache::is_away()
        && cache::store_barrier(s.vcpus as usize)
            .pending(cache::control().barrier_epoch)
            .is_some()
    {
        return;
    }
    let at = cache::native_offset(b, elr);
    let all = cache::sites(b);
    let Ok(idx) = all.binary_search_by_key(&at, |site| site.native_offset as u64) else {
        return;
    };
    let site = all[idx];
    if site.kind != object::kind::LDMXCSR {
        return;
    }
    // SAFETY: `frame_ptr` is the gate's live EL1 frame; admission guarantees `site.base_reg < 31`.
    let val = u64::from(unsafe { (*frame_ptr).x[usize::from(site.base_reg)] } as u32);
    if val & !MXCSR_MASK != 0 {
        return;
    }
    // SAFETY: FRAME_VA is mapped EL1 RW; X87_RUN is a 1-byte field inside it.
    if unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } != 0 {
        return;
    }
    let old_mxcsr = s.cpu.mxcsr;
    let old_ctx = s.cpu.code_context();
    let old_trap = s.fp_trap_flags != 0;
    s.cpu.mxcsr = val;
    if s.cpu.code_context() != old_ctx || trap_flags_mode(&s.cpu) != old_trap {
        s.cpu.mxcsr = old_mxcsr;
        return;
    }
    unsafe {
        apply_mxcsr_in_frame(frame_ptr, s, val);
        resume(s, frame_ptr, cache::resume_va(b, site.imm as u64), spsr)
    }
}

/// A synchronous exception from generated code (EL0) other than an `svc` or a stop, classified by site first: a `brk`
/// at a check stub of the block holding ELR, or a data abort at one of its access sites whose recorded address range
/// holds FAR ([`access_aborted`]: a shadow miss to retry, or a guest fault; a trapped non-canonical address, the private
/// window included, is #GP or #SS). Only an exception at no site, or not of its site's kind, halts: an instruction the
/// hardware refused at EL0 (`trapped`), an abort in the resident's private window or the guest-state alias's slot
/// (`private_access`), else
/// `site_mismatch` at a site and `unknown_abort` elsewhere.
unsafe fn aborted(frame_ptr: *mut NativeFrame) -> ! {
    let (esr, far, elr, spsr): (u64, u64, u64, u64);
    unsafe {
        asm!("mrs {0}, esr_el1", "mrs {1}, far_el1", "mrs {2}, elr_el1", "mrs {3}, spsr_el1",
             out(reg) esr, out(reg) far, out(reg) elr, out(reg) spsr);
        if esr >> 26 == 0x3c && esr & 0xffff == 15 {
            ldmxcsr_fast(frame_ptr, elr, spsr);
        } else {
            abort_fast(frame_ptr, esr, far, elr, spsr);
        }
        aborted_slow(&*frame_ptr, esr, far, elr, spsr)
    }
}

#[inline(never)]
unsafe fn aborted_slow(f: &NativeFrame, esr: u64, far: u64, elr: u64, spsr: u64) -> ! {
    unsafe {
        let mut s = load();
        // A shared probe of a page-crossing store (`natemu_abi::execution::probe`): its stub's block and the stub are found
        // from d0, which holds the word after the stub's split check (the stub's `adr`), at every word that can trap: the
        // probes (`probe` 1 the first, 2 the second) and the `brk` (0). The probe must be the stub's store's.
        let thunk = natemu_abi::execution::probe::at(elr);
        let ret = u64::from_le_bytes(f.q[0][..8].try_into().unwrap_or([0; 8]));
        let interrupted_pc = if thunk.is_some() { ret } else { elr };
        let block = cache::block_at(interrupted_pc);
        let all = block.map_or(&[][..], cache::sites);
        // `native` for every outcome: ESR, FAR, and ELR as an offset in its block when it is in one, else absolute.
        let at = match (block, thunk) {
            (Some(b), None) => cache::native_offset(b, elr),
            _ => elr,
        };
        s.native = [esr, far, at];
        let at_site = |at: u64| {
            all.binary_search_by_key(&at, |site| site.native_offset as u64)
                .ok()
                .map(|i| all[i])
        };
        let (found, probe) = match (block, thunk) {
            (_, None) => (at_site(at), 0),
            (None, Some(_)) => (None, 0),
            (Some(b), Some((index, o))) => {
                let code = cache::block_code_va(b);
                let word = |o: u64| ((code + o) as *const u32).read();
                let site = natemu_abi::execution::probe::stub_of(all, word, ret.wrapping_sub(code)).map(|i| all[i]).filter(|site| {
                    natemu_abi::execution::probe::index(natemu_abi::execution::context_bits32(b.context), site.base_reg, u32::from(site.width))
                        == Some(index)
                });
                use natemu_abi::execution::probe::{BRK, FIRST, SECOND};
                match o {
                    FIRST => (site, 1),
                    SECOND => (site, 2),
                    BRK => (site, 0),
                    _ => (None, 0),
                }
            }
        };
        // The syndrome must be the class this site's kind produces, before anything is taken or stepped: BRK from
        // AArch64 with the stub's immediate (1 branch target, 2 split, 3 divide), else a data abort from EL0 inside the
        // site's access (access_aborted checks the rest).
        let brk = |imm: u64| esr >> 26 == 0x3c && esr & 0xffff == imm;
        let ours = |site: &Site| {
            from_el0(spsr)
                && match site.kind {
                    object::kind::GUARD => brk(1),
                    object::kind::SEGMENT => brk(14),
                    // The `brk` (a step unit's stub, at the site; 32-bit code's, behind the probes), or a probe's data abort:
                    // a translation or permission fault on the byte it writes, the store's first or last, reported as a
                    // write or as a read (the M4 reports an atomic's translation fault as a read); or its watchpoint.
                    // Any other syndrome there is no site's.
                    object::kind::SPLIT => {
                        let byte = site_address(site, f)
                            .wrapping_add(if probe == 2 { u64::from(site.width) - 1 } else { 0 });
                        brk(2) && probe == 0
                            || probe != 0
                                && (esr >> 26 == 0x34
                                    || esr >> 26 == 0x24 && matches!(esr & 63, 4..=7 | 12..=15) && far == byte)
                    }
                    object::kind::DIVIDE => brk(3),
                    object::kind::ALIGN => brk(4),
                    object::kind::SIMD => brk(5),
                    object::kind::X87 => brk(7),
                    object::kind::PENDING => brk(8),
                    object::kind::DENORM => brk(9),
                    object::kind::STACK => brk(10),
                    object::kind::FLDCW => brk(11),
                    object::kind::X87TAG => brk(12),
                    object::kind::X87GUESS => brk(13),
                    object::kind::LDMXCSR => brk(15),
                    object::kind::CR8 => brk(16),
                    object::kind::MASKMOV => brk(17),
                    // S4: a watchpoint (EC 0x34, from EL0) at an access site: FAR names a watched byte, not necessarily the access's.
                    _ if esr >> 26 == 0x34 => !matches!(site.kind, object::kind::OTHER),
                    _ => {
                        esr >> 26 == 0x24
                            && far.wrapping_sub(site_address(site, f)) < u64::from(site.width)
                    }
                }
        };
        let (Some(b), Some(site)) = (block, found.filter(ours)) else {
            // UNDEFINED (system registers, TLB maintenance, `eret`, `hvc`, `udf`), WFI/WFE, illegal execution state,
            // MSR/MRS/SYS traps (DAIF, cache maintenance, CTR_EL0, debug channel, counters), SME, PC and SP alignment.
            if matches!(esr >> 26, 0x00 | 0x01 | 0x0e | 0x18 | 0x1d | 0x22 | 0x26) {
                halt(&s, stop::TRAPPED)
            }
            // Instruction or data abort from EL0 in the private window or the guest-state alias's slot (G1: a fetch from
            // the page, or an access beside it; FAR is valid for both), at no access site.
            if matches!(esr >> 26, 0x20 | 0x24)
                && (WINDOW.contains(&far) || GUEST_STATE_SLOT.contains(&far))
            {
                halt(&s, stop::PRIVATE_ACCESS)
            }
            halt(
                &s,
                if found.is_some() {
                    stop::SITE_MISMATCH
                } else {
                    stop::UNKNOWN_ABORT
                },
            )
        };
        // The page drain may mark the block dead. It leaves the private slot and the placed records in their
        // current generation until finish_invalidations handles FLUSH; borrow them again after the page cuts.
        let mut pending = cache::drain();
        let barrier_e = if cache::is_away() {
            None
        } else {
            let vcpus = s.vcpus as usize;
            let seen = cache::control().barrier_epoch;
            cache::store_barrier(vcpus).pending(seen)
        };
        let b = if pending & cache::PAGES == 0 {
            b
        } else {
            cache::block_at(interrupted_pc).unwrap_or_else(|| halt(&s, stop::BAD_LINK))
        };
        let origin = if b.flags & cache::TAIL_FLAG != 0 {
            cache::tail_origin(b)
        } else {
            b
        };
        let rf_pc = cache::control().rf_entry_pc;
        let rf_owns = s.mid_string != 0
            || (origin.flags & cache::REGION == 0
                && site.guest_offset == 0
                && (origin.flags & cache::STEP != 0
                    || (rf_pc != 0
                        && (rf_pc == cache::block_entry(origin)
                            || (origin.flags & cache::PIC != 0
                                && rf_pc >= cache::block_full_entry(origin)
                                && rf_pc <= cache::block_entry(origin))
                            || (b.flags & cache::TAIL_FLAG != 0
                                && rf_pc >= cache::block_code_va(b)
                                && rf_pc < cache::block_code_va(b) + u64::from(b.code_size))))));
        if s.cpu.rflags & RFLAGS_RF != 0 && !rf_owns {
            // A linked block or an instruction past the entered block's first: clear stale RF before restart/step/retry.
            s.cpu.rflags &= !RFLAGS_RF;
            cache::control().rf_entry_pc = 0;
        }
        let expected = if b.flags & cache::TAIL_FLAG != 0
            && cache::control().stop_test == area::STOP_TEST_FLUSH
            && origin.flags & cache::PIC != 0
            && cache::running_rip(b) != origin.rip
            && cache::control().flush_target == [u64::from(cache::id_of(origin)), cache::running_rip(b)]
        {
            // The interrupted instance's actual RIP before its slot is retired. Two aliases can execute identical
            // guest instructions and converge on the same final state even if the wrong alias is stepped here.
            let rip = guest_rip_at(b, site.guest_offset);
            cache::publish_test_retired_origin(origin);
            pending |= cache::FLUSH;
            Some(rip)
        } else {
            None
        };
        let force_flush = pending & cache::FLUSH != 0 || cache::gen_wrapped() != 0;
        let reasons = force_flush || barrier_e.is_some();
        let restart = origin.flags & cache::STEP == 0 && (reasons || cache::is_dead(origin));
        if restart {
            BankSite::at(origin, &site).bank(&mut s, f);
        }
        finish_invalidations(&mut s, pending, barrier_e, force_flush);
        if let Some(rip) = expected {
            if !cache::test_retired_cleared() {
                halt(&s, stop::BAD_STOP)
            }
            cache::control().tails[tail::FLUSH_AT_ABORT] += 1;
            if s.cpu.rip != rip {
                s.native = [rip, s.cpu.rip, elr];
                halt(&s, stop::BAD_STOP)
            }
        }
        if restart {
            s.debug &= !(0xf << debug::HITS);
            step(&mut s)
        }
        // Gather plan (2.4): an inline gather's element load in a step block would step into itself; admission keeps it out
        // of every non-bulk object, so one here is the producer's or the host's error.
        if (object::gather_element(&site) || object::maskmov_element(&site)) && b.flags & cache::STEP != 0 {
            halt(&s, stop::SITE_MISMATCH)
        }
        // A flat segment's end precedes the alignment or watchpoint decision. Data aborts and split
        // stores make the same extent check in their handlers, before walking either page.
        if (site.kind == object::kind::ALIGN || esr >> 26 == 0x34)
            && s.cpu.code_mode() == Some(CodeMode::Compat32)
            && u64::from(site_address(&site, f) as u32) + u64::from(site.width) > 1 << 32
        {
            guest_fault(s, f, b, &site, noncanonical(&site))
        }
        // (A probe that met a watchpoint is the split store's business: it tests the debug registers itself.)
        if esr >> 26 == 0x34 && site.kind != object::kind::SPLIT {
            watch::hit(s, f, b, &site, elr, spsr)
        }
        match site.kind {
            // M2 checkpoint C: an instruction's operand check through a limited FS or GS, whose inline test failed or whose
            // segment the record does not model (read-only, expand-down, a code segment): the bank's descriptor decides. A
            // fault is at the instruction (the state before it, as at any site); else generated code goes on after the
            // check with the base in x1. An operand whose bytes then run across 4 GiB is the access's business
            // ([`wrapped`]).
            object::kind::SEGMENT => {
                cache::control().segment_checks += 1;
                let offset = f.x[usize::from(site.base_reg)] as u32;
                if let Err(e) = segments::operand(&s.cpu, u32::from(site.segment), u64::from(offset), u64::from(site.width), site.intent == object::INTENT_WRITE) {
                    guest_fault(s, f, b, &site, e)
                }
                let frame = &raw mut (*shared()).captured;
                (*frame).x[1] = u64::from(s.cpu.seg[usize::from(site.segment)].base as u32);
                write_record(record(), &s);
                resume(&s, frame, cache::resume_va(b, site.imm as u64), spsr)
            }
            // A branch target checked non-canonical: #GP(0) at the branch.
            object::kind::GUARD => guest_fault(s, f, b, &site, noncanonical(&site)),
            // #DE: no error code.
            object::kind::DIVIDE => guest_fault(s, f, b, &site, [0, 0, 0]),
            // A legacy SSE operand that is not 16-byte aligned (I5a): #GP(0) before any walk.
            object::kind::ALIGN => guest_fault(s, f, b, &site, [13, 0, 0]),
            object::kind::SIMD | object::kind::X87 | object::kind::PENDING => {
                fp_exception(s, f, b, &site, spsr)
            }
            object::kind::DENORM => denormal_exit(s, f, b, &site),
            object::kind::X87GUESS => {
                let (word, bit) = natemu_abi::execution::cache::x87_varied_bit(cache::running_rip(b));
                bank_at(&mut s, f, b, &site);
                let in_tail = b.flags & cache::TAIL_FLAG != 0;
                let origin = if in_tail {
                    cache::tail_origin(b)
                } else {
                    b
                };
                let retire_id = (origin.flags & (cache::DEAD | cache::STEP) == 0).then(|| cache::id_of(origin));
                if in_tail && retire_id.is_some() {
                    cache::control().tails[tail::X87_GUESS] += 1;
                }
                x87_guess_miss(s, word, bit, retire_id)
            }
            // (Resumed, when a walk was contended, at the `brk` that came here or at the stub's first word, never at the
            // second probe: the first page's shadow may be gone by then, and the store after two probes must not fault.)
            object::kind::SPLIT => {
                let again = if esr >> 26 == 0x3c && thunk.is_none() { elr } else { cache::resume_va(b, u64::from(site.native_offset)) };
                split(s, f, b, all, &site, again, spsr)
            }
            // An 8-byte push found its stack pointer misaligned (`imm == 0`, fexc --push-run), or a coalesced
            // same-page range check on a general base register straddled a 4 KiB page (`2 <= imm <= 2048`): the
            // instruction runs alone in a step block whose split check completes or faults it exactly; the block after
            // it starts at the next instruction. Only RSP alignment traps (`imm == 0`) count toward `STACK_TRAP_LIMIT`.
            object::kind::STACK if b.flags & cache::STEP == 0 => {
                if site.imm == 0 {
                    s.cpu.stack_traps += 1;
                    cache::control().stack_checks += 1;
                    if s.cpu.stack_traps == natemu_abi::execution::STACK_TRAP_LIMIT {
                        cache::control().fast_sys.armed = 0;
                    }
                }
                step_from(s, f, b, &site)
            }
            // Inline (V)LDMXCSR control/mask-change or reserved-bit fallback (`brk #15`):
            // validate MXCSR_MASK, apply in-frame when code context and trap-flags mode stay identical,
            // or bank + commit MXCSR + advance RIP and re-dispatch on context/mode change (zero host trips).
            object::kind::LDMXCSR if b.flags & cache::STEP == 0 => {
                let val = u64::from(f.x[usize::from(site.base_reg)] as u32);
                if val & !MXCSR_MASK != 0 {
                    guest_fault(s, f, b, &site, [13, 0, 0])
                }
                // SAFETY: FRAME_VA is mapped EL1 RW; X87_RUN is a 1-byte field inside it.
                if (FRAME_VA as *const u8)
                    .add(frame::X87_RUN as usize)
                    .read_volatile()
                    != 0
                {
                    step_from(s, f, b, &site)
                }
                let old_mxcsr = s.cpu.mxcsr;
                let old_ctx = s.cpu.code_context();
                let old_trap = s.fp_trap_flags != 0;
                s.cpu.mxcsr = val;
                let same = s.cpu.code_context() == old_ctx && trap_flags_mode(&s.cpu) == old_trap;
                if same {
                    s.cpu.rflags &= !RFLAGS_RF;
                    cache::control().rf_entry_pc = 0;
                    let frame = &raw mut (*shared()).captured;
                    apply_mxcsr_in_frame(frame, &mut s, val);
                    write_record(record(), &s);
                    resume(&s, frame, cache::resume_va(b, site.imm as u64), spsr)
                }
                s.cpu.mxcsr = old_mxcsr;
                bank_at(&mut s, f, b, &site);
                s.cpu.mxcsr = val;
                cache::control().fast_sys.armed = 0;
                s.cpu.rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(site.width)));
                completed(&mut s);
                dispatch(&mut s)
            }
            // M2 task 4: a translated FLDCW whose word changes the exception masks (or inline CR8 / MASKMOV fallback):
            // the instruction runs alone, as the resident's transaction (a one-instruction unit cuts it).
            object::kind::FLDCW | object::kind::CR8 | object::kind::MASKMOV
                if b.flags & cache::STEP == 0 =>
            {
                step_from(s, f, b, &site)
            }
            // M2 task 4: an x87 stack fault found by the instruction's check at its start: the instruction runs alone (its
            // one-instruction unit has no such check: it computes the masked response).
            object::kind::X87TAG if b.flags & cache::STEP == 0 => step_from(s, f, b, &site),
            _ => access_aborted(s, f, b, &site, [esr, far, elr, spsr]),
        }
    }
}

/// The in-block DE screen skip's check (`DENORM` stub): the FP trap handler ([`fp::trap`]) wrote a result that may be a denormal since the
/// last check, and the code that follows skipped the screens of operands it took for such results. The pending byte is cleared and the vCPU
/// leaves the block at the instruction the stub precedes (the bank holds the state before it, as at any site; the instructions before it
/// completed): the dispatcher's next block screens every operand of that instruction as a block-entry value.
/// M2 task 4: a unit compiled for an x87 stack top and tag byte ([`State::x87_guess`]) met another pair at the test before
/// an x87 instruction (`X87GUESS` stub; the bank holds the state before that instruction, the instructions before it
/// completed). The unit is retired and its RIP noted, so the next request for it comes without a guess, and the vCPU goes
/// on at the instruction through the dispatcher.
#[inline(never)]
fn x87_guess_miss(mut s: State, word: usize, bit: u64, retire_id: Option<u32>) -> ! {
    cache::control().x87_varied[word] |= bit;
    cache::control().unified.spec_misses += 1;
    // U2 (D11): the unit stays, right for the vCPUs whose x87 state it was compiled for; this vCPU drops its own
    // entries of it and, its RIP now noted, asks for a unit without a guess. (Counted as an invalidation: the RIP is
    // requested again. A relocated tail gives up its cached origin.)
    if let Some(id) = retire_id {
        cache::drop_own_entries(id);
        s.invalidations += 1;
    }
    // The instructions before the test's completed. At the unit's first instruction too: the unit was reached from another
    // block (a link, the dispatcher: the resident's RF, if set, is that block's first instruction's, long completed), since
    // the resident itself does not enter such a unit with RF set when its test would fire ([`find_from`],
    // [`first_test_fires`]: the instruction then runs alone, so a breakpoint on it, already reported, is not reported again).
    completed(&mut s);
    unsafe { dispatch(&mut s) }
}
#[inline(never)]
fn denormal_exit(mut s: State, f: &NativeFrame, b: &Block, site: &Site) -> ! {
    // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; the byte lies inside it.
    unsafe { (FRAME_VA as *mut u8).add(frame::DE_PENDING as usize).write_volatile(0) };
    bank_at(&mut s, f, b, site);
    // (As in `x87_guess_miss`; a step block, which the resident enters whatever RF is, completed nothing before its
    // first instruction.)
    if site.guest_offset != 0 || b.flags & cache::STEP == 0 {
        completed(&mut s);
    }
    unsafe { dispatch(&mut s) }
}

/// I5c: a floating-point exception check stub (the state before its instruction is at the stub, as at an access site):
/// an SSE/AVX instruction's unmasked SIMD exception (#XM or #UD, its operation's flags in the check word x0: FPSR), an x87 instruction's
/// unmasked exception that leaves its operands unaltered (its check word in w0: only the flags are set, and the
/// instruction is done, `width` its length; #MF waits for the next waiting instruction), or a waiting instruction with an
/// x87 exception pending (#MF with CR0.NE, else the stop `unsupported_ferr`: [`x87::pending`]).
#[inline(never)]
fn fp_exception(mut s: State, f: &NativeFrame, b: &Block, site: &Site, spsr: u64) -> ! {
    let before = s.cpu.mxcsr;
    // The check word (x0, as an x87 stub's): FPSR, and without AFP with DE unmasked also FPSR bit 7 (IDC) when the software test of
    // the instruction's operands found a denormal (AFP fallback 3b, row 7). Where the hardware raises IDC the word is FPSR itself.
    let mut word = f.x[0];
    if site.kind == object::kind::SIMD && s.cpu.no_afp != 0 {
        // AFP fallback, decision C: without AFP, UFC means tiny before rounding, x86 judges after it. With UE unmasked the site
        // (width, imm: crates/abi `tiny`) says which operands the instruction's multiplies, divides, FMAs and narrowing converts
        // had, in the registers the stub still holds: when no lane is tiny after rounding (round to ±MIN_NORMAL), x86 raises no UE.
        if let Some(d) = tiny::Desc::decode(site.width, site.imm)
            .filter(|_| site.guest_offset2 != object::NONE32 && word & FPSR_UFC != 0 && simd_unmasked(before) & 16 != 0)
            && !tiny::any_tiny(&d, (before >> 13 & 3) as u32, |r| f.q[r as usize & 31])
        {
            word &= !FPSR_UFC;
            // Nothing else unmasked is raised: the instruction completes. Its check passed, so generated code goes on after the check
            // with the word the flags are folded from (x0) without the UFC, as if the hardware had not raised it.
            if word & fpsr_bits(simd_unmasked(before)) == 0 {
                unsafe {
                    let frame = &raw mut (*shared()).captured;
                    (*frame).x[0] = word;
                    resume(&s, frame, cache::resume_va(b, u64::from(site.guest_offset2)), spsr)
                }
            }
        }
    }
    bank_at(&mut s, f, b, site);
    let e = match site.kind {
        object::kind::SIMD => sse::exception(&mut s.cpu, before, word),
        object::kind::X87 => {
            x87::exception(s.cpu.fcw, f.x[0]);
            s.cpu.rip = s.cpu.rip.wrapping_add(u64::from(site.width));
            completed(&mut s);
            unsafe { dispatch(&mut s) }
        }
        _ => match x87::pending(&s) {
            Err(e) => e,
            Ok(()) => halt(&s, stop::SITE_MISMATCH), // the check saw a flag the page does not hold
        },
    };
    deliver(&mut s, Event::Exception(e));
    unsafe { dispatch(&mut s) }
}

/// A data abort at an access site: a shadow miss to retry, or a guest fault.
unsafe fn access_aborted(
    mut s: State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    [esr, far, elr, spsr]: [u64; 4],
) -> ! {
    let store = matches!(
        site.kind,
        object::kind::STORE | object::kind::PUSH | object::kind::STORE_PAIR
    );
    // A swap (memory XCHG) or LOCK atomic (I3: ld<op>al, casal, caspal) may report either direction: its translation is a
    // write (Arm ARM MemAtomic, also when a CAS comparison fails), but ESR.WnR is not reliable for atomics (the M4 reports a
    // translation fault of one as a read); it writes nothing.
    let swap = matches!(site.kind, object::kind::SWAP | object::kind::ATOMIC);
    let write_abort = (esr >> 6) & 1 != 0;
    let write = site.intent == object::INTENT_WRITE;
    let address = site_address(site, f);
    let width = u64::from(site.width);
    // M2 task 3a: 32-bit code's addresses wrap at 4 GiB, but FEX adds a small displacement, and steps ESP for PUSH and
    // POP, with 64-bit arithmetic (`[ebp-8]` with EBP = 4 reaches FFFF_FFFF_FFFF_FFFCH; ESP = 1_0000_0000H after a POP at
    // FFFF_FFFCH), so the access aborts above 4 GiB, where a 32-bit process has nothing mapped. It is made again at the
    // wrapped address: the base register is moved by the multiple of 4 GiB that puts the access there (its low half,
    // all a 32-bit register holds, is unchanged), and the word runs again. An access that would run across 4 GiB is
    // outside the flat segment's limit (SDM Vol.3 5.3): #GP(0), or #SS(0) through SS.
    if s.cpu.code_mode() != Some(CodeMode::Bits64) {
        if address >> 32 != 0 && site.base_reg < 31 {
            unsafe {
                let frame = &raw mut (*shared()).captured;
                let base = &mut (*frame).x[site.base_reg as usize];
                *base = base.wrapping_sub(address & !0xffff_ffff);
                write_record(record(), &s);
                resume(&s, frame, elr, spsr)
            }
        }
        // M2 checkpoint C: through FS or GS such an access is the segment's to judge (its bytes wrap to linear 0 when the
        // operand lies within the limit, [`straddle`]): a load is made here over the two pages; a LOCKed access or XCHG
        // goes on to its split lock below (it crosses 16 bytes); a store was caught by its split stub ([`split`]).
        if address.saturating_add(width) > 1 << 32 {
            if let Err(e) = straddle(&s.cpu, site, address, width, write) {
                guest_fault(s, f, b, site, e)
            }
            if !swap {
                unsafe { wrapped_load(s, f, b, site, address, elr, spsr) }
            }
        }
    }
    let touched = compat_pages(&s.cpu, address, width);
    let alignment = esr & 63 == 0x21 && esr >> 26 == 0x24;
    // CMPXCHG16B (a 16-byte caspal) on an operand that is not 16-byte aligned: #GP(0) (SDM CMPXCHG16B), checked before the
    // address is translated (QEMU's order; Arm ARM abort prioritization: an alignment fault from the instruction's own
    // alignment requirement is taken before any translation, access-flag or permission fault).
    if site.kind == object::kind::ATOMIC && width == 16 && alignment && address & 15 != 0 {
        guest_fault(s, f, b, site, [13, 0, 0])
    }
    // X2: under x86 alignment checking (SCTLR_EL1.A while it runs), a misaligned access is #AC(0) after the canonical
    // check (made first, as for every access) and before any page walk, so before a split lock too. A 16- or 32-byte vector
    // access (I8: a VEX.256 operand, one Q-register pair) that is 8-byte aligned is not one the SDM lets fault (MOVUPS and the
    // like: "may or may not" only below 8-byte alignment, Vol.3 7.15); complete that native access in the resident.
    if alignment && alignment_check(&s.cpu) != 0 {
        if touched.is_none() {
            guest_fault(s, f, b, site, noncanonical(site))
        }
        if width >= 16 && site.data_class == object::CLASS_FPR && address & 7 == 0 {
            unsafe { vector_aligned(s, f, b, site, address, elr, spsr) }
        }
        guest_fault(s, f, b, site, [17, 0, 0])
    }
    // A swap or atomic whose operand crosses 16 bytes takes an alignment fault (LSE2) before any effect: a split lock, made
    // by the resident ([`split_lock`]), unless x86's canonical check (made first) fails.
    if swap && alignment && (address & 15) + width > 16 {
        if touched.is_none() {
            guest_fault(s, f, b, site, noncanonical(site))
        }
        unsafe { split_lock(s, f, b, site, address, width, elr, spsr) }
    }
    // Data abort from EL0, translation or permission fault, direction, intent and FAR as recorded.
    if esr >> 26 != 0x24
        || (write_abort != store && !swap)
        || (write_abort && !write)
        || !matches!(esr & 63, 4..=7 | 12..=15)
        || far.wrapping_sub(address) >= width
    {
        halt(&s, stop::SITE_MISMATCH)
    }
    // A non-canonical address (unmapped, EL1-only, or execute-only in the private window, or beside the guest-state alias
    // in its slot: generated code runs at EL0 with no address guard) is #GP, or #SS for a stack-segment site, whichever byte faulted.
    let Some(touched) = touched else {
        guest_fault(s, f, b, site, noncanonical(site))
    };
    // A repeat of the last retry with its shadow untouched, and no shadow reset or flush since, would loop.
    // (Native PCs repeat legitimately: cached blocks run again.)
    if s.last_retry
        == [
            elr,
            far,
            tables::descriptor(s.cpu.cpl, far),
            s.shadow_generation,
        ]
    {
        halt(&s, stop::NO_PROGRESS)
    }
    let access = if write { Access::Write } else { Access::Read };
    // Every page the access touches, in address order, before the retry. A contended walk resumes at once, outside
    // the no-progress test (the abort repeats until the walk wins; the watchdog contains a livelock). M3: a device page
    // among them (walked, so every fault it owes came first) takes the device path instead of a retry.
    let (mut device, mut uncached, mut mapped) = ([None; 2], false, false);
    // A reset or a capacity empty while the touched pages are shadowed may take an earlier page's new shadow (a 2 MiB
    // crossing access whose second page found the sub-pool full): the retry then faults where this one did, which is
    // progress, not a loop.
    let before = (s.shadow_generation, cache::control().pcid_switch[area::pcid_switch::CAPACITY]);
    for (k, va) in touched.into_iter().flatten().enumerate() {
        let p = crate::perf::enter(crate::perf::SHADOW);
        let translated = translate(&mut s, f, b, site, va, access);
        crate::perf::leave(p);
        match translated {
            None => unsafe {
                write_record(record(), &s);
                resume(&s, &raw mut (*shared()).captured, elr, spsr)
            },
            Some((gpa, Class::Other)) => device[k] = Some(gpa),
            // Mapped device memory: shadowed, the retry runs natively (any form, the page's type whatever it is).
            Some((_, c)) => {
                uncached |= c.uncached();
                mapped |= matches!(c, Class::Mapped(_));
            }
        }
    }
    // Gather plan (2.4): an inline gather's element whose access misses on a page that is not plain RAM (a device's, an
    // unassigned one, a mapped region's) runs the gather alone, before the device path or an all-ones shadow could complete
    // the element here: its transaction stops or completes as it does for a cut gather (`unsupported_mmio`, or the
    // masked-off elements' completion). Only a page reached here, unshadowed, is decided so: an unassigned page an earlier
    // read shadowed onto the all-ones page, or a mapped region's page already shadowed, is read by the element's plain load
    // as any plain x86 load reads it (execution/gather.rs: which of the two a guest sees depends on shadow history). Device
    // pages are never shadowed, so their elements always reach the transaction.
    if (object::gather_element(site) || object::maskmov_element(site)) && (device != [None; 2] || mapped) && b.flags & cache::STEP == 0 {
        step_from(s, f, b, site)
    }
    // L3 (amendment): a read whose non-RAM pages are all unassigned shadows them onto the all-ones page and retries, so
    // every read form runs natively; anything else (a write, a device's page) takes the device path.
    let shadow_gen = s.shadow_generation;
    if device != [None; 2] && (write || !mmio::ones(&mut s, f, b, site, touched, device)) {
        if let ([Some(gpa), None], [_, None], false) = (device, touched, write) {
            mmio::load_in_place(&s, site, gpa, elr, spsr);
        }
        if write {
            mmio::drop_unassigned_store(&mut s, f, b, site, touched, device, elr, spsr);
        }
        if s.shadow_generation == shadow_gen {
            mmio::device(s, f, b, site, device[0].filter(|_| touched[1].is_none()))
        }
    }
    if s.shadow_generation != shadow_gen {
        s.last_retry = [0; 4];
        s.retries += 1;
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, elr, spsr)
        }
    }
    // M2 (UC): an access touching UC RAM (either page of a crossing one) runs its instruction alone, from its start; in
    // the step block the page is now shadowed, and every access before it is made globally visible first.
    if uncached {
        if b.flags & cache::STEP == 0 {
            cache::control().uncached_steps += 1;
            step_from(s, f, b, site)
        }
        unsafe { asm!("dmb ish") };
    }
    s.last_retry = if (s.shadow_generation, cache::control().pcid_switch[area::pcid_switch::CAPACITY]) != before {
        [0; 4]
    } else {
        [elr, far, tables::descriptor(s.cpu.cpl, far), s.shadow_generation]
    };
    s.retries += 1;
    unsafe {
        write_record(record(), &s);
        resume(&s, &raw mut (*shared()).captured, elr, spsr)
    }
}

/// M2 checkpoint C: whether an access of 32-bit code whose bytes run across 4 GiB is legal. Through a flat segment it is
/// the limit fault it always was (#GP(0), #SS(0) through SS). Through FS or GS (the site's tag, which admission holds to
/// the instruction's operand) the loaded descriptor decides at the offset the address stands for: within the limit and
/// of a permitted kind, the linear address wraps and the bytes continue at 0 (the AMD reference machine, tests/smp
/// `compat-kvm`); else the segment's fault. This is exact whether the block checked the operand inline (a limited
/// segment) or not (a 4 GiB one with a base).
fn straddle(c: &Cpu, site: &Site, address: u64, width: u64, write: bool) -> Result<(), segments::Exception> {
    if !matches!(site.segment, object::SEG_FS | object::SEG_GS) {
        return Err(noncanonical(site));
    }
    let offset = (address as u32).wrapping_sub(c.seg[usize::from(site.segment)].base as u32);
    segments::operand(c, u32::from(site.segment), u64::from(offset), width, write).map(|_| ())
}

/// [`data_hits`] of an access of 32-bit code whose bytes may wrap to linear 0 ([`straddle`]).
fn compat_hits(c: &Cpu, address: u64, width: u64, write: bool) -> u64 {
    if c.code_mode() == Some(CodeMode::Bits64) || address + width <= 1 << 32 {
        return data_hits(&c.dr, address, width, write);
    }
    let first = (1 << 32) - address;
    data_hits(&c.dr, address, first, write) | data_hits(&c.dr, 0, width - first, write)
}

/// [`pages`], with the second page of an access that [`straddle`] allowed at linear 0.
fn compat_pages(c: &Cpu, address: u64, width: u64) -> Option<[Option<u64>; 2]> {
    let wrap = |va: u64| if c.code_mode() == Some(CodeMode::Bits64) { va } else { va & 0xffff_ffff };
    pages(address, width).map(|[first, second]| [first, second.map(wrap)])
}

/// M2 checkpoint C: a native load of 32-bit code through FS or GS whose bytes wrap from FFFF_FFFFH to 0 ([`straddle`]
/// allowed it), made here: both pages walked for reading before anything changes, the bytes copied from the two spans,
/// the transfer register(s) written as the load instruction at `elr` writes them (zero-extended), and generated code resumed after it,
/// where it computes the x86 result and flags as for any load. So no x86 instruction is named: the native load is all
/// that is completed. #AC under alignment checking (the access is misaligned) and a data breakpoint (the instruction
/// then runs alone) as for a page-crossing access; a device page on either side is refused, unassigned ones read as ones.
#[inline(never)]
unsafe fn wrapped_load(mut s: State, f: &NativeFrame, b: &Block, site: &Site, address: u64, elr: u64, spsr: u64) -> ! {
    let width = usize::from(site.width);
    let pair = site.kind == object::kind::LOAD_PAIR;
    let fpr = site.data_class == object::CLASS_FPR;
    if !matches!(site.kind, object::kind::LOAD | object::kind::LOAD_PAIR)
        || site.writeback != object::WB_NONE
        || !matches!((pair, fpr, width), (false, false, 2 | 4 | 8) | (false, true, 2 | 4 | 8 | 16) | (true, true, 32))
    {
        halt(&s, stop::SITE_MISMATCH)
    }
    if alignment_check(&s.cpu) != 0 && !(width >= 16 && fpr && address & 7 == 0) {
        guest_fault(s, f, b, site, [17, 0, 0])
    }
    let first = ((1u64 << 32) - address) as usize;
    // (The load half of a read-modify-write is walked for writing, as x86 does; its breakpoint is a read's here and a
    // write's at its store.)
    let rmw = site.intent == object::INTENT_WRITE;
    let hits = compat_hits(&s.cpu, address, width as u64, false);
    if s.cpu.dr[5] & DR7_ENABLES != 0 && hits != 0 && b.flags & cache::STEP == 0 {
        step_from(s, f, b, site)
    }
    let (mut gpa, mut class) = ([0; 2], [Class::Other; 2]);
    let generation = s.shadow_generation;
    for (k, va) in [address, 0].into_iter().enumerate() {
        let Some((pa, c)) = translate(&mut s, f, b, site, va, if rmw { Access::Write } else { Access::Read }) else {
            unsafe {
                write_record(record(), &s);
                resume(&s, &raw mut (*shared()).captured, elr, spsr)
            }
        };
        (gpa[k], class[k]) = (pa & !4095 | va & 4095, c);
    }
    // Mapped device memory: RAM and one region's pages are read as RAM is; a region beside a page that is neither (or a
    // second region) has no completion here.
    let memory = Class::memory(&class);
    let mixed = memory.is_none();
    if mixed && class.iter().any(|c| matches!(c, Class::Mapped(_))) {
        mmio::refuse(s, f, b, site, natemu_abi::execution::mmio::CROSSING)
    }
    if mixed {
        // A read-modify-write has no device completion, on any page that is not RAM (both write walks have succeeded;
        // nothing is committed).
        if rmw {
            mmio::refuse(s, f, b, site, natemu_abi::execution::mmio::FORM)
        }
        let device = gpa.map(|p| (!mmio::ram(p)).then_some(p));
        if !mmio::ones(&mut s, f, b, site, [Some(address), Some(0)], device) {
            mmio::refuse(s, f, b, site, natemu_abi::execution::mmio::CROSSING)
        }
    }
    split_wait(&mut s, &gpa);
    if reclassify(&s, generation, &class) {
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, elr, spsr)
        }
    }
    let mut bytes = [0u8; 32];
    unsafe { asm!("dmb ish") };
    match &memory {
        None => segments::copy_mixed(&mut s, gpa, first, &mut bytes[..width], false),
        Some(m) => segments::copy_memory(&mut s, m, gpa, first, &mut bytes[..width], false),
    }
    unsafe { asm!("dsb ish") };
    if s.cpu.dr[5] & DR7_ENABLES != 0 {
        s.debug |= hits << debug::HITS;
    }
    // The load word zero-extends a general register (fexc emits no sign-extending load: it extends afterwards); a word
    // that would not is none this completion knows. (A general-register pair is MOVAPS's aligned 16 bytes, which cannot
    // run across 4 GiB: refused above.)
    let word = if let Some(o) =
        elr.checked_sub(cache::exec_code_va() + natemu_abi::execution::cache::SLOT as u64)
            .filter(|&o| o < natemu_abi::execution::cache::SLOT_BYTES as u64)
    {
        unsafe { ((natemu_abi::execution::cache::SLOT_WRITE_VA + o) as *const u32).read_volatile() }
    } else {
        cache::readable_word(elr).unwrap_or_else(|| halt(&s, stop::SITE_MISMATCH))
    };
    if !fpr && word >> 27 & 7 == 7 && word >> 26 & 1 == 0 && word >> 23 & 1 == 1 {
        halt(&s, stop::SITE_MISMATCH)
    }
    let frame = unsafe { &raw mut (*shared()).captured };
    let (rt, rt2) = (usize::from(site.data_reg[0]) & 31, usize::from(site.data_reg[1]) & 31);
    let quad = |k: usize| u64::from_le_bytes(bytes[8 * k..8 * k + 8].try_into().unwrap());
    unsafe {
        if fpr {
            (*frame).q[rt].copy_from_slice(&bytes[..16]);
            if pair {
                (*frame).q[rt2].copy_from_slice(&bytes[16..]);
            }
        } else if rt != 31 {
            (*frame).x[rt] = quad(0);
        }
        s.splits += 1;
        write_record(record(), &s);
        resume(&s, frame, elr + 4, spsr)
    }
}

/// Arm alignment checking is stricter than x86 for an 8-byte-aligned vector operand. Complete the one admitted
/// native access, then let the remaining generated instructions finish the x86 operation (including its flags).
#[inline(never)]
unsafe fn vector_aligned(
    mut s: State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    address: u64,
    elr: u64,
    spsr: u64,
) -> ! {
    let width = usize::from(site.width);
    let write = matches!(site.kind, object::kind::STORE | object::kind::STORE_PAIR);
    if !matches!(
        (site.kind, width),
        (object::kind::LOAD | object::kind::STORE, 16)
            | (object::kind::LOAD_PAIR | object::kind::STORE_PAIR, 32)
    ) {
        halt(&s, stop::SITE_MISMATCH)
    }
    let hits = data_hits(&s.cpu.dr, address, width as u64, write);
    if hits != 0 && b.flags & cache::STEP == 0 {
        step_from(s, f, b, site)
    }
    let touched = pages(address, width as u64).unwrap(); // the abort path checked the whole range first
    let mut gpa = [0; 2];
    let mut class = [Class::Ram(false); 2];
    let mut uncached = false;
    let generation = s.shadow_generation;
    // Complete all walks before touching data, so a fault on the second page leaves the entire access uncommitted.
    for (k, va) in touched.into_iter().enumerate() {
        if let Some(va) = va {
            let Some((pa, c)) = translate(
                &mut s,
                f,
                b,
                site,
                va,
                if write { Access::Write } else { Access::Read },
            ) else {
                unsafe {
                    write_record(record(), &s);
                    resume(&s, &raw mut (*shared()).captured, elr, spsr)
                }
            };
            (gpa[k], class[k]) = (pa, c);
            uncached |= c.uncached();
        }
    }
    // Mapped device memory: RAM and one region's pages are accessed as RAM is.
    let Some(memory) = Class::memory(&class) else {
        mmio::device(s, f, b, site, Some(gpa[0]).filter(|_| touched[1].is_none()))
    };
    split_wait(&mut s, &gpa[..1 + usize::from(touched[1].is_some())]);
    if reclassify(&s, generation, &class) {
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, elr, spsr)
        }
    }
    let head = width.min((4096 - (address & 4095)) as usize);
    let parts = [(gpa[0], head), (gpa[1], width - head)];
    let mut bytes = [0u8; 32];
    if write {
        bytes[..16].copy_from_slice(&f.q[site.data_reg[0] as usize & 31]);
        if width == 32 {
            bytes[16..].copy_from_slice(&f.q[site.data_reg[1] as usize & 31]);
        }
    }
    if uncached {
        cache::control().uncached_resident += 1;
    }
    // Conservative ordering on this cold completion path, with indivisible aligned eight-byte pieces.
    unsafe { asm!("dmb ish") };
    let mut offset = 0;
    for (pa, count) in parts {
        if count != 0 {
            let Some(ptr) = memory.range(pa, count as u64) else {
                halt(&s, stop::SHADOW)
            };
            for at in (0..count).step_by(8) {
                unsafe {
                    let p = ptr.add(at).cast::<u64>();
                    if write {
                        core::ptr::write_volatile(
                            p,
                            u64::from_le_bytes(
                                bytes[offset + at..offset + at + 8].try_into().unwrap(),
                            ),
                        );
                    } else {
                        bytes[offset + at..offset + at + 8]
                            .copy_from_slice(&core::ptr::read_volatile(p).to_le_bytes());
                    }
                }
            }
            if write {
                cache::rechecked(pa);
            }
        }
        offset += count;
    }
    unsafe { asm!("dsb ish") };
    s.debug |= hits << debug::HITS;
    let frame = unsafe { &raw mut (*shared()).captured };
    unsafe {
        if !write {
            (*frame).q[site.data_reg[0] as usize & 31].copy_from_slice(&bytes[..16]);
            if width == 32 {
                (*frame).q[site.data_reg[1] as usize & 31].copy_from_slice(&bytes[16..]);
            }
        }
        if site.writeback != object::WB_NONE {
            let base = address
                .wrapping_sub(site.imm as i64 as u64)
                .wrapping_add(site.writeback_delta as i64 as u64);
            match site.base_reg {
                31 => (*frame).sp = base,
                n => (*frame).x[n as usize] = base,
            }
        }
        s.splits += 1;
        write_record(record(), &s);
        resume(&s, frame, elr + 4, spsr)
    }
}

/// `ACCESS_COMPLETED` for a page-crossing store (split stub): translate both pages
/// with write intent, then write the access's data register through owned RAM in
/// guest byte order, apply its writeback and resume after it. A fault on either page
/// stops before any byte is written.
unsafe fn split(
    mut s: State,
    f: &NativeFrame,
    b: &Block,
    all: &[Site],
    stub: &Site,
    again: u64,
    spsr: u64,
) -> ! {
    let Ok(i) = all.binary_search_by_key(&stub.guest_offset2, |site| site.native_offset) else {
        halt(&s, stop::SITE_MISMATCH)
    };
    let access = all[i];
    let width = access.width as usize;
    let vector_pair =
        access.kind == object::kind::STORE_PAIR && access.data_class == object::CLASS_FPR;
    if (width > 16 && !(width == 32 && vector_pair))
        || (width > 8
            && access.data_class != object::CLASS_FPR
            && access.kind != object::kind::STORE_PAIR)
    {
        halt(&s, stop::SITE_MISMATCH)
    }
    let mut address = site_address(stub, f);
    // M2 task 3a: 32-bit code's store wraps at 4 GiB and may not run across it ([`access_aborted`]); the store and its
    // writeback below are made from the wrapped address.
    if s.cpu.code_mode() != Some(CodeMode::Bits64) {
        address &= 0xffff_ffff;
        // M2 checkpoint C: through FS or GS the store wraps to linear 0 when the segment allows it ([`straddle`]).
        if address + width as u64 > 1 << 32
            && let Err(e) = straddle(&s.cpu, &access, address, width as u64, true)
        {
            guest_fault(s, f, b, stub, e)
        }
    }
    // S4: a page-crossing store meeting a data breakpoint traps after its instruction: run alone (its step block's split
    // records the bits).
    if s.cpu.dr[5] & DR7_ENABLES != 0 && compat_hits(&s.cpu, address, width as u64, true) != 0 {
        if b.flags & cache::STEP == 0 {
            step_from(s, f, b, stub)
        }
        s.debug |= compat_hits(&s.cpu, address, width as u64, true) << debug::HITS;
    }
    let Some([Some(first), Some(second)]) = compat_pages(&s.cpu, address, width as u64) else {
        match compat_pages(&s.cpu, address, width as u64) {
            None => guest_fault(s, f, b, stub, noncanonical(stub)),
            Some(_) => halt(&s, stop::SITE_MISMATCH), // the check fired for an access within one page
        }
    };
    // X2: a store crossing a page is misaligned: #AC(0) under alignment checking (an 8-byte aligned 16-byte vector store
    // excepted, as in [`access_aborted`]: completed here).
    if alignment_check(&s.cpu) != 0
        && !(width >= 16 && access.data_class == object::CLASS_FPR && address & 7 == 0)
    {
        guest_fault(s, f, b, stub, [17, 0, 0])
    }
    // A contended walk resumes at the stub, which takes this path again.
    let p = crate::perf::enter(crate::perf::SHADOW);
    let generation = s.shadow_generation;
    let gpa = [first, second].map(|va| translate(&mut s, f, b, stub, va, Access::Write));
    crate::perf::leave(p);
    let [Some((gpa0, c0)), Some((gpa1, c1))] = gpa else {
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, again, spsr)
        }
    };
    // M3: a page-crossing store with a device page on either side is refused (both pages walked first).
    // (M2 checkpoint C: a store that wraps to linear 0 through FS or GS and meets only RAM and firmware pages is made, the
    // bytes for the image dropped, as the resident's own stores there.)
    let wrapped = address + width as u64 > 1 << 32 && s.cpu.code_mode() != Some(CodeMode::Bits64);
    // Mapped device memory: a store across two pages of one region, or between RAM and a region, is made as RAM's.
    let memory = Class::memory(&[c0, c1]);
    let (uc0, uc1) = (c0.uncached(), c1.uncached());
    let rom = wrapped && access.rmw == object::RMW_NONE && [gpa0, gpa1].iter().all(|&p| mmio::ram(p) || mmio::rom(p));
    if memory.is_none() && !rom {
        mmio::refuse(s, f, b, stub, if wrapped && access.rmw != object::RMW_NONE { natemu_abi::execution::mmio::FORM } else { natemu_abi::execution::mmio::CROSSING })
    }
    let gpa = [gpa0, gpa1];
    split_wait(&mut s, &gpa);
    if reclassify(&s, generation, &[c0, c1]) {
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, again, spsr)
        }
    }
    // One data register: a general one, or the low `width` bytes of a vector one (I5a); or MOVAPS m128's X-register pair
    // (I5a, `STORE_PAIR`: aligned, so it never crosses a page, but completed alike); or a VEX.256 operand's Q-register pair
    // (I8: `stp qA, qB`, 32 bytes, low half first).
    let x = |r: u8| if r == 31 { 0 } else { f.x[r as usize] };
    let mut bytes = [0u8; 32];
    match (access.data_class, access.data_reg[0]) {
        (object::CLASS_FPR, r) => {
            bytes[..16].copy_from_slice(&f.q[r as usize & 31]);
            if vector_pair {
                bytes[16..].copy_from_slice(&f.q[access.data_reg[1] as usize & 31]);
            }
        }
        (_, r) if access.kind == object::kind::STORE_PAIR => bytes[..16].copy_from_slice(
            &(u128::from(x(r)) | u128::from(x(access.data_reg[1])) << 64).to_le_bytes(),
        ),
        (_, r) => bytes[..16].copy_from_slice(&u128::from(x(r)).to_le_bytes()),
    }
    let head = (4096 - (address & 4095)) as usize;
    let targets = if rom {
        unsafe { asm!("dmb ish") };
        segments::copy_mixed(&mut s, gpa, head, &mut bytes[..width], true);
        None
    } else {
        let memory = memory.unwrap_or_else(|| halt(&s, stop::SHADOW));
        let (Some(to0), Some(to1)) = (memory.range(gpa[0], head as u64), memory.range(gpa[1], (width - head) as u64)) else {
            halt(&s, stop::SHADOW)
        };
        Some((to0, to1))
    };
    unsafe {
        // M2 (UC): a store to UC RAM is made after every earlier access is globally visible (and, by the `dsb` after it,
        // before any later one).
        if uc0 || uc1 {
            cache::control().uncached_resident += 1;
            asm!("dmb ish");
        }
        if let Some((to0, to1)) = targets {
            guest_memory::copy_volatile(to0, bytes.as_ptr(), head);
            guest_memory::copy_volatile(to1, bytes[head..].as_ptr(), width - head);
        }
        asm!("dsb ish");
        // A peer may have marked either page since its code bits were cleared (or found clear) in `translate`.
        if !rom {
            cache::rechecked(gpa[0]);
            cache::rechecked(gpa[1]);
        }
        // Writeback: the access's base becomes what the store would have left in it, derived from the
        // address checked at the stub (base + imm), never from the base register's value at the stub, which
        // need not hold the access's base yet. Pre-index (imm = delta): the address; post-index (imm = 0):
        // the address + delta.
        let resume = &raw mut (*shared()).captured;
        if access.writeback != object::WB_NONE {
            let base = address
                .wrapping_sub(access.imm as i64 as u64)
                .wrapping_add(access.writeback_delta as i64 as u64);
            match access.base_reg {
                31 => (*resume).sp = base,
                n => (*resume).x[n as usize] = base,
            }
        }
        s.splits += 1;
        if natemu_abi::execution::cache::region(u64::from(b.code)) == 3 {
            cache::control().r3_split_completions += 1;
        }
        write_record(record(), &s);
        // (Split-check plan step A: in the hot copy when it holds the next word, whose exits links patch; the cold code's
        // would each leave through the linker.)
        let next = u64::from(access.native_offset) + 4;
        self::resume(
            &s,
            resume,
            cache::resume_va(b, next),
            spsr,
        )
    }
}

/// A split lock (no-stop change, November 6, 2026; was the stop `unsupported_atomic`): the Arm atomic at `elr` (FEX's
/// lowering of a LOCKed read-modify-write, XCHG with memory, CMPXCHG8B/16B: SWPAL, LDADDAL, LDCLRAL, LDEORAL, LDSETAL,
/// CASAL, CASPAL, admission's closed set) on `[address, address + width)`, which crosses 16 bytes, made here with plain
/// loads and stores under the VM's split lock ([`cache::split_begin`]: no other vCPU accesses the pages meanwhile), so it
/// is atomic for every vCPU as x86's locked access is (split locks across a cache line too: x86 only makes them slow). Its
/// result registers are written as the Arm instruction's and the block resumes after it: FEX's code around it computes the
/// x86 result and flags as for an aligned operand. Faults first, before any byte moves: both pages walked for write in
/// address order (a locked access is a write whatever it computes: #PF with CR2 the first faulting byte's page start);
/// #AC was checked before; a device page is refused (`unsupported_mmio`, as any atomic there), mapped device memory is not.
/// A data breakpoint on the operand runs the instruction alone (step block) so its trap follows it. Cost: one shadow reset of every other vCPU
/// holding shadows, and their refaults, paid only by split locks.
#[allow(clippy::too_many_arguments)]
unsafe fn split_lock(
    mut s: State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    address: u64,
    width: u64,
    elr: u64,
    spsr: u64,
) -> ! {
    if s.cpu.dr[5] & DR7_ENABLES != 0 && compat_hits(&s.cpu, address, width, true) != 0 {
        if b.flags & cache::STEP == 0 {
            step_from(s, f, b, site)
        }
        s.debug |= compat_hits(&s.cpu, address, width, true) << debug::HITS;
    }
    let mut gpa = [u64::MAX; 2];
    let touched = compat_pages(&s.cpu, address, width).into_iter().flatten().flatten();
    for (k, va) in touched.enumerate() {
        match translate(&mut s, f, b, site, va, Access::Write) {
            None => unsafe {
                write_record(record(), &s);
                resume(&s, &raw mut (*shared()).captured, elr, spsr)
            },
            Some((g, Class::Ram(_) | Class::Mapped(_))) => gpa[k] = g & !4095,
            Some(_) => mmio::refuse(s, f, b, site, natemu_abi::execution::mmio::ATOMIC),
        }
    }
    if gpa[1] == u64::MAX {
        gpa[1] = gpa[0];
    }
    // The Arm instruction (admission's encodings, `admission/structure.rs`).
    let word = if let Some(o) = elr
        .checked_sub(cache::exec_code_va() + natemu_abi::execution::cache::SLOT as u64)
        .filter(|&o| o < natemu_abi::execution::cache::SLOT_BYTES as u64)
    {
        unsafe { ((natemu_abi::execution::cache::SLOT_WRITE_VA + o) as *const u32).read_volatile() }
    } else {
        cache::readable_word(elr).unwrap_or_else(|| halt(&s, stop::SITE_MISMATCH))
    };
    let reg = |shift: u32| (word >> shift & 31) as usize;
    let (rs, rt) = (reg(16), reg(0));
    // (kind, element size): 0 SWP, 1 LD<op> (op in bits 14:12), 2 CAS, 3 CASP (a pair of elements).
    let (kind, size) = match word {
        w if w & 0x3fe0_fc00 == 0x38e0_8000 => (0, 1u64 << (w >> 30)),
        w if w & 0x3fe0_cc00 == 0x38e0_0000 => (1, 1 << (w >> 30)),
        w if w & 0x3fe0_fc00 == 0x08e0_fc00 => (2, 1 << (w >> 30)),
        w if w & 0xbfe0_fc00 == 0x0860_fc00 => (3, 4 << (w >> 30 & 1)),
        _ => halt(&s, stop::SITE_MISMATCH),
    };
    if width != if kind == 3 { 2 * size } else { size } {
        halt(&s, stop::SITE_MISMATCH)
    }
    let x = |r: usize| if r == 31 { 0 } else { f.x[r] };
    gpa[0] |= address & 4095;
    let done = split_atomic(&mut s, gpa, width, size, |lo, hi, mask| match kind {
        0 => [x(rs) & mask, 0],
        1 => [
            match word >> 12 & 7 {
                0 => lo.wrapping_add(x(rs)),
                1 => lo & !x(rs),
                2 => lo ^ x(rs),
                _ => lo | x(rs),
            } & mask,
            0,
        ],
        2 => [if lo == x(rs) & mask { x(rt) & mask } else { lo }, 0],
        _ => {
            if [lo, hi] == [x(rs) & mask, x(rs + 1) & mask] {
                [x(rt) & mask, x(rt + 1) & mask]
            } else {
                [lo, hi]
            }
        }
    });
    // Mapped device memory gone while this vCPU waited for its turn: the retry classifies the page again.
    let Some([lo, hi]) = done else {
        unsafe {
            write_record(record(), &s);
            resume(&s, &raw mut (*shared()).captured, elr, spsr)
        }
    };
    // The Arm results: SWP and LD<op> Rt := the old value, CAS Rs := it, CASP Rs, Rs+1 := the old pair (XZR discards).
    let frame = unsafe { &raw mut (*shared()).captured };
    let set = |r: usize, v: u64| {
        if r != 31 {
            unsafe { (*frame).x[r] = v }
        }
    };
    match kind {
        0 | 1 => set(rt, lo),
        2 => set(rs, lo),
        _ => (set(rs, lo), set(rs + 1, hi)).0,
    }
    unsafe {
        write_record(record(), &s);
        resume(&s, frame, elr + 4, spsr)
    }
}

/// Atomically update preflighted physical RAM or mapped device memory: the first address includes its page offset. Atomic
/// for every vCPU; the Mac's own threads and GPU are not held off device memory. `None`, nothing done: a page is in no
/// mapped region any more.
fn split_atomic(
    s: &mut State,
    gpa: [u64; 2],
    width: u64,
    size: u64,
    update: impl FnOnce(u64, u64, u64) -> [u64; 2],
) -> Option<[u64; 2]> {
    let mask = if size == 8 {
        u64::MAX
    } else {
        (1 << (8 * size)) - 1
    };
    let head = (4096 - (gpa[0] & 4095)).min(width) as usize;
    let parts = [
        (gpa[0], head),
        (gpa[1], width as usize - head),
    ];
    let p = crate::perf::enter(crate::perf::SHOOTDOWN);
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(
        s.vcpu as usize,
        natemu_abi::execution::cache::io_test::BEFORE_SPLIT,
    );
    cache::split_begin(gpa, s.vcpus as usize, || {
        serve_in_barrier(s);
    });
    crate::perf::leave(p);
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(
        s.vcpu as usize,
        natemu_abi::execution::cache::io_test::IN_SPLIT_LOCK,
    );
    // Each page's memory, a region's looked up only now: serving a peer's remap while waiting may have moved it. From here to
    // `split_end` this vCPU serves nothing, so a remap or an unmap waits for it.
    let memory = gpa.map(|g| {
        let page = g & !4095;
        if mmio::ram(page) { Some(guest_ram()) } else { mmio::mapped(page).map(mmio::Region::memory) }
    });
    let [Some(first), Some(second)] = memory else {
        cache::split_end();
        return None;
    };
    let memory = [first, second];
    let mut old = [0u8; 24];
    let mut done = 0;
    for (&(g, n), memory) in parts.iter().zip(&memory) {
        if n != 0 && !memory.copy_out(g, &mut old[done..done + n]) {
            halt(s, stop::SHADOW)
        }
        done += n;
    }
    // The old element(s): the low one at the address, CASP's high one `size` bytes on.
    let element = |at: usize| u64::from_le_bytes(old[at..at + 8].try_into().unwrap()) & mask;
    let (lo, hi) = (
        element(0),
        if width != size { element(size as usize) } else { 0 },
    );
    let new = update(lo, hi, mask);
    let mut bytes = [0u8; 24];
    bytes[..8].copy_from_slice(&new[0].to_le_bytes());
    if width != size {
        bytes[size as usize..size as usize + 8].copy_from_slice(&new[1].to_le_bytes());
    }
    let mut done = 0;
    for (&(g, n), memory) in parts.iter().zip(&memory) {
        if n != 0 {
            if cache::translated(g) {
                FetchWrites(s).code_write(g);
            }
            if !memory.copy_in(g, &bytes[done..done + n]) {
                halt(s, stop::SHADOW)
            }
            cache::rechecked(g);
        }
        done += n;
    }
    cache::split_end();
    s.splits += 1;
    Some([lo, hi])
}

/// Protects all pages of a resident access from split locks. Serving a shadow-drop request clears our holding bit:
/// re-mark and recheck the whole set afterwards, since waiting on a later page can invalidate an earlier check.
pub(super) fn split_wait(s: &mut State, gpa: &[u64]) {
    loop {
        cache::holding();
        if !gpa.iter().any(|&page| cache::split_held(page)) {
            return;
        }
        #[cfg(feature = "io-test-hooks")]
        crate::io_test::point(
            s.vcpu as usize,
            natemu_abi::execution::cache::io_test::SPLIT_WAITED,
        );
        while gpa.iter().any(|&page| cache::split_held(page)) {
            serve_in_barrier(s);
            core::hint::spin_loop();
        }
    }
}

/// L3 (amendment): shadows linear page `va` (of an unassigned guest-physical page) read-only onto the all-ones page; on
/// table capacity exhaustion evicts every shadow once and retries.
/// Mapped device memory: never onto a page of an enabled region (`gpa`'s; the table read after this vCPU's holding flag
/// is set, `mmio::mapped`, so a remap's shootdown sees this shadow): then nothing is installed and every shadow goes (the
/// region was published after the caller classified the page, a remap race), so the retried access is progress
/// (`access_aborted`'s no-progress test sees the generation move) and classifies the page again.
fn install_ones(s: &mut State, va: u64, gpa: u64) {
    cache::holding();
    if mmio::mapped(gpa).is_some() || mmio::rom(gpa) {
        return reset_shadows(s);
    }
    root_cache::mark_unretainable(tables::current_slot());
    if tables::install_ones(s.cpu.cpl, va).is_ok() {
        return;
    }
    reset_shadows(s);
    s.evictions += 1;
    // The reset cleared the holding flag: re-establish it and re-check the table.
    cache::holding();
    if mmio::mapped(gpa).is_some() || mmio::rom(gpa) {
        return;
    }
    if tables::install_ones(s.cpu.cpl, va).is_err() {
        halt(s, stop::SHADOW)
    }
    root_cache::mark_unretainable(tables::current_slot());
}

/// Mapped device memory, the remap trigger (docs/restructure/mapped-device-memory-plan.md): the region table's `seq`,
/// read before a port or device request ([`remapped`] compares it once the request is answered).
pub(super) fn mapped_seq() -> u64 {
    cache::mapped_regions().seq.load(core::sync::atomic::Ordering::Acquire)
}
/// After a port or device exit answered `DONE` (its polls included): if the region table's `seq` moved since `before`
/// (this exit's device published, or another vCPU's did meanwhile), runs the remap shootdown and resets this vCPU's own
/// shadows before the guest runs again. A `before` of 0 is a VM without regions (`Backing::machine` publishes every
/// region before any vCPU runs, so `seq` is nonzero from the start exactly when there are any, and 0 never moves): no
/// second load then.
#[inline(always)]
pub(super) fn remapped(s: &mut State, before: u64) {
    if before != 0 && mapped_seq() != before {
        remap(s)
    }
}
#[cold]
#[inline(never)]
fn remap(s: &mut State) {
    let vcpus = s.vcpus as usize;
    cache::remap_shootdown(vcpus, || {
        serve_in_barrier(s);
    });
    reset_shadows(s);
}
/// A completion that read the region table (a [`Class::Mapped`] page among `class`) and then waited ([`split_wait`],
/// which may serve a peer's shadow drop: a remap's shootdown among them) accesses the region only if no reset came in
/// between (`generation`, the shadow generation before its walks); else its classes may name a table older than a remap
/// that has since completed, and it retries the instruction (the retry walks and classifies again). RAM-only accesses never
/// retry: RAM does not move.
fn reclassify(s: &State, generation: u64, class: &[Class]) -> bool {
    s.shadow_generation != generation && class.iter().any(|c| matches!(c, Class::Mapped(_)))
}

/// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): shadows linear page `va`, which the walk `t`
/// translated (for `access`) to non-RAM page `t.gpa`, onto that page of the enabled region holding it, and returns the
/// region; `None` when no enabled region holds the page (nothing installed: the device path). The install protocol, in
/// this one place: this vCPU's holding flag (SeqCst), then the table read (`mmio::mapped`), then the install, so a remap's
/// shootdown either finds the flag or this read sees the new table; a reset in between (capacity) clears the flag, so the
/// table is read again. Writable as RAM's: W and D (the D=1 read upgrade of fault-around chunk 1 with it, unless that is
/// off), the walk's A/D updates made; global as the walk's G with CR4.PGE. No memory-type stepping (a stated deviation:
/// device memory has no side effects), no code mark and no writable-page bit (those index RAM's pages; no fetch or walk
/// uses a mapped page). A peer's split lock on the page is waited for, before each table read: serving its shadow drop is a
/// reset too.
fn install_mapped(s: &mut State, va: u64, t: &paging::Translation, access: Access) -> Option<mmio::Region> {
    let writable = t.writable
        && t.dirty
        && (access == Access::Write || cache::control().writable_on_read_off == 0);
    let global = t.global && s.cpu.cr4 & CR4_PGE != 0;
    mmio::mapped(t.gpa)?;
    split_wait(s, &[t.gpa]);
    let mut region = mmio::mapped(t.gpa)?;
    // The holder race's test point: held here, after the table read, while a peer publishes and shoots down.
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::point(s.vcpu as usize, natemu_abi::execution::cache::io_test::MAPPED_BEFORE_INSTALL);
    let mut evicted = false;
    loop {
        match tables::install(s.cpu.cpl, va, &region.memory(), t.gpa, writable, global, t.leaf_bytes != 4096) {
            Ok(()) => break,
            Err(shadow::Error::Capacity) if !evicted => {
                reset_shadows(s);
                s.evictions += 1;
                evicted = true;
                split_wait(s, &[t.gpa]);
                region = mmio::mapped(t.gpa)?;
            }
            Err(_) => halt(s, stop::SHADOW),
        }
    }
    cache::control().mapped_installs += 1;
    Some(region)
}

/// M2 Part 2: shadows linear page `va` read-only with page `gpa` of the firmware image ([`mmio::ones`]: x86 reads ROM as
/// memory; its stores never reach the shadow). Whatever the memory type: the image never changes, so the order of its reads
/// cannot be seen. No writable bit or code mark is involved. On table capacity exhaustion, as [`install`].
fn install_rom(s: &mut State, va: u64, gpa: u64, global: bool) {
    tables::mark_global_in(s.cpu.cpl, va); // (as install_ones: the install does not see its leaf's G, so the slot's filter says it may be global)
    let image = mmio::roms();
    root_cache::mark_unretainable(tables::current_slot());
    if tables::install(s.cpu.cpl, va, &image, gpa, false, global, true).is_ok() {
        return;
    }
    reset_shadows(s);
    s.evictions += 1;
    if !mmio::rom(gpa) {
        return;
    }
    let image = mmio::roms();
    if tables::install(s.cpu.cpl, va, &image, gpa, false, global, true).is_err() {
        halt(s, stop::SHADOW)
    }
    root_cache::mark_unretainable(tables::current_slot());
}

/// Shadows linear page `va` with guest-physical `gpa` (a writable shadow's bit is already set, see [`translate`]); on
/// table capacity exhaustion evicts every shadow once and retries. The eviction clears the writable bits: the bit is
/// set again and the marks read again, and a page marked meanwhile is shadowed read-only (the access faults again and
/// takes the code-write path).
fn install(s: &mut State, va: u64, gpa: u64, writable: bool, global: bool, large: bool) {
    install_with_old(s, va, gpa, writable, global, large, |_, _| {});
}

fn install_with_old(
    s: &mut State,
    va: u64,
    gpa: u64,
    writable: bool,
    global: bool,
    large: bool,
    on_old: impl FnOnce(&mut State, u64),
) -> u64 {
    // Waiting for a peer's split lock serves its shadow-drop request, which resets this vCPU's shadows and clears its writable
    // bits, this page's included: then the bit is set again and the marks read again, as after the eviction below (else a
    // writable shadow without a bit lets a code write through it go unnoticed by a peer's later `mark`).
    let generation = s.shadow_generation;
    split_wait(s, &[gpa]);
    let writable = writable && {
        generation == s.shadow_generation || {
            cache::shadowed_writable(gpa);
            !cache::translated(gpa)
        }
    };
    match tables::install_returning(s.cpu.cpl, va, &guest_ram(), gpa, writable, global, large) {
        Ok((old, new)) => {
            on_old(s, old);
            if writable {
                cache::writable_installed(s.cpu.cpl == 3, va, gpa);
            }
            crate::study::installed(s.cpu.cpl == 3, va, writable, global);
            new
        }
        Err(shadow::Error::Capacity) => {
            reset_shadows(s);
            split_wait(s, &[gpa]); // the reset cleared this vCPU's shadow flag: set again before the install
            let writable = writable && {
                cache::shadowed_writable(gpa);
                !cache::translated(gpa)
            };
            s.evictions += 1;
            let Ok((_, new)) = tables::install_returning(s.cpu.cpl, va, &guest_ram(), gpa, writable, global, large) else {
                halt(s, stop::SHADOW)
            };
            on_old(s, 0);
            if writable {
                cache::writable_installed(s.cpu.cpl == 3, va, gpa);
            }
            crate::study::installed(s.cpu.cpl == 3, va, writable, global);
            new
        }
        Err(_) => halt(s, stop::SHADOW),
    }
}

/// PCID check mode (`Control::pcid_check`) and debug builds: after a CR3 load the current slot is labelled with the
/// loaded PCID, and no writer epoch fell since the last load (stop [`stop::PCID_CHECK`], kinds 5 and 6).
fn pcid_check_label(pcid: u64) {
    let label = tables::current_label();
    if label != pcid + 1 {
        halt_native([0, label, 5 | (pcid + 1) << 12], stop::PCID_CHECK)
    }
    let c = cache::control();
    let mut now = [0u64; 9];
    now[0] = c.writer_epochs[0];
    now[1..].copy_from_slice(&c.writer_slots);
    for (i, (&n, &last)) in now.iter().zip(&c.pcid_check_epochs).enumerate() {
        if n < last {
            halt_native([i as u64, last, 6 | n << 12], stop::PCID_CHECK)
        }
    }
    c.pcid_check_epochs = now;
}
/// PCID check mode: the current slot, just kept or restored by a no-flush load, against a walk of the guest's tables
/// under the loaded CR3 (reads only: no accessed or dirty bit is written): every shadow of a guest-RAM page must map the
/// frame the walk finds, writable only where the walk grants writes, and every restored user code-TLB entry the frame
/// the walk finds. A no-flush load keeps entries only the guest has not invalidated: Linux flushes every change that
/// removes a translation or a right. A difference may still be on its way out (another CPU running the same tables
/// changed them and sends its shootdown after this load), so it is an error only when the slot's next check finds it
/// again (stop [`stop::PCID_CHECK`], kinds 1 to 4): by then the flush, or a flushing load of the PCID, removed it.
/// For Linux-like guests: one that leaves a removed translation in its TLB on purpose would stop.
fn pcid_check_slot(s: &State) {
    let ram = guest_ram();
    let read = |gpa: u64| ram.range(gpa, 8).map(|p| unsafe { p.cast::<u64>().read_volatile() });
    let cr3 = s.cpu.cr3 & paging::PA_MASK;
    let walk = |va: u64| -> Option<(u64, bool, bool, bool, u64)> {
        let (mut table, mut rw, mut user, mut nx) = (cr3, true, true, false);
        for level in (1..=4u32).rev() {
            let e = read(table + ((va >> (12 + 9 * (level - 1))) & 511) * 8)?;
            if e & 1 == 0 {
                return None;
            }
            (rw, user, nx) = (rw && e & 2 != 0, user && e & 4 != 0, nx || e >> 63 != 0);
            let pa = e & paging::PA_MASK & !0xfff;
            if level == 1 || (level <= 3 && e & 0x80 != 0) {
                let size = 1u64 << (12 + 9 * (level - 1));
                return Some(((pa & !(size - 1)) + (va & (size - 1) & !4095), rw, user, nx, e));
            }
            table = pa;
        }
        None
    };
    let base = cache::control().ram_ipa;
    let slot = tables::current_slot() % 8;
    let pending = cache::control().pcid_check_pending[slot];
    // Each difference: (linear page, what the slot held, the stop's record). The first becomes the slot's pending one;
    // the pending one found again is the stop.
    let (mut first, mut again) = (None, None);
    let mut differ = |held: [u64; 2], record: [u64; 3]| {
        first.get_or_insert(held);
        if held == pending && again.is_none() {
            again = Some(record);
        }
    };
    let mut compared = 0u64;
    if base != 0 {
        tables::slot_leaves(|va, d| {
            let ipa = d & 0x0000_ffff_ffff_f000;
            if ipa < base || ram.range(ipa - base, 4096).is_none() {
                return; // the all-ones page, a ROM or mapped region's page: not guest RAM
            }
            compared += 1;
            let gpa = ipa - base;
            match walk(va) {
                None => differ([va, d], [va, gpa, 1]),
                Some((g, ..)) if g != gpa => differ([va, d], [va, gpa, 2 | g]),
                Some((_, false, _, _, e)) if d & shadow::READ_ONLY == 0 => differ([va, d], [va, e, 3]),
                _ => {}
            }
        });
    }
    let smep = s.cpu.cr4 & CR4_SMEP != 0;
    cache::ctlb_entries(|va, frame| {
        compared += 1;
        match walk(va) {
            Some((g, _, u, nx, _))
                if g >> 12 == frame
                    && (if va >> 63 == 0 { u } else { !u || !smep })
                    && !nx => {}
            Some((g, ..)) => differ([va | 1, frame], [va, frame << 12, 4 | g]),
            None => differ([va | 1, frame], [va, frame << 12, 4]),
        }
    });
    let c = cache::control();
    c.pcid_checks[0] += 1;
    c.pcid_checks[1] += compared;
    c.pcid_check_pending[slot] = first.unwrap_or([0, 0]);
    if let Some(b) = again {
        halt_native(b, stop::PCID_CHECK)
    }
}
