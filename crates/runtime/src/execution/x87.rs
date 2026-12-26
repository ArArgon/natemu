//! x87 transactions (I6), on FEX's reduced-precision state in the guest-state page (`frame::X87_*`): ST(i) as doubles,
//! TOP, C0..C3, the abridged tag word, FEX's IE byte and the x87 exception word (FPSR order, SF in bit 6); FCW is the
//! bank's ([`Cpu::fcw`], written into the page at every block entry). FNINIT, FNCLEX, FLDCW, FLDENV/FNSTENV, FRSTOR/FNSAVE,
//! FLD/FSTP m80, FBLD/FBSTP m80bcd and the 287 no-ops (FNENI/FNDISI/FNSETPM) run here; every other admitted x87 form is generated code. Gating (SDM Vol.3 Table 2-2): #NM under
//! CR0.EM or CR0.TS before anything else (translation cuts gated forms as [`system::X87_GATED`]). Unmasked exceptions (I5c):
//! FCW's masks key the code (`Cpu::code_context`); an instruction's unmasked exception sets its flags (ES and B follow,
//! [`fsw_summary`]) and #MF is due at the next waiting instruction (SDM Vol.1 8.6, 8.7.1): generated code checks at each
//! one, the waiting transactions here ([`pending`]). Not modelled: the last instruction and data pointers and opcode
//! (stored as 0). 80-bit values are rounded to doubles on the way in (by FCW.RC) and widened exactly on the way out: the
//! reduced-precision deviation (plan I6).
use super::segments::{Exception, address, linear, operand_range};
use super::*;

use natemu_abi::x87::{BCD_INDEFINITE, bcd_f80, f80_bcd, from_f80, to_f80};

const NM: Exception = [7, 0, 0];
const FSW_SF: u64 = 1 << 6;
const FSW_IE: u64 = 1;

/// The guest-state page through the resident's EL1 alias.
fn page(at: u32) -> *mut u8 {
    // SAFETY (callers): FRAME_VA maps the vCPU's frame page; every x87 field lies inside it (abi layout test).
    (FRAME_VA as *mut u8).wrapping_add(at as usize)
}
fn get8(at: u32) -> u64 {
    unsafe { u64::from(page(at).read_volatile()) }
}
fn set8(at: u32, v: u64) {
    unsafe { page(at).write_volatile(v as u8) }
}
fn get32(at: u32) -> u64 {
    unsafe { u64::from((page(at) as *mut u32).read_volatile()) }
}
fn set32(at: u32, v: u64) {
    unsafe { (page(at) as *mut u32).write_volatile(v as u32) }
}
pub(super) fn top() -> u64 {
    get8(frame::X87_TOP) & 7
}
/// FCW's rounding and precision control are to nearest and 64 bits: what a unit compiled for a guess takes for granted.
pub(super) fn standard_control() -> bool {
    get8(frame::X87_FCW + 1) & 15 == 3
}
/// x87 runs in 80 bits (accurate mode): the page's registers are 80-bit values, else doubles.
pub(super) fn eighty() -> bool {
    // SAFETY: the record is this vCPU's; the mode is set before its first block and never changes.
    unsafe { natemu_abi::execution::x87_80_key((*record()).cpu.accurate_fp) != 0 }
}
/// Physical register `r` in the 80-bit format: (significand, sign and exponent).
pub(super) fn f80(r: u64) -> (u64, u16) {
    if !eighty() {
        return to_f80(mm(r));
    }
    let at = page(frame::X87_MM + 16 * (r as u32 & 7));
    unsafe { ((at as *mut u64).read_volatile(), (at.add(8) as *mut u16).read_volatile()) }
}
/// Writes physical register `r`; a double is rounded by `rc` (FCW.RC).
pub(super) fn set_f80(r: u64, (mant, se): (u64, u16), rc: u64) {
    if !eighty() {
        return set_mm(r, from_f80(mant, se, rc));
    }
    let at = page(frame::X87_MM + 16 * (r as u32 & 7));
    unsafe {
        (at as *mut u64).write_volatile(mant);
        (at.add(8) as *mut u64).write_volatile(u64::from(se));
    }
}
/// The QNaN floating-point indefinite.
const INDEFINITE80: (u64, u16) = (0xc000_0000_0000_0000, 0xffff);
/// Physical register `r`'s low 64 bits (an MMX register).
pub(super) fn mm(r: u64) -> u64 {
    unsafe { (page(frame::X87_MM + 16 * (r as u32 & 7)) as *mut u64).read_volatile() }
}
pub(super) fn set_mm(r: u64, v: u64) {
    forget_integer();
    unsafe { (page(frame::X87_MM + 16 * (r as u32 & 7)) as *mut u64).write_volatile(v) }
}
/// The abridged tag byte (bit i: physical register i is not empty; FXSAVE's FTW field) and its write (I5b).
pub(super) fn abridged() -> u64 {
    get8(frame::X87_FTW)
}
pub(super) fn set_abridged(v: u64) {
    set8(frame::X87_FTW, v & 0xff)
}
/// Complete a successful MMX instruction without changing its physical registers or other x87 status.
pub(super) fn enter_mmx() {
    set8(frame::X87_TOP, 0);
    set_abridged(0xff);
}
fn valid(r: u64) -> bool {
    get8(frame::X87_FTW) >> (r & 7) & 1 != 0
}
fn set_valid(r: u64, on: bool) {
    let ftw = get8(frame::X87_FTW) & !(1 << (r & 7));
    set8(frame::X87_FTW, ftw | u64::from(on) << (r & 7));
}

