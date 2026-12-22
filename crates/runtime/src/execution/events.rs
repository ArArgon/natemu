//! Asynchronous x86 events (plan X2): external interrupts and NMIs, their eligibility, CLI/STI/POPF/HLT.
//!
//! Sources post into the vCPU's shared event record ([`Events`], in the global area: an atomic OR of a vector bit or the
//! NMI bit) and then ring its doorbell; the doorbell only stops generated code precisely (`interrupted`), and the
//! x86 semantics are applied here, at every boundary the resident sees: the top of `find`'s loop (every precise stop,
//! every resident entry that dispatches, and after every system instruction). An event is taken when it is eligible
//! (SDM Vol.3 7.9 Table 7-2: NMI before maskable interrupts; `tools/models/delivery_model.py` `recognise`):
//! - a maskable interrupt (the one the local APIC delivers by its priority rules, [`lapic::deliverable`], X3, or before
//!   it an ExtINT from the 8259 at LINT0, [`lapic::extint`], L4a) needs RFLAGS.IF and no shadow;
//! - an NMI needs NMI blocking clear (set when one is delivered, released by IRET) and no shadow. The model permits an
//!   STI shadow to block NMIs or not (A9); this one blocks them (one rule for both shadows).
//! An event blocked only by a shadow (the STI shadow when STI set IF, or the MOV SS shadow) is taken at the boundary
//! after exactly one more instruction: that instruction runs alone (a single-instruction block in the step slot, or a
//! system transaction; the step block's every exit enters the resident), then the boundary after it is evaluated again
//! ([`take`] returns true). A shadow is honoured exactly at the boundary after its instruction: a system instruction or a
//! delivery ends it, and so does entering generated code (`enter`; a doorbell at that block's first word arms a stop
//! instead of stopping there, `State::shadow_entry`), since every later resident entry follows a completed instruction.
//! A shadow-setting instruction inside a shadow replaces it with its own (STI only when IF was 0): within
//! the model's set-valued `sti?`/`mov_ss?`. Delivery is `delivery::deliver` with EXT = 1, no error code and RF = 1 when
//! the boundary is between REP iterations (`State::mid_string`), else the current RF.
//!
//! HLT parks the vCPU in `wfi` in the VM ([`park`]): with the in-kernel GIC, HVF holds it without a host exit; a
//! doorbell wakes it, the resident acknowledges every pending IRQ, takes its invalidations (a peer may be waiting for its
//! shadow reset or page drop) and wakes only for an event it can take (an enabled interrupt or an unblocked NMI, model A10). While
//! parked its record says so (`Events::halted`): the host's watchdog treats it as idle, and the host may end its run
//! ([`Events::end`], [`stop::HALTED`]) when no source could wake it.
//!
//! M2 Part 2: the NMI bit shares its word with INIT and SIPI ([`Events::pending`], [`super::startup`]). A pending INIT
//! comes first at every boundary ([`next`]: not masked by IF, NMI blocking or a shadow; SDM Vol.3 Table 7-2 class 3) and
//! wakes HLT; [`take`] takes it ([`super::startup::init`]) and has the interpreter entered; the interpreter loop's event
//! point is [`interpreted`].
use super::lapic;
use super::segments::{Exception, linear};
use super::*;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
use natemu_abi::execution::cache::{Events, pending};

const IF: u64 = 1 << 9;
const TF: u64 = 1 << 8;
const IOPL: u64 = 3 << 12;
/// The flags POPF may write (CF PF AF ZF SF TF IF DF OF IOPL NT AC ID: not RF, VM, VIF, VIP; SDM Vol.2 POPF).
const POPF_FLAGS: u64 = 0x1
    | 0x4
    | 0x10
    | 0x40
    | 0x80
    | TF
    | IF
    | 1 << 10
    | 1 << 11
    | IOPL
    | 1 << 14
    | 1 << 18
    | 1 << 21;

/// This vCPU's event record word at `field` (an offset in [`Events`]).
fn word(s: &State, field: usize) -> &'static AtomicU64 {
    lapic::event_word(s.vcpu, field)
}

