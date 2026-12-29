//! Unified resident execution for string instructions (`MOVS`, `STOS`, `LODS`, `CMPS`, `SCAS`):
//! - translated string sites that reach a device/MMIO page ([`mmio_step`], including bulk `FexcRepMovs`/`FexcRepStos`);
//! - compatibility 32-bit `MOVS`/`CMPS`/`LODS` with an `FS` or `GS` source ([`transaction`]).
//!
//! Each entry executes at most one element: preflights all operands in access order before any side effect,
//! classifies touched pages (RAM, mapped device memory, ROM/unassigned reads, claimed device MMIO via
//! [`mmio::transfer`]), commits registers/flags/watchpoints, and leaves `RIP` and `mid_string` at an
//! exact interruptible boundary between `REP` iterations (with entry `REP CMPS` arithmetic flags preserved
//! for system-mode `REP CMPS` faults).
use super::*;
use natemu_abi::{
    code_object::{self as object, StringOp},
    execution::mmio as status,
    interp::exec::{ARITHMETIC, ZF, sub_flags},
};
use segments::{Exception, OperandRange};

const SS0: Exception = [12, 0, 0];

#[derive(Clone, Copy)]
struct StringSpec {
    op: StringOp,
    width: usize,
    repeat: u8,
    addr32: bool,
    src_seg: u8,
    length: u8,
    from_system: bool,
    save_entry_flags: bool,
}

#[derive(Clone, Copy)]
struct Preflight {
    va: u64,
    gpa: [u64; 2],
    head: usize,
    width: usize,
    crosses: bool,
    write: bool,
}

#[derive(Clone, Copy)]
enum AccessKind {
    Ram,
    Mapped(mmio::Region),
    MixedRead,
    Rom,
    Device,
}

fn range_for(seg: u8) -> OperandRange {
    match usize::from(seg) {
        SREG_FS | SREG_GS => OperandRange::Based,
        SREG_SS => OperandRange::Flat(SS0),
        _ => OperandRange::Flat(GP),
    }
}

fn preflight(
    s: &mut State,
    seg: u8,
    reg_idx: usize,
    width: usize,
    write: bool,
    mask32: bool,
) -> Result<Preflight, Exception> {
    let ea = if mask32 {
        u64::from(s.cpu.gpr[reg_idx] as u32)
    } else {
        s.cpu.gpr[reg_idx]
    };
    let range = range_for(seg);
    let va = segments::operand(&s.cpu, u32::from(seg), ea, width as u64, write)?;
    if range.outside(&s.cpu, va, width as u64) {
        return Err(range.fault());
    }
    if s.cpu.alignment_check() && va & (width as u64 - 1) != 0 {
        return Err([17, 0, 0]);
    }
    let gpa = segments::pages(s, va, width as u64, write, false, range)?;
    let head = width.min((4096 - (va & 4095)) as usize);
    Ok(Preflight {
        va,
        gpa,
        head,
        width,
        crosses: head < width,
        write,
    })
}