/// FSW from the page under `fcw`: TOP, C0..C3, the exception flags (FEX's IE byte, the exception word in FPSR order and SF)
/// and ES and B from them and FCW's masks (I5c).
pub(super) fn fsw(fcw: u64) -> u64 {
    let x = get32(frame::X87_EXCEPTIONS);
    let flags = get8(frame::X87_IE) & 1
        | (get8(frame::X87_PE) & 1) << 5
        | (get8(frame::X87_SF) & 1) << 6
        | x & 1
        | (x >> 7 & 1) << 1
        | (x >> 1 & 0xf) << 2
        | x & FSW_SF;
    flags
        | fsw_summary(flags, fcw)
        | top() << 11
        | (get8(frame::X87_C0) & 1) << 8
        | (get8(frame::X87_C1) & 1) << 9
        | (get8(frame::X87_C2) & 1) << 10
        | (get8(frame::X87_C3) & 1) << 14
}
/// Writes FSW's TOP, condition codes and exception flags (bits 6:0; ES and B follow from the masks) into the page.
pub(super) fn set_fsw(v: u64) {
    forget_integer();
    set8(frame::X87_TOP, v >> 11 & 7);
    for (at, bit) in [
        (frame::X87_C0, 8),
        (frame::X87_C1, 9),
        (frame::X87_C2, 10),
        (frame::X87_C3, 14),
    ] {
        set8(at, v >> bit & 1);
    }
    set8(frame::X87_IE, 0);
    set8(frame::X87_PE, 0);
    set8(frame::X87_SF, 0);
    set32(
        frame::X87_EXCEPTIONS,
        v & 1 | (v >> 1 & 1) << 7 | (v >> 2 & 0xf) << 1 | v & FSW_SF,
    );
}
/// M2 task 4, lazy x87 flags (tools/fexc/shim/fexc_hook.h): at a bank inside an x87 run, the run's flags that are not in the
/// exception word yet. They are in FPSR; when the interrupted instruction saved FPSR's flags before its own floating-point
/// ops (the pending byte with bit 5 set: a store that converts first, an instruction with a stack check), the saved ones
/// count and its own are dropped with it.
pub(super) fn fold_run(fpsr: u64) {
    let held = get8(frame::X87_PENDING);
    let flags = if held & 0x20 != 0 { held } else { fpsr } & 0x9f;
    set32(frame::X87_EXCEPTIONS, get32(frame::X87_EXCEPTIONS) | flags);
}
/// M2 task 4: the x87 stack state at a fault point of an instruction before which generated code wrote nothing of it
/// ([`natemu_abi::code_object::X87Map`]): the registers still in host registers, TOP and the tag byte, into the page.
/// (A map that changes nothing leaves the kept integer: its FISTP m64, faulting again in its second run, is not a pair's
/// site, so nothing would keep the integer anew.)
pub(super) fn rebuild(map: &natemu_abi::code_object::X87Map, f: &NativeFrame) {
    let eighty = eighty();
    let before = (top(), abridged(), [0, 1, 2, 3, 4, 5, 6, 7].map(mm));
    for (r, &v) in map.reg.iter().enumerate() {
        if let Some(q) = f.q.get(v as usize) {
            let half = |i: usize| u64::from_le_bytes(q[i..i + 8].try_into().unwrap());
            unsafe { (page(frame::X87_MM + 16 * r as u32) as *mut u64).write_volatile(half(0)) }
            if eighty {
                unsafe { (page(frame::X87_MM + 16 * r as u32 + 8) as *mut u64).write_volatile(half(8) & 0xffff) }
            }
        }
    }
    set8(frame::X87_TOP, u64::from(map.top));
    set_abridged(u64::from(map.tags));
    if before != (top(), abridged(), [0, 1, 2, 3, 4, 5, 6, 7].map(mm)) {
        forget_integer();
    }
}
/// M2 task 4 ([`frame::X87_INT`]): the integer a faulting FISTP m64 at `rip` was storing under the address space `cr3`,
/// with ST(0)'s bits as they are.
pub(super) fn keep_integer(rip: u64, integer: u64, cr3: u64) {
    let st0 = mm(top());
    for (at, v) in [
        (frame::X87_INT, integer),
        (frame::X87_INT_ST0, st0),
        (frame::X87_INT_CR3, cr3),
        (frame::X87_INT_KEPT_RIP, rip),
        (frame::X87_INT_RIP, rip),
    ] {
        unsafe { (page(at) as *mut u64).write_volatile(v) }
    }
}
/// The kept integer is dropped: the x87 register file is being written by the resident (a transaction, a restore, a
/// helper), so ST(0) is no longer the register the faulting FISTP m64 left.
pub(super) fn forget_integer() {
    for at in [frame::X87_INT_RIP, frame::X87_INT_KEPT_RIP] {
        unsafe { (page(at) as *mut u64).write_volatile(0) }
    }
}
fn get64(at: u32) -> u64 {
    unsafe { (page(at) as *const u64).read_volatile() }
}
fn set64(at: u32, v: u64) {
    unsafe { (page(at) as *mut u64).write_volatile(v) }
}
/// The entry, if there is one under `cr3` ([`frame::x87_int_kept`]: not one generated code used or cleared) and ST(0) is
/// still its double: the integer ST(0) stands for.
pub(super) fn kept_integer(cr3: u64) -> Option<u64> {
    // (80-bit x87: ST(0) holds every integer itself.)
    (!eighty() && frame::x87_int_kept(
        get64(frame::X87_INT_KEPT_RIP),
        get64(frame::X87_INT_CR3),
        get64(frame::X87_INT_RIP),
        cr3,
    ) && valid(top())
        && mm(top()) == get64(frame::X87_INT_ST0))
    .then(|| get64(frame::X87_INT))
}
/// CR3 goes from `old` to `new`: an entry gone under `old` is dropped; the kept integer is another address space's unless
/// its CR3 is the new one ([`frame::x87_int_live`]).
pub(super) fn address_space(old: u64, new: u64) {
    let (rip, cr3) = (get64(frame::X87_INT_KEPT_RIP), get64(frame::X87_INT_CR3));
    if !frame::x87_int_kept(rip, cr3, get64(frame::X87_INT_RIP), old) {
        return forget_integer();
    }
    set64(frame::X87_INT_RIP, frame::x87_int_live(rip, cr3, new));
}
/// The review of the kept integer: the entry lives through a save and restore of the x87 registers between the fault and
/// the FISTP m64's second run (the fault sleeps and another task runs, the task moves to another vCPU, a signal is
/// delivered on the way back, the kernel uses the FPU: `kernel_fpu_begin`). The save image holds ST(0) as the integer
/// itself (the 80-bit format holds every 64-bit integer: what hardware's image holds; [`super::xsave`]), and a restore
/// whose ST(0) is such an integer, one that no double holds, makes the entry again, here: for the register's double as
/// restored, and for the RIP and address space of the next return to CPL 3 ([`bind_integer`]), which the kernel makes
/// right after it restores a task's registers. A program that restores such an image itself and does not return to a
/// FISTP m64 leaves an entry for an RIP it is not at: as any stale entry, it can only give an integer that converts to
/// exactly the double in ST(0).
pub(super) fn restored_integer(integer: u64) {
    if eighty() {
        return;
    }
    set64(frame::X87_INT, integer);
    set64(frame::X87_INT_ST0, mm(top()));
    set64(frame::X87_INT_CR3, frame::X87_INT_UNBOUND);
    set64(frame::X87_INT_KEPT_RIP, frame::X87_INT_UNBOUND);
    set64(frame::X87_INT_RIP, 0);
}
/// A system instruction went to CPL 3 at `rip` under `cr3`: a restored entry is for that instruction.
#[inline(always)]
pub(super) fn bind_integer(rip: u64, cr3: u64) {
    if get64(frame::X87_INT_KEPT_RIP) == frame::X87_INT_UNBOUND {
        set64(frame::X87_INT_CR3, cr3);
        set64(frame::X87_INT_KEPT_RIP, rip);
        set64(frame::X87_INT_RIP, rip);
    }
}
/// The full tag word (SDM Vol.1 8.1.7): 11 empty, else from the double: 01 zero, 10 NaN or infinity, 00 valid (a denormal
/// double is a normal 80-bit value).
pub(super) fn ftw() -> u64 {
    (0..8).fold(0, |t, r| {
        let (m, se) = f80(r);
        let tag = if !valid(r) {
            3
        } else if m == 0 && se & 0x7fff == 0 {
            1
        } else if se & 0x7fff == 0x7fff || m >> 63 == 0 {
            2
        } else {
            0
        };
        t | tag << (2 * r)
    })
}