#[derive(Clone, Copy, PartialEq)]
enum Next {
    /// M2 Part 2: an INIT (it outranks every other event and is masked by none).
    Init,
    Nmi,
    Interrupt(u64),
    /// L4a: an ExtINT at LINT0 (its vector comes from the PIC when taken).
    ExtInt,
    /// An event a shadow alone blocks.
    Step,
}
/// The event this boundary may take (Table 7-2), if any.
fn next(s: &State) -> Option<Next> {
    // One load of the pending word: 0 on a running vCPU with no NMI or INIT pending (W is never set while it runs, S only
    // with I). An NMI is seen exactly as before (its bit, while NMIs are not blocked); an INIT before anything else.
    let p = word(s, core::mem::offset_of!(Events, pending)).load(SeqCst);
    let nmi = p != 0 && {
        if p & pending::INIT != 0 {
            return Some(Next::Init);
        }
        p & pending::NMI != 0 && s.nmi_blocked == 0
    };
    // L4a: an ExtINT ignores the APIC's priority and comes before the IRR (QEMU's `apic_get_interrupt`).
    let interrupt = match s.cpu.rflags & IF {
        0 => None,
        _ if lapic::extint(s) => Some(Next::ExtInt),
        _ => lapic::deliverable(s).map(Next::Interrupt),
    };
    match (nmi, interrupt) {
        (false, None) => None,
        _ if s.cpu.mov_ss != 0 || s.sti_shadow != 0 => Some(Next::Step),
        (true, _) => Some(Next::Nmi),
        (false, i) => i,
    }
}

/// Perf chunk 22: [`take`] would take nothing at this boundary and no shadow step is owed (no event it may take, none a
/// shadow holds).
pub(super) fn none(s: &State) -> bool {
    next(s).is_none()
}

/// Perf chunk 15: an event is pending that would be taken at a boundary with RFLAGS.IF set and no shadow (an NMI not blocked,
/// the ExtINT or an APIC interrupt [`next`] takes): the resident's event-pending byte, which an inline STI reads. The common
/// case (no vector, ExtINT or unblocked NMI posted) is one relaxed look at the record's words: a post this misses rings the
/// doorbell after its store (the sender's order), whose IRQ is taken once generated code runs and writes the byte again.
/// Not seen here: a LAPIC timer expiry that is due but not yet polled, and reinject's backlog (both enter the IRR at the
/// next boundary's `lapic::poll`). Such an interrupt, with IF = 0 when it fell due, is taken at the first block exit after
/// the inline STI's next instruction rather than right after it: later than an interrupt already pending would be, which
/// the SDM permits for one recognised after the STI (the timer's expiry is asynchronous to the instruction stream).
/// Whether any LAPIC IRR or PIC LINT0 vector bit is pending (checked by inline MOV CR8 writes via `frame::IRR_ANY`).
pub(super) fn irr_any(s: &State) -> bool {
    use core::mem::offset_of;
    let w = |field: usize| word(s, field).load(core::sync::atomic::Ordering::Relaxed);
    let v = offset_of!(Events, vectors);
    (w(v) | w(v + 8) | w(v + 16) | w(v + 24) | w(offset_of!(Events, lint0))) != 0
}

pub(super) fn held(s: &State) -> bool {
    use core::mem::offset_of;
    let w = |field: usize| word(s, field).load(core::sync::atomic::Ordering::Relaxed);
    let v = offset_of!(Events, vectors);
    let nmi = s.nmi_blocked == 0 && w(offset_of!(Events, pending)) != 0;
    nmi || (w(v) | w(v + 8) | w(v + 16) | w(v + 24) | w(offset_of!(Events, lint0)) != 0
        && (lapic::extint(s) || super::hv::has_lazy_eoi(s.vcpu) || lapic::deliverable(s).is_some()))
}