fn classify(s: &mut State, pf: &Preflight) -> (AccessKind, (u64, u64)) {
    let touched_gpas = &pf.gpa[..1 + usize::from(pf.crosses)];
    if touched_gpas.iter().all(|&g| mmio::ram(g)) {
        return (AccessKind::Ram, (0, 0));
    }
    loop {
        let seq_gen = (super::mapped_seq(), s.shadow_generation);
        let mut region: Option<mmio::Region> = None;
        for &g in touched_gpas {
            if !mmio::ram(g)
                && !super::lapic::claims(g)
                && !mmio::rom(g)
                && let Some(r) = mmio::mapped(g)
            {
                if region.is_some_and(|q| q != r) {
                    if (super::mapped_seq(), s.shadow_generation) != seq_gen {
                        break;
                    }
                    mmio::stop_with(s, status::CROSSING)
                }
                region = Some(r);
            }
        }
        if (super::mapped_seq(), s.shadow_generation) != seq_gen {
            continue;
        }
        if let Some(r) = region {
            let uniform = touched_gpas.iter().all(|&g| {
                mmio::ram(g)
                    || (!super::lapic::claims(g)
                        && !mmio::rom(g)
                        && g.wrapping_sub(r.base) < r.len)
            });
            if !uniform {
                if (super::mapped_seq(), s.shadow_generation) != seq_gen {
                    continue;
                }
                mmio::stop_with(s, status::CROSSING)
            }
            return (AccessKind::Mapped(r), seq_gen);
        }
        if pf.write {
            if pf.crosses {
                mmio::stop_with(s, status::CROSSING)
            }
            return if mmio::rom(pf.gpa[0]) {
                (AccessKind::Rom, seq_gen)
            } else {
                (AccessKind::Device, seq_gen)
            };
        }
        let touched = [
            Some(pf.va),
            pf.crosses
                .then(|| segments::wrap(&s.cpu, pf.va + pf.head as u64)),
        ];
        let device =
            [0, 1].map(|k| touched[k].and_then(|_| (!mmio::ram(pf.gpa[k])).then_some(pf.gpa[k])));
        let res =
            mmio::readable_pages(s, touched, device, |s, gpa| unsafe { mmio::page(s, gpa, false) });
        if (super::mapped_seq(), s.shadow_generation) != seq_gen {
            continue;
        }
        match res {
            Ok(true) => return (AccessKind::MixedRead, seq_gen),
            Ok(false) => {
                if pf.crosses {
                    mmio::stop_with(s, status::CROSSING)
                }
                return (AccessKind::Device, seq_gen);
            }
            Err(why) => mmio::stop_with(s, why),
        }
    }
}

fn do_access(
    s: &mut State,
    pf: &Preflight,
    mut kind: AccessKind,
    mut seq_gen: (u64, u64),
    buf: &mut [u8],
) {
    loop {
        if !matches!(kind, AccessKind::Ram)
            && (super::mapped_seq(), s.shadow_generation) != seq_gen
        {
            (kind, seq_gen) = classify(s, pf);
            continue;
        }
        if matches!(
            kind,
            AccessKind::Ram | AccessKind::Mapped(_) | AccessKind::MixedRead
        ) {
            super::split_wait(s, &pf.gpa[..1 + usize::from(pf.crosses)]);
            if !matches!(kind, AccessKind::Ram)
                && (super::mapped_seq(), s.shadow_generation) != seq_gen
            {
                (kind, seq_gen) = classify(s, pf);
                continue;
            }
        }
        match kind {
            AccessKind::Ram | AccessKind::Mapped(_) => {
                let mapped_reg = match kind {
                    AccessKind::Mapped(r) => Some(r),
                    _ => None,
                };
                let memory = mapped_reg.map_or_else(guest_ram, mmio::Region::memory);
                if !pf.crosses {
                    if pf.write && mapped_reg.is_none() && cache::translated(pf.gpa[0]) {
                        FetchWrites(s).code_write(pf.gpa[0]);
                    }
                    let Some(p) = memory.range(pf.gpa[0], pf.width as u64) else {
                        halt(s, stop::SHADOW)
                    };
                    unsafe {
                        if pf.write {
                            let mut raw = [0u8; 8];
                            raw[..pf.width].copy_from_slice(&buf[..pf.width]);
                            rotate::store(p, pf.width as u64, u64::from_le_bytes(raw));
                        } else {
                            asm!("dmb ish");
                            let val = rotate::load(p, pf.width as u64);
                            buf[..pf.width].copy_from_slice(&val.to_le_bytes()[..pf.width]);
                        }
                    }
                    if pf.write && mapped_reg.is_none() {
                        cache::rechecked(pf.gpa[0]);
                    }
                } else {
                    if pf.write {
                        unsafe { asm!("dmb ish") };
                    }
                    segments::copy_memory(
                        s,
                        &memory,
                        pf.gpa,
                        pf.head,
                        &mut buf[..pf.width],
                        pf.write,
                    );
                    unsafe {
                        if pf.write {
                            asm!("dsb ish")
                        } else {
                            asm!("dmb ish")
                        }
                    };
                }
            }
            AccessKind::MixedRead => {
                unsafe { asm!("dmb ish") };
                segments::copy_mixed(s, pf.gpa, pf.head, &mut buf[..pf.width], false);
                unsafe { asm!("dmb ish") };
            }
            AccessKind::Rom | AccessKind::Device => {
                let data = pf.write.then(|| {
                    let mut raw = [0u8; 8];
                    raw[..pf.width].copy_from_slice(&buf[..pf.width]);
                    u64::from_le_bytes(raw)
                });
                let val = mmio::transfer(s, pf.gpa[0], pf.width as u64, data);
                if !pf.write {
                    buf[..pf.width].copy_from_slice(&val.to_le_bytes()[..pf.width]);
                }
            }
        }
        return;
    }
}