/// A register as `f80.c` has it, and what a helper instruction reads and does (its `effect`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Reg {
    m: u64,
    s: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Effect {
    st0: Reg,
    st1: Reg,
    valid0: bool,
    valid1: bool,
    free: bool,
    write0: bool,
    write1: bool,
    pop: bool,
    push: bool,
    c: [i8; 4],
    pushed: Reg,
    flags: u32,
}
unsafe extern "C" {
    fn natemu_f80_helper(function: u32, fcw: u32, e: *mut Effect) -> u32;
    fn natemu_f80_op(function: u32, fcw: u32, a: *const Reg, b: *const Reg, out: *mut Reg) -> u32;
}
/// `svc #F80`: the operation `function` of tools/fexc/shim/f80.S on `a` and `b`; its flags go into the exception word.
pub(super) fn operation(function: u64, fcw: u64, a: u128, b: u128) -> u128 {
    let reg = |v: u128| Reg { m: v as u64, s: (v >> 64) as u64 & 0xffff };
    let mut out = Reg::default();
    // SAFETY: plain C over the structures given.
    let flags = unsafe { natemu_f80_op(function as u32, fcw as u32, &reg(a), &reg(b), &mut out) };
    set32(frame::X87_EXCEPTIONS, get32(frame::X87_EXCEPTIONS) | u64::from(flags));
    u128::from(out.m) | u128::from(out.s) << 64
}