/// Takes every event this boundary may take, delivering each (the handler's first instruction is a boundary too).
/// True when an event is pending that a shadow alone blocks: the caller runs exactly one instruction next.
pub(super) fn take(s: &mut State) -> bool {
    loop {
        let event = match next(s) {
            None => return false,
            Some(Next::Step) => return true,
            // M2 Part 2: the INIT state (an AP then waits for its SIPI), then the interpreter at the next pass of `find`'s
            // loop: the record is the trap test's ([`debug::INTERPRET`]), as after a transaction that made such a state.
            Some(Next::Init) => {
                super::startup::init(s);
                s.debug |= debug::INTERPRET;
                return false;
            }
            Some(Next::Nmi) => {
                // Its bit alone, while no INIT is pending: one sent since the look dropped the NMI and is taken first.
                if word(s, core::mem::offset_of!(Events, pending))
                    .fetch_update(SeqCst, SeqCst, natemu_abi::lapic::startup::nmi_taken)
                    .is_err()
                {
                    continue;
                }
                s.nmi_blocked = 1; // before delivery, and kept if it faults (SDM Vol.3 7.7.2; model A8)
                s.nmis += 1;
                2
            }
            Some(Next::Interrupt(v)) => {
                lapic::accept(s, v);
                s.interrupts += 1;
                // Keep the host watchdog's view current while warm guest code stays in EL0/EL1 without HVC exits.
                unsafe { write_record(&raw mut (*record()).interrupts, &s.interrupts) };
                v
            }
            Some(Next::ExtInt) => {
                s.interrupts += 1;
                unsafe { write_record(&raw mut (*record()).interrupts, &s.interrupts) };
                lapic::take_extint(s)
            }
        };
        let mid_string = s.mid_string != 0;
        deliver(
            s,
            Event::External {
                vector: event,
                mid_string,
            },
        );
        // S4: a frame store that met a data breakpoint traps before anything else at the handler's first boundary
        // (the caller takes it first; a delivery ended any shadow, so nothing holds it).
        if s.debug & debug::TRAP != 0 {
            return false;
        }
    }
}

/// An event the interpreter loop does not deliver ([`interpreted`]): the boot-time interpreter's typed stop names it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Undelivered {
    /// An NMI (not blocked).
    Nmi,
    /// With RFLAGS.IF: the local APIC's highest deliverable vector (left in the IRR).
    Interrupt(u64),
    /// With RFLAGS.IF: the ExtINT at LINT0 (not acknowledged: the PIC keeps it).
    ExtInt,
}

/// M2 Part 2: the interpreter loop's event point (boot-interpreter plan section 5), for `interpret::events` at every
/// boundary in interpreted state, before its instruction and after the steps of `find`'s prologue that come before
/// events there (the I/O checkpoint, the invalidations, the LAPIC poll, the debug state).
///
/// Contract: a pending INIT is taken here ([`super::startup::init`]: the INIT state; an AP then waits for its SIPI and
/// leaves with the SIPI's state, the BSP at the reset vector), and the boundary of that new state is then looked at as
/// any other. `None`: nothing to stop for; the caller goes on with the instruction at the bank's state, which may be a
/// new one, so it reads its mode and CS again.
/// Nothing else is taken or acknowledged: `Some` names the event that would be delivered at this boundary (an NMI not
/// blocked; with RFLAGS.IF, the ExtINT at LINT0 or the APIC's highest deliverable vector, Table 7-2's order), left
/// pending for the caller's typed stop (no event is delivered in interpreted modes). Shadows are not consulted (the MOV
/// SS shadow is ignored there, and STI is not interpreted). A fixed vector can be in the IRR of a vCPU started by a SIPI
/// (a send that raced its INIT, `lapic::init_reset`): it is reported only once software enables the APIC, as delivery.
/// Interpreted HLT may wait in [`park`]: an INIT ends it (this point then takes it), an NMI or an enabled interrupt ends it
/// for the typed stop, a SIPI does not (it changes nothing in a vCPU that is neither INIT-pending nor waiting).
pub(super) fn interpreted(s: &mut State) -> Option<Undelivered> {
    let mut p = word(s, core::mem::offset_of!(Events, pending)).load(SeqCst);
    if p & pending::INIT != 0 {
        // The boundary after the INIT state or the SIPI's start (no instruction between) looks again: an NMI held through
        // the wait, or sent since, is the first event there (initsipi_model A1, J5).
        super::startup::init(s);
        p = word(s, core::mem::offset_of!(Events, pending)).load(SeqCst);
    }
    if p & pending::NMI != 0 && s.nmi_blocked == 0 {
        return Some(Undelivered::Nmi);
    }
    match s.cpu.rflags & IF {
        0 => None,
        _ if lapic::extint(s) => Some(Undelivered::ExtInt),
        _ => lapic::deliverable(s).map(Undelivered::Interrupt),
    }
}