fn step_ptr(s: &mut State, idx: usize, delta: u64, mask32: bool) {
    let next = s.cpu.gpr[idx].wrapping_add(delta);
    s.cpu.gpr[idx] = if mask32 { u64::from(next as u32) } else { next };
}

fn execute(s: &mut State, spec: StringSpec) -> Result<(), Exception> {
    let compat = s.cpu.code_mode() != Some(CodeMode::Bits64);
    let mask32 = compat || spec.addr32;
    let previous = core::mem::take(&mut s.mid_string);
    let count = if mask32 {
        u64::from(s.cpu.gpr[1] as u32)
    } else {
        s.cpu.gpr[1]
    };
    if spec.repeat != object::STRING_REP_NONE && count == 0 {
        (s.cpu.mov_ss, s.sti_shadow, s.mid_string) = (0, 0, 0);
        if spec.from_system {
            ends_in_mode(s);
        }
        completed(s);
        s.cpu.rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(spec.length)));
        return Ok(());
    }
    let w = spec.width;
    let arithmetic = u64::from(ARITHMETIC);
    let saved = if previous & 2 != 0 {
        previous & arithmetic
    } else {
        s.cpu.rflags & arithmetic
    };
    let ops = match spec.op {
        StringOp::Movs => (
            preflight(s, spec.src_seg, 6, w, false, mask32),
            Some((SREG_ES as u8, 7usize, true)),
        ),
        StringOp::Cmps => (
            preflight(s, SREG_ES as u8, 7, w, false, mask32),
            Some((spec.src_seg, 6usize, false)),
        ),
        StringOp::Stos => (preflight(s, SREG_ES as u8, 7, w, true, mask32), None),
        StringOp::Lods => (preflight(s, spec.src_seg, 6, w, false, mask32), None),
        StringOp::Scas => (preflight(s, SREG_ES as u8, 7, w, false, mask32), None),
    };
    let pair = ops.0.and_then(|pf0| {
        let pf1 = match ops.1 {
            Some((seg, reg, wr)) => Some(preflight(s, seg, reg, w, wr, mask32)?),
            None => None,
        };
        Ok((pf0, pf1))
    });
    let (pf0, pf1) = match pair {
        Ok(p) => p,
        Err(e) => {
            if spec.save_entry_flags && spec.repeat != object::STRING_REP_NONE && spec.op == StringOp::Cmps {
                s.cpu.rflags = (s.cpu.rflags & !arithmetic) | saved;
            }
            return Err(e);
        }
    };
    // Classify both operands before either side executes so a crossing/unassigned refusal on op1 stops cleanly.
    let (k0, sg0) = classify(s, &pf0);
    let c1 = pf1.as_ref().map(|pf| classify(s, pf));

    let mut b0 = [0u8; 8];
    let mut b1 = [0u8; 8];
    let mut again = spec.repeat != object::STRING_REP_NONE && count > 1;
    match spec.op {
        StringOp::Movs => {
            do_access(s, &pf0, k0, sg0, &mut b0);
            let (k1, sg1) = c1.unwrap();
            do_access(s, pf1.as_ref().unwrap(), k1, sg1, &mut b0);
        }
        StringOp::Stos => {
            b0 = s.cpu.gpr[0].to_le_bytes();
            do_access(s, &pf0, k0, sg0, &mut b0);
        }
        StringOp::Lods => {
            do_access(s, &pf0, k0, sg0, &mut b0);
            let val = u64::from_le_bytes(b0);
            let old = s.cpu.gpr[0];
            s.cpu.gpr[0] = match w {
                1 => (old & !0xff) | (val & 0xff),
                2 => (old & !0xffff) | (val & 0xffff),
                4 => val & 0xffff_ffff,
                _ => val,
            };
        }
        StringOp::Cmps | StringOp::Scas => {
            do_access(s, &pf0, k0, sg0, &mut b0);
            let (lhs, rhs) = if spec.op == StringOp::Cmps {
                let (k1, sg1) = c1.unwrap();
                do_access(s, pf1.as_ref().unwrap(), k1, sg1, &mut b1);
                (u64::from_le_bytes(b1), u64::from_le_bytes(b0))
            } else {
                (s.cpu.gpr[0], u64::from_le_bytes(b0))
            };
            let flags = sub_flags(lhs, rhs, w as u8);
            s.cpu.rflags = (s.cpu.rflags & !arithmetic) | flags;
            again &= (flags & u64::from(ZF) != 0) == (spec.repeat == object::STRING_REP);
        }
    }

    let delta = if s.cpu.rflags & RFLAGS_DF == 0 {
        w as u64
    } else {
        (w as u64).wrapping_neg()
    };
    if matches!(spec.op, StringOp::Movs | StringOp::Lods | StringOp::Cmps) {
        step_ptr(s, 6, delta, mask32);
    }
    if matches!(
        spec.op,
        StringOp::Movs | StringOp::Stos | StringOp::Cmps | StringOp::Scas
    ) {
        step_ptr(s, 7, delta, mask32);
    }
    if spec.repeat != object::STRING_REP_NONE {
        let next = count - 1;
        s.cpu.gpr[1] = if mask32 { u64::from(next as u32) } else { next };
    }
    super::watch::access(s, pf0.va, w as u64, pf0.write);
    if let Some(pf1) = &pf1 {
        super::watch::access(s, pf1.va, w as u64, pf1.write);
    }
    (s.cpu.mov_ss, s.sti_shadow) = (0, 0);
    if spec.from_system {
        ends_in_mode(s);
    }
    if again {
        s.mid_string = if spec.save_entry_flags && spec.op == StringOp::Cmps {
            2 | saved
        } else {
            1
        };
        completed(s);
    } else {
        s.mid_string = 0;
        completed(s);
        s.cpu.rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(spec.length)));
    }
    Ok(())
}