/// I6b: the helper instruction D9 `function` (`svc #X87`, [`natemu_abi::x87::helper`]) on the page's stack under FCW `fcw`:
/// reads ST(0), ST(1) and whether TOP - 1 is empty, writes the values, tags, TOP, the condition codes the instruction defines
/// and ORs its flags into the exception word. False (nothing written) for a function that is no helper.
pub(super) fn helper(function: u64, fcw: u64) -> bool {
    if eighty() {
        return helper80(function, fcw);
    }
    let t = top();
    let reg = |i: u64| valid(t + i).then(|| mm(t + i));
    let o = natemu_abi::x87::Operands {
        st0: reg(0),
        st1: reg(1),
        free: !valid(t + 7),
        rc: fcw >> 10 & 3,
    };
    let Some(mut e) = u8::try_from(function)
        .ok()
        .and_then(|f| natemu_abi::x87::helper(f, o))
    else {
        return false;
    };
    // I5c: an unmasked stack fault, IE or ZE leaves TOP and the operands unchanged, setting only its flags (and C1 for the
    // stack fault: SDM Vol.1 8.5.1-8.5.3); OE, UE and PE store the result (a register destination; its exponent is the
    // double's, not biased: the reduced-precision deviation) and #MF follows.
    use natemu_abi::x87::flag::{IE, SF, ZE};
    let unmasked = fpsr_bits(x87_unmasked(fcw)) as u32;
    let pre = if e.flags & SF != 0 {
        e.flags & (IE | SF)
    } else {
        e.flags & (IE | ZE)
    };
    if pre & unmasked & (IE | ZE) != 0 {
        e = natemu_abi::x87::Effect {
            c: [
                None,
                if e.flags & SF != 0 { e.c[1] } else { None },
                None,
                None,
            ],
            flags: pre,
            ..Default::default()
        };
    }
    for (i, v) in [(0, e.st0), (1, e.st1)] {
        if let Some(v) = v {
            set_mm(t + i, v);
            set_valid(t + i, true);
        }
    }
    let mut t = t;
    if e.pop {
        set_valid(t, false);
        t = (t + 1) & 7;
    }
    if let Some(v) = e.push {
        t = (t + 7) & 7;
        set_mm(t, v);
        set_valid(t, true);
    }
    set8(frame::X87_TOP, t);
    for (at, c) in [
        (frame::X87_C0, e.c[0]),
        (frame::X87_C1, e.c[1]),
        (frame::X87_C2, e.c[2]),
        (frame::X87_C3, e.c[3]),
    ] {
        if let Some(c) = c {
            set8(at, u64::from(c));
        }
    }
    set32(
        frame::X87_EXCEPTIONS,
        get32(frame::X87_EXCEPTIONS) | u64::from(e.flags),
    );
    true
}
/// [`helper`] on 80-bit values (`f80.c`).
fn helper80(function: u64, fcw: u64) -> bool {
    let t = top();
    let reg = |i: u64| {
        let (m, s) = f80(t + i);
        Reg { m, s: u64::from(s) }
    };
    let mut e = Effect {
        st0: reg(0),
        st1: reg(1),
        valid0: valid(t),
        valid1: valid(t + 1),
        free: !valid(t + 7),
        ..Default::default()
    };
    // SAFETY: plain C over the structure given.
    if unsafe { natemu_f80_helper(function as u32, fcw as u32, &mut e) } == 0 {
        return false;
    }
    // I5c: an unmasked stack fault, IE or ZE leaves TOP and the operands unchanged, setting only its flags (and C1 for the
    // stack fault: SDM Vol.1 8.5.1-8.5.3).
    use natemu_abi::x87::flag::{IE, SF, ZE};
    let unmasked = fpsr_bits(x87_unmasked(fcw)) as u32;
    let pre = e.flags & if e.flags & SF != 0 { IE | SF } else { IE | ZE };
    if pre & unmasked & (IE | ZE) != 0 {
        let c1 = if e.flags & SF != 0 { e.c[1] } else { -1 };
        e = Effect { c: [-1, c1, -1, -1], flags: pre, ..Default::default() };
    }
    for (i, w, v) in [(0, e.write0, e.st0), (1, e.write1, e.st1)] {
        if w {
            set_f80(t + i, (v.m, v.s as u16), 0);
            set_valid(t + i, true);
        }
    }
    let mut t = t;
    if e.pop {
        set_valid(t, false);
        t = (t + 1) & 7;
    }
    if e.push {
        t = (t + 7) & 7;
        set_f80(t, (e.pushed.m, e.pushed.s as u16), 0);
        set_valid(t, true);
    }
    set8(frame::X87_TOP, t);
    for (at, c) in [frame::X87_C0, frame::X87_C1, frame::X87_C2, frame::X87_C3].into_iter().zip(e.c) {
        if c >= 0 {
            set8(at, c as u64);
        }
    }
    set32(
        frame::X87_EXCEPTIONS,
        get32(frame::X87_EXCEPTIONS) | u64::from(e.flags),
    );
    true
}