/// CLI, STI, POPF, HLT (its check: the park follows the commit, [`park`]) and the test drivers' event hook, after the
/// common #UD (LOCK) check. 64-bit mode, no VME/PVI in the profile (CR4.VME, PVI stay 0): CLI and STI at CPL > IOPL are
/// #GP(0); HLT at CPL > 0 is #GP(0).
pub(super) fn transaction(s: &mut State, i: System) -> Result<(), Exception> {
    let (cpl, iopl) = (s.cpu.cpl, s.cpu.rflags >> 12 & 3);
    match i.kind {
        system::CLI | system::STI if cpl > iopl => Err(GP),
        system::CLI => {
            s.cpu.rflags &= !IF;
            Ok(())
        }
        system::STI => {
            // The shadow only when STI sets IF (SDM Vol.3 7.8.1); it replaces a shadow this STI runs in.
            if s.cpu.rflags & IF == 0 {
                s.sti_shadow = 1;
            }
            s.cpu.rflags |= IF;
            Ok(())
        }
        system::HLT if cpl != 0 => Err(GP),
        system::HLT | system::EVENT_HOOK => Ok(()),
        system::POPF => popf(s, i),
        _ => halt(s, stop::BAD_REPLY),
    }
}

/// POPF/POPFQ (SDM Vol.2 POPF, 64-bit mode, VM = 0; POPFD from 32-bit code, ESP wrapping, M2 task 3b): pops 8 bytes (4
/// in 32-bit code, 2 with a 66 prefix) at RSP (#SS(0) non-canonical or across 4 GiB,
/// #PF, #AC at CPL 3) and writes the flags the CPL allows: at CPL 0 every flag of [`POPF_FLAGS`]; above CPL 0 not IOPL,
/// and not IF when CPL > IOPL (both stay as they were, no fault). RF, VM, VIF and VIP are unaffected (RF then ends with
/// the instruction, `commit`). A TF it sets takes effect after the next instruction (S4: `find` reads TF at each start).
fn popf(s: &mut State, i: System) -> Result<(), Exception> {
    let n = i.size as usize;
    let rsp = s.cpu.gpr[4];
    let mut b = [0u8; 8];
    linear(s, rsp, &mut b[..n], false, false, [12, 0, 0])?;
    let mut mask = if n == 2 {
        POPF_FLAGS & 0xffff
    } else {
        POPF_FLAGS
    };
    if s.cpu.cpl > 0 {
        mask &= !IOPL;
        if s.cpu.cpl > s.cpu.rflags >> 12 & 3 {
            mask &= !IF;
        }
    }
    s.cpu.rflags = s.cpu.rflags & !mask | u64::from_le_bytes(b) & mask | 2;
    s.cpu.gpr[4] = super::segments::wrap(&s.cpu, rsp.wrapping_add(n as u64));
    Ok(())
}

/// BT/BTS/BTR/BTC with a memory operand under alignment checking or data breakpoints (fexc cut it for the
/// operand-unit precheck). LOCK BT is #UD. The operand at EA (and, for a register
/// bit offset, the operand-sized unit EA + size * (offset >> log2(bits)) it selects, which has EA's alignment) must be
/// aligned to its size: #AC(0) when it is not and that unit is canonical (a non-canonical one is the step's #GP/#SS, which
/// comes first). Otherwise `Ok`: the caller steps the instruction compiled without the cut.
pub(super) fn bit_test(s: &mut State, i: System) -> Result<(), Exception> {
    if i.lock != 0 && i.cr == 0 {
        return Err(UD);
    }
    let size = u64::from(i.size);
    let mut operand = i;
    if i.reg != system::NO_REG {
        let r = s.cpu.gpr[i.reg as usize];
        let offset = match size {
            2 => r as i16 as i64,
            4 => r as i32 as i64,
            _ => r as i64,
        };
        operand.disp = operand
            .disp
            .wrapping_add((offset >> (size * 8).trailing_zeros()).wrapping_mul(size as i64));
    }
    let unit = super::segments::address(&s.cpu, &operand, size, i.cr != 0)?;
    // S4: the complete operand-sized unit meets data breakpoints. The following native step now accesses that same
    // unit; duplicate hit bits are harmless and a fault suppresses the pending data-breakpoint trap.
    super::watch::access(s, unit, size, i.cr != 0);
    if s.cpu.alignment_check()
        && unit & (size - 1) != 0
        && !super::segments::operand_range(&operand).outside(&s.cpu, unit, size)
    {
        return Err([17, 0, 0]);
    }
    Ok(())
}