/// Compatibility 32-bit `MOVS`/`CMPS`/`LODS` with an `FS` or `GS` source (`system` transaction).
pub(super) fn transaction(s: &mut State, i: System) -> Result<(), Exception> {
    if s.cpu.code_mode() != Some(CodeMode::Compat32) {
        halt(s, stop::BAD_REPLY)
    }
    let op = match i.kind {
        system::MOVS => StringOp::Movs,
        system::CMPS => StringOp::Cmps,
        system::LODS => StringOp::Lods,
        _ => halt(s, stop::BAD_REPLY),
    };
    let repeat = if i.prefixes & system::REP != 0 {
        if op == StringOp::Cmps && i.cr != 0 {
            object::STRING_REPNE
        } else {
            object::STRING_REP
        }
    } else {
        object::STRING_REP_NONE
    };
    execute(
        s,
        StringSpec {
            op,
            width: i.size as usize,
            repeat,
            addr32: false,
            src_seg: i.segment as u8,
            length: i.length as u8,
            from_system: true,
            save_entry_flags: true,
        },
    )
}

/// Completes one iteration of a translated string instruction that aborted on a non-RAM/device page.
pub(super) fn mmio_step(mut s: State, sc: object::StringCompletion) -> ! {
    let spec = StringSpec {
        op: sc.op,
        width: usize::from(sc.width),
        repeat: sc.repeat,
        addr32: sc.addr32,
        src_seg: sc.src_seg,
        length: sc.length,
        from_system: false,
        save_entry_flags: false,
    };
    if let Err(e) = execute(&mut s, spec) {
        deliver(&mut s, Event::Exception(e));
    }
    unsafe { dispatch(&mut s) }
}