/// #NM under CR0.EM or CR0.TS (any x87 form; WAIT, which the host gates only under TS with MP, as well).
fn gate(c: &Cpu) -> Result<(), Exception> {
    if c.cr0 & (CR0_EM | CR0_TS) != 0 {
        Err(NM)
    } else {
        Ok(())
    }
}
/// #AC(0) under alignment checking for an x87 memory operand that is not `align`-aligned (SDM Vol.3 Table 7-7), after the
/// canonical check (which [`linear`] makes first otherwise).
fn aligned(s: &State, va: u64, n: u64, align: u64, i: &System) -> Result<(), Exception> {
    if operand_range(i).outside(&s.cpu, va, n) {
        return Err(operand_range(i).fault());
    }
    if alignment_check(&s.cpu) != 0 && va & (align - 1) != 0 {
        Err([17, 0, 0])
    } else {
        Ok(())
    }
}
/// I5c: a waiting x87 instruction with an exception pending (a flag whose FCW mask is clear: FSW.ES; SDM Vol.1 8.7.1): #MF
/// before it runs with CR0.NE, else the stop `unsupported_ferr` (MS-DOS compatibility mode reports through the FERR# pin,
/// IRQ13 and IGNNE#, which this board does not wire; plan I5c).
pub(super) fn pending(s: &State) -> Result<(), Exception> {
    if fsw_summary(fsw(s.cpu.fcw), s.cpu.fcw) == 0 {
        return Ok(());
    }
    if s.cpu.cr0 & CR0_NE == 0 {
        halt(s, stop::UNSUPPORTED_FERR)
    }
    Err([16, 0, 0])
}
/// I5c: an unmasked stack fault of a resident form: IE, SF and C1 (1 for an overflow), nothing else.
fn stack_fault(overflow: bool) {
    set32(
        frame::X87_EXCEPTIONS,
        get32(frame::X87_EXCEPTIONS) | FSW_IE | FSW_SF,
    );
    set8(frame::X87_C1, u64::from(overflow));
}
/// I5c: an x87 instruction's check found an unmasked exception that leaves its operands unaltered (its stub; check word `w`,
/// [`x87_fault_flags`]): only its flags (and C1) are set; #MF follows at the next waiting instruction.
pub(super) fn exception(fcw: u64, w: u64) {
    let (flags, c1) = x87_fault_flags(w, fcw);
    set32(frame::X87_EXCEPTIONS, get32(frame::X87_EXCEPTIONS) | flags);
    if let Some(c1) = c1 {
        set8(frame::X87_C1, u64::from(c1));
    }
}