/// HLT (committed: RIP is past it): parks in `wfi` until an event can be taken, which the caller then delivers (its
/// frame holds the RIP after the HLT). Each wake acknowledges every pending doorbell (IRQs stay masked at EL1; a pending
/// one still ends `wfi`) and takes this vCPU's invalidations. The host's end request stops the vCPU `halted` here.
pub(super) fn park(s: &mut State) {
    let p = crate::perf::enter(crate::perf::HALTED);
    // A stop a doorbell asked for while this vCPU ran to its HLT is served here, at the boundary after the HLT.
    served(s);
    unsafe { write_record(record(), s) };
    let halted = word(s, core::mem::offset_of!(Events, halted));
    let posts = word(s, core::mem::offset_of!(Events, posts));
    // Perf chunk 14 (`perf` resident only): the wake latency, from the first post after this point (`Events::rung`).
    let rung = word(s, core::mem::offset_of!(Events, rung));
    if crate::perf::ON {
        rung.store(0, SeqCst);
    }
    let (mut parked, mut woke, mut deadline) = (false, false, u64::MAX);
    let mut polled = None;
    // The re-armable mailbox ([`Wake`]): halted with IF = 0 in translated code, an AP also watches it.
    let watch = wake().mailbox != 0 && s.cpu.rflags & IF == 0 && s.cpu.interpreted_mode().is_none();
    let prev = cache::barrier_leave_wait(s);
    let low_cr3_t0 = cache::low_cr3_now();
    loop {
        doorbells(s);
        // Drain the wake before checking its work: the opposite order can consume an I/O
        // kick after the checkpoint and then sleep with an unacknowledged window pending.
        super::io_checkpoint(s);
        take_invalidations(s);
        // X3: the posts seen are counted before the look, so a post after it shows as unseen (senders count after the bit).
        let seen = posts.load(SeqCst);
        lapic::poll(s);
        if next(s).is_some() {
            break;
        }
        if watch && rearm_watch(s, true) {
            break;
        }
        // X3: armed, its own LAPIC timer wakes it (the host does not end it then).
        let wakes = lapic::can_wake(s);
        halted.store(
            if wakes { 2 } else { 1 } | seen << natemu_abi::execution::cache::HALTED_SEEN_SHIFT,
            SeqCst,
        );
        if !wakes && word(s, core::mem::offset_of!(Events, end)).load(SeqCst) != 0 {
            // A Wakeup written before the host's decision to end (by a vCPU that then halted) is still served, as in
            // `wait_mailbox` (review N2).
            if watch && rearm_watch(s, false) {
                break;
            }
            // A peer's post may land between `next` and the load of `end`: look once more before ending.
            if next(s).is_some() {
                break;
            }
            halt(s, stop::HALTED)
        }
        if !parked {
            parked = true;
            s.halts += 1; // it waits: an event it could take at once never parks it
            // A sleeping resident publishes nothing else before the host may end it: keep its count current.
            unsafe { write_record(&raw mut (*record()).halts, &s.halts) };
        }
        // L5: `wfi`, woken on time for the timer's next expiry.
        deadline = lapic::deadline();
        // Halt polling: the first wait of this halt spins for its wake before it sleeps; the later ones (after the
        // timer's early wakes, or a doorbell that brought nothing to take) only sleep.
        // A halt that waits again was not ended by what the poll caught: it is judged by its whole length (one that
        // still ends inside the window then counts as a short sleep and widens it, which only favours polling).
        if let Some((_, caught)) = &mut polled {
            *caught = false;
            super::io_halt_wait(s, 0);
        } else {
            polled = Some((lapic::now(), super::io_halt_wait(s, s.halt_poll)));
        }
        if crate::perf::ON && !woke {
            let r = rung.load(SeqCst);
            if r != 0 {
                woke = true;
                crate::perf::wake(crate::perf::POST_WAKE, lapic::now().saturating_sub(r));
            }
        }
    }
    if crate::perf::ON && parked {
        let (r, t) = (rung.load(SeqCst), lapic::now());
        if r != 0 {
            crate::perf::wake(crate::perf::POST_RUN, t.saturating_sub(r));
        } else if deadline <= t {
            crate::perf::wake(crate::perf::TIMER_RUN, t - deadline);
        }
    }
    // The next halt's poll window, from how long this one lasted. In the state record: it lasts across resident entries.
    if let Some((since, caught)) = polled {
        s.halt_poll = lapic::poll_next(s, s.halt_poll, caught, lapic::now().saturating_sub(since));
    }
    halted.store(0, SeqCst);
    cache::low_cr3_paused(cache::low_cr3_now().saturating_sub(low_cr3_t0));
    cache::barrier_return_wait(s, prev);
    crate::perf::leave(p);
}

/// The vCPU's re-armable mailbox record ([`WAKE_VA`]).
fn wake() -> &'static mut Wake {
    // SAFETY: this vCPU's own page, mapped at WAKE_VA; the host writes it only before the vCPU first runs.
    unsafe { &mut *(WAKE_VA as *mut Wake) }
}

/// A command in the mailbox at `gpa` for this vCPU (its APIC ID: the vCPU number, L2).
enum Command {
    Nothing,
    /// Wakeup: the mailbox's head word as read, and the vector (read after the command, acquire).
    Wake(u64, u64),
    /// Test: the head word as read.
    Test(u64),
}
fn command(s: &State, gpa: u64) -> Command {
    let Some(p) = guest_ram().range(gpa, 16) else {
        return Command::Nothing;
    };
    // SAFETY: aligned loads of guest RAM through the resident's alias.
    let head = unsafe { AtomicU64::from_ptr(p.cast()) }.load(SeqCst);
    if head >> 32 != s.vcpu {
        return Command::Nothing;
    }
    match head & 0xffff {
        mailbox::WAKEUP => {
            Command::Wake(head, unsafe { core::ptr::read_volatile(p.add(mailbox::VECTOR as usize).cast::<u64>()) })
        }
        mailbox::TEST => Command::Test(head),
        _ => Command::Nothing,
    }
}
/// The acknowledgement of the command read as `head`: its command field to Noop, only if the head is still that word
/// (review N1: a late store must not erase the OS's next command), through the alias with the code-write protocol (peers'
/// marks: other waiting APs).
fn acknowledge_command(s: &mut State, gpa: u64, head: u64) {
    let p = guest_ram().range(gpa, 16).unwrap();
    if cache::translated(gpa) {
        cache::written(gpa);
        s.invalidations += 1;
    }
    let _ = unsafe { AtomicU64::from_ptr(p.cast()) }.compare_exchange(head, head & !0xffff, SeqCst, SeqCst);
    cache::rechecked(gpa);
}
/// The re-armed watch of a halted AP: mark the mailbox page (`mark`: a later store rings this vCPU) when `marking`,
/// then read it, as `wait_mailbox` does. A Test is acknowledged and the page marked and read again (the acknowledgement's
/// store drops the mark). True for a Wakeup: its vector is noted for the next boundary ([`rewake_due`]), through the trap
/// test ([`debug::INTERPRET`]), as after an INIT.
fn rearm_watch(s: &mut State, marking: bool) -> bool {
    let gpa = wake().mailbox;
    loop {
        if marking {
            super::mark(s, gpa);
        }
        match command(s, gpa) {
            Command::Nothing => return false,
            Command::Test(head) => {
                acknowledge_command(s, gpa, head);
                wake().tests += 1;
            }
            Command::Wake(_, vector) => {
                wake().vector = vector;
                s.debug |= debug::INTERPRET;
                return true;
            }
        }
    }
}
/// At the boundary after a re-armed Wakeup ([`rearm_watch`]; the trap test, before the interpreter's look): the AP
/// restarts as firmware that takes an offline CPU back would. An INIT pending first wins (it is taken next; the Wakeup
/// is left unacknowledged). Else INIT's reset (`startup::reset`: the architectural state, the local APIC, every shadow
/// and link), the wake state the AP first had (`Wake::cpu`; the host's per-run FP fields kept) at the vector, a global
/// flush, then the acknowledgement of the Wakeup if it is still there.
pub(super) fn rewake_due(s: &mut State) {
    let w = wake();
    if w.vector == 0 {
        return;
    }
    let vector = core::mem::take(&mut w.vector);
    if super::startup::init_pending(s) {
        return;
    }
    let (no_afp, accurate_fp) = (s.cpu.no_afp, s.cpu.accurate_fp);
    super::startup::reset(s);
    s.cpu = wake().cpu;
    (s.cpu.rip, s.cpu.no_afp, s.cpu.accurate_fp) = (vector, no_afp, accurate_fp);
    super::tlb(s, true);
    wake().rearms += 1;
    let gpa = wake().mailbox;
    if let Command::Wake(head, _) = command(s, gpa) {
        acknowledge_command(s, gpa, head);
    }
}
/// Doorbells that woke a waiting vCPU count as one stop taken at a resident entry (the others merged into it): the host's
/// kickers wait for one, so it is made visible at once.
pub(super) fn doorbells(s: &mut State) {
    let n = acknowledge();
    if n > 0 {
        taken(s);
        (s.stops_resident, s.merged) = (s.stops_resident + 1, s.merged + n - 1);
        unsafe { write_record(record(), s) };
    }
}