/// Executes the x87 transaction `i` (any CPL; LOCK is #UD before this). `Ok`: committed, RIP moves past it.
pub(super) fn transaction(s: &mut State, i: System) -> Result<(), Exception> {
    gate(&s.cpu)?;
    forget_integer();
    // I5c: the waiting forms take a pending exception first (the non-waiting FNINIT, FNCLEX, FNSTENV, FNSAVE do not).
    if matches!(
        i.kind,
        system::FLDCW
            | system::FLDENV
            | system::FRSTOR
            | system::FLD80
            | system::FSTP80
            | system::FBLD
            | system::FBSTP
    ) {
        pending(s)?;
    }
    let fault = operand_range(&i);
    // The environment image: FCW, FSW, FTW at 2- or 4-byte strides (the rest: instruction and data pointers, 0 here).
    let (env, stride) = if i.size == 2 { (14, 2) } else { (28, 4) };
    match i.kind {
        system::X87_GATED => halt(s, stop::BAD_REPLY), // cut as gated under these very controls
        system::X87_NOP => {} // non-waiting 8087/287 no-ops (FNENI/FNDISI/FNSETPM): gated above, no #MF, no state change
        system::FNINIT => {
            s.cpu.fcw = FCW_INIT;
            set_fsw(0);
            set8(frame::X87_FTW, 0);
        }
        system::FNCLEX => {
            set8(frame::X87_IE, 0);
            set8(frame::X87_PE, 0);
            set8(frame::X87_SF, 0);
            set32(frame::X87_EXCEPTIONS, 0);
        }
        system::FLDCW => {
            let va = address(&s.cpu, &i, 2, false)?;
            aligned(s, va, 2, 2, &i)?;
            let mut buf = [0; 2];
            linear(s, va, &mut buf, false, false, fault)?;
            // I5c: new masks re-key the code; a flag already set that the new FCW unmasks is pending (SDM FLDCW).
            s.cpu.fcw = u64::from(u16::from_le_bytes(buf));
        }
        system::FNSTENV | system::FNSAVE => {
            let n = if i.kind == system::FNSAVE {
                env + 80
            } else {
                env
            };
            let va = address(&s.cpu, &i, n, true)?;
            aligned(s, va, n, stride as u64, &i)?;
            let mut buf = [0u8; 108];
            for (k, v) in [s.cpu.fcw, fsw(s.cpu.fcw), ftw()].into_iter().enumerate() {
                buf[k * stride..k * stride + 2].copy_from_slice(&(v as u16).to_le_bytes());
            }
            for k in 0..8 * u64::from(i.kind == system::FNSAVE) {
                let (mant, se) = f80(top() + k);
                let at = env as usize + 10 * k as usize;
                buf[at..at + 8].copy_from_slice(&mant.to_le_bytes());
                buf[at + 8..at + 10].copy_from_slice(&se.to_le_bytes());
            }
            linear(s, va, &mut buf[..n as usize], true, false, fault)?;
            if i.kind == system::FNSAVE {
                s.cpu.fcw = FCW_INIT;
                set_fsw(0);
                set8(frame::X87_FTW, 0);
            } else {
                s.cpu.fcw |= FCW_MASKS; // FNSTENV then masks every exception (SDM FSTENV/FNSTENV)
            }
        }
        system::FLDENV | system::FRSTOR => {
            let n = if i.kind == system::FRSTOR {
                env + 80
            } else {
                env
            };
            let va = address(&s.cpu, &i, n, false)?;
            aligned(s, va, n, stride as u64, &i)?;
            let mut buf = [0u8; 108];
            linear(s, va, &mut buf[..n as usize], false, false, fault)?;
            let word =
                |k: usize| u64::from(u16::from_le_bytes([buf[k * stride], buf[k * stride + 1]]));
            let (fcw, sw, tw) = (word(0), word(1), word(2));
            s.cpu.fcw = fcw; // (an unmasked flag in the new FSW is pending: ES follows from it, SDM FLDENV)
            set_fsw(sw);
            // The tag word's empty/non-empty per physical register (the class is the value's).
            set8(
                frame::X87_FTW,
                (0..8).fold(0, |a, r| a | u64::from(tw >> (2 * r) & 3 != 3) << r),
            );
            if i.kind == system::FRSTOR {
                let top = sw >> 11 & 7;
                for k in 0..8 {
                    let at = env as usize + 10 * k as usize;
                    let mant = u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
                    let se = u16::from_le_bytes([buf[at + 8], buf[at + 9]]);
                    set_f80(top + k, (mant, se), fcw >> 10 & 3);
                }
            }
        }
        system::FLD80 => {
            let va = address(&s.cpu, &i, 10, false)?;
            aligned(s, va, 10, 8, &i)?;
            let mut buf = [0u8; 10];
            linear(s, va, &mut buf, false, false, fault)?;
            let new = top().wrapping_sub(1) & 7;
            // FLD m80 raises nothing but a stack overflow (SDM Vol.2 FLD: no #IA, #D for an 80-bit source): IE and SF with
            // C1 = 1, the indefinite loaded (masked response).
            let overflow = valid(new);
            if overflow && x87_unmasked(s.cpu.fcw) & 1 != 0 {
                // I5c: IE unmasked: TOP and the registers unchanged, only IE, SF and C1 = 1 (SDM Vol.1 8.5.1.1).
                return Ok(stack_fault(true));
            }
            let value = if overflow {
                INDEFINITE80
            } else {
                (
                    u64::from_le_bytes(buf[..8].try_into().unwrap()),
                    u16::from_le_bytes([buf[8], buf[9]]),
                )
            };
            if overflow {
                set_fsw(fsw(s.cpu.fcw) | FSW_IE | FSW_SF);
            }
            set8(frame::X87_C1, u64::from(overflow));
            set_f80(new, value, s.cpu.fcw >> 10 & 3);
            set_valid(new, true);
            set8(frame::X87_TOP, new);
        }
        system::FSTP80 => {
            let va = address(&s.cpu, &i, 10, true)?;
            aligned(s, va, 10, 8, &i)?;
            // An empty ST(0) is a stack underflow: IE and SF with C1 = 0, the indefinite stored (masked response).
            let underflow = !valid(top());
            if underflow && x87_unmasked(s.cpu.fcw) & 1 != 0 {
                // I5c: IE unmasked: nothing stored, no pop, only IE, SF and C1 = 0 (SDM Vol.1 8.5.1.1; the address checks
                // above came first, the store's #PF cannot: no store is made).
                return Ok(stack_fault(false));
            }
            let (mant, se) = if underflow {
                (0xc000_0000_0000_0000, 0xffff)
            } else {
                f80(top())
            };
            let mut buf = [0u8; 10];
            buf[..8].copy_from_slice(&mant.to_le_bytes());
            buf[8..].copy_from_slice(&se.to_le_bytes());
            linear(s, va, &mut buf, true, false, fault)?;
            if underflow {
                set_fsw(fsw(s.cpu.fcw) | FSW_IE | FSW_SF);
            }
            set8(frame::X87_C1, 0);
            set_valid(top(), false);
            set8(frame::X87_TOP, top() + 1 & 7);
        }
        system::FBLD => {
            let va = address(&s.cpu, &i, 10, false)?;
            aligned(s, va, 10, 8, &i)?;
            let mut buf = [0u8; 10];
            linear(s, va, &mut buf, false, false, fault)?;
            let new = top().wrapping_sub(1) & 7;
            // FBLD raises nothing but a stack overflow (SDM Vol.2 FBLD): IE and SF with C1 = 1, indefinite loaded.
            let overflow = valid(new);
            if overflow && x87_unmasked(s.cpu.fcw) & 1 != 0 {
                return Ok(stack_fault(true));
            }
            let value = if overflow {
                INDEFINITE80
            } else {
                bcd_f80(buf)
            };
            if overflow {
                set_fsw(fsw(s.cpu.fcw) | FSW_IE | FSW_SF);
            }
            set8(frame::X87_C1, u64::from(overflow));
            set_f80(new, value, s.cpu.fcw >> 10 & 3);
            set_valid(new, true);
            set8(frame::X87_TOP, new);
        }
        system::FBSTP => {
            let va = address(&s.cpu, &i, 10, true)?;
            aligned(s, va, 10, 8, &i)?;
            let underflow = !valid(top());
            let (mut buf, flags, c1) = if underflow {
                (
                    BCD_INDEFINITE,
                    natemu_abi::x87::flag::IE | natemu_abi::x87::flag::SF,
                    false,
                )
            } else {
                let (mant, se) = f80(top());
                f80_bcd(mant, se, s.cpu.fcw >> 10 & 3)
            };
            // I5c: unmasked IE (#IS or #IA): nothing stored, no pop, only IE (and SF + C1 = 0 for #IS) set
            // (SDM Vol.1 8.5.1.1-8.5.1.2; address/#AC checks came first, no store is made so store #PF cannot).
            if flags & natemu_abi::x87::flag::IE != 0 && x87_unmasked(s.cpu.fcw) & 1 != 0 {
                if underflow {
                    stack_fault(false);
                } else {
                    set32(
                        frame::X87_EXCEPTIONS,
                        get32(frame::X87_EXCEPTIONS) | u64::from(natemu_abi::x87::flag::IE),
                    );
                }
                return Ok(());
            }
            linear(s, va, &mut buf, true, false, fault)?;
            if flags != 0 {
                set32(
                    frame::X87_EXCEPTIONS,
                    get32(frame::X87_EXCEPTIONS) | u64::from(flags),
                );
            }
            set8(frame::X87_C1, u64::from(c1));
            set_valid(top(), false);
            set8(frame::X87_TOP, top() + 1 & 7);
        }
        _ => halt(s, stop::BAD_REPLY),
    }
    Ok(())
}