/// X4: an AP in the firmware's waiting state (`State::mailbox`), before it ever runs: the responder of the ACPI
/// multiprocessor wakeup mailbox, version 0 (ACPI 6.5 5.2.12.19). The OS writes the APIC ID and the wakeup vector, then
/// the command (Linux: a release store, `acpi_wakeup_cpu`). The AP whose APIC ID (= its vCPU number, L2) matches a
/// Wakeup command caches the vector, then clears the command to Noop as its acknowledgement and starts at the vector in
/// its bank's state, the firmware's (long mode, paging with the vector's page identity mapped, flat selectors, IF = 0:
/// the host's); any other ID or command is ignored, and the mailbox is never looked at again (one wakeup per AP).
///
/// **The wait** is the code cache's own write watch: the AP marks the mailbox page as holding its translations
/// ([`super::mark`]: no vCPU keeps a writable shadow of it once that returns), so any later guest store to the page
/// faults in its writer's resident, which posts the page to the AP and rings its doorbell (`cache::written`) before the
/// store completes; the AP sleeps in `wfi` (no host exit with the in-kernel GIC) and, on each doorbell, drains, marks
/// the page again and reads the mailbox. A store made before a mark is seen by the read after it, one made after rings
/// the AP: no wake-up is lost and nothing polls. (Measured alternative: `ldaxr` + `wfe`, the exclusive monitor's wake,
/// does not sleep under HVF: `wfe` returned about every 0.8 us.) While waiting the vCPU is idle for the watchdog and the
/// host's end rule (`Events::halted` state 1, every post seen: no post wakes it, the APIC's events stay pending for
/// after the wakeup); the host's end request is read before the mailbox, so a command written before the decision to
/// end (by a vCPU that then halted) is still served.
///
/// M2 Part 2: an INIT ends the wait (false: the caller takes it, [`super::startup::init`]): it is looked at after the posts
/// seen are read and before `halted` is published (an AP with an INIT pending never looks idle), and once more after the
/// end request is read (initsipi_model: the INIT a peer sent before the host's decision is taken, not ended). True: woken.
pub(super) fn wait_mailbox(s: &mut State) -> bool {
    let from = crate::perf::enter(crate::perf::MAILBOX);
    let gpa = s.mailbox;
    let Some(p) = guest_ram().range(gpa, 16).filter(|_| gpa % 4096 == 0) else {
        halt(s, stop::UNSUPPORTED_MODE)
    };
    let (halted, posts, end) = (
        word(s, core::mem::offset_of!(Events, halted)),
        word(s, core::mem::offset_of!(Events, posts)),
        word(s, core::mem::offset_of!(Events, end)),
    );
    let prev = cache::barrier_leave_wait(s);
    loop {
        doorbells(s);
        // As in HLT, never consume the only I/O wake after checking the window request.
        super::io_checkpoint(s);
        take_invalidations(s);
        let seen = posts.load(SeqCst);
        if super::startup::init_pending(s) {
            cache::barrier_return_wait(s, prev);
            crate::perf::leave(from);
            return false;
        }
        halted.store(
            1 | seen << natemu_abi::execution::cache::HALTED_SEEN_SHIFT,
            SeqCst,
        );
        let ending = end.load(SeqCst) != 0;
        if ending && super::startup::init_pending(s) {
            cache::barrier_return_wait(s, prev);
            crate::perf::leave(from);
            return false;
        }
        // The re-mark's cost (the review's item): it may spin until a writer that holds a writable shadow of the page
        // drops it (a writer in the host answers only when it next enters the VM); each such writer drops the page's
        // writable shadows, or all its shadows when its reverse map or drop slots fall short (docs/writable-drop.md;
        // `State::shootdowns` counts the writers asked).
        let t0 = ticks();
        super::mark(s, gpa);
        s.mailbox_mark_ticks += ticks() - t0;
        // SAFETY: aligned loads of guest RAM through the resident's alias; the vector after the command (acquire).
        let head = unsafe { AtomicU64::from_ptr(p.cast()) }.load(SeqCst);
        if head & 0xffff == mailbox::TEST && head >> 32 == s.vcpu {
            // Version 1's Test (review N6): acknowledged, the AP still waiting; the page is marked again next pass.
            acknowledge_command(s, gpa, head);
            wake().tests += 1;
            continue;
        }
        if head & 0xffff == mailbox::WAKEUP && head >> 32 == s.vcpu {
            // ORDER (an invariant held by this code, checked by inspection; no test can see it, since the OS may write
            // the vector again only after the acknowledgement, and `run_x4.py`'s probe of that window rarely lands in
            // it): the vector is read here, before the acknowledgement's store below (ACPI 6.5 5.2.12.19: the firmware
            // "must cache the content in the mailbox which might be used later before clear the command").
            s.cpu.rip =
                unsafe { core::ptr::read_volatile(p.add(mailbox::VECTOR as usize).cast::<u64>()) };
            (s.mailbox, s.mailbox_acked) = (0, ticks());
            halted.store(0, SeqCst); // running before the OS can see the acknowledgement (the host's end rule)
            cache::barrier_return_wait(s, prev);
            // The acknowledgement, a store through the alias with the code-write protocol (peers' marks: other waiting APs).
            if cache::translated(gpa) {
                cache::written(gpa);
                s.invalidations += 1;
            }
            unsafe { core::sync::atomic::AtomicU16::from_ptr(p.cast()) }.store(0, SeqCst);
            cache::rechecked(gpa);
            crate::perf::leave(from);
            return true;
        }
        if ending {
            halt(s, stop::HALTED)
        }
        s.mailbox_wakes += 1;
        // Waits for an interrupt (masked at EL1: it only wakes the PE); a sample bell alone does not end it.
        crate::bell::wfi();
    }
}

/// Acknowledges and ends every pending doorbell (ICC_IAR1_EL1 until it reads a spurious INTID, ICC_EOIR1_EL1 each);
/// how many there were. ISR_EL1.I ends the loop first when no IRQ is signalled: under HVF's GIC each ICC access traps
/// (about 1.2 us, measured: io-benchmarks.md "Shorter depth-1 path"), ISR_EL1 does not, so a wake by one doorbell
/// costs two traps, not three. A doorbell ISR_EL1 misses stays pending: it ends the next `wfi` at once, or interrupts
/// generated code (`interrupted`), so none is lost. EL0 sampler (`profile` builds): an INTID a wait's bell test already
/// acknowledged comes first, and a sample bell is ended and counted as taken in a wait, never as a doorbell (no stop, no
/// wake): `natemu_abi::sample::next`, which without the feature is the plain loop.
fn acknowledge() -> u64 {
    let mut any = 0;
    while let Some(intid) = natemu_abi::sample::next(&mut crate::bell::Gic, &mut crate::bell::Bells) {
        // L5: a timer IRQ before its expiry (a halted vCPU's early wake, `lapic::wait`) is no stop and no counted IRQ.
        let counted = intid != lapic::TIMER_PPI || lapic::timer_irq();
        unsafe { asm!("msr S3_0_C12_C12_1, {i}", "isb", i = in(reg) intid) };
        if !counted {
            continue;
        }
        any += 1;
        let c = cache::control();
        c.irqs += 1;
        c.irq_sgis += u64::from(intid < 16);
    }
    any
}
