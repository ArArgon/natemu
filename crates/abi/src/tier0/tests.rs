//! Extracted decoder, boundary-flag, `lockable`, and `stop_index` tests for `tier0`.
extern crate std;
use super::decode::{NONE, RIP, Seg, canonical, decode};
use super::flags::{AF, ARITHMETIC, CF, DF, OF, PF, SF, ZF, fex_flags, from_fex, raw, rflags};
use super::*;
use crate::interp::exec as reference;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Page {
    bytes: Vec<u8>,
    write: bool,
    exec: bool,
}
#[derive(Clone, Debug, Default)]
struct Mem {
    pages: BTreeMap<u64, Page>,
}
const PAGE: u64 = 0x1000;
const CODE: u64 = 0x40_1000;
const DATA: u64 = 0x60_0000;
const NONCANONICAL: u64 = 0x0000_8000_0000_0000;

fn pf(address: u64, access: Access) -> Fault {
    Fault { kind: FaultKind::PageFault, address, access }
}

impl Mem {
    fn map(&mut self, va: u64, write: bool, exec: bool) {
        self.pages.entry(va & !(PAGE - 1)).or_insert(Page { bytes: vec![0; PAGE as usize], write, exec });
    }
    fn poke(&mut self, va: u64, bytes: &[u8]) {
        for (k, &b) in bytes.iter().enumerate() {
            let a = va + k as u64;
            self.map(a, true, true);
            self.pages.get_mut(&(a & !(PAGE - 1))).unwrap().bytes[(a & (PAGE - 1)) as usize] = b;
        }
    }
    fn page(&self, a: u64) -> Option<&Page> {
        self.pages.get(&(a & !(PAGE - 1)))
    }
    fn peek(&self, va: u64) -> u8 {
        self.page(va).unwrap().bytes[(va & (PAGE - 1)) as usize]
    }
    fn allowed(&self, va: u64, size: u64, access: Access) -> Result<(), Fault> {
        for k in 0..size {
            let a = va.wrapping_add(k);
            let ok = match (self.page(a), access) {
                (Some(p), Access::Fetch) => p.exec,
                (Some(_), Access::Read) => true,
                (Some(p), Access::Write) => p.write,
                (None, _) => false,
            };
            if !ok {
                return Err(pf(a, access));
            }
        }
        Ok(())
    }
}

impl Fetch for Mem {
    fn fetch(&mut self, va: u64, buf: &mut [u8]) -> Result<(), Fault> {
        self.allowed(va, buf.len() as u64, Access::Fetch)?;
        for (k, b) in buf.iter_mut().enumerate() {
            *b = self.peek(va + k as u64);
        }
        Ok(())
    }
}

fn machine(code: &[u8]) -> Mem {
    let mut m = Mem::default();
    m.map(CODE, false, true);
    m.poke(CODE, code);
    m.pages.get_mut(&CODE).unwrap().write = false;
    m.map(DATA, true, false);
    m
}

fn all_flags(bits: u64) -> u64 {
    [CF, PF, AF, ZF, SF, OF].iter().enumerate().fold(0, |f, (k, &b)| if bits >> k & 1 != 0 { f | b } else { f })
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn operand(&mut self) -> u64 {
        const EDGES: [u64; 12] =
            [0, 1, 0x7f, 0x80, 0xff, 0x7fff, 0x8000, 0xffff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, u64::MAX];
        let r = self.next();
        match r % 4 {
            0 => EDGES[(r >> 8) as usize % EDGES.len()],
            1 => EDGES[(r >> 8) as usize % EDGES.len()].wrapping_add(r >> 40 & 3).wrapping_sub(1),
            _ => self.next(),
        }
    }
}

#[test]
fn conditions_match_the_boot_interpreter() {
    for bits in 0..64u64 {
        let f = all_flags(bits);
        for cc in 0..16u8 {
            assert_eq!(flags::condition(cc, f), reference::condition(cc, f));
        }
    }
}

#[test]
fn fex_form_round_trips() {
    for bits in 0..64u64 {
        let f = all_flags(bits);
        let s = FlagState { flags: raw(f), rflags_other: 0x202 | DF };
        let (nzcv, pf, af) = fex_flags(&s);
        assert_eq!((u64::from(nzcv), pf, af), crate::execution::native_flags(f));
        assert_eq!(crate::execution::guest_flags(0, nzcv.into(), pf, af, true), f);
        assert_eq!(nzcv >> 29 & 1, u32::from(f & CF == 0), "C is !CF");
        let mut t = FlagState::default();
        from_fex(&mut t, nzcv, pf, af, 0x246 | DF);
        assert_eq!(rflags(&t), (0x246 | DF) & !ARITHMETIC | f | 2);
    }
    let s = FlagState { flags: flags::lazy(flags::op::SUB, 8, 0x10, 0x11, 0x10u64.wrapping_sub(0x11), false), rflags_other: 2 };
    let (nzcv, pf, af) = fex_flags(&s);
    assert_eq!(crate::execution::guest_flags(0, nzcv.into(), pf, af, true), CF | AF | SF | PF);
    assert_eq!(rflags(&FlagState::default()), 2);
}

#[test]
fn conditions_on_the_record() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for n in 0..200_000u32 {
        let (a, b, size) = (rng.operand(), rng.operand(), [1, 2, 4, 8][n as usize % 4]);
        let f = match n / 4 % 7 {
            0 => flags::lazy(flags::op::ADD, size, a, b, a.wrapping_add(b).wrapping_add(rng.next() & 1), false),
            1 => flags::lazy(flags::op::SUB, size, a, b, a.wrapping_sub(b).wrapping_sub(rng.next() & 1), false),
            2 => flags::lazy(flags::op::LOGIC, size, a, b, a & b, false),
            3 => flags::lazy(flags::op::INC, size, a, 1, a.wrapping_add(1), rng.next() & 1 != 0),
            4 => flags::lazy(flags::op::DEC, size, a, 1, a.wrapping_sub(1), rng.next() & 1 != 0),
            5 => raw(rng.next()),
            _ => LazyFlags {
                op: rng.next() as u8 % 8,
                size: rng.next() as u8 % 10,
                cf_in: rng.next() as u8,
                _pad: [0; 5],
                result: a,
                src: b,
                dst: rng.operand(),
            },
        };
        for cc in 0..16 {
            assert_eq!(flags::cond(cc, &f), flags::condition(cc, flags::arithmetic(&f)), "{cc} {f:x?}");
        }
    }
}

#[test]
fn fetches() {
    // An instruction ending at the page's end never fetches the next (unmapped) page.
    let end = CODE + PAGE - 3;
    let mut m = machine(&[]);
    m.poke(end, &[0x48, 0x01, 0xc8]);
    let insn = decode(&mut m, end).unwrap();
    assert_eq!(insn.len, 3);
    // One that crosses into it faults on the next page's first byte.
    let mut m = machine(&[]);
    m.poke(end + 1, &[0x48, 0x01]);
    assert_eq!(decode(&mut m, end + 1), Err(DecodeOutcome::Fault(pf(CODE + PAGE, Access::Fetch))));
    // Across two executable pages.
    let mut m = machine(&[]);
    m.poke(end + 1, &[0x48, 0x01, 0xc8]);
    assert_eq!(decode(&mut m, end + 1).unwrap().len, 3);
    // A page that is not executable.
    let mut m = machine(&[]);
    assert_eq!(decode(&mut m, DATA), Err(DecodeOutcome::Fault(pf(DATA, Access::Fetch))));
    // 15 bytes decode; 16 are #GP.
    let mut m = machine(&[[0x66u8; 14].as_slice(), &[0x90]].concat());
    assert_eq!(decode(&mut m, CODE).unwrap().len, 15);
    let mut m = machine(&[[0x66u8; 15].as_slice(), &[0x90]].concat());
    assert_eq!(decode(&mut m, CODE), Err(DecodeOutcome::Fault(Fault { kind: FaultKind::Gp, address: CODE, access: Access::Fetch })));
    // A non-canonical RIP.
    let mut m = machine(&[]);
    assert!(!canonical(NONCANONICAL));
    assert_eq!(
        decode(&mut m, NONCANONICAL),
        Err(DecodeOutcome::Fault(Fault { kind: FaultKind::Gp, address: NONCANONICAL, access: Access::Fetch }))
    );
}

#[test]
fn stops_and_system_instructions() {
    let stops: &[&[u8]] = &[
        &[0x67, 0x8b, 0x03],             // address-size prefix
        &[0xd9, 0xc0],                   // x87
        &[0x0f, 0x58, 0xc0],             // SSE ADDPS (unsupported arithmetic)
        &[0x0f, 0x6f, 0xc0],             // MMX MOVQ (no 66/F3 prefix)
        &[0x0f, 0xef, 0xc0],             // MMX PXOR (no 66 prefix)
        &[0x0f, 0xd6, 0xc0],             // #UD 0F D6 without 66
        &[0xf2, 0x0f, 0x6f, 0xc0],       // #UD F2 0F 6F
        &[0x66, 0xf3, 0x0f, 0x10, 0xc0], // conflicting 66+F3 on SSE
        &[0xf2, 0xf3, 0x0f, 0x10, 0xc0], // conflicting F2+F3 on SSE
        &[0xc5, 0xf8, 0x77],             // VEX
        &[0x9d],                         // POPF
        &[0x66, 0x74, 0x02],             // 66 Jcc (near branch)
        &[0x0f, 0x38, 0x00, 0xc0],       // PSHUFB
        &[0x06],                         // invalid in 64-bit mode
        &[0x8e, 0xd8],                   // MOV DS
        &[0xc8, 0, 0, 0],                // ENTER
        &[0xf3, 0xff, 0xc0],             // REP before INC
        &[0xf2, 0xa4],                   // REPNE MOVSB
        &[0xf2, 0xc3],                   // F2 before RET
    ];
    for &code in stops {
        let mut m = machine(code);
        assert_eq!(decode(&mut m, CODE), Err(DecodeOutcome::Stop), "{code:02x?}");
    }
    let system: &[&[u8]] = &[
        &[0x0f, 0x05],                   // SYSCALL
        &[0x0f, 0x07],                   // SYSRET
        &[0x0f, 0x34],                   // SYSENTER
        &[0x0f, 0xa2],                   // CPUID
        &[0x0f, 0x31],                   // RDTSC
        &[0x0f, 0x01, 0xf9],             // RDTSCP
        &[0x0f, 0x01, 0xd0],             // XGETBV
        &[0x0f, 0x01, 0xf8],             // SWAPGS
        &[0x0f, 0x01, 0x10],             // LGDT
        &[0x0f, 0x01, 0x38],             // INVLPG
        &[0x66, 0x0f, 0x38, 0x82, 0x03], // INVPCID
        &[0x0f, 0x22, 0xd8],             // MOV CR3
        &[0x0f, 0x23, 0xf8],             // MOV DR7
        &[0x0f, 0x30],                   // WRMSR
        &[0x0f, 0x32],                   // RDMSR
        &[0xcc],                         // INT3
        &[0xcd, 0x80],                   // INT n
        &[0x0f, 0x0b],                   // UD2
        &[0xf4],                         // HLT
        &[0xfa],                         // CLI
        &[0xfb],                         // STI
        &[0x48, 0xcf],                   // IRETQ
        &[0xe4, 0x60],                   // IN
        &[0xee],                         // OUT
        &[0xf3, 0x6e],                   // REP OUTSB
    ];
    for &code in system {
        let mut m = machine(code);
        assert_eq!(decode(&mut m, CODE), Err(DecodeOutcome::System), "{code:02x?}");
    }
}

#[test]
fn decode_addressing_and_prefixes() {
    // REX discarded if a legacy prefix follows: 48 66 01 c8 -> opsize=true, rex=0, osz=2.
    let mut m = machine(&[0x48, 0x66, 0x01, 0xc8]);
    let insn = decode(&mut m, CODE).unwrap();
    assert_eq!((insn.rex, insn.opsize, insn.osz()), (0, true, 2));
    // SIB + REX.W + REX.R + REX.X + REX.B + disp8: 4f 8b 4c 94 f8 -> mov r9, [r12 + r10*4 - 8]
    let mut m = machine(&[0x4f, 0x8b, 0x4c, 0x94, 0xf8]);
    let insn = decode(&mut m, CODE).unwrap();
    assert_eq!((insn.reg, insn.base, insn.index, insn.scale, insn.disp as i64), (9, 12, 10, 2, -8));
    // RIP-relative: 48 8d 05 10 00 00 00
    let mut m = machine(&[0x48, 0x8d, 0x05, 0x10, 0x00, 0x00, 0x00]);
    let insn = decode(&mut m, CODE).unwrap();
    assert_eq!((insn.base, insn.index, insn.disp), (RIP, NONE, 0x10));
    // FS/GS not overwritten by DS/SS: 64 36 48 8b 04 25 28 00 00 00
    let mut m = machine(&[0x64, 0x36, 0x48, 0x8b, 0x04, 0x25, 0x28, 0x00, 0x00, 0x00]);
    let insn = decode(&mut m, CODE).unwrap();
    assert_eq!((insn.seg, insn.base, insn.index, insn.disp), (Seg::Fs, NONE, NONE, 0x28));
}

#[test]
fn lockable_and_stop_index_helpers() {
    let mut m = machine(&[0xf0, 0x48, 0x01, 0x0b]); // lock add [rbx], rcx
    let insn = decode(&mut m, CODE).unwrap();
    assert!(insn.lock && lockable(&insn));

    let mut m = machine(&[0xf0, 0x48, 0x01, 0xc8]); // lock add rax, rcx (reg dst -> not lockable)
    let insn = decode(&mut m, CODE).unwrap();
    assert!(insn.lock && !lockable(&insn));

    let mut m = machine(&[0xf0, 0x48, 0x39, 0x0b]); // lock cmp [rbx], rcx (cmp -> not lockable)
    let insn = decode(&mut m, CODE).unwrap();
    assert!(insn.lock && !lockable(&insn));

    let mut m = machine(&[0xf0, 0x48, 0x81, 0x3b, 1, 0, 0, 0]); // lock cmp qword [rbx], 1 (group 7 -> not lockable)
    let insn = decode(&mut m, CODE).unwrap();
    assert!(insn.lock && !lockable(&insn));

    let mut m = machine(&[0xf0, 0x48, 0x0f, 0xb1, 0x0b]); // lock cmpxchg [rbx], rcx
    let insn = decode(&mut m, CODE).unwrap();
    assert!(insn.lock && lockable(&insn));

    assert_eq!(stop_index(&[]), 0);
    assert_eq!(stop_index(&[0x67, 0x48, 0x8b, 0x03]), 0x8b);
    assert_eq!(stop_index(&[0x66, 0x0f, 0x38, 0x00, 0xc0]), 256 + 0x38);
}

/// Straight-line code up to an instruction `fexc` compiles is left to it whole; anything else is cut as before.
#[test]
fn straight_line_handoff() {
    use crate::code_object::end_reason::{SYSTEM_INSTRUCTION, UNSUPPORTED_FORM};
    let on = EmitConfig::default();
    let off = EmitConfig { sse_enabled: false, ..on };
    let after = |prefix: &[u8], seq: &[u8], cfg: &EmitConfig| decode_block(CODE, &[prefix, seq].concat(), cfg);
    let fp: &[&[u8]] = &[
        &[0xf2, 0x0f, 0x58, 0xc1],             // addsd xmm0, xmm1
        &[0xf2, 0x48, 0x0f, 0x2a, 0xc0],       // cvtsi2sd xmm0, rax
        &[0x66, 0x44, 0x0f, 0xfe, 0xc1],       // paddd xmm8, xmm1
        &[0x66, 0x0f, 0x38, 0x00, 0xc1],       // pshufb xmm0, xmm1
        &[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x08], // palignr xmm0, xmm1, 8
        &[0xc5, 0xf5, 0x58, 0xc2],             // vaddpd ymm0, ymm1, ymm2
        &[0xd8, 0xc1],                         // fadd st0, st1
        &[0x0f, 0x6f, 0x03],                   // movq mm0, [rbx]
    ];
    let int: &[&[u8]] = &[
        &[0xf0, 0x11, 0x0b],                         // lock adc [rbx], ecx
        &[0xf0, 0x19, 0x0b],                         // lock sbb [rbx], ecx
        &[0xf0, 0x83, 0x1b, 0x01],                   // lock sbb dword [rbx], 1
    ];
    for &seq in fp.iter().chain(int) {
        let stop = after(&[0x90], seq, &on).unwrap_err();
        assert_eq!((stop.reason, stop.is_system), (StopReason::Handoff, false), "{seq:02x?}");
        assert_eq!(usize::from(stop.stop_index), stop_index(seq), "{seq:02x?}");
        // As the first instruction it is refused as ever, and after a conditional exit the prefix stays Tier-0's.
        assert_eq!(after(&[], seq, &on).unwrap_err().reason, StopReason::Unsupported, "{seq:02x?}");
        let p = after(&[0x90, 0x74, 0x10], seq, &on).unwrap();
        assert_eq!((p.count, p.end_reason), (2, UNSUPPORTED_FORM), "{seq:02x?}");
    }
    // Under CR0.EM/TS or without CR4.OSFXSR fexc cuts before the FP/SIMD forms (#UD, #NM), so nothing would be joined.
    for &seq in fp {
        let p = after(&[0x90], seq, &off).unwrap();
        assert_eq!((p.count, p.end_reason), (1, UNSUPPORTED_FORM), "{seq:02x?}");
    }
    let cut: &[(&[u8], u8)] = &[
        (&[0xf0, 0xf7, 0x1b], UNSUPPORTED_FORM),       // lock neg dword [rbx]
        (&[0x9d], UNSUPPORTED_FORM),                   // popf
        (&[0x0f, 0xae, 0x03], UNSUPPORTED_FORM),       // fxsave [rbx]
        (&[0x66, 0x0f, 0xf7, 0xc1], UNSUPPORTED_FORM), // maskmovdqu xmm0, xmm1
        (&[0xfa], SYSTEM_INSTRUCTION),                 // cli
    ];
    for &(seq, reason) in cut {
        let p = after(&[0x90], seq, &on).unwrap();
        assert_eq!((p.count, p.end_reason), (1, reason), "{seq:02x?}");
    }
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut seen = [0usize; 4];
    for n in 0..60_000u32 {
        let mut code = [0u8; 16];
        for b in code.iter_mut() {
            let r = rng.next();
            *b = match r % 8 {
                0 => [0x66, 0x67, 0xf0, 0xf2, 0xf3, 0x64, 0x65, 0x36, 0x48, 0x41, 0x0f][(r >> 8) as usize % 11],
                _ => (r >> 16) as u8,
            };
        }
        let mut m = machine(&code);
        let rip = if n % 7 == 0 {
            let r = CODE + PAGE - 5;
            m.poke(r, &code[..5]);
            r
        } else {
            CODE
        };
        let k = match decode(&mut m, rip) {
            Ok(_) => 0,
            Err(DecodeOutcome::Stop) => 1,
            Err(DecodeOutcome::System) => 2,
            Err(DecodeOutcome::Fault(_)) => 3,
        };
        seen[k] += 1;
    }
    assert!(seen.iter().all(|&n| n > 100), "{seen:?}");
}

// ============================================================================
// Phase 1 Tier-0 Emitter Tests: Encoder, Block Cutter, Liveness, Invariants
// ============================================================================

#[test]
fn a64_encodes_instructions_and_atomics() {
    use super::a64::{AtomicOp, CodeBuf, Cond, Shift};
    use crate::execution::{DISPATCH_PLACEHOLDER, load_constant, svc};

    let mut raw = [0u8; 256];
    let mut cb = CodeBuf::new(&mut raw);
    let ops = [
        (cb.nop().unwrap(), NOP_WORD),
        (cb.cfinv().unwrap(), 0xd500_401f),
        (cb.dmb_ish().unwrap(), 0xd503_3bbf),
        (cb.mrs_nzcv(24).unwrap(), 0xd53b_4218),
        (cb.msr_nzcv(24).unwrap(), 0xd51b_4218),
        (cb.rmif(22, 63, 2).unwrap(), 0xba1f_86c2),
        (cb.brk(1).unwrap(), 0xd420_0020),
        (cb.brk(2).unwrap(), 0xd420_0040),
        (cb.svc(svc::LINK).unwrap(), 0xd400_0001 | (u32::from(svc::LINK) << 5)),
        // LSE atomics: size bits 1=00, 2=01, 4=10, 8=11.
        (cb.swpal(1, 21, 22, 20).unwrap(), 0x38f5_8296),
        (cb.swpal(8, 21, 22, 20).unwrap(), 0xf8f5_8296),
        (cb.ld_atomic_al(AtomicOp::Add, 4, 21, 22, 20).unwrap(), 0xb8f5_0296),
        (cb.ld_atomic_al(AtomicOp::Clr, 2, 21, 22, 20).unwrap(), 0x78f5_1296),
        (cb.ld_atomic_al(AtomicOp::Eor, 8, 21, 22, 20).unwrap(), 0xf8f5_2296),
        (cb.ld_atomic_al(AtomicOp::Set, 1, 21, 22, 20).unwrap(), 0x38f5_3296),
        (cb.casal(4, 22, 21, 20).unwrap(), 0x88f6_fe95),
        (cb.casal(8, 22, 21, 20).unwrap(), 0xc8f6_fe95),
        // Pre-index STR & post-index LDR writeback forms (`as -arch arm64` verified).
        (cb.str_pre(8, 4, 8, -8).unwrap(), 0xf81f_8d04),
        (cb.str_pre(4, 0, 1, 255).unwrap(), 0xb80f_fc20),
        (cb.str_pre(2, 2, 31, -256).unwrap(), 0x7810_0fe2),
        (cb.str_pre(1, 3, 30, 1).unwrap(), 0x3800_1fc3),
        (cb.ldr_post(8, 4, 8, 8).unwrap(), 0xf840_8504),
        (cb.ldr_post(4, 0, 1, -256).unwrap(), 0xb850_0420),
        (cb.ldr_post(2, 2, 31, 255).unwrap(), 0x784f_f7e2),
        (cb.ldr_post(1, 3, 30, -1).unwrap(), 0x385f_f7c3),
    ];
    for &(off, want) in &ops {
        assert_eq!(cb.word_at(off), Ok(want), "off={off}");
    }
    assert!(cb.str_pre(16, 0, 1, 0).is_err());
    assert!(cb.ldr_post(16, 0, 1, 0).is_err());
    assert!(cb.str_pre(8, 0, 1, -257).is_err());
    assert!(cb.str_pre(8, 0, 1, 256).is_err());
    assert!(cb.ldr_post(8, 0, 1, -257).is_err());
    assert!(cb.ldr_post(8, 0, 1, 256).is_err());
    assert!(cb.str_pre(8, 32, 1, 0).is_err());
    assert!(cb.str_pre(8, 0, 32, 0).is_err());
    assert!(cb.ldr_post(8, 32, 1, 0).is_err());
    assert!(cb.ldr_post(8, 0, 32, 0).is_err());

    // Branch placeholder + patching
    let b_off = cb.b(0).unwrap();
    assert_eq!(cb.word_at(b_off), Ok(DISPATCH_PLACEHOLDER));
    let bc_off = cb.b_cond(Cond::Hi, 0).unwrap();
    let cbz_off = cb.cbz(true, 0, 0).unwrap();
    let tbz_off = cb.tbnz(0, 12, 0).unwrap();
    let target = cb.offset();
    cb.patch_branch(b_off, target).unwrap();
    cb.patch_branch(bc_off, target).unwrap();
    cb.patch_branch(cbz_off, target).unwrap();
    cb.patch_branch(tbz_off, target).unwrap();
    assert_eq!(cb.word_at(b_off), Ok(0x1400_0004));
    assert_eq!(cb.word_at(bc_off), Ok(0x5400_0068));

    // load_u64 matches execution::load_constant
    for &val in &[0u64, 0x1234, 0xdead_beef, 0x0001_0000_0002_0003, 0xffff_8000_0040_1234] {
        let mut b = [0u8; 32];
        let mut c = CodeBuf::new(&mut b);
        let off = c.load_u64(0, val).unwrap();
        assert_eq!(off, 0);
        let (expected, n) = load_constant(val, 0);
        assert_eq!(c.offset() as usize, n * 4);
        for (k, &w) in expected[..n].iter().enumerate() {
            assert_eq!(c.word_at((k * 4) as u32), Ok(w), "val={val:#x} k={k}");
        }
    }
    let _ = Shift::Lsl;
}

#[test]
fn decode_block_boundaries_limits_and_stops() {
    let cfg = EmitConfig::default();

    // Exact page boundary fit vs cross-page split:
    // NOP (1B) + ADD EAX, ECX (2B, 0x01 c8) at rip = 0x1000 - 3 fits cleanly; adding one more byte stops before cross-page.
    let bytes = [0x90u8, 0x01, 0xc8, 0x01, 0xd0];
    let p_exact = decode_block(0x1000 - 3, &bytes[..3], &cfg).unwrap();
    assert_eq!((p_exact.count, p_exact.guest_bytes), (2, 3));
    let p_cross = decode_block(0x1000 - 2, &bytes, &cfg).unwrap();
    // Only NOP fits before 2-byte ADD crosses 0x1000
    assert_eq!(
        (p_cross.count, p_cross.guest_bytes, p_cross.end_reason),
        (1, 1, crate::code_object::end_reason::END_OF_INPUT)
    );
    // Crossing at insn 0 refuses cleanly
    let cross0 = decode_block(0x1000 - 1, &[0x01, 0xc8], &cfg).unwrap_err();
    assert_eq!(cross0.reason, StopReason::CrossPage);
    assert!(!cross0.is_system);

    // MAX_INSNS cap
    let nops = [0x90u8; MAX_INSNS + 8];
    let p32 = decode_block(CODE, &nops, &cfg).unwrap();
    assert_eq!(
        (p32.count, p32.guest_bytes, p32.end_reason),
        (MAX_INSNS, MAX_INSNS as u32, crate::code_object::end_reason::MAX_INSTRUCTIONS)
    );

    // MAX_GUEST_BYTES = 256 cap (using 10-byte MOVABS RAX, imm64 = 48 b8 + 8B imm)
    let mut big = Vec::new();
    for _ in 0..30 {
        big.extend_from_slice(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8]);
    }
    let p_bytes = decode_block(CODE, &big, &cfg).unwrap();
    assert!(p_bytes.guest_bytes <= MAX_GUEST_BYTES as u32);
    assert_eq!(p_bytes.count, 25);

    // Default Tier-0 caps at 4 link points (3 Jcc + fallthrough, matching FEX `--ext-conds 4`),
    // while `max_link_points = MAX_LINK_POINTS` (8) allows 7 Jcc + fallthrough.
    let mut eight_jcc = Vec::new();
    for i in 0..8u8 {
        eight_jcc.extend_from_slice(&[0x74, 0x20 + i]); // je +disp (2B)
        eight_jcc.push(0x90); // nop (1B)
    }
    let p_jcc4 = decode_block(CODE, &eight_jcc, &cfg).unwrap();
    assert_eq!((p_jcc4.count, p_jcc4.guest_bytes), (6, 9));
    let mut cfg8 = cfg;
    cfg8.max_link_points = MAX_LINK_POINTS;
    let p_jcc8 = decode_block(CODE, &eight_jcc, &cfg8).unwrap();
    assert_eq!((p_jcc8.count, p_jcc8.guest_bytes), (14, 21));

    // Clean stops before what fexc would not join to the block either, and before LOCK NEG
    let cuts: &[(&[u8], bool, u8)] = &[
        (&[0x90, 0x0f, 0xa2], true, crate::code_object::end_reason::SYSTEM_INSTRUCTION), // cpuid
        (&[0x90, 0x0f, 0x05], true, crate::code_object::end_reason::SYSTEM_INSTRUCTION), // syscall
        (&[0x90, 0x8c, 0xc0], false, crate::code_object::end_reason::UNSUPPORTED_FORM),  // mov ax, es
        (&[0x90, 0x66, 0x0f, 0xc8], false, crate::code_object::end_reason::UNSUPPORTED_FORM), // 16-bit bswap
        (&[0x90, 0xf0, 0x01, 0xc8], false, crate::code_object::end_reason::UNSUPPORTED_FORM), // lock add reg, reg
        (&[0x90, 0xf0, 0xf7, 0x1b], false, crate::code_object::end_reason::UNSUPPORTED_FORM), // lock neg [rbx]
    ];
    for &(seq, is_sys, er) in cuts {
        let p = decode_block(CODE, seq, &cfg).unwrap();
        assert_eq!((p.count, p.end_reason), (1, er), "{seq:02x?}");
        let err = decode_block(CODE, &seq[1..], &cfg).unwrap_err();
        assert_eq!(err.is_system, is_sys, "{seq:02x?}");
    }
}

#[test]
fn pic_reloc_contract() {
    use crate::execution::relocate_code_mode;
    use crate::pic;

    // 1. Canonical user block with RIP-relative EA, Jcc, CALL rel32, CALL rax, JMP, fallthrough.
    let mut code = [0u8; 16 * 1024];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let mut relocs = [0u32; crate::execution::cache::MAX_RELOCS as usize];

    let guest_rip_ea_call = [
        0x48, 0x8b, 0x05, 0x20, 0x00, 0x00, 0x00, // mov rax, [rip + 0x20]
        0x48, 0x8d, 0x0d, 0xf0, 0xff, 0xff, 0xff, // lea rcx, [rip - 0x10]
        0x75, 0x10,                               // jne +0x10
        0xe8, 0x30, 0x00, 0x00, 0x00,             // call +0x30
    ];
    let rip_user = 0x7f12_3456_7400u64;
    let cfg = EmitConfig::default();
    let e = compile_block_with_relocs(
        rip_user,
        &guest_rip_ea_call,
        &cfg,
        &mut code,
        &mut sites,
        &mut links,
        &mut relocs,
    )
    .unwrap();
    assert!(e.relocatable);
    assert_eq!(e.body_offset, 4);
    assert_eq!(e.relocs_len, 5, "2 RIP EAs + 1 CALL retaddr + 2 LinkPoints (call + jcc)");

    let raw = code[..e.code_len as usize].to_vec();
    let rel = &relocs[..e.relocs_len];
    pic::eligible(&raw, rel, &links[..e.links_len], rip_user, false).expect("pic::eligible");

    let mut pic_code = raw.clone();
    let mut pic_links = [LinkPoint::NONE; MAX_LINK_POINTS];
    pic_links[..e.links_len].copy_from_slice(&links[..e.links_len]);
    pic::rewrite(&mut pic_code, rel, &mut pic_links, rip_user, false).expect("pic::rewrite");
    assert!(pic::proved(
        |o| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap()),
        |o| u32::from_le_bytes(pic_code[o..o + 4].try_into().unwrap()),
        raw.len(),
        rel,
        &pic_links,
        rip_user,
        e.dispatch_exit,
        false,
    ));

    // Also test indirect CALL rax (`ff d0`) + JMP + fallthrough under relocate_code_mode.
    let guest_ind = [
        0xff, 0xd0,       // call rax
    ];
    let e_ind = compile_block_with_relocs(
        rip_user,
        &guest_ind,
        &cfg,
        &mut code,
        &mut sites,
        &mut links,
        &mut relocs,
    )
    .unwrap();
    assert!(e_ind.relocatable);
    assert_eq!(e_ind.relocs_len, 1);
    let raw_ind = code[..e_ind.code_len as usize].to_vec();
    let rel_ind = &relocs[..e_ind.relocs_len];
    pic::eligible(&raw_ind, rel_ind, &links[..e_ind.links_len], rip_user, false).unwrap();
    let mut reloc_code = raw_ind.clone();
    let mut reloc_links = [LinkPoint::NONE; MAX_LINK_POINTS];
    reloc_links[..e_ind.links_len].copy_from_slice(&links[..e_ind.links_len]);
    relocate_code_mode(
        &mut reloc_code,
        rel_ind,
        &mut reloc_links,
        rip_user,
        0x7f34_5678_9400,
        e_ind.guest_bytes,
        false,
    )
    .expect("relocate_code_mode");

    // 2. Canonical upper-half kernel address + sequential JMP + fallthrough (`4-word` `load_rip_u64`).
    let rip_kern = 0xffff_8880_1234_5600u64;
    let e_kern = compile_block_with_relocs(
        rip_kern,
        &[0x48, 0x01, 0xc8, 0xeb, 0x10], // add rax, rcx; jmp +0x10
        &cfg,
        &mut code,
        &mut sites,
        &mut links,
        &mut relocs,
    )
    .unwrap();
    assert!(e_kern.relocatable);
    let raw_k = code[..e_kern.code_len as usize].to_vec();
    pic::eligible(&raw_k, &relocs[..e_kern.relocs_len], &links[..e_kern.links_len], rip_kern, false).unwrap();

    // 3. Non-canonical branch fallback marks `relocatable == false` and `relocs_len == 0`.
    let rip_edge = 0x0000_7fff_ffff_fff8u64;
    let e_nc = compile_block_with_relocs(
        rip_edge,
        &[0xeb, 0x20], // jmp +0x20 -> 0x0000_8000_0000_001a (non-canonical)
        &cfg,
        &mut code,
        &mut sites,
        &mut links,
        &mut relocs,
    )
    .unwrap();
    assert!(!e_nc.relocatable);
    assert_eq!(e_nc.relocs_len, 0);
}

#[test]
fn liveness_and_prologue_layout() {
    let mut code = [0u8; 4096];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];

    // Header (0..4) + entry body directly at ENTRY_OFFSET (4).
    let block_bytes = [
        0x48, 0x01, 0xc8, // add rax, rcx (live flags clobbered by next add => PF/AF/CF dead!)
        0x48, 0x01, 0xd0, // add rax, rdx (last insn before exit => all flags + cf_inv=true live)
    ];
    let e0 = compile_block(CODE, &block_bytes, &EmitConfig::default(), &mut code, &mut sites, &mut links).unwrap();
    assert_eq!(e0.body_offset, 4);
    assert_eq!(&code[0..4], &[0, 0, 0, 0]);

    // Liveness: check dead PF/AF elides x26/x27 writes on insn 0, INC skips mrs/rmif before ADD
    let plan = decode_block(CODE, &[0x48, 0xff, 0xc0, 0x48, 0x01, 0xc8], &EmitConfig::default()).unwrap();
    let mut live = [liveness::FlagInfo::default(); 2];
    liveness::analyze_block(&plan.insns[..2], &mut live);
    assert_eq!(live[0].live_out, 0); // ADD writes F_ALL so live_out[0] == 0!
    assert_eq!(live[1].live_out, liveness::F_ALL);

    // Site barrier before PUSH reg (`FF /6`) and POP reg (`8F /0`): F_ALL must be live out of insn 0!
    let plan_push = decode_block(CODE, &[0x48, 0x01, 0xc8, 0xff, 0xf3], &EmitConfig::default()).unwrap();
    liveness::analyze_block(&plan_push.insns[..2], &mut live);
    assert_eq!(live[0].live_out, liveness::F_ALL);

    let plan_pop_8f = decode_block(CODE, &[0x48, 0x01, 0xc8, 0x8f, 0xc1, 0x31, 0xc0], &EmitConfig::default()).unwrap();
    let mut live3 = [liveness::FlagInfo::default(); 3];
    liveness::analyze_block(&plan_pop_8f.insns[..3], &mut live3);
    assert_eq!(live3[0].live_out, liveness::F_ALL);
}

fn check_emitted_invariants(rip: u64, bytes: &[u8], cfg: &EmitConfig) -> EmittedBlock {
    use crate::code_object::{NONE32, SEG_SS, WB_NONE, WB_POST, WB_PRE, completion, kind};
    use crate::execution::{DISPATCH_PLACEHOLDER, link_point};
    use crate::pic::svc_slot;

    let mut code = [0u8; 16 * 1024];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let mut relocs = [0u32; crate::execution::cache::MAX_RELOCS as usize];
    let e = compile_block_with_relocs(rip, bytes, cfg, &mut code, &mut sites, &mut links, &mut relocs).unwrap();
    assert_eq!(e.code_len % 4, 0);
    assert_eq!(e.body_offset, 4);
    assert_eq!(e.hot_body_end % 4, 0);
    assert!(e.hot_body_end >= e.body_offset && e.hot_body_end < e.code_len);
    assert!(e.sites_len <= MAX_SITES);
    assert!(e.links_len <= cfg.max_link_points);
    if e.dispatch_exit != 0 {
        assert_eq!(
            u32::from_le_bytes(code[e.dispatch_exit as usize..e.dispatch_exit as usize + 4].try_into().unwrap()),
            DISPATCH_PLACEHOLDER
        );
    }

    let word_at = |off: u64| -> u32 {
        let i = off as usize;
        u32::from_le_bytes(code[i..i + 4].try_into().unwrap())
    };
    let svc_link_word = 0xd400_0001u32 | (u32::from(crate::execution::svc::LINK) << 5);
    for lp in &links[..e.links_len] {
        assert!(link_point(word_at, e.code_len, lp, false), "invalid link point {lp:?}");
        assert_eq!(word_at(svc_slot(word_at, lp)), svc_link_word, "missing svc slot for {lp:?}");
        assert!(canonical(lp.target), "non-canonical literal link target {:#x}", lp.target);
    }
    if e.relocatable {
        if let Err(why) = crate::pic::eligible(
            &code[..e.code_len as usize],
            &relocs[..e.relocs_len],
            &links[..e.links_len],
            rip,
            false,
        ) {
            assert_eq!(why, crate::pic::refusal::REACH, "unexpected pic refusal {why} at rip={rip:#x}");
        }
    } else {
        assert_eq!(e.relocs_len, 0);
    }

    let mut prev_nat = None;
    let sites_slice = &sites[..e.sites_len];
    for s in sites_slice {
        assert!(s.native_offset >= e.body_offset && s.native_offset < e.code_len);
        assert_eq!(s.native_offset % 4, 0);
        match s.writeback {
            WB_NONE => assert_eq!(s.writeback_delta, 0),
            WB_PRE => {
                assert!(matches!(s.kind, kind::PUSH | kind::SPLIT));
                assert_eq!((s.width, s.imm, s.writeback_delta), (8, -8, -8));
            }
            WB_POST => {
                assert_eq!(s.kind, kind::POP);
                assert_eq!((s.width, s.imm, s.writeback_delta), (8, 0, 8));
            }
            other => panic!("unexpected writeback {other} on {s:?}"),
        }
        assert!(s.segment <= SEG_SS);
        assert_eq!(s.located, 1);
        if let Some(prev) = prev_nat {
            assert!(s.native_offset > prev, "non-ascending site offset: {prev} >= {}", s.native_offset);
        }
        prev_nat = Some(s.native_offset);

        match s.kind {
            kind::GUARD => assert_eq!(word_at(u64::from(s.native_offset)), 0xd420_0020),
            kind::STACK => {
                assert_eq!(word_at(u64::from(s.native_offset)), 0xd420_0140);
                assert_eq!(s.base_reg, crate::execution::SRA[4]);
                assert_eq!(s.imm, 0);
                assert_eq!(s.writeback, WB_NONE);
            }
            kind::SPLIT => {
                assert_eq!(word_at(u64::from(s.native_offset)), 0xd420_0040);
                assert!(s.width > 1);
                assert!(s.data_class == crate::code_object::CLASS_FPR || s.data_reg[0] > 1);
                let paired = sites_slice.iter().find(|p| p.native_offset == s.guest_offset2);
                assert!(paired.is_some(), "split site {s:?} has no paired store");
                let store = paired.unwrap();
                assert_eq!(store.width, s.width);
                assert_eq!(store.data_reg[0], s.data_reg[0]);
                assert_eq!(store.data_class, s.data_class);
                assert_eq!(store.writeback, s.writeback);
                assert_eq!(store.writeback_delta, s.writeback_delta);
                assert_eq!(store.imm, s.imm);
            }
            kind::ALIGN => {
                assert_eq!(word_at(u64::from(s.native_offset)), 0xd420_0080);
                assert_eq!(s.width, 16);
                assert_eq!(s.data_class, crate::code_object::CLASS_FPR);
                assert!(!matches!(s.base_reg, 0 | 31));
                let paired = sites_slice.iter().find(|p| p.native_offset == s.guest_offset2);
                assert!(paired.is_some(), "align site {s:?} has no paired access");
                let acc = paired.unwrap();
                assert!(matches!(acc.kind, kind::LOAD | kind::STORE));
                assert_eq!(acc.width, 16);
                assert_eq!(acc.data_class, crate::code_object::CLASS_FPR);
                assert_eq!(acc.data_reg[0], s.data_reg[0]);
            }
            kind::LOAD | kind::STORE => {
                if s.guest_offset2 != NONE32 {
                    assert!(completion(s).is_some(), "invalid MMIO completion on {s:?}");
                }
            }
            _ => {}
        }
    }
    e
}

#[test]
fn structural_invariants_and_random_blocks() {
    let cfg = EmitConfig::default();
    // Curated corpus exercising all supported classes & prefixes
    let corpus: &[&[u8]] = &[
        &[0x48, 0x8b, 0x03, 0x48, 0x89, 0x4b, 0x08, 0xc3], // mov rax, [rbx]; mov [rbx+8], rcx; ret
        &[0xf0, 0x48, 0x01, 0x0b, 0xf0, 0x48, 0x0f, 0xb1, 0x0b, 0x87, 0x03], // lock add; lock cmpxchg; xchg
        &[0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0, 0, 0, 0x65, 0x48, 0x89, 0x03], // fs/gs
        &[0x74, 0x04, 0x75, 0x08, 0x0f, 0x8c, 0x10, 0, 0, 0, 0xeb, 0x02], // 3 jcc + jmp
        &[0x48, 0xff, 0xd0], // call rax
        &[0xff, 0x13],       // call [rbx]
        &[0x48, 0xcf],       // iret (system refusal handled separately)
        &[0x8f, 0x44, 0x24, 0x08, 0xc9, 0xc2, 0x10, 0x00], // pop [rsp+8]; leave; ret 16
        &[0xd3, 0x03, 0xd2, 0x3b, 0xf0, 0x0f, 0xba, 0x2b, 3], // rol/sar by cl on [rbx]; lock bts [rbx], 3
        &[0x0f, 0x57, 0xc0, 0x66, 0x0f, 0xef, 0xc9, 0x0f, 0x28, 0x03, 0x0f, 0x29, 0x43, 0x10, 0xf3, 0x0f, 0x6f, 0x13, 0xf3, 0x0f, 0x7f, 0x53, 0x08], // sse xorps/pxor/movaps/movdqu
        &[0x66, 0x48, 0x0f, 0x6e, 0xc0, 0x66, 0x48, 0x0f, 0x7e, 0xc3, 0xf3, 0x0f, 0x7e, 0xc8, 0x66, 0x0f, 0xd6, 0xc8], // movq gpr/xmm
        &[0xf6, 0xc3, 0x0f, 0xf7, 0xc1, 0xaa, 0x00, 0x00, 0x00], // f6/f7 /0 test
        &[0xf6, 0xcb, 0x0f], // f6 /1 refused (matches fexc REFUSED_FORMS)
    ];
    for &seq in corpus {
        if seq == &[0x48, 0xcf] || seq == &[0xf6, 0xcb, 0x0f] {
            assert!(compile_block(CODE, seq, &cfg, &mut [0; 4096], &mut [unsafe { core::mem::zeroed() }; MAX_SITES], &mut [LinkPoint::NONE; MAX_LINK_POINTS]).is_err());
        } else {
            check_emitted_invariants(CODE, seq, &cfg);
        }
    }

    // 20,000 random byte buffers: zero panics, all emitted blocks satisfy structural invariants.
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut compiled = 0usize;
    let mut refused = 0usize;
    for n in 0..20_000u32 {
        let mut buf = [0u8; 64];
        for b in buf.iter_mut() {
            let r = rng.next();
            *b = match r % 7 {
                0 => [0x48, 0x4c, 0x66, 0xf0, 0xf3, 0x0f, 0x89, 0x8b, 0x01, 0x74, 0xc3, 0x90][(r >> 8) as usize % 12],
                _ => (r >> 16) as u8,
            };
        }
        let rip = if n % 11 == 0 { CODE + PAGE - 9 } else { CODE };
        match decode_block(rip, &buf, &cfg) {
            Ok(_) => {
                check_emitted_invariants(rip, &buf, &cfg);
                compiled += 1;
            }
            Err(_) => {
                refused += 1;
            }
        }
    }
    assert!(compiled > 1_000 && refused > 1_000, "compiled={compiled} refused={refused}");
}

// ============================================================================
// Apple Silicon Executable Differential Verification
// ============================================================================

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod arm64_exec {
    use super::*;
    use crate::code_object::{SEG_DS, SEG_SS, Site, kind};
    use crate::execution::{ARITHMETIC_FLAGS, DISPATCH_PLACEHOLDER, frame, guest_flags, native_flags, svc};

    #[repr(C, align(16))]
    #[derive(Clone, Copy, Debug)]
    struct JitState {
        gpr: [u64; 16],      // offset 0..128
        pf: u64,             // offset 128
        af: u64,             // offset 136
        nzcv: u64,           // offset 144
        exit_rip: u64,       // offset 152
        exit_tag: u64,       // offset 160
        frame_ptr: u64,      // offset 168
        scr: [u64; 5],       // offset 176..216 (x20..x24)
        _pad: u64,           // offset 216..224
        xmm: [[u64; 2]; 16], // offset 224..480 (v16..v31)
    }

    impl Default for JitState {
        fn default() -> Self {
            Self {
                gpr: [0; 16],
                pf: 0,
                af: 0,
                nzcv: 0,
                exit_rip: 0,
                exit_tag: 0,
                frame_ptr: 0,
                scr: [0; 5],
                _pad: 0,
                xmm: [[0; 2]; 16],
            }
        }
    }

    impl JitState {
        fn read_a64_reg(&self, reg: u8) -> u64 {
            match reg {
                0 => self.exit_rip,
                4 => self.gpr[0],
                7 => self.gpr[1],
                5 => self.gpr[2],
                6 => self.gpr[3],
                8 => self.gpr[4],
                9 => self.gpr[5],
                10 => self.gpr[6],
                11 => self.gpr[7],
                12 => self.gpr[8],
                13 => self.gpr[9],
                14 => self.gpr[10],
                15 => self.gpr[11],
                16 => self.gpr[12],
                17 => self.gpr[13],
                19 => self.gpr[14],
                29 => self.gpr[15],
                20..=24 => self.scr[usize::from(reg - 20)],
                26 => self.pf,
                27 => self.af,
                28 => self.frame_ptr,
                31 => 0,
                _ => panic!("unexpected A64 register {reg}"),
            }
        }
    }

    core::arch::global_asm!(
        ".globl _natemu_tier0_test_call",
        "_natemu_tier0_test_call:",
        "sub sp, sp, #112",
        "stp x19, x20, [sp, #0]",
        "stp x21, x22, [sp, #16]",
        "stp x23, x24, [sp, #32]",
        "stp x25, x26, [sp, #48]",
        "stp x27, x28, [sp, #64]",
        "stp x29, x30, [sp, #80]",
        "str x0, [sp, #96]",
        "mov x2, x1",
        "ldr x3, [x0, #144]",
        "msr nzcv, x3",
        "ldr x26, [x0, #128]",
        "ldr x27, [x0, #136]",
        "ldr x28, [x0, #168]",
        "mov x20, #0",
        "mov x21, #0",
        "mov x22, #0",
        "mov x23, #0",
        "mov x24, #0",
        "ldr x4,  [x0, #0]",
        "ldr x7,  [x0, #8]",
        "ldr x5,  [x0, #16]",
        "ldr x6,  [x0, #24]",
        "ldr x8,  [x0, #32]",
        "ldr x9,  [x0, #40]",
        "ldr x10, [x0, #48]",
        "ldr x11, [x0, #56]",
        "ldr x12, [x0, #64]",
        "ldr x13, [x0, #72]",
        "ldr x14, [x0, #80]",
        "ldr x15, [x0, #88]",
        "ldr x16, [x0, #96]",
        "ldr x17, [x0, #104]",
        "ldr x19, [x0, #112]",
        "ldr x29, [x0, #120]",
        "add x3, x0, #224",
        "ldp q16, q17, [x3, #0]",
        "ldp q18, q19, [x3, #32]",
        "ldp q20, q21, [x3, #64]",
        "ldp q22, q23, [x3, #96]",
        "ldp q24, q25, [x3, #128]",
        "ldp q26, q27, [x3, #160]",
        "ldp q28, q29, [x3, #192]",
        "ldp q30, q31, [x3, #224]",
        "mov x0, #0",
        "mov x1, #0",
        "mov x3, #0",
        "blr x2",
        "mrs x3, nzcv",
        "ldr x1, [sp, #96]",
        "str x3, [x1, #144]",
        "str x0, [x1, #152]",
        "str x2, [x1, #160]",
        "add x3, x1, #224",
        "stp q16, q17, [x3, #0]",
        "stp q18, q19, [x3, #32]",
        "stp q20, q21, [x3, #64]",
        "stp q22, q23, [x3, #96]",
        "stp q24, q25, [x3, #128]",
        "stp q26, q27, [x3, #160]",
        "stp q28, q29, [x3, #192]",
        "stp q30, q31, [x3, #224]",
        "str x26, [x1, #128]",
        "str x27, [x1, #136]",
        "str x4,  [x1, #0]",
        "str x7,  [x1, #8]",
        "str x5,  [x1, #16]",
        "str x6,  [x1, #24]",
        "str x8,  [x1, #32]",
        "str x9,  [x1, #40]",
        "str x10, [x1, #48]",
        "str x11, [x1, #56]",
        "str x12, [x1, #64]",
        "str x13, [x1, #72]",
        "str x14, [x1, #80]",
        "str x15, [x1, #88]",
        "str x16, [x1, #96]",
        "str x17, [x1, #104]",
        "str x19, [x1, #112]",
        "str x29, [x1, #120]",
        "str x20, [x1, #176]",
        "str x21, [x1, #184]",
        "str x22, [x1, #192]",
        "str x23, [x1, #200]",
        "str x24, [x1, #208]",
        "ldp x19, x20, [sp, #0]",
        "ldp x21, x22, [sp, #16]",
        "ldp x23, x24, [sp, #32]",
        "ldp x25, x26, [sp, #48]",
        "ldp x27, x28, [sp, #64]",
        "ldp x29, x30, [sp, #80]",
        "add sp, sp, #112",
        "ret",
        ".globl _natemu_tier0_test_div_u",
        "_natemu_tier0_test_div_u:",
        "mov x3, #0",
        "b _natemu_tier0_test_div_common",
        ".globl _natemu_tier0_test_div_s",
        "_natemu_tier0_test_div_s:",
        "mov x3, #1",
        "_natemu_tier0_test_div_common:",
        "sub sp, sp, #432",
        "stp x4,  x5,  [sp, #0]",
        "stp x6,  x7,  [sp, #16]",
        "stp x8,  x9,  [sp, #32]",
        "stp x10, x11, [sp, #48]",
        "stp x12, x13, [sp, #64]",
        "stp x14, x15, [sp, #80]",
        "stp x16, x17, [sp, #96]",
        "stp x29, x30, [sp, #112]",
        "mrs x4, nzcv",
        "str x4, [sp, #128]",
        "add x5, sp, #144",
        "stp q16, q17, [x5, #0]",
        "stp q18, q19, [x5, #32]",
        "stp q20, q21, [x5, #64]",
        "stp q22, q23, [x5, #96]",
        "stp q24, q25, [x5, #128]",
        "stp q26, q27, [x5, #160]",
        "stp q28, q29, [x5, #192]",
        "stp q30, q31, [x5, #224]",
        "add x4, sp, #400",
        "bl _natemu_tier0_test_div_rust",
        "add x5, sp, #144",
        "ldp q16, q17, [x5, #0]",
        "ldp q18, q19, [x5, #32]",
        "ldp q20, q21, [x5, #64]",
        "ldp q22, q23, [x5, #96]",
        "ldp q24, q25, [x5, #128]",
        "ldp q26, q27, [x5, #160]",
        "ldp q28, q29, [x5, #192]",
        "ldp q30, q31, [x5, #224]",
        "ldr x4, [sp, #128]",
        "msr nzcv, x4",
        "ldp x29, x30, [sp, #112]",
        "ldp x16, x17, [sp, #96]",
        "ldp x14, x15, [sp, #80]",
        "ldp x12, x13, [sp, #64]",
        "ldp x10, x11, [sp, #48]",
        "ldp x8,  x9,  [sp, #32]",
        "ldp x6,  x7,  [sp, #16]",
        "ldp x4,  x5,  [sp, #0]",
        "ldp x0,  x1,  [sp, #400]",
        "ldr x2,       [sp, #416]",
        "add sp, sp, #432",
        "ret",
    );

    static DIV_SLOW_CALLS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    #[unsafe(no_mangle)]
    extern "C" fn natemu_tier0_test_div_rust(hi: u64, lo: u64, div: u64, signed: u64, out: *mut [u64; 3]) {
        DIV_SLOW_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let res = match crate::execution::divide(signed != 0, hi, lo, div) {
            Some((q, r)) => [q, r, 0],
            None => [0, 0, 1],
        };
        unsafe { *out = res };
    }

    unsafe extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn sys_icache_invalidate(start: *mut u8, len: usize);
        fn natemu_tier0_test_call(state: *mut JitState, entry: *const u8);
        fn natemu_tier0_test_div_u();
        fn natemu_tier0_test_div_s();
    }

    const TAG_DISPATCH: u64 = 0x100;
    const TAG_SITE_BASE: u64 = 0x1000;

    #[derive(Clone, Debug)]
    struct StagedBlock {
        entry_off: usize,
        sites: Vec<Site>,
        links: Vec<LinkPoint>,
    }

    struct ExecArena {
        ptr: *mut u8,
        cap: usize,
        len: usize,
        sealed: bool,
    }

    impl ExecArena {
        fn new(cap: usize) -> Self {
            let aligned = (cap + 0x3fff) & !0x3fff;
            let ptr = unsafe { mmap(core::ptr::null_mut(), aligned, 3, 0x1002, -1, 0) };
            assert!(ptr as isize != -1, "mmap arena failed");
            Self { ptr, cap: aligned, len: 0, sealed: false }
        }

        fn stage(&mut self, rip: u64, guest: &[u8], cfg: &EmitConfig) -> StagedBlock {
            assert!(!self.sealed);
            let mut code = [0u8; 16 * 1024];
            let mut sites_arr = [unsafe { core::mem::zeroed() }; MAX_SITES];
            let mut links_arr = [LinkPoint::NONE; MAX_LINK_POINTS];
            let emitted = compile_block(rip, guest, cfg, &mut code, &mut sites_arr, &mut links_arr).unwrap();
            self.stage_compiled(emitted, &code, &sites_arr, &links_arr)
        }

        fn stage_in_page(&mut self, rip: u64, page: &[u8], cfg: &EmitConfig) -> StagedBlock {
            assert!(!self.sealed);
            let mut code = [0u8; 16 * 1024];
            let mut sites_arr = [unsafe { core::mem::zeroed() }; MAX_SITES];
            let mut links_arr = [LinkPoint::NONE; MAX_LINK_POINTS];
            let emitted = compile_block_in_page(rip, page, cfg, &mut code, &mut sites_arr, &mut links_arr).unwrap();
            self.stage_compiled(emitted, &code, &sites_arr, &links_arr)
        }

        fn stage_compiled(
            &mut self,
            emitted: EmittedBlock,
            code: &[u8],
            sites_arr: &[Site],
            links_arr: &[LinkPoint],
        ) -> StagedBlock {

            let base = (self.len + 15) & !15;
            let mut cursor = base + emitted.code_len as usize;
            let svc_div_u_word = 0xd400_0001u32 | (u32::from(svc::DIV_U) << 5);
            let svc_div_s_word = 0xd400_0001u32 | (u32::from(svc::DIV_S) << 5);
            let mut div_svcs: Vec<(usize, bool)> = Vec::new();
            for off in (0..emitted.code_len as usize).step_by(4) {
                let w = u32::from_le_bytes(code[off..off + 4].try_into().unwrap());
                if w == svc_div_u_word {
                    div_svcs.push((base + off, false));
                } else if w == svc_div_s_word {
                    div_svcs.push((base + off, true));
                }
            }

            let stubs_needed = emitted.links_len + usize::from(emitted.dispatch_exit != 0) + 1 + emitted.sites_len;
            assert!(cursor + stubs_needed * 8 + div_svcs.len() * 40 <= self.cap, "ExecArena overflow");

            unsafe {
                core::ptr::copy_nonoverlapping(code.as_ptr(), self.ptr.add(base), emitted.code_len as usize);
            }

            let write_stub = |buf: *mut u8, cur: &mut usize, br_off: usize, tag: u16| unsafe {
                let stub_off = *cur;
                let movz = 0xd280_0002u32 | (u32::from(tag) << 5); // movz x2, #tag
                let ret = 0xd65f_03c0u32;
                core::ptr::copy_nonoverlapping(movz.to_le_bytes().as_ptr(), buf.add(stub_off), 4);
                core::ptr::copy_nonoverlapping(ret.to_le_bytes().as_ptr(), buf.add(stub_off + 4), 4);
                let disp = ((stub_off as isize - br_off as isize) >> 2) as i32;
                let b_word = 0x1400_0000u32 | ((disp as u32) & 0x03ff_ffff);
                core::ptr::copy_nonoverlapping(b_word.to_le_bytes().as_ptr(), buf.add(br_off), 4);
                *cur += 8;
            };

            let svc_link_word = 0xd400_0001u32 | (u32::from(svc::LINK) << 5);
            for (k, lp) in links_arr[..emitted.links_len].iter().enumerate() {
                let mut svc_off = None;
                for delta in (0..=16).step_by(4) {
                    let o = lp.offset as usize + delta;
                    if o + 4 <= emitted.code_len as usize
                        && u32::from_le_bytes(code[o..o + 4].try_into().unwrap()) == svc_link_word
                    {
                        svc_off = Some(base + o);
                        break;
                    }
                }
                write_stub(self.ptr, &mut cursor, svc_off.expect("svc #LINK"), k as u16);
            }

            if emitted.dispatch_exit != 0 {
                assert_eq!(
                    u32::from_le_bytes(code[emitted.dispatch_exit as usize..emitted.dispatch_exit as usize + 4].try_into().unwrap()),
                    DISPATCH_PLACEHOLDER
                );
                write_stub(self.ptr, &mut cursor, base + emitted.dispatch_exit as usize, TAG_DISPATCH as u16);
            }

            for (s_idx, s) in sites_arr[..emitted.sites_len].iter().enumerate() {
                if matches!(
                    s.kind,
                    kind::GUARD
                        | kind::SPLIT
                        | kind::DIVIDE
                        | kind::ALIGN
                        | kind::STACK
                        | kind::SEGMENT
                ) {
                    write_stub(
                        self.ptr,
                        &mut cursor,
                        base + s.native_offset as usize,
                        (TAG_SITE_BASE + s_idx as u64) as u16,
                    );
                }
            }
            for (svc_off, signed) in div_svcs {
                let stub_off = cursor;
                let target = if signed {
                    natemu_tier0_test_div_s as *const () as usize as u64
                } else {
                    natemu_tier0_test_div_u as *const () as usize as u64
                };
                let back_disp = (((svc_off + 4) as isize - (stub_off + 36) as isize) >> 2) as i32;
                let words: [u32; 10] = [
                    0xd100_43ff,                                              // sub sp, sp, #16
                    0xa900_7be3,                                              // stp x3, x30, [sp]
                    0xd280_0003 | (((target & 0xffff) as u32) << 5),          // movz x3, #lo0
                    0xf2a0_0003 | ((((target >> 16) & 0xffff) as u32) << 5),  // movk x3, #lo1, lsl #16
                    0xf2c0_0003 | ((((target >> 32) & 0xffff) as u32) << 5),  // movk x3, #lo2, lsl #32
                    0xf2e0_0003 | ((((target >> 48) & 0xffff) as u32) << 5),  // movk x3, #lo3, lsl #48
                    0xd63f_0060,                                              // blr x3
                    0xa940_7be3,                                              // ldp x3, x30, [sp]
                    0x9100_43ff,                                              // add sp, sp, #16
                    0x1400_0000 | ((back_disp as u32) & 0x03ff_ffff),         // b svc_off + 4
                ];
                unsafe {
                    for (idx, w) in words.iter().enumerate() {
                        core::ptr::copy_nonoverlapping(w.to_le_bytes().as_ptr(), self.ptr.add(stub_off + idx * 4), 4);
                    }
                    let disp = ((stub_off as isize - svc_off as isize) >> 2) as i32;
                    let b_word = 0x1400_0000u32 | ((disp as u32) & 0x03ff_ffff);
                    core::ptr::copy_nonoverlapping(b_word.to_le_bytes().as_ptr(), self.ptr.add(svc_off), 4);
                }
                cursor += 40;
            }
            self.len = cursor;

            StagedBlock {
                entry_off: base + emitted.body_offset as usize,
                sites: sites_arr[..emitted.sites_len].to_vec(),
                links: links_arr[..emitted.links_len].to_vec(),
            }
        }

        fn seal(&mut self) {
            assert!(!self.sealed);
            unsafe {
                assert_eq!(mprotect(self.ptr, self.cap, 5), 0, "mprotect RX");
                sys_icache_invalidate(self.ptr, self.len);
            }
            self.sealed = true;
        }

        fn run(&self, blk: &StagedBlock, state: &mut JitState) {
            assert!(self.sealed);
            unsafe {
                natemu_tier0_test_call(state as *mut JitState, self.ptr.add(blk.entry_off));
            }
        }
    }

    impl Drop for ExecArena {
        fn drop(&mut self) {
            unsafe {
                munmap(self.ptr, self.cap);
            }
        }
    }

    fn init_state_with_flags(rflags: u64, frame_buf: &mut [u8; 0x500]) -> JitState {
        let (nzcv, pf, af) = native_flags(rflags);
        frame_buf.fill(0);
        frame_buf[frame::DF as usize] = if rflags & DF != 0 { 0xff } else { 1 };
        JitState {
            pf,
            af,
            nzcv,
            frame_ptr: frame_buf.as_mut_ptr() as u64,
            ..Default::default()
        }
    }

    #[test]
    fn exec_matches_interp_vectors_5408() {
        const VECTORS: &str = include_str!("../../tests/interp_vectors.txt");
        let names = [
            "add", "or", "adc", "sbb", "and", "sub", "xor", "cmp", "test", "inc", "dec", "shl", "shr", "sar", "bt",
            "bts", "btr", "btc", "xadd",
        ];

        // Build and stage the 19 x 3 = 57 unique x86 register-form encodings once in a sealed arena.
        let mut arena = ExecArena::new(128 * 1024);
        let mut staged: [[Option<StagedBlock>; 4]; 19] = core::array::from_fn(|_| core::array::from_fn(|_| None));
        let cfg = EmitConfig::default();
        for o in 0..19usize {
            for sz in [1u8, 2, 4] {
                let mut code = Vec::new();
                if sz == 2 {
                    code.push(0x66);
                }
                match o {
                    0..=7 => {
                        let base_op = ((o as u8) << 3) | u8::from(sz != 1);
                        code.extend_from_slice(&[base_op, 0xc8]); // op eax/ax/al, ecx/cx/cl
                    }
                    8 => code.extend_from_slice(&[0x84 | u8::from(sz != 1), 0xc8]), // test al/ax/eax, cl/cx/ecx
                    9 => code.extend_from_slice(&[0xfe | u8::from(sz != 1), 0xc0]), // inc al/ax/eax
                    10 => code.extend_from_slice(&[0xfe | u8::from(sz != 1), 0xc8]), // dec al/ax/eax
                    11..=13 => {
                        let g = match o {
                            11 => 4u8,
                            12 => 5,
                            _ => 7,
                        };
                        code.extend_from_slice(&[0xd2 | u8::from(sz != 1), 0xc0 | (g << 3)]); // shl/shr/sar rm, cl
                    }
                    14..=17 if sz != 1 => {
                        let op2 = match o {
                            14 => 0xa3u8,
                            15 => 0xab,
                            16 => 0xb3,
                            _ => 0xbb,
                        };
                        code.extend_from_slice(&[0x0f, op2, 0xc8]); // bt/bts/btr/btc ax/eax, cx/ecx
                    }
                    18 => code.extend_from_slice(&[0x0f, 0xc0 | u8::from(sz != 1), 0xc8]), // xadd al/ax/eax, cl/cx/ecx
                    _ => continue,
                }
                staged[o][usize::from(sz - 1)] = Some(arena.stage(CODE, &code, &cfg));
            }
        }
        arena.seal();

        let mut frame_buf = [0u8; 0x500];
        let mut tested = 0usize;
        for line in VECTORS.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<&str> = line.split(' ').collect();
            let hex = |s: &str| u32::from_str_radix(s, 16).unwrap();
            let o = names.iter().position(|&n| n == f[0]).unwrap();
            let sz = (f[1].parse::<u32>().unwrap() / 8) as u8;
            let (a, b, flags, result, b_out, flags_out) =
                (hex(f[2]), hex(f[3]), hex(f[4]), hex(f[5]), hex(f[6]), hex(f[7]));
            let blk = staged[o][usize::from(sz - 1)].as_ref().expect("staged");

            let mut st = init_state_with_flags(u64::from(flags), &mut frame_buf);
            st.gpr[0] = u64::from(a);
            st.gpr[1] = u64::from(b);
            arena.run(blk, &mut st);
            assert!(st.exit_tag == 0, "unexpected trap tag {:#x} on {line}", st.exit_tag);

            let mask = match sz {
                1 => 0xffu64,
                2 => 0xffffu64,
                _ => 0xffff_ffffu64,
            };
            let got_a = st.gpr[0] & mask;
            let got_b = st.gpr[1] & 0xffff_ffff;
            let got_flags = guest_flags(u64::from(flags), st.nzcv, st.pf, st.af, true) as u32;

            let (count, bits) = (b & 31, u32::from(sz) * 8);
            let undef = match o {
                1 | 4 | 6 | 8 => AF as u32,
                11..=13 if count == 0 => 0,
                11..=13 => {
                    (AF as u32)
                        | if count != 1 { OF as u32 } else { 0 }
                        | if o != 13 && count >= bits { CF as u32 } else { 0 }
                }
                14..=17 => (OF | SF | AF | PF) as u32,
                _ => 0,
            };
            let defined = (ARITHMETIC_FLAGS as u32) & !undef;
            assert_eq!(got_a, u64::from(result), "result mismatch: {line}");
            assert_eq!(got_b, u64::from(if o == 18 { b_out } else { b }), "b_out mismatch: {line}");
            assert_eq!(got_flags & defined, flags_out & defined, "flags mismatch: {line} (got {got_flags:#x}, want {flags_out:#x})");
            tested += 1;
        }
        assert_eq!(tested, 5408);
    }

    struct HostRam {
        base: *mut u8,
        guest_base: u64,
        len: usize,
    }

    impl HostRam {
        fn new(guest_base: u64, len: usize) -> Self {
            let aligned = (len + 0x3fff) & !0x3fff;
            let base = unsafe { mmap(core::ptr::null_mut(), aligned, 3, 0x1002, -1, 0) };
            assert!(base as isize != -1);
            // Actually we store guest VA == raw pointer in GPRs for direct EL1 execution!
            // Keep `guest_base` unused (or map directly using host address of buffer!).
            let _ = guest_base;
            Self { base, guest_base: base as u64, len: aligned }
        }
        fn va(&self, off: usize) -> u64 {
            assert!(off < self.len);
            self.guest_base + off as u64
        }
        fn read_u64(&self, off: usize) -> u64 {
            unsafe { core::ptr::read_unaligned(self.base.add(off).cast::<u64>()) }
        }
        fn write_u64(&mut self, off: usize, v: u64) {
            unsafe { core::ptr::write_unaligned(self.base.add(off).cast::<u64>(), v) }
        }
        fn read_u32(&self, off: usize) -> u32 {
            unsafe { core::ptr::read_unaligned(self.base.add(off).cast::<u32>()) }
        }
        fn write_u32(&mut self, off: usize, v: u32) {
            unsafe { core::ptr::write_unaligned(self.base.add(off).cast::<u32>(), v) }
        }
        fn read_u8(&self, off: usize) -> u8 {
            unsafe { *self.base.add(off) }
        }
        fn write_u8(&mut self, off: usize, v: u8) {
            unsafe { *self.base.add(off) = v }
        }
        fn read_bytes(&self, off: usize, len: usize) -> Vec<u8> {
            let mut out = vec![0u8; len];
            unsafe { core::ptr::copy_nonoverlapping(self.base.add(off), out.as_mut_ptr(), len) };
            out
        }
    }

    impl Drop for HostRam {
        fn drop(&mut self) {
            unsafe {
                munmap(self.base, self.len);
            }
        }
    }

    struct InterpRam32 {
        base32: u32,
        bytes: Vec<u8>,
    }

    impl InterpRam32 {
        fn new(base32: u32, len: usize) -> Self {
            Self { base32, bytes: vec![0; len] }
        }
        fn off(&self, linear: u32) -> usize {
            (linear - self.base32) as usize
        }
        fn write_u64(&mut self, off: usize, v: u64) {
            self.bytes[off..off + 8].copy_from_slice(&v.to_le_bytes());
        }
        fn read_u64(&self, off: usize) -> u64 {
            u64::from_le_bytes(self.bytes[off..off + 8].try_into().unwrap())
        }
    }

    impl reference::Memory for InterpRam32 {
        fn check(&mut self, linear: u32, size: u32, _write: bool) -> Result<(), reference::Exit> {
            let off = linear.wrapping_sub(self.base32) as usize;
            assert!(off + size as usize <= self.bytes.len());
            Ok(())
        }
        fn read(&mut self, linear: u32, size: u8) -> u32 {
            let off = self.off(linear);
            let mut v = 0u32;
            for k in 0..usize::from(size) {
                v |= u32::from(self.bytes[off + k]) << (8 * k);
            }
            v
        }
        fn write(&mut self, linear: u32, size: u8, value: u32) {
            let off = self.off(linear);
            for k in 0..usize::from(size) {
                self.bytes[off + k] = (value >> (8 * k)) as u8;
            }
        }
        fn compare_exchange(&mut self, linear: u32, size: u8, old: u32, new: u32) -> u32 {
            let cur = reference::Memory::read(self, linear, size);
            if cur == old {
                reference::Memory::write(self, linear, size, new);
            }
            cur
        }
    }

    fn interp_flat_cpu(rip: u64, rflags: u64, gpr: [u64; 16]) -> crate::execution::Cpu {
        use crate::execution::{CR0_PE, DR_RESET, FCW_INIT, LDTR_RESET, MXCSR_RESET, Segment, TABLE_RESET, TR_RESET};
        let seg = |selector: u16, attributes: u16| Segment {
            selector,
            attributes,
            limit: u32::MAX,
            base: 0,
        };
        crate::execution::Cpu {
            gpr,
            rip,
            rflags: rflags | 2,
            cr0: CR0_PE,
            cr3: 0,
            cr4: 0,
            efer: 0,
            cpl: 0,
            cr2: 0,
            cr8: 0,
            dr: DR_RESET,
            seg: [
                seg(0x10, 0xc093),
                seg(0x08, 0xc09b),
                seg(0x10, 0xc093),
                seg(0x10, 0xc093),
                seg(0x10, 0xc093),
                seg(0x10, 0xc093),
            ],
            ldtr: LDTR_RESET,
            tr: TR_RESET,
            gdtr: TABLE_RESET,
            idtr: TABLE_RESET,
            mov_ss: 0,
            xmm: [[0; 2]; 16],
            mxcsr: MXCSR_RESET,
            fcw: FCW_INIT,
            xcr0: 1,
            no_afp: 0,
            accurate_fp: 0,
            stack_traps: 0,
        }
    }

    #[test]
    fn exec_matches_boot_interp_blocks() {
        use crate::execution::SREG_DS;
        use crate::interp::{Insn as InterpInsn, NO_REG as I_NO_REG, Operand, kind as ikind, op as iop};
        let imm32 = |v: u32| Operand { kind: ikind::IMM, reg: 0, size: 4, pad: 0, value: v };
        let imm1 = |v: u32| Operand { kind: ikind::IMM, reg: 0, size: 1, pad: 0, value: v };
        let r32 = |r: u8| Operand { kind: ikind::REG, reg: r, size: 4, pad: 0, value: 0 };
        let r8 = |r: u8| Operand { kind: ikind::REG, reg: r, size: 1, pad: 0, value: 0 };
        let m32 = Operand { kind: ikind::MEM, reg: 0, size: 4, pad: 0, value: 0 };
        let mk = |o: u8, length: u8, ops: [Operand; 3], base: u8, index: u8, scale: u8, disp: u32| InterpInsn {
            op: o,
            length,
            size: 4,
            address: 4,
            segment: SREG_DS as u8,
            lock: 0,
            cc: 0,
            pad: 0,
            operands: ops,
            base,
            index,
            scale,
            pad2: 0,
            disp,
            bytes: [0; 16],
        };

        // Block 1: multi-instruction arithmetic, shifts, INC/DEC CF-preservation, memory RMW, Jcc not-taken & taken!
        let code1: &[u8] = &[
            0x01, 0xc8,                   // add eax, ecx
            0xff, 0xc3,                   // inc ebx (preserves CF!)
            0x11, 0xd0,                   // adc eax, edx
            0x29, 0x37,                   // sub [edi], esi
            0xd3, 0xe0,                   // shl eax, cl
            0x0f, 0xba, 0x6f, 0x04, 0x03, // bts [edi+4], 3
            0x8d, 0x74, 0x8b, 0x10,       // lea esi, [ebx + ecx*4 + 16]
            0x85, 0xc0,                   // test eax, eax
            0x74, 0x20,                   // jz +0x20
            0x0f, 0xc1, 0x1f,             // xadd [edi], ebx
        ];
        let mut arena = ExecArena::new(64 * 1024);
        let blk1 = arena.stage(CODE, code1, &EmitConfig::default());
        arena.seal();

        let mut jit_ram = HostRam::new(DATA, 4096);
        let data32 = 0x10_0000u32;
        let mut interp_ram = InterpRam32::new(data32, 4096);
        let mut frame_buf = [0u8; 0x500];
        let p32 = reference::Context {
            protected: true,
            code32: true,
            stack32: true,
            cpl: 0,
        };

        for &(eax, ecx, edx, ebx, esi, mem0, mem4, rf_in) in &[
            (0xffff_fff0u64, 0x21u64, 5u64, 7u64, 3u64, 100u64, 0u64, 2u64),
            (0x0000_0000u64, 0x00u64, 0u64, 9u64, 0u64, 50u64, 8u64, 2u64 | CF), // CL=0, ZF taken!
            (0x8000_0001u64, 0x03u64, 2u64, 0xffff_ffffu64, 10u64, 10u64, 0xffu64, 2u64 | CF | AF | OF),
        ] {
            let mut gpr = [0u64; 16];
            gpr[0] = eax;
            gpr[1] = ecx;
            gpr[2] = edx;
            gpr[3] = ebx;
            gpr[6] = esi;
            let mut st = init_state_with_flags(rf_in, &mut frame_buf);
            st.gpr = gpr;
            st.gpr[7] = jit_ram.va(0x100);
            jit_ram.write_u64(0x100, mem0 | (mem4 << 32));

            arena.run(&blk1, &mut st);

            // Step identical instruction stream in boot interpreter `interp::exec::step` (32-bit flat)
            let mut igpr = gpr;
            igpr[7] = u64::from(data32 + 0x100);
            interp_ram.write_u64(0x100, mem0 | (mem4 << 32));
            let mut cpu = interp_flat_cpu(CODE, rf_in, igpr);

            let none = Operand::NONE;
            let mut jcc = mk(iop::JCC, 2, [imm32(0x20), none, none], I_NO_REG, I_NO_REG, 0, 0);
            jcc.cc = 4;
            let seq = [
                mk(iop::ADD, 2, [r32(0), r32(1), none], I_NO_REG, I_NO_REG, 0, 0),
                mk(iop::INC, 2, [r32(3), none, none], I_NO_REG, I_NO_REG, 0, 0),
                mk(iop::ADC, 2, [r32(0), r32(2), none], I_NO_REG, I_NO_REG, 0, 0),
                mk(iop::SUB, 2, [m32, r32(6), none], 7, I_NO_REG, 0, 0),
                mk(iop::SHL, 2, [r32(0), r8(1), none], I_NO_REG, I_NO_REG, 0, 0),
                mk(iop::BTS, 5, [m32, imm1(3), none], 7, I_NO_REG, 0, 4),
                mk(iop::LEA, 4, [r32(6), m32, none], 3, 1, 2, 16),
                mk(iop::TEST, 2, [r32(0), r32(0), none], I_NO_REG, I_NO_REG, 0, 0),
                jcc,
                mk(iop::XADD, 3, [m32, r32(3), none], 7, I_NO_REG, 0, 0),
            ];
            for ins in &seq {
                let prev_rip = cpu.rip;
                reference::step(&mut cpu, p32, ins, &mut interp_ram).unwrap();
                if ins.op == iop::JCC && cpu.rip != prev_rip + 2 {
                    break;
                }
            }

            assert_eq!(st.exit_rip, cpu.rip);
            for r in 0..8 {
                if r != 7 {
                    assert_eq!(st.gpr[r] & 0xffff_ffff, cpu.gpr[r] & 0xffff_ffff, "gpr[{r}] mismatch");
                }
            }
            assert_eq!(jit_ram.read_u64(0x100), interp_ram.read_u64(0x100), "RAM mismatch");
            let got_f = guest_flags(rf_in, st.nzcv, st.pf, st.af, true) as u32;
            let defined = if cpu.rip == CODE + 23 + 0x20 { (ARITHMETIC_FLAGS & !AF) as u32 } else { ARITHMETIC_FLAGS as u32 };
            assert_eq!(got_f & defined, (cpu.rflags as u32) & defined, "flags mismatch");
        }
    }

    #[test]
    fn exec_covers_64bit_isa_and_atomics() {
        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(128 * 1024);
        let cfg = EmitConfig::default();

        // 1. High-8 (AH..BH), MOVZX, MOVSX, MOVSXD, BSWAP, CBW/CWDE/CDQE, CWD/CDQ/CQO, CLC/CMC/STC, CLD/STD
        let b1 = arena.stage(CODE, &[
            0xb8, 0x78, 0x56, 0x34, 0x12, // mov eax, 0x12345678
            0x80, 0xc4, 0x10,             // add ah, 0x10 -> 0x66 (eax = 0x12346678)
            0x0f, 0xb6, 0xdc,             // movzx ebx, ah -> 0x66
            0x48, 0x63, 0xc8,             // movsxd rcx, eax
            0x48, 0x0f, 0xc9,             // bswap rcx
            0x66, 0x98,                   // cbw (ax = sign_ext(al=0x78) = 0x0078)
            0x48, 0x98,                   // cdqe
            0x48, 0x99,                   // cqo (rdx = 0)
            0xf8, 0xf5,                   // clc; cmc => CF=1
            0xfd,                         // std => DF=1
        ], &cfg);

        // 2. Stack: PUSH imm8, PUSH r64, POP r64, PUSH r/m64, POP [rsp+8], CALL rel32 + LEAVE + RET
        let b2_call = arena.stage(CODE, &[
            0x6a, 0x2a,                   // push 0x2a
            0x48, 0x89, 0xe5,             // mov rbp, rsp
            0xff, 0x34, 0x24,             // push qword ptr [rsp]
            0x8f, 0x44, 0x24, 0x08,       // pop qword ptr [rsp+8]
            0xe8, 0x10, 0x00, 0x00, 0x00, // call +0x10 (callee at CODE + 17 + 0x10)
        ], &cfg);
        let b2_ret = arena.stage(CODE + 33, &[
            0xc9,                         // leave (rsp = rbp + 8, pop rbp)
            0xc2, 0x08, 0x00,             // ret 8
        ], &cfg);

        // 3. Conditional: CMOVcc + SETcc + multi-Jcc (including PF-based JP/JNP & CF+ZF JBE/JA!)
        let b3_cond = arena.stage(CODE, &[
            0x48, 0x39, 0xd8,             // cmp rax, rbx (0x0f - 0x10 => CF=1, SF=1, PF=0 (0xff has 8 bits -> PF=1! wait -1 = 0xff => even parity => PF=1!))
            0x0f, 0x42, 0xc9,             // cmovb ecx, ecx (self nop)
            0x0f, 0x46, 0xca,             // cmovbe ecx, edx (CF=1 => takes edx!)
            0x0f, 0x9a, 0x07,             // setp byte ptr [rdi] (PF=1 => 1)
            0x7a, 0x40,                   // jp +0x40 (taken!)
        ], &cfg);

        // 4. IMUL 1/2/3-op, MUL, ROL/ROR, BSF/BSR/TZCNT/LZCNT
        let b4_scan = arena.stage(CODE, &[
            0x48, 0x6b, 0xc0, 0xfb,       // imul rax, rax, -5
            0x48, 0x0f, 0xaf, 0xc3,       // imul rax, rbx
            0x48, 0xf7, 0xe1,             // mul rcx (sets rdx = high64)
            0xc0, 0xc0, 0x03,             // rol al, 3
            0x48, 0xc1, 0xc9, 0x05,       // ror rcx, 5
            0x48, 0x0f, 0xbc, 0xf3,       // bsf rsi, rbx
            0x4d, 0x0f, 0xbd, 0xd3,       // bsr r10, r11
            0x4d, 0x0f, 0xbc, 0xe1,       // bsf r12, r9 (src=0 -> r12 unchanged!)
            0xf3, 0x48, 0x0f, 0xbd, 0xff, // lzcnt rdi, rdi
            0xf3, 0x4d, 0x0f, 0xbc, 0xc1, // tzcnt r8, r9 (src=0 -> r8=64, CF=1, ZF=0)
        ], &cfg);
        let b4_tz1 = arena.stage(CODE, &[
            0xf3, 0x48, 0x0f, 0xbc, 0xc0, // tzcnt rax, rax (src=1 -> rax=0, ZF=1, CF=0)
        ], &cfg);

        // 5. FS:/GS: + Option 2B-lite atomics + XCHG [mem] + LOCK BTS/BTR/BTC + CMPXCHG match/mismatch
        let b5_atom = arena.stage(CODE, &[
            0x64, 0x48, 0x8b, 0x04, 0x25, 0x10, 0, 0, 0, // mov rax, fs:[0x10]
            0x65, 0x48, 0x03, 0x04, 0x25, 0x18, 0, 0, 0, // add rax, gs:[0x18]
            0x87, 0x1f,                   // xchg [rdi], ebx
            0xf0, 0x48, 0x01, 0x4f, 0x08, // lock add [rdi+8], rcx
            0xf0, 0x80, 0x67, 0x10, 0x0f, // lock and byte ptr [rdi+16], 0x0f
            0xf0, 0x48, 0xff, 0x4f, 0x18, // lock dec qword ptr [rdi+24]
            0xf0, 0x48, 0xf7, 0x57, 0x20, // lock not qword ptr [rdi+32]
            0xf0, 0x0f, 0xc1, 0x77, 0x28, // lock xadd [rdi+40], esi
            0xf0, 0x48, 0x0f, 0xb1, 0x57, 0x30, // lock cmpxchg [rdi+48], rdx (match)
            0xf0, 0x66, 0x0f, 0xba, 0x6f, 0x38, 0x09, // lock bts word ptr [rdi+56], 9
            0xf0, 0x48, 0x0f, 0xba, 0x77, 0x40, 0x02, // lock btr qword ptr [rdi+64], 2
            0xf0, 0x0f, 0xba, 0x7f, 0x48, 0x01, // lock btc dword ptr [rdi+72], 1
            0xf0, 0x48, 0x0f, 0xb1, 0x57, 0x50, // lock cmpxchg [rdi+80], rdx (mismatch -> rax = [rdi+80])
        ], &cfg);
        arena.seal();

        let mut fb = [0u8; 0x500];

        // Run b1
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0xffff_ffff_0000_0000;
        arena.run(&b1, &mut st);
        assert_eq!(st.gpr[0], 0x1234_0078);
        assert_eq!(st.gpr[2], 0);
        assert_eq!(st.gpr[3], 0x66);
        assert_eq!(st.gpr[1], (0x12346678u64).swap_bytes());
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & CF, CF);
        assert_eq!(fb[frame::DF as usize], 0xff);

        // Run b2_call -> b2_ret
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = ram.va(0x800);
        st.gpr[5] = 0x1111_2222_3333_4444;
        arena.run(&b2_call, &mut st);
        assert_eq!(st.exit_rip, CODE + 33);
        assert_eq!(st.gpr[5], ram.va(0x7f8));
        assert_eq!(st.gpr[4], ram.va(0x7f0));
        assert_eq!(ram.read_u64(0x7f8), 0x2a);      // push 0x2a; push [rsp]; pop [rsp+8] -> arg 0x2a
        assert_eq!(ram.read_u64(0x7f0), CODE + 17); // pushed call return address
        // Simulate callee prologue `push rbp; mov rbp, rsp` before running b2_ret (`leave; ret 8`)
        ram.write_u64(0x7e8, 0xaaaa_bbbb_cccc_dddd);
        st.gpr[5] = ram.va(0x7e8);
        arena.run(&b2_ret, &mut st);
        assert_eq!(st.exit_rip, CODE + 17);
        assert_eq!(st.gpr[5], 0xaaaa_bbbb_cccc_dddd);
        assert_eq!(st.gpr[4], ram.va(0x800));

        // Run b3_cond
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x0f;
        st.gpr[3] = 0x10; // rax - rbx = -1 -> low byte 0xff -> PF=1, CF=1
        st.gpr[1] = 0x1111_2222_3333_4444;
        st.gpr[2] = 0xdead_beef_cafe_babe;
        st.gpr[7] = ram.va(0x400);
        arena.run(&b3_cond, &mut st);
        assert_eq!(st.gpr[1], 0xcafe_babe);
        assert_eq!(ram.read_bytes(0x400, 1)[0], 1);
        assert_eq!(st.exit_rip, CODE + 14 + 0x40);
        assert!(b3_cond.links.iter().any(|l| l.target == CODE + 14 + 0x40));

        // Run b4_scan
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 7;
        st.gpr[3] = 0x1000; // bit 12
        st.gpr[1] = 0x2000;
        st.gpr[7] = 0x0000_0100_0000_0000; // lzcnt64 = 23
        st.gpr[11] = 0x0040_0000;          // r11 bit 22 -> bsr = 22
        st.gpr[9] = 0;                     // r9 = 0 -> bsf r12 leaves r12; tzcnt r8 = 64
        st.gpr[12] = 0x5555_6666_7777_8888;
        arena.run(&b4_scan, &mut st);
        assert_eq!(st.gpr[6], 12);
        assert_eq!(st.gpr[10], 22);
        assert_eq!(st.gpr[12], 0x5555_6666_7777_8888);
        assert_eq!(st.gpr[7], 23);
        assert_eq!(st.gpr[8], 64);
        assert_eq!(st.gpr[2], 0x1fff);
        assert_eq!(st.gpr[1], (0x2000u64).rotate_right(5));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (ZF | CF), CF);

        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 1;
        arena.run(&b4_tz1, &mut st);
        assert_eq!(st.gpr[0], 0);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (ZF | CF), ZF);

        // Run b5_atom (FS, GS, XCHG, LOCK ADD/AND/DEC/NOT/XADD/CMPXCHG/BTS/BTR/BTC)
        let fs_base = ram.va(0x1000);
        let gs_base = ram.va(0x1200);
        ram.write_u64(0x1010, 0x0000_0000_0000_1000);
        ram.write_u64(0x1218, 0x0000_0000_0000_2000); // expected rax = 0x3000
        let base_off = 0x2000usize;
        ram.write_u64(base_off, 0x1111_2222);
        ram.write_u64(base_off + 8, 100);
        ram.write_u64(base_off + 16, 0xab);
        ram.write_u64(base_off + 24, 0);
        ram.write_u64(base_off + 32, 0x0f0f);
        ram.write_u64(base_off + 40, 50);
        ram.write_u64(base_off + 48, 0x3000); // matches rax -> replaced with rdx!
        ram.write_u64(base_off + 56, 0x0001); // bit 9 set -> 0x0201
        ram.write_u64(base_off + 64, 0x000f); // bit 2 cleared -> 0x000b
        ram.write_u64(base_off + 72, 0x0003); // bit 1 flipped -> 0x0001
        ram.write_u64(base_off + 80, 0x1234_5678_9abc_def0); // mismatches rax (0x3000) -> rax gets this!

        let mut st = init_state_with_flags(2, &mut fb);
        fb[frame::FS_BASE as usize..frame::FS_BASE as usize + 8].copy_from_slice(&fs_base.to_le_bytes());
        fb[frame::GS_BASE as usize..frame::GS_BASE as usize + 8].copy_from_slice(&gs_base.to_le_bytes());
        st.gpr[7] = ram.va(base_off);
        st.gpr[3] = 0x9999_8888;
        st.gpr[1] = 25;
        st.gpr[6] = 7;
        st.gpr[2] = 0x7777_6666_5555_4444;
        arena.run(&b5_atom, &mut st);
        assert_eq!(st.gpr[3], 0x1111_2222);
        assert_eq!(ram.read_u64(base_off) & 0xffff_ffff, 0x9999_8888);
        assert_eq!(ram.read_u64(base_off + 8), 125);
        assert_eq!(ram.read_u64(base_off + 16) & 0xff, 0x0b);
        assert_eq!(ram.read_u64(base_off + 24), u64::MAX);
        assert_eq!(ram.read_u64(base_off + 32), !0x0f0fu64);
        assert_eq!(st.gpr[6] & 0xffff_ffff, 50);
        assert_eq!(ram.read_u64(base_off + 40) & 0xffff_ffff, 57);
        assert_eq!(ram.read_u64(base_off + 48), 0x7777_6666_5555_4444);
        assert_eq!(ram.read_u64(base_off + 56) & 0xffff, 0x0201);
        assert_eq!(ram.read_u64(base_off + 64), 0x000b);
        assert_eq!(ram.read_u64(base_off + 72) & 0xffff_ffff, 0x0001);
        assert_eq!(st.gpr[0], 0x1234_5678_9abc_def0);
        assert_eq!(ram.read_u64(base_off + 80), 0x1234_5678_9abc_def0);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ZF, 0);
    }

    #[test]
    fn exec_fault_contracts_and_relink_stub() {
        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();

        // 1. Page-crossing split-store on PUSH / MOV / ADD [mem] -> SPLIT site triggers BEFORE RSP/flags commit!
        let b_split = arena.stage(CODE, &[
            0x01, 0x44, 0x24, 0x08, // add [rsp+8], eax (dummy 4B store)
            0x48, 0x89, 0x1f,       // mov [rdi], rbx -> splits if rdi & 0xfff >= 0xff9!
        ], &cfg);
        let cfg_no_stack = EmitConfig { push_run_ok: false, ..cfg };
        let b_push_split = arena.stage(CODE, &[
            0x50, // push rax -> splits if rsp & 0xfff in 1..=7 (with push_run_ok=false)!
        ], &cfg_no_stack);
        let b_push_stack = arena.stage(CODE, &[
            0x50, // push rax -> traps kind::STACK if rsp & 7 != 0 (with push_run_ok=true)!
        ], &cfg);

        // 2. Non-canonical GUARD on RET and CALL reg (must fault BEFORE popping/pushing RSP!)
        let b_ret = arena.stage(CODE, &[0xc3], &cfg);
        let b_call = arena.stage(CODE, &[0xff, 0xd0], &cfg); // call rax

        arena.seal();
        let mut fb = [0u8; 0x500];

        // Split test: rdi at page offset 0xffc (last 4 bytes of page 0x1000) for an 8-byte store!
        let page_end = (ram.va(0x1000) + 0xfff) & !0xfff;
        let split_va = page_end + 0xffc;
        let mut st = init_state_with_flags(2 | CF | ZF, &mut fb);
        st.gpr[4] = ram.va(0x200); // rsp safe for insn 0
        st.gpr[0] = 5;
        st.gpr[3] = 0x1234_5678_9abc_def0;
        st.gpr[7] = split_va;
        arena.run(&b_split, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let s_idx = (st.exit_tag - TAG_SITE_BASE) as usize;
        let site = b_split.sites[s_idx];
        assert_eq!(site.kind, kind::SPLIT);
        assert_eq!(site.width, 8);
        assert_eq!(site.segment, SEG_DS);
        assert_eq!(st.read_a64_reg(site.base_reg), split_va);
        assert_eq!(st.read_a64_reg(site.data_reg[0]), 0x1234_5678_9abc_def0);

        // PUSH split: rsp = page_boundary + 4 -> rsp - 8 = ...ffc (crosses page!) -> RSP NOT decremented yet!
        let rsp_page = page_end + 4;
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = rsp_page;
        st.gpr[0] = 0xcafe_babe_dead_beef;
        arena.run(&b_push_split, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let psite = b_push_split.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!(psite.kind, kind::SPLIT);
        assert_eq!(psite.segment, SEG_SS);
        assert_eq!((psite.writeback, psite.writeback_delta, psite.imm), (crate::code_object::WB_PRE, -8, -8));
        assert_eq!(st.gpr[4], rsp_page, "RSP must not be committed before split store completes");
        assert_eq!(st.read_a64_reg(psite.base_reg).wrapping_add(psite.imm as i64 as u64), rsp_page - 8);
        assert_eq!(st.read_a64_reg(psite.data_reg[0]), 0xcafe_babe_dead_beef);

        // PUSH with push_run_ok=true: misaligned RSP traps kind::STACK BEFORE decrementing RSP!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = rsp_page;
        st.gpr[0] = 0xcafe_babe_dead_beef;
        arena.run(&b_push_stack, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let ssite = b_push_stack.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((ssite.kind, ssite.segment, ssite.imm), (kind::STACK, SEG_SS, 0));
        assert_eq!(st.gpr[4], rsp_page, "RSP must not be committed when STACK check traps");

        // Non-canonical RET: stack top has non-canonical 0x0000_8000_0000_0000 -> GUARD traps BEFORE RSP+=8!
        let sp_off = 0x400usize;
        ram.write_u64(sp_off, NONCANONICAL);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[4] = ram.va(sp_off);
        arena.run(&b_ret, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let gsite = b_ret.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!(gsite.kind, kind::GUARD);
        assert_eq!(st.gpr[4], ram.va(sp_off), "RSP must not change on non-canonical RET guard");
        assert_eq!(st.read_a64_reg(gsite.base_reg), NONCANONICAL);
        assert_eq!(
            guest_flags(2, st.nzcv, st.pf, st.af, gsite.cf_inverted != 0) & CF,
            CF
        );

        // Non-canonical CALL rax: GUARD traps BEFORE decrementing RSP!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0xffff_7fff_ffff_fff0;
        st.gpr[4] = ram.va(sp_off);
        arena.run(&b_call, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let csite = b_call.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!(csite.kind, kind::GUARD);
        assert_eq!(st.gpr[4], ram.va(sp_off), "RSP must not change on non-canonical CALL guard");
        assert_eq!(st.read_a64_reg(csite.base_reg), 0xffff_7fff_ffff_fff0);
    }

    #[test]
    fn exec_edge_cases_mem_cl_setcc_and_widths() {
        let mut ram = HostRam::new(DATA, 8 * 1024);
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();

        // 1. Dynamic CL shift on multi-byte memory operand (>1B triggers split check using w0, testing w1 cnt!)
        let b_mem_cl = arena.stage(CODE, &[
            0xd3, 0x2f,                   // shr dword ptr [rdi], cl
            0x48, 0xd3, 0x47, 0x08,       // rol qword ptr [rdi+8], cl
        ], &cfg);

        // 2. SETBE / SETA when cf_inv == false (right after ADD), plus 16-bit CMOV false preserving upper 48 bits vs 32-bit zeroing
        let b_cf_false = arena.stage(CODE, &[
            0x01, 0xd8,                   // add eax, ebx (cf_inv becomes false!)
            0x0f, 0x96, 0x47, 0x00,       // setbe byte ptr [rdi] (reads C==CF path without inverting!)
            0x0f, 0x97, 0x47, 0x01,       // seta  byte ptr [rdi+1]
            0x66, 0x0f, 0x44, 0xca,       // cmove cx, dx (16-bit)
            0x0f, 0x45, 0xf2,             // cmovne esi, edx (32-bit: zeroes top 32!)
        ], &cfg);

        // 3. 64-bit ADC / SBB + 16-bit/8-bit IMUL / NEG
        let b_64_adc_sbb = arena.stage(CODE, &[
            0x48, 0x11, 0xd8,             // adc rax, rbx
            0x48, 0x19, 0xd1,             // sbb rcx, rdx
            0x66, 0xf7, 0xdd,             // neg bp
            0x66, 0x0f, 0xaf, 0xf3,       // imul si, bx
        ], &cfg);

        arena.seal();
        let mut fb = [0u8; 0x500];

        // Test b_mem_cl: both cl == 0 and cl != 0
        ram.write_u64(0x100, 0x0000_0000_8000_0010);
        ram.write_u64(0x108, 0x8000_0000_0000_0001);
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[7] = ram.va(0x100);
        st.gpr[1] = 4; // cl = 4
        arena.run(&b_mem_cl, &mut st);
        assert_eq!(ram.read_u64(0x100) & 0xffff_ffff, 0x0800_0001);
        assert_eq!(ram.read_u64(0x108), 0x0000_0000_0000_0018);

        ram.write_u64(0x100, 0x1234_5678);
        ram.write_u64(0x108, 0xdead_beef_cafe_babe);
        let mut st = init_state_with_flags(2 | CF | ZF, &mut fb);
        st.gpr[7] = ram.va(0x100);
        st.gpr[1] = 64; // 64 & 31 == 0 for dword, 64 & 63 == 0 for qword!
        arena.run(&b_mem_cl, &mut st);
        assert_eq!(ram.read_u64(0x100) & 0xffff_ffff, 0x1234_5678);
        assert_eq!(ram.read_u64(0x108), 0xdead_beef_cafe_babe);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | ZF), CF | ZF);

        // Test b_cf_false: eax=0xffff_fff0 + ebx=0x20 -> 0x10 (CF=1, ZF=0 -> SETBE=1, SETA=0, CMOVE false, CMOVNE true)
        ram.write_u64(0x200, 0);
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0xffff_fff0;
        st.gpr[3] = 0x20;
        st.gpr[1] = 0xaaaa_bbbb_cccc_dddd;
        st.gpr[2] = 0x1111_2222_3333_4444;
        st.gpr[6] = 0xffff_ffff_9999_9999;
        st.gpr[7] = ram.va(0x200);
        arena.run(&b_cf_false, &mut st);
        assert_eq!(ram.read_bytes(0x200, 2), [1, 0]);
        assert_eq!(st.gpr[1], 0xaaaa_bbbb_cccc_dddd); // 16-bit CMOV false preserved all bits
        assert_eq!(st.gpr[6], 0x3333_4444);           // 32-bit CMOVNE zeroed top 32 bits!

        // Now eax=5 + ebx=5 -> 10 (CF=0, ZF=0 -> SETBE=0, SETA=1)
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 5;
        st.gpr[3] = 5;
        st.gpr[7] = ram.va(0x200);
        arena.run(&b_cf_false, &mut st);
        assert_eq!(ram.read_bytes(0x200, 2), [0, 1]);

        // Test b_64_adc_sbb: rax = 0xffff...ff + 0xfffe + CF(1) = 0xfffe (CF=1), rcx = 10 - 5 - CF(1) = 4, bp = -0x1234 = 0xedcc, si = 0x0100 * 0xfffe = 0xfe00
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = u64::MAX;
        st.gpr[3] = 0xfffe;
        st.gpr[1] = 10;
        st.gpr[2] = 5;
        st.gpr[5] = 0x1111_2222_3333_1234;
        st.gpr[6] = 0x4444_5555_6666_0100;
        arena.run(&b_64_adc_sbb, &mut st);
        assert_eq!(st.gpr[0], 0xfffe);
        assert_eq!(st.gpr[1], 4);
        assert_eq!(st.gpr[5], 0x1111_2222_3333_edcc);
        assert_eq!(st.gpr[6], 0x4444_5555_6666_fe00);
    }

    #[test]
    fn bit_test_zero_disp_base_reg() {
        // Zero-displacement `[reg]` (`compute_ea` returns `gpr(base)` instead of `SCR_ADDR`):
        // both unlocked and `lock` forms with register and immediate bit indices must address `[reg]`,
        // even when `SCR_ADDR` (`x20`) holds stale garbage beforehand.
        let mut ram = HostRam::new(DATA, 8192);
        let mut arena = ExecArena::new(32 * 1024);
        let cfg = EmitConfig::default();

        let b_mem = arena.stage(
            CODE,
            &[
                // mov rdi, [rax] (sets SCR_ADDR? No, use add [rax], 0? Use non-zero disp [rax+8] or leave SCR_ADDR untouched)
                0x48, 0x0f, 0xab, 0x2c, 0x24,       // bts [rsp], rbp
                0x48, 0x0f, 0xa3, 0x04, 0x24,       // bt [rsp], rax
                0x40, 0x0f, 0x92, 0xc5,             // setb bpl
                0xf0, 0x48, 0x0f, 0xba, 0x2c, 0x24, 0x03, // lock bts qword ptr [rsp], 3
                0x48, 0x0f, 0xba, 0x37, 0x05,       // btr qword ptr [rdi], 5
            ],
            &cfg,
        );

        let b_gs_test = arena.stage(
            CODE,
            &[
                0x65, 0xf6, 0x05, 0x00, 0x01, 0x00, 0x00, 0xf0, // testb $0xf0, %gs:0x100(%rip)
                0x0f, 0x95, 0xc0,                               // setne al
            ],
            &cfg,
        );

        arena.seal();
        let mut fb = [0u8; 0x500];
        let mut st = init_state_with_flags(2, &mut fb);
        ram.write_u64(0x100, 0);
        ram.write_u64(0x108, 0);
        ram.write_u64(0x200, 0xffff);
        st.gpr[4] = ram.va(0x100); // rsp -> [0x100..0x110]
        st.gpr[7] = ram.va(0x200); // rdi
        st.gpr[5] = 66;            // rbp = bit 66 (qword +8, bit 2)
        st.gpr[0] = 66;            // rax = bit 66 (tests bit set above!)
        arena.run(&b_mem, &mut st);
        assert_eq!(ram.read_u64(0x100), 1 << 3);
        assert_eq!(ram.read_u64(0x108), 1 << 2);
        assert_eq!(st.gpr[5] & 0xff, 1);
        assert_eq!(ram.read_u64(0x200), 0xffff & !(1 << 5));

        // TEST [gs:disp(%rip)], imm8 regression: compute_ea must not clobber imm in SCR_T3
        let gs_base = ram.va(0x300).wrapping_sub(CODE + 8 + 0x100);
        ram.write_u64(0x300, 0x10);
        let mut st = init_state_with_flags(2, &mut fb);
        fb[frame::GS_BASE as usize..frame::GS_BASE as usize + 8].copy_from_slice(&gs_base.to_le_bytes());
        arena.run(&b_gs_test, &mut st);
        assert_eq!(st.gpr[0] & 0xff, 1);
        ram.write_u64(0x300, 0x0f);
        let mut st = init_state_with_flags(2, &mut fb);
        fb[frame::GS_BASE as usize..frame::GS_BASE as usize + 8].copy_from_slice(&gs_base.to_le_bytes());
        arena.run(&b_gs_test, &mut st);
        assert_eq!(st.gpr[0] & 0xff, 0);
    }

    #[test]
    fn exec_cmpxchg_narrow_reg_preserves_src() {
        let mut arena = ExecArena::new(32 * 1024);
        let cfg = EmitConfig::default();
        // 8-bit cmpxchgb cl, al (fails before SCR_T4 fix: AluOp::Cmp clobbered SCR_T4 holding cl!)
        let b_al_cl = arena.stage(CODE, &[0x0f, 0xb0, 0xc8], &cfg);
        // 8-bit cmpxchgb ah, dl
        let b_dl_ah = arena.stage(CODE, &[0x0f, 0xb0, 0xe2], &cfg);
        // 16-bit cmpxchgw r9w, r11w
        let b_r11w_r9w = arena.stage(CODE, &[0x66, 0x45, 0x0f, 0xb1, 0xcb], &cfg);
        arena.seal();

        let mut fb = [0u8; 0x500];

        // cmpxchgb cl, al: al == al -> al becomes cl (0x7b), upper bytes of rax preserved.
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1122_3344_5566_7733;
        st.gpr[1] = 0xaaaa_bbbb_cccc_dd7b;
        arena.run(&b_al_cl, &mut st);
        assert_eq!(st.gpr[0], 0x1122_3344_5566_777b);
        assert_ne!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ZF, 0);

        // cmpxchgb ah, dl (equal): dl becomes ah (0x5a), upper bytes of rdx preserved.
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x0000_0000_0000_5a42; // al=0x42, ah=0x5a
        st.gpr[2] = 0xdead_beef_cafe_ba42; // dl=0x42
        arena.run(&b_dl_ah, &mut st);
        assert_eq!(st.gpr[2], 0xdead_beef_cafe_ba5a);
        assert_ne!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ZF, 0);

        // cmpxchgw r9w, r11w (equal + unequal): equal writes r9w into r11w; unequal writes r11w into ax.
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1111_2222_3333_4455;
        st.gpr[9] = 0x9999_8888_7777_beef;
        st.gpr[11] = 0xaaaa_bbbb_cccc_4455;
        arena.run(&b_r11w_r9w, &mut st);
        assert_eq!(st.gpr[11], 0xaaaa_bbbb_cccc_beef);
        assert_ne!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ZF, 0);

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1111_2222_3333_0001;
        st.gpr[9] = 0x9999_8888_7777_beef;
        st.gpr[11] = 0xaaaa_bbbb_cccc_4455;
        arena.run(&b_r11w_r9w, &mut st);
        assert_eq!(st.gpr[0], 0x1111_2222_3333_4455);
        assert_eq!(st.gpr[11], 0xaaaa_bbbb_cccc_4455);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ZF, 0);
    }

    #[test]
    fn exec_fast_path_alu_lea_and_decode_lut() {
        // Verify SHAPE_LUT + decode_in_page_into matches Fetch-based decode across all 512 opcodes.
        for op in 0u16..512 {
            let mut raw = [0x90u8; 16];
            if op < 256 {
                raw[0] = op as u8;
                if matches!(op, 0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x40..=0x4f | 0x0f) {
                    continue;
                }
            } else {
                raw[0] = 0x0f;
                let b2 = (op - 256) as u8;
                if b2 == 0x38 || b2 == 0x3a {
                    continue;
                }
                raw[1] = b2;
            }
            let mut m = machine(&raw);
            let a = decode::decode(&mut m, CODE);
            let mut fast = DecodedInsn::EMPTY.insn;
            let b = decode::decode_in_page_into(&raw, CODE, &mut fast).map(|()| fast);
            assert_eq!(b, a, "decode_in_page_into mismatch on op {op:#x}");
        }

        let mut arena = ExecArena::new(32 * 1024);
        let cfg = EmitConfig::default();
        let b_fast = arena.stage(
            CODE,
            &[
                // Negative imm12 flip when flags dead, then non-flip when CF live!
                0x48, 0x83, 0xc4, 0xd8,       // add rsp, -40 (flags clobbered below -> flips to sub #40)
                0x48, 0x83, 0xec, 0xf0,       // sub rsp, -16 (flags clobbered below -> flips to add #16)
                0x83, 0xc0, 0xf8,             // add eax, -8 (must set CF=1 when eax >= 8!)
                0x0f, 0x92, 0xc2,             // setb dl (reads CF from add -8)
                0x48, 0x83, 0xf8, 0x00,       // cmp rax, 0
                0x40, 0x0f, 0x9c, 0xc6,       // setl sil (REX 0x40 needed for SIL vs DH!)
                // Logical immediates with & without live PF/AF
                0x25, 0xff, 0x00, 0xff, 0x00, // and eax, 0x00ff00ff (dead PF/AF, overwritten by xor!)
                0x48, 0x81, 0xcb, 0x00, 0x10, 0, 0, // or rbx, 0x1000
                0x48, 0x83, 0xf1, 0x0f,       // xor rcx, 0x0f (live before test -> dead PF/AF? Wait test writes all!)
                0xa9, 0x00, 0x00, 0x00, 0x00, // test eax, 0 (imm == 0, dead before inc!)
                0xff, 0xc0,                   // inc eax (direct dst, dead PF/AF)
                0x48, 0xf7, 0xdb,             // neg rbx (direct dst, dead PF/AF)
                // Direct LEA (32-bit zero-ext, 64-bit imm12)
                0x44, 0x8d, 0x10,             // lea r10d, [rax]
                0x44, 0x8d, 0x58, 0x10,       // lea r11d, [rax + 16]
                0x4c, 0x8d, 0x63, 0xe0,       // lea r12, [rbx - 32]
                // Keep final test eax, 0xff with live exit flags (`PF`, `AF`, `ZF`, `SF`)
                0xa9, 0xff, 0x00, 0x00, 0x00, // test eax, 0xff (live PF/AF at exit!)
            ],
            &cfg,
        );
        arena.seal();
        assert!(b_fast.entry_off < 1024);

        let mut fb = [0u8; 0x500];
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = 0x1000;                    // rsp -> 0x1000 - 40 + 16 = 0x0fe8
        st.gpr[0] = 0xffff_ffff_0000_000a;     // rax -> add eax,-8 -> 2 (CF=1!), cmp 0 -> not lt, and 0x00ff00ff -> 2, inc -> 3
        st.gpr[3] = 0x0000_0000_0000_0005;     // rbx -> or 0x1000 -> 0x1005, neg -> -0x1005
        st.gpr[1] = 0x0000_0000_0000_00aa;     // rcx -> xor 0xf -> 0xa5
        st.gpr[6] = 0xffff_ffff_0000_00ff;
        st.gpr[2] = 0xffff_ffff_ffff_ff00;     // rdx -> setb dl = 0..01
        st.gpr[10] = 0xaaaa_bbbb_0000_0000;    // verify 32-bit LEA zeroes top 32 bits!
        arena.run(&b_fast, &mut st);

        assert_eq!(st.gpr[4], 0x0fe8);
        assert_eq!(st.gpr[0], 3);
        assert_eq!(st.gpr[4], 0x0fe8);
        assert_eq!(st.gpr[0], 3);
        assert_eq!(st.gpr[2], 0xffff_ffff_ffff_ff01); // setb dl == 1 proved CF from `add eax, -8` was NOT flipped!
        assert_eq!(st.gpr[6], 0xffff_ffff_0000_0000); // setl sil == 0
        assert_eq!(st.gpr[3], (-0x1005i64) as u64);
        assert_eq!(st.gpr[1], 0xa5);
        assert_eq!(st.gpr[10], 3);                    // r10d = [rax] = 3
        assert_eq!(st.gpr[11], 19);                   // r11d = [rax + 16] = 19
        assert_eq!(st.gpr[12], ((-0x1005i64) - 32) as u64);
        let f = guest_flags(2, st.nzcv, st.pf, st.af, true);
        // test eax(3), 0xff => PF=1 (popcnt(3)=2 even), AF=0, ZF=0, SF=0, CF=0, OF=0
        assert_eq!(f & ARITHMETIC, PF);
    }

    #[test]
    fn exec_zeroing_idioms_set_zf_with_nonzero_sp() {
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();
        // All 4 zeroing-idiom sites that previously called `cmp_imm(w, XZR, 0, false)` (`subs wzr, wsp, #0`).
        let cases: &[(&str, &[u8])] = &[
            ("xor eax, eax (31 c0)", &[0x31, 0xc0]),
            ("xor rax, rax (48 31 c0)", &[0x48, 0x31, 0xc0]),
            ("xor eax, eax (33 c0)", &[0x33, 0xc0]),
            ("xor rax, rax (48 33 c0)", &[0x48, 0x33, 0xc0]),
            ("sub eax, eax (29 c0)", &[0x29, 0xc0]),
            ("sub rax, rax (48 29 c0)", &[0x48, 0x29, 0xc0]),
            ("sub eax, eax (2b c0)", &[0x2b, 0xc0]),
            ("sub rax, rax (48 2b c0)", &[0x48, 0x2b, 0xc0]),
            ("and eax, 0 (83 e0 00)", &[0x83, 0xe0, 0x00]),
            ("and rax, 0 (48 83 e0 00)", &[0x48, 0x83, 0xe0, 0x00]),
            ("test eax, 0 (a9 00 00 00 00)", &[0xa9, 0x00, 0x00, 0x00, 0x00]),
            ("test rax, 0 (48 a9 00 00 00 00)", &[0x48, 0xa9, 0x00, 0x00, 0x00, 0x00]),
        ];
        let staged: Vec<_> = cases.iter().map(|&(name, bytes)| (name, arena.stage(CODE, bytes, &cfg))).collect();
        arena.seal();
        let mut fb = [0u8; 0x500];
        for (name, blk) in &staged {
            let mut st = init_state_with_flags(2 | CF | SF | OF | AF, &mut fb);
            st.gpr[0] = 0x1234_5678_9abc_def0;
            arena.run(blk, &mut st);
            let f = guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC;
            assert_eq!(f, ZF | PF, "{name}: expected ZF|PF, got {f:#x}");
            if !name.starts_with("test") {
                assert_eq!(st.gpr[0], 0, "{name}: expected RAX=0");
            }
        }
    }

    #[test]
    fn exec_cmp_pf_af_with_clobbered_nzcv() {
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();
        // `cmp al, bl; setp cl; add r8, r9` (8-bit CMP with dead NZCV, live PF only)
        let b8_bytes = [0x38, 0xd8, 0x0f, 0x9a, 0xc1, 0x4d, 0x01, 0xc8];
        // `cmp eax, ebx; setp cl; add r8, r9` (32-bit CMP with dead NZCV, live PF only)
        let b32_bytes = [0x39, 0xd8, 0x0f, 0x9a, 0xc1, 0x4d, 0x01, 0xc8];
        let b8 = arena.stage(CODE, &b8_bytes, &cfg);
        let b32 = arena.stage(CODE + 0x100, &b32_bytes, &cfg);
        arena.seal();

        let mut fb = [0u8; 0x500];
        for (a, b, r8, r9, want_pf) in [
            (0x10u64, 0x01u64, 0x00u64, 0x02u64, 1u64), // 0x0f -> popcount=4 (PF=1), add=0x02 (PF=0)
            (0x03u64, 0x01u64, 0x00u64, 0x03u64, 0u64), // 0x02 -> popcount=1 (PF=0), add=0x03 (PF=1)
            (0x15u64, 0x07u64, 0x01u64, 0x02u64, 0u64), // 0x0e -> popcount=3 (PF=0), add=0x03 (PF=1)
            (0x05u64, 0x02u64, 0x01u64, 0x01u64, 1u64), // 0x03 -> popcount=2 (PF=1), add=0x02 (PF=0)
        ] {
            for (b_ref, exit_rip, tag) in [
                (&b8, CODE + b8_bytes.len() as u64, "8-bit"),
                (&b32, CODE + 0x100 + b32_bytes.len() as u64, "32-bit"),
            ] {
                let mut st = init_state_with_flags(2 | CF | PF | AF | ZF | SF | OF, &mut fb);
                st.gpr[0] = a;
                st.gpr[3] = b;
                st.gpr[1] = 0x55;
                st.gpr[8] = r8;
                st.gpr[9] = r9;
                arena.run(b_ref, &mut st);
                assert_eq!((st.exit_tag, st.exit_rip), (0, exit_rip), "{tag} block must execute whole sequence");
                assert_eq!(st.gpr[1] & 0xff, want_pf, "{tag} CMP PF mismatch for {a:#x} - {b:#x}");
            }
        }
    }

    #[test]
    fn exec_taken_and_fallthrough_flags() {
        // A NOP between producer and branch forces the eager template. Start it one
        // byte earlier so both versions have identical exit addresses.
        let mut arena = ExecArena::new(256 * 1024);
        let mut pairs = Vec::new();
        let ops: &[&[u8]] = &[
            &[0x85, 0xc0],                         // test eax,eax
            &[0x48, 0x85, 0xc0],                   // test rax,rax
            &[0x84, 0xe4],                         // test ah,ah
            &[0x85, 0xc8],                         // test eax,ecx
            &[0xa9, 0x10, 0, 0, 0],                // test eax,16
            &[0xf6, 0x07, 0x80],                   // test byte [rdi],128
            &[0x39, 0xc8],                         // cmp eax,ecx
            &[0x48, 0x3b, 0x07],                   // cmp rax,[rdi]
            &[0x39, 0x0f],                         // cmp [rdi],ecx
            &[0x48, 0x83, 0x3f, 0xff],             // cmp qword [rdi],-1
            &[0x3d, 0x10, 0, 0, 0],                // cmp eax,16
            &[0x81, 0xf8, 0x78, 0x56, 0x34, 0x12], // cmp eax,0x12345678
        ];
        let cfg = EmitConfig::default();
        for &op in ops {
            for cc in 0..16 {
                // XOR kills all flags. ADC still needs the producer's carry.
                for tail in [[0x31, 0xd2], [0x11, 0xca]] {
                    let mut code = vec![0x83, 0xc2, 1]; // ADD leaves non-inverted carry
                    code.extend_from_slice(op);
                    let before = code.len();
                    code.extend_from_slice(&[0x70 + cc, 32]);
                    code.extend_from_slice(&tail);
                    let fused = arena.stage(CODE + 1, &code, &cfg);
                    code.insert(before, 0x90);
                    let eager = arena.stage(CODE, &code, &cfg);
                    assert_eq!(fused.sites.len(), eager.sites.len());
                    pairs.push((code, fused, eager));
                }
            }
        }
        arena.seal();
        let mut fb = [0; 0x500];
        for (code, fused, eager) in pairs {
            for a in [0, 1, 15, 16, 0x8000, 0x8000_0000, 0xffff_ffff_0000_0000, u64::MAX] {
                let mem = a ^ 0x91;
                let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
                st.gpr[0] = a;
                st.gpr[1] = 17;
                st.gpr[7] = core::ptr::from_ref(&mem) as u64;
                let mut expected = st.clone();
                arena.run(&eager, &mut expected);
                arena.run(&fused, &mut st);
                let result = |s: &JitState| (s.exit_rip, s.gpr, guest_flags(2, s.nzcv, s.pf, s.af, true));
                assert_eq!(result(&st), result(&expected), "{code:x?} a={a:x}");
            }
        }
    }

    #[test]
    fn exec_direct_operands_and_folded_moves() {
        let a = 0xffff_ffff_0000_8010;
        let b = 0xffff_ffff_8000_0001;
        let cases: &[(&[u8], u64, u64)] = &[
            (&[0x83, 0x3f, 0xff], a, CF | AF),                       // cmp dword [rdi],-1
            (&[0x83, 0x3f, 0x10], a, CF | SF | PF),                  // cmp dword [rdi],16
            (&[0xa8, 0x10], a, 0),                                  // test al,16
            (&[0xf6, 0xc4, 0x80], a, SF),                            // test ah,128
            (&[0x66, 0xa9, 0, 0x80], a, PF | SF),                    // test ax,0x8000
            (&[0x89, 0xd8, 0x01, 0xc0], 2, CF | OF),                 // mov eax,ebx / add eax,eax
            (&[0x8b, 0xc3, 0x83, 0xe8, 1], 0x8000_0000, PF | SF),   // sub eax,1
            (&[0x89, 0xd8, 0x25, 0xff, 0, 0, 0], 1, 0),             // and eax,255
            (&[0x48, 0x89, 0xd8, 0x48, 0x33, 0xc0], 0, PF | ZF),     // xor rax,rax
            (&[0x48, 0x89, 0xd8, 0x48, 0x83, 0xc8, 0], b, SF),       // or rax,0
            (&[0x89, 0xd8, 0xd1, 0xe8], 0x4000_0000, CF | PF | OF),  // shr eax,1
            (&[0x89, 0xd8, 0xd1, 0xc8], 0xc000_0000, ARITHMETIC ^ OF), // ror eax,1
            (&[0x89, 0xd8, 0xc1, 0xe0, 32], b as u32 as u64, ARITHMETIC), // masked count zero
            (&[0x89, 0xd8, 0x48, 0xd1, 0xe8], 0x4000_0000, CF | PF), // differing width: shr rax,1
            (&[0x89, 0xd8, 0x83, 0xd0, 1], 0x8000_0003, SF | PF),    // carry input: adc eax,1
        ];
        let mut arena = ExecArena::new(32 * 1024);
        let blocks: Vec<_> = cases.iter().map(|(code, ..)| arena.stage(CODE, code, &EmitConfig::default())).collect();
        arena.seal();
        let mut fb = [0u8; 0x500];
        let mem = 0u32;
        for (&(code, value, flags), block) in cases.iter().zip(&blocks) {
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[0] = a;
            st.gpr[3] = b;
            st.gpr[7] = core::ptr::from_ref(&mem) as u64;
            let mut expected = st.gpr;
            expected[0] = value;
            arena.run(block, &mut st);
            assert_eq!(st.exit_rip, CODE + code.len() as u64, "{code:x?}");
            assert_eq!(st.gpr, expected, "{code:x?}");
            assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, flags, "{code:x?}");
        }
    }

    #[test]
    fn exec_deferred_pf_af_site_recovery_and_jcc_exits() {
        use crate::code_object::kind;
        use crate::tier0::flags::{ARITHMETIC, DeferredFlags, arithmetic, lazy, op, szp};

        let mut ram = HostRam::new(DATA, 16 * 1024);
        let page_end = (ram.va(0x1000) + 0xfff) & !0xfff;
        let split_va = page_end + 0xffc; // 8-byte store crosses page boundary -> kind::SPLIT trap!
        let safe_va = ram.va(0x200);
        let cfg = EmitConfig::default();

        // Helper: bank flags exactly as `BankSite::bank` does in `crates/runtime/src/execution.rs`.
        let bank_site_flags = |st: &JitState, site: &Site| -> u64 {
            let rf = guest_flags(2, st.nzcv, st.pf, st.af, site.cf_inverted != 0);
            let d = DeferredFlags::from_site(site);
            d.apply(rf, &st.gpr, st.pf) & ARITHMETIC
        };

        // Each case:
        // - executes a flag-setting producer (with optional Jcc),
        // - hits a page-crossing store `mov [rdi], r8` (which traps at `kind::SPLIT`),
        // - followed by `xor edx, edx` (killing all 6 flags on the normal path so PF/AF & FullTest defer!).
        // We assert BOTH:
        // 1. `DeferredFlags::from_site(&site)` is non-Live (proving deferral actually fired!), AND
        // 2. `bank_site_flags(&st, &site)` matches exact x86 architectural `RFLAGS`!
        let mut arena = ExecArena::new(128 * 1024);

        // 1. `test rax, rax; je +0x20; mov [rdi], r8; xor edx, edx` -> FullTest (cbz fusion across Site!)
        let b_test_cbz = arena.stage(CODE, &[
            0x48, 0x85, 0xc0,       // test rax, rax
            0x74, 0x20,             // je +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 2. `cmp eax, 0; je +0x20; mov [rdi], r8; xor edx, edx` -> FullTest32 (cbz fusion on CMP r, 0!)
        let b_cmp0_cbz = arena.stage(CODE + 0x100, &[
            0x83, 0xf8, 0x00,       // cmp eax, 0
            0x74, 0x20,             // je +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 3. `xor eax, eax; mov eax, 7; mov [rdi], r8; xor edx, edx` -> FullZero (survives EAX overwrite!)
        let b_xor_zero = arena.stage(CODE + 0x200, &[
            0x31, 0xc0,                   // xor eax, eax
            0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7 (clobbers EAX, FullZero has 0 GPR deps!)
            0x4c, 0x89, 0x07,             // mov [rdi], r8
            0x31, 0xd2,                   // xor edx, edx
        ], &cfg);
        // 4. `add eax, ebx; mov [rdi], r8; xor edx, edx` -> AddReg
        let b_add_reg = arena.stage(CODE + 0x300, &[
            0x01, 0xd8,             // add eax, ebx
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 5. `add eax, eax; mov [rdi], r8; xor edx, edx` -> AddSelf
        let b_add_self = arena.stage(CODE + 0x400, &[
            0x01, 0xc0,             // add eax, eax
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 6. `sub eax, ebx; mov [rdi], r8; xor edx, edx` -> SubReg
        let b_sub_reg = arena.stage(CODE + 0x500, &[
            0x29, 0xd8,             // sub eax, ebx
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 7. `add eax, 0x17; mov [rdi], r8; xor edx, edx` -> AddImm
        let b_add_imm = arena.stage(CODE + 0x600, &[
            0x83, 0xc0, 0x17,       // add eax, 0x17
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 8. `sub eax, 0x17; je +0x20; mov [rdi], r8; xor edx, edx` -> SubImm across BOTH Jcc and Site!
        let b_sub_imm_jcc = arena.stage(CODE + 0x700, &[
            0x83, 0xe8, 0x17,       // sub eax, 0x17
            0x74, 0x20,             // je +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 9. `neg eax; mov [rdi], r8; xor edx, edx` -> NegReg
        let b_neg = arena.stage(CODE + 0x800, &[
            0xf7, 0xd8,             // neg eax
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 10. `cmp [rsi], 0x15; je +0x20; mov [rdi], r8; xor edx, edx` -> CmpMemImm
        let b_cmp_mem_imm = arena.stage(CODE + 0x900, &[
            0x83, 0x3e, 0x15,       // cmp dword [rsi], 0x15
            0x74, 0x20,             // je +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 11. `cmp [rsi], ebx; jl +0x20; mov [rdi], r8; xor edx, edx` -> CmpMemReg
        let b_cmp_mem_reg = arena.stage(CODE + 0xa00, &[
            0x39, 0x1e,             // cmp dword [rsi], ebx
            0x7c, 0x20,             // jl +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 12. `cmp ebx, [rsi]; jg +0x20; mov [rdi], r8; xor edx, edx` -> CmpRegMem
        let b_cmp_reg_mem = arena.stage(CODE + 0xb00, &[
            0x3b, 0x1e,             // cmp ebx, dword [rsi]
            0x7f, 0x20,             // jg +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 13. `test [rsi], ebx; je +0x20; mov [rdi], r8; xor edx, edx` -> LogicPfReg
        let b_test_mem = arena.stage(CODE + 0xc00, &[
            0x85, 0x1e,             // test dword [rsi], ebx
            0x74, 0x20,             // je +0x20
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 14. `and eax, ebx; mov [rdi], r8; xor edx, edx` -> FullTest32 on 32-bit logic op!
        let b_and_full = arena.stage(CODE + 0xd00, &[
            0x21, 0xd8,             // and eax, ebx
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 15. Clobber-before-site: `test rax, rax; je +0x20; mov rax, [rsi]; mov [rdi], r8; xor edx, edx`
        //     RAX is overwritten by `mov rax, [rsi]` before `mov [rdi], r8`, so `mov [rdi], r8` MUST still
        //     recover exact pre-load RAX TEST flags (not the overwritten RAX!).
        let b_clobber_site = arena.stage(CODE + 0xe00, &[
            0x48, 0x85, 0xc0,       // test rax, rax
            0x74, 0x20,             // je +0x20
            0x48, 0x8b, 0x06,       // mov rax, [rsi]
            0x4c, 0x89, 0x07,       // mov [rdi], r8
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        // 16. `add eax, ebx; div ecx; xor edx, edx` -> `#DE` DIVIDE trap with deferred AddReg!
        let b_div_de = arena.stage(CODE + 0xf00, &[
            0x01, 0xd8,             // add eax, ebx
            0xf7, 0xf1,             // div ecx
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);

        arena.seal();
        let mut fb = [0u8; 0x500];

        // 1. TEST rax, rax + JE (taken AND fallthrough SPLIT fault!)
        for &val in &[0u64, 1, 3, 0x10, 0x8000_0000_0000_0003, u64::MAX] {
            let want = szp(val, 8);
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[0] = val;
            st.gpr[7] = split_va;
            arena.run(&b_test_cbz, &mut st);
            if val == 0 {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(st.exit_rip, CODE + 5 + 0x20);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                assert!(st.exit_tag >= TAG_SITE_BASE);
                let site = b_test_cbz.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(site.kind, kind::SPLIT);
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::FullTest { reg: 0, wide: true });
                assert_eq!(bank_site_flags(&st, &site), want, "test_cbz val={val:#x}");
            }
        }

        // 2. CMP eax, 0 + JE (taken AND fallthrough SPLIT fault!)
        for &val in &[0u64, 1, 3, 0x8000_0000, 0xffff_ffff_0000_0000] {
            let want = szp(val, 4);
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[0] = val;
            st.gpr[7] = split_va;
            arena.run(&b_cmp0_cbz, &mut st);
            if (val as u32) == 0 {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(st.exit_rip, CODE + 0x100 + 5 + 0x20);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                let site = b_cmp0_cbz.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::FullTest { reg: 0, wide: false });
                assert_eq!(bank_site_flags(&st, &site), want, "cmp0_cbz val={val:#x}");
            }
        }

        // 3. XOR eax, eax -> FullZero survives `mov eax, 7`!
        {
            let mut st = init_state_with_flags(2 | CF | OF | SF | AF, &mut fb);
            st.gpr[0] = 0x1234_5678;
            st.gpr[7] = split_va;
            arena.run(&b_xor_zero, &mut st);
            let site = b_xor_zero.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::FullZero);
            assert_eq!(st.gpr[0], 7);
            assert_eq!(bank_site_flags(&st, &site), ZF | PF);
        }

        // 4-9. ADD/SUB/NEG arithmetic deferred PF/AF at SPLIT fault + SubImm taken Jcc!
        let pairs = [(0x0fu32, 0x01u32), (0x10, 0x01), (0x7fff_ffff, 1), (0x8000_0008, 0x8000_0009), (0x17, 0x17), (0, 0)];
        for &(a, b) in &pairs {
            // AddReg
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_add_reg, &mut st);
            let site = b_add_reg.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::AddReg { dst: 0, rhs: 3 });
            let want_add = arithmetic(&lazy(op::ADD, 4, u64::from(a), u64::from(b), u64::from(a.wrapping_add(b)), false));
            assert_eq!(bank_site_flags(&st, &site), want_add, "add_reg {a:#x}+{b:#x}");

            // AddSelf
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[7] = split_va;
            arena.run(&b_add_self, &mut st);
            let site = b_add_self.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::AddSelf { dst: 0 });
            let want_self = arithmetic(&lazy(op::ADD, 4, u64::from(a), u64::from(a), u64::from(a.wrapping_add(a)), false));
            assert_eq!(bank_site_flags(&st, &site), want_self, "add_self {a:#x}");

            // SubReg
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_sub_reg, &mut st);
            let site = b_sub_reg.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::SubReg { dst: 0, rhs: 3 });
            let want_sub = arithmetic(&lazy(op::SUB, 4, u64::from(a), u64::from(b), u64::from(a.wrapping_sub(b)), false));
            assert_eq!(bank_site_flags(&st, &site), want_sub, "sub_reg {a:#x}-{b:#x}");

            // AddImm(0x17)
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[7] = split_va;
            arena.run(&b_add_imm, &mut st);
            let site = b_add_imm.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::AddImm { dst: 0, imm8: 0x17 });
            let want_addi = arithmetic(&lazy(op::ADD, 4, u64::from(a), 0x17, u64::from(a.wrapping_add(0x17)), false));
            assert_eq!(bank_site_flags(&st, &site), want_addi, "add_imm {a:#x}");

            // SubImm(0x17) + JE
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[7] = split_va;
            arena.run(&b_sub_imm_jcc, &mut st);
            let want_subi = arithmetic(&lazy(op::SUB, 4, u64::from(a), 0x17, u64::from(a.wrapping_sub(0x17)), false));
            if a == 0x17 {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want_subi);
            } else {
                let site = b_sub_imm_jcc.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::SubImm { dst: 0, imm8: 0x17 });
                assert_eq!(bank_site_flags(&st, &site), want_subi, "sub_imm {a:#x}");
            }

            // NegReg
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[7] = split_va;
            arena.run(&b_neg, &mut st);
            let site = b_neg.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::NegReg { dst: 0 });
            let want_neg = arithmetic(&lazy(op::SUB, 4, 0, u64::from(a), u64::from(0u32.wrapping_sub(a)), false));
            assert_eq!(bank_site_flags(&st, &site), want_neg, "neg {a:#x}");

            // And -> FullTest32
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_and_full, &mut st);
            let site = b_and_full.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::FullTest { reg: 0, wide: false });
            assert_eq!(bank_site_flags(&st, &site), szp(u64::from(a & b), 4), "and_full {a:#x}&{b:#x}");
        }

        // 10-13. CmpMemImm, CmpMemReg, CmpRegMem, LogicPfReg (both taken Jcc AND fallthrough SPLIT fault!)
        for &(m, b) in &[(0x15u32, 0x05u32), (0x10, 0x01), (0x04, 0x15), (0x8000_0000, 1)] {
            ram.write_u64(0x200, u64::from(m));

            // CmpMemImm(0x15) + JE
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[6] = safe_va;
            st.gpr[7] = split_va;
            arena.run(&b_cmp_mem_imm, &mut st);
            let want = arithmetic(&lazy(op::SUB, 4, u64::from(m), 0x15, u64::from(m.wrapping_sub(0x15)), false));
            if m == 0x15 {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                let site = b_cmp_mem_imm.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::CmpMemImm { imm8: 0x15 });
                assert_eq!(bank_site_flags(&st, &site), want, "cmp_mem_imm m={m:#x}");
            }

            // CmpMemReg + JL
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[6] = safe_va;
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_cmp_mem_reg, &mut st);
            let want = arithmetic(&lazy(op::SUB, 4, u64::from(m), u64::from(b), u64::from(m.wrapping_sub(b)), false));
            if (m as i32) < (b as i32) {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                let site = b_cmp_mem_reg.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::CmpMemReg { rhs: 3 });
                assert_eq!(bank_site_flags(&st, &site), want, "cmp_mem_reg {m:#x}-{b:#x}");
            }

            // CmpRegMem + JG
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[6] = safe_va;
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_cmp_reg_mem, &mut st);
            let want = arithmetic(&lazy(op::SUB, 4, u64::from(b), u64::from(m), u64::from(b.wrapping_sub(m)), false));
            if (b as i32) > (m as i32) {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                let site = b_cmp_reg_mem.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::CmpRegMem { lhs: 3 });
                assert_eq!(bank_site_flags(&st, &site), want, "cmp_reg_mem {b:#x}-{m:#x}");
            }

            // TestMem + JE -> LogicPfReg
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[6] = safe_va;
            st.gpr[3] = u64::from(b);
            st.gpr[7] = split_va;
            arena.run(&b_test_mem, &mut st);
            let want = szp(u64::from(m & b), 4);
            if (m & b) == 0 {
                assert!(st.exit_tag < TAG_SITE_BASE);
                assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC, want);
            } else {
                let site = b_test_mem.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::LogicPfReg);
                assert_eq!(bank_site_flags(&st, &site), want, "test_mem {m:#x}&{b:#x}");
            }
        }

        // 15. Clobber-before-site: `mov rax, [rsi]` overwrites RAX with 0 before `mov [rdi], r8` traps!
        //     Flags at `mov [rdi], r8` MUST still reflect original RAX = 0x8000_0000_0000_0001 (SF=1, ZF=0, PF=0), NOT 0!
        {
            ram.write_u64(0x200, 0);
            let orig = 0x8000_0000_0000_0001u64;
            let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
            st.gpr[0] = orig;
            st.gpr[6] = safe_va;
            st.gpr[7] = split_va;
            arena.run(&b_clobber_site, &mut st);
            assert!(st.exit_tag >= TAG_SITE_BASE);
            let site = b_clobber_site.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(site.kind, kind::SPLIT);
            assert_eq!(st.gpr[0], 0);
            assert_eq!(bank_site_flags(&st, &site), szp(orig, 8), "clobber-before-site must preserve pre-clobber flags");
        }

        // 16. `#DE` DIVIDE trap after `add eax, ebx`: exact PF/AF recovered from `AddReg`!
        {
            let (a, b) = (0x0fu32, 0x01u32);
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = u64::from(a);
            st.gpr[3] = u64::from(b);
            st.gpr[1] = 0; // divisor = 0 -> #DE!
            arena.run(&b_div_de, &mut st);
            assert!(st.exit_tag >= TAG_SITE_BASE);
            let site = b_div_de.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!(site.kind, kind::DIVIDE);
            assert_eq!(DeferredFlags::from_site(&site), DeferredFlags::AddReg { dst: 0, rhs: 3 });
            let want = arithmetic(&lazy(op::ADD, 4, u64::from(a), u64::from(b), u64::from(a.wrapping_add(b)), false));
            assert_eq!(bank_site_flags(&st, &site), want);
        }
    }

    #[test]
    fn exec_sse_f6_f7_group1_and_batch2b_fast_paths() {
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();

        // 1. Register SSE moves & bitwise XORs + upper-lane preservation/zeroing:
        //    - xorps xmm0, xmm1
        //    - pxor xmm2, xmm2 (zeroing)
        //    - movups xmm3, xmm4
        //    - movss xmm5, xmm6 (preserves upper 96 bits of xmm5!)
        //    - movsd xmm7, xmm8 (preserves upper 64 bits of xmm7!)
        //    - movd xmm9, eax (zeroes upper 96 bits of xmm9!)
        //    - movq xmm10, rbx (zeroes upper 64 bits of xmm10!)
        //    - movd ecx, xmm11 (zeroes upper 32 bits of rcx!)
        //    - movq rdx, xmm12
        //    - movq xmm13, xmm13 (F3 0F 7E -> zeroes upper 64 bits!)
        //    - movq xmm14, xmm15 (66 0F D6 -> zeroes upper 64 bits!)
        let b_sse_reg = arena.stage(
            CODE,
            &[
                0x0f, 0x57, 0xc1,             // xorps xmm0, xmm1
                0x66, 0x0f, 0xef, 0xd2,       // pxor xmm2, xmm2
                0x0f, 0x10, 0xdc,             // movups xmm3, xmm4
                0xf3, 0x0f, 0x10, 0xee,       // movss xmm5, xmm6
                0xf2, 0x41, 0x0f, 0x10, 0xf8, // movsd xmm7, xmm8
                0x66, 0x44, 0x0f, 0x6e, 0xc8, // movd xmm9, eax
                0x66, 0x4c, 0x0f, 0x6e, 0xd3, // movq xmm10, rbx
                0x66, 0x44, 0x0f, 0x7e, 0xd9, // movd ecx, xmm11
                0x66, 0x4c, 0x0f, 0x7e, 0xe2, // movq rdx, xmm12
                0xf3, 0x45, 0x0f, 0x7e, 0xed, // movq xmm13, xmm13
                0x66, 0x45, 0x0f, 0xd6, 0xfe, // movq xmm14, xmm15
            ],
            &cfg,
        );

        // 2. Memory SSE ops (loads/stores, scalar upper zeroing, aligned + misaligned ALIGN checks, SPLIT checks):
        let b_sse_mem = arena.stage(
            CODE + 0x200,
            &[
                0x0f, 0x28, 0x07,             // movaps xmm0, [rdi]
                0x66, 0x0f, 0x57, 0x47, 0x10, // xorpd xmm0, [rdi + 0x10]
                0x66, 0x0f, 0x7f, 0x47, 0x20, // movdqa [rdi + 0x20], xmm0
                0xf3, 0x0f, 0x10, 0x4f, 0x03, // movss xmm1, [rdi + 3]
                0xf2, 0x0f, 0x10, 0x57, 0x05, // movsd xmm2, [rdi + 5]
                0xf3, 0x0f, 0x6f, 0x5f, 0x07, // movdqu xmm3, [rdi + 7]
                0x66, 0x0f, 0x11, 0x5f, 0x31, // movupd [rdi + 0x31], xmm3
                0x66, 0x0f, 0xd6, 0x67, 0x43, // movq [rdi + 0x43], xmm4
                0xf3, 0x0f, 0x7e, 0x6f, 0x43, // movq xmm5, [rdi + 0x43]
                0x66, 0x0f, 0x7e, 0x77, 0x51, // movd [rdi + 0x51], xmm6
                0x66, 0x0f, 0x6e, 0x7f, 0x51, // movd xmm7, [rdi + 0x51]
            ],
            &cfg,
        );

        // 3. Misaligned movaps [rdi] -> triggers ALIGN stub (`brk #4`) BEFORE touching xmm0!
        let b_sse_align_trap = arena.stage(CODE + 0x400, &[0x0f, 0x28, 0x07], &cfg);

        // 4. Unaligned movups [rdi], xmm0 crossing 4 KiB page -> triggers SPLIT stub (`brk #2`).
        let b_sse_split_trap = arena.stage(CODE + 0x500, &[0x0f, 0x11, 0x07], &cfg);

        // 5. F6/F7 /1 TEST, negative CMP/ADD/SUB flags, TEST reg, reg, TEST imm8, LEA, MOV r8,0
        let b_2b_a = arena.stage(
            CODE + 0x600,
            &[
                0xb0, 0x00,                         // mov al, 0
                0xb4, 0x00,                         // mov ah, 0
                0x48, 0x85, 0xc9,                   // test rcx, rcx
                0x41, 0x0f, 0x94, 0xc0,             // sete r8b
                0x48, 0x83, 0xf9, 0xff,             // cmp rcx, -1
                0x41, 0x0f, 0x94, 0xc1,             // sete r9b
                0x41, 0x0f, 0x92, 0xc2,             // setb r10b
                0x48, 0x83, 0xea, 0xf0,             // sub rdx, -0x10
                0x41, 0x0f, 0x97, 0xc3,             // seta r11b
                0xf7, 0xc0, 0x0f, 0x00, 0xff, 0x00, // test eax, 0x00ff000f (/0)
                0x41, 0x0f, 0x95, 0xc4,             // setnz r12b
                0x40, 0xf6, 0xc6, 0x80,             // test sil, 0x80 (/0)
                0x41, 0x0f, 0x98, 0xc5,             // sets r13b
                0x4c, 0x8d, 0xb4, 0xb7, 0x00, 0x10, 0x00, 0x00, // lea r14, [rdi + rsi*4 + 0x1000]
                0x4c, 0x8d, 0x3d, 0x20, 0x00, 0x00, 0x00, // lea r15, [rip + 0x20]
            ],
            &cfg,
        );

        // 6. Test `add rsp, 0x20; pop rbx; pop r12; cmp rcx, -1` with live exit flags (PF/AF/CF/ZF/SF/OF)!
        let b_2b_flags = arena.stage(
            CODE + 0x800,
            &[
                0x48, 0x83, 0xc4, 0x20, // add rsp, 0x20
                0x5b,                   // pop rbx
                0x41, 0x5c,             // pop r12
                0x48, 0x83, 0xf9, 0xff, // cmp rcx, -1
            ],
            &cfg,
        );

        arena.seal();
        let mut fb = [0u8; 0x500];

        // Run 1: Register SSE ops
        let mut st = init_state_with_flags(2 | CF | PF | AF | ZF | SF | OF, &mut fb);
        st.gpr[0] = 0x1122_3344_5566_7788;
        st.gpr[3] = 0xfeed_face_cafe_babe;
        st.gpr[1] = 0xffff_ffff_ffff_ffff;
        st.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        st.xmm[1] = [0x0101_0101_0101_0101, 0xffff_ffff_ffff_ffff];
        st.xmm[2] = [0xdead_beef_dead_beef, 0xcafe_babe_cafe_babe];
        st.xmm[4] = [0xaaaa_bbbb_cccc_dddd, 0x1234_5678_9abc_def0];
        st.xmm[5] = [0x0000_0000_ffff_ffff, 0x9999_8888_7777_6666];
        st.xmm[6] = [0x1111_1111_2222_2222, 0x3333_3333_4444_4444];
        st.xmm[7] = [0x0000_0000_0000_0000, 0xabcd_ef01_2345_6789];
        st.xmm[8] = [0x1234_5678_9abc_def0, 0x5555_5555_5555_5555];
        st.xmm[9] = [u64::MAX, u64::MAX];
        st.xmm[10] = [u64::MAX, u64::MAX];
        st.xmm[11] = [0x1234_5678_9abc_def0, 0xaaaa_bbbb_cccc_dddd];
        st.xmm[12] = [0x0fed_cba9_8765_4321, 0x1111_2222_3333_4444];
        st.xmm[13] = [0x1122_3344_5566_7788, 0xdead_beef_cafe_babe];
        st.xmm[14] = [0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff];
        st.xmm[15] = [0x0011_2233_4455_6677, 0x8899_aabb_ccdd_eeff];
        arena.run(&b_sse_reg, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.xmm[0], [0x1111_2222_3333_4444 ^ 0x0101_0101_0101_0101, 0x5555_6666_7777_8888 ^ 0xffff_ffff_ffff_ffff]);
        assert_eq!(st.xmm[2], [0, 0]);
        assert_eq!(st.xmm[3], st.xmm[4]);
        assert_eq!(st.xmm[5], [0x0000_0000_2222_2222, 0x9999_8888_7777_6666]);
        assert_eq!(st.xmm[7], [0x1234_5678_9abc_def0, 0xabcd_ef01_2345_6789]);
        assert_eq!(st.xmm[9], [0x5566_7788, 0]);
        assert_eq!(st.xmm[10], [0xfeed_face_cafe_babe, 0]);
        assert_eq!(st.gpr[1], 0x9abc_def0);
        assert_eq!(st.gpr[2], 0x0fed_cba9_8765_4321);
        assert_eq!(st.xmm[13], [0x1122_3344_5566_7788, 0]);
        assert_eq!(st.xmm[14], [0x0011_2233_4455_6677, 0]);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ARITHMETIC_FLAGS);

        // Run 2: Memory SSE ops
        #[repr(C, align(16))]
        struct AlignedBuf([u8; 256]);
        let mut mem = AlignedBuf([0u8; 256]);
        for (k, b) in mem.0.iter_mut().enumerate() {
            *b = (k as u8).wrapping_mul(3).wrapping_add(1);
        }
        let base = mem.0.as_mut_ptr() as u64;
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[7] = base;
        st.xmm[1] = [u64::MAX, u64::MAX];
        st.xmm[2] = [u64::MAX, u64::MAX];
        st.xmm[4] = [0x0102_0304_0506_0708, 0xffff_ffff_ffff_ffff];
        st.xmm[5] = [u64::MAX, u64::MAX];
        st.xmm[6] = [0x1122_3344_5566_7788, 0xffff_ffff_ffff_ffff];
        st.xmm[7] = [u64::MAX, u64::MAX];
        arena.run(&b_sse_mem, &mut st);
        assert_eq!(st.exit_tag, 0);
        let q0_a = u128::from_le_bytes(mem.0[0..16].try_into().unwrap());
        let q0_b = u128::from_le_bytes(mem.0[16..32].try_into().unwrap());
        let q0_out = u128::from_le_bytes(mem.0[32..48].try_into().unwrap());
        assert_eq!(q0_out, q0_a ^ q0_b);
        let m_ss = u32::from_le_bytes(mem.0[3..7].try_into().unwrap());
        assert_eq!(st.xmm[1], [u64::from(m_ss), 0]);
        let m_sd = u64::from_le_bytes(mem.0[5..13].try_into().unwrap());
        assert_eq!(st.xmm[2], [m_sd, 0]);
        let m_dqu: [u8; 16] = mem.0[7..23].try_into().unwrap();
        assert_eq!(&mem.0[0x31..0x41], &m_dqu);
        assert_eq!(&mem.0[0x43..0x4b], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(st.xmm[5], [0x0102_0304_0506_0708, 0]);
        assert_eq!(&mem.0[0x51..0x55], &0x5566_7788u32.to_le_bytes());
        assert_eq!(st.xmm[7], [0x5566_7788, 0]);

        // Run 3: Misaligned movaps -> ALIGN stub (`brk #4`)
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[7] = base + 8;
        st.xmm[0] = [0xaaaa, 0xbbbb];
        arena.run(&b_sse_align_trap, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let site_i = (st.exit_tag - TAG_SITE_BASE) as usize;
        assert_eq!(b_sse_align_trap.sites[site_i].kind, kind::ALIGN);
        assert_eq!(st.xmm[0], [0xaaaa, 0xbbbb], "xmm0 untouched on #GP ALIGN");

        // Run 4: Page-crossing movups store -> SPLIT stub (`brk #2`)
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[7] = 0x1000_0ff8;
        arena.run(&b_sse_split_trap, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let site_i = (st.exit_tag - TAG_SITE_BASE) as usize;
        assert_eq!(b_sse_split_trap.sites[site_i].kind, kind::SPLIT);

        // Run 5: F6/F7 /1 + Batch 2B fast paths (rcx=-1 and rcx=0)
        for (rcx_in, rdx_in, rax_in, rsi_in, want_r8, want_r9, want_r10, want_r11, want_r12, want_r13) in [
            (u64::MAX, 0xffff_ffff_ffff_fff0u64, 0x0000_0000u64, 0x80u64, 0u64, 1u64, 0u64, 0u64, 0u64, 1u64),
            (0u64, 0xffff_ffff_ffff_fff5u64, 0x0001_0000u64, 0x7fu64, 1u64, 0u64, 1u64, 1u64, 1u64, 0u64),
        ] {
            let mut st = init_state_with_flags(2 | CF, &mut fb);
            st.gpr[0] = rax_in | 0xffff;
            st.gpr[1] = rcx_in;
            st.gpr[2] = rdx_in;
            st.gpr[6] = rsi_in;
            st.gpr[7] = 0x1000;
            arena.run(&b_2b_a, &mut st);
            assert_eq!(st.gpr[0] & 0xffff, 0, "mov al,0; mov ah,0 failed");
            assert_eq!(st.gpr[8] & 0xff, want_r8);
            assert_eq!(st.gpr[9] & 0xff, want_r9);
            assert_eq!(st.gpr[10] & 0xff, want_r10);
            assert_eq!(st.gpr[11] & 0xff, want_r11);
            assert_eq!(st.gpr[12] & 0xff, want_r12);
            assert_eq!(st.gpr[13] & 0xff, want_r13);
            assert_eq!(st.gpr[14], 0x1000 + rsi_in * 4 + 0x1000);
            assert_eq!(st.gpr[15], CODE + 0x600 + 64 + 0x20);
        }

        // Run 6: Full 6-flag verification on `add rsp, 0x20; pop rbx; pop r12; cmp rcx, -1`
        let mut stack = [0u64; 16];
        stack[4] = 0x1111_2222_3333_4444;
        stack[5] = 0xaaaa_bbbb_cccc_dddd;
        for (rcx_val, want_flags) in [
            (0u64, CF | AF),
            (u64::MAX, ZF | PF),
            (0x10u64, CF | AF | PF),
            (0x7fff_ffff_ffff_ffff, CF | SF | OF | PF),
        ] {
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[4] = stack.as_ptr() as u64;
            st.gpr[1] = rcx_val;
            arena.run(&b_2b_flags, &mut st);
            assert_eq!(st.gpr[3], 0x1111_2222_3333_4444);
            assert_eq!(st.gpr[12], 0xaaaa_bbbb_cccc_dddd);
            assert_eq!(st.gpr[4], unsafe { stack.as_ptr().add(6) } as u64);
            assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, want_flags, "rcx={rcx_val:#x}");
        }
    }

    #[test]
    fn exec_mov_store_run_split_and_resume() {
        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(4096);
        let block = arena.stage(CODE, &[
            0x48, 0x89, 0x43, 0xf8,             // [rbx-8] = rax
            0x48, 0x89, 0x0b,                   // [rbx] = rcx
            0x48, 0xc7, 0x43, 8, 0, 0, 0, 0,    // [rbx+8] = 0
            0x48, 0x89, 0x53, 16,               // [rbx+16] = rdx
        ], &EmitConfig::default());
        arena.seal();
        let mut fb = [0; 0x500];
        let values = [1, 2, 0, 3];
        let page = ((ram.va(0x1000) + 4095) & !4095) - ram.va(0);
        // All offsets around the boundary, including aligned, unaligned in-page,
        // and a real split at each store. A trap must leave later stores untouched.
        for start in (page as usize - 32)..=(page as usize + 8) {
            let mut st = init_state_with_flags(2 | ARITHMETIC_FLAGS, &mut fb);
            st.gpr[..4].copy_from_slice(&[1, 2, 3, ram.va(start + 8)]);
            for j in 0..4 {
                ram.write_u64(start + 8 * j, u64::MAX);
            }
            arena.run(&block, &mut st);
            if let Some(k) = (0..4).find(|j| (ram.va(start + 8 * j) & 4095) > 4088) {
                assert!(st.exit_tag >= TAG_SITE_BASE);
                let split = block.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!((split.kind, split.guest_offset), (kind::SPLIT, [0, 4, 7, 15][k]));
                for (j, &val) in values.iter().enumerate() {
                    assert_eq!(ram.read_u64(start + 8 * j), if j < k { val } else { u64::MAX });
                }
                // Model execution::split completing the store and resuming at paired STR + 4.
                ram.write_u64(start + 8 * k, st.read_a64_reg(split.data_reg[0]));
                let mut tail = block.clone();
                tail.entry_off += split.guest_offset2 as usize; // entry was at code + 4
                arena.run(&tail, &mut st);
            }
            assert_eq!(st.exit_tag, 0);
            assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ARITHMETIC_FLAGS);
            for (j, &val) in values.iter().enumerate() {
                assert_eq!(ram.read_u64(start + 8 * j), val);
            }
        }
    }

    #[test]
    fn exec_density_opt_contracts() {
        use crate::tier0::flags::{ARITHMETIC, DeferredFlags, arithmetic, lazy, op, szp};

        let mut ram = HostRam::new(DATA, 24 * 1024);
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();

        let bank_site_flags = |st: &JitState, site: &Site| -> u64 {
            let rf = guest_flags(2, st.nzcv, st.pf, st.af, site.cf_inverted != 0);
            DeferredFlags::from_site(site).apply(rf, &st.gpr, st.pf) & ARITHMETIC
        };

        // 1. Mixed-width StoreRun (8B + 1B + 4B + nonzero imm 4B) preceded by deferred `add eax, edx`
        //    across EVERY alignment around a 4 KiB page boundary, verifying BOTH store values AND
        //    that deferred `AddReg` flags are stamped on every hot/cold/split site!
        let b_mixed_run = arena.stage(CODE, &[
            0x01, 0xd0,                               // add eax, edx (defers PF/AF!)
            0x48, 0x89, 0x03,                         // [rbx+0]  = rax (8B)
            0xc6, 0x43, 0x08, 0x5a,                   // [rbx+8]  = 0x5a (1B nonzero)
            0x89, 0x4b, 0x0c,                         // [rbx+12] = ecx (4B, width < max_size!)
            0xc7, 0x43, 0x10, 0x78, 0x56, 0x34, 0x12, // [rbx+16] = 0x12345678 (4B nonzero, last!)
            0x31, 0xf6,                               // xor esi, esi (kills flags so AddReg defers!)
        ], &cfg);

        // 2. Large-disp (>4096) ColdStub::Split (`mov [rbx + 0x1008], rax`).
        let b_large_split = arena.stage(CODE, &[
            0x48, 0x89, 0x83, 0x08, 0x10, 0x00, 0x00, // mov [rbx + 0x1008], rax
        ], &cfg);

        // 3. `TEST r/m, (1 << bit)` + `JE/JNE` must NEVER emit `tbz`/`tbnz` targeting cold ExitStubs
        //    (±32 KiB reach is unsafe for hot/cold chunks), while preserving exact taken flags!
        let b_test_b7 = arena.stage(CODE, &[
            0xa8, 0x80,             // test al, 0x80 (sign bit of byte -> SF=1, PF=0 on JNE taken!)
            0x75, 0x10,             // jne +0x10
            0x31, 0xc0,             // xor eax, eax
        ], &cfg);
        let b_test_b8 = arena.stage(CODE, &[
            0xf7, 0xc3, 0x00, 0x01, 0x00, 0x00, // test ebx, 0x100 (bit 8 -> SF=0, PF=1 on JNE taken!)
            0x75, 0x10,             // jne +0x10
            0x31, 0xc0,             // xor eax, eax
        ], &cfg);
        let b_test_je = arena.stage(CODE, &[
            0xf6, 0xc4, 0x04,       // test ah, 4 (high8 bit 2)
            0x74, 0x10,             // je +0x10 (ZF=1, SF=0, PF=1, AF=0, CF=0, OF=0 on taken!)
            0x31, 0xc0,             // xor eax, eax
        ], &cfg);

        // 4. CMP [mem], 0 + JE (byte) with dead fallthrough flags -> cbz + FullZero.
        let b_cmp_m8_0 = arena.stage(CODE, &[
            0x80, 0x3b, 0x00,       // cmp byte ptr [rbx], 0
            0x74, 0x10,             // je +0x10
            0x31, 0xc0,             // xor eax, eax
        ], &cfg);

        // 5. Folded `[base + index*4 + disp]` load, `ldrsb`/`ldrsh`/`ldrsw` MOVSX/MOVSXD,
        //    `SHL r, 1`/`SHL r, 5`, `SETcc + MOVZX`, `MOV + NEG/NOT/BSWAP/INC/IMUL`, `fs:[0x28]`.
        let b_idioms = arena.stage(CODE, &[
            0x48, 0x63, 0x44, 0x8b, 0x10, // movsxd rax, dword ptr [rbx + rcx*4 + 0x10]
            0x48, 0x0f, 0xbe, 0x53, 0x04, // movsx rdx, byte ptr [rbx + 4]
            0x48, 0xd1, 0xe0,             // shl rax, 1
            0x48, 0xc1, 0xe0, 0x05,       // shl rax, 5
            0x48, 0x85, 0xc0,             // test rax, rax
            0x0f, 0x98, 0xc6,             // sets sil
            0x0f, 0xb6, 0xf6,             // movzx esi, sil (folded SETcc+MOVZX!)
            0x89, 0xfa,                   // mov edx, edi
            0xf7, 0xd2,                   // not edx (folded MOV+NOT!)
            0x64, 0x48, 0x8b, 0x2c, 0x25, 0x28, 0x00, 0x00, 0x00, // mov rbp, qword ptr fs:[0x28]
        ], &cfg);

        // 6. Composition audit: `SETcc + MOVZX` after `FullTest` AND `SETP + MOVZX` after `AddReg`
        //    AND `MOV + INC` preserving CF after `FullTest` AND `MOV + NOT` clobbering deferred GPR!
        let b_setcc_deferred = arena.stage(CODE, &[
            0x48, 0x85, 0xc0,       // test rax, rax
            0x74, 0x20,             // je +0x20 (cbz + FullTest!)
            0x0f, 0x98, 0xc1,       // sets cl
            0x0f, 0xb6, 0xc9,       // movzx ecx, cl (reads SF from FullTest!)
            0x01, 0xd0,             // add eax, edx (defers PF/AF!)
            0x0f, 0x9a, 0xc6,       // setp sil
            0x0f, 0xb6, 0xf6,       // movzx esi, sil (reads PF from AddReg!)
        ], &cfg);
        let b_mov_not_clobber = arena.stage(CODE, &[
            0x48, 0x85, 0xc0,       // test rax, rax
            0x74, 0x20,             // je +0x20 (FullTest on rax!)
            0x48, 0x89, 0xd8,       // mov rax, rbx
            0x48, 0xf7, 0xd0,       // not rax (folded MOV+NOT clobbers rax!)
            0x4c, 0x89, 0x07,       // mov [rdi], r8 (SPLIT site must still see pre-clobber TEST flags!)
            0x31, 0xd2,             // xor edx, edx
        ], &cfg);
        let b_mov_inc_cf = arena.stage(CODE, &[
            0x48, 0x85, 0xc0,       // test rax, rax (clears CF!)
            0x74, 0x20,             // je +0x20 (FullTest!)
            0x89, 0xd8,             // mov eax, ebx
            0xff, 0xc0,             // inc eax (folded MOV+INC must preserve CF=0 from TEST!)
            0x0f, 0x92, 0xc1,       // setb cl (reads CF!)
            0x0f, 0xb6, 0xc9,       // movzx ecx, cl
        ], &cfg);

        arena.seal();
        let mut fb = [0u8; 0x500];

        // Verify NO `tbz`/`tbnz` emitted in hot body of TEST + Jcc or JPE/JPO exit cases!
        for (name, x86) in [
            ("test_b7", &[0xa8u8, 0x80, 0x75, 0x10, 0x31, 0xc0][..]),
            ("test_b8", &[0xf7, 0xc3, 0x00, 0x01, 0x00, 0x00, 0x75, 0x10, 0x31, 0xc0][..]),
            ("test_je", &[0xf6, 0xc4, 0x04, 0x74, 0x10, 0x31, 0xc0][..]),
            ("jpe_rel8", &[0x7a, 0x10, 0x31, 0xc0][..]),
            ("jpo_rel8", &[0x7b, 0x10, 0x31, 0xc0][..]),
            ("jpe_rel32", &[0x0f, 0x8a, 0x10, 0x00, 0x00, 0x00, 0x31, 0xc0][..]),
            ("jpo_rel32", &[0x0f, 0x8b, 0x10, 0x00, 0x00, 0x00, 0x31, 0xc0][..]),
        ] {
            let mut cbuf = [0u8; 256];
            let mut sbuf = [unsafe { core::mem::zeroed() }; 16];
            let mut lbuf = [LinkPoint::NONE; MAX_LINK_POINTS];
            let em = compile_block(CODE, x86, &cfg, &mut cbuf, &mut sbuf, &mut lbuf).unwrap();
            for off in (4..em.hot_body_end as usize).step_by(4) {
                let w = u32::from_le_bytes(cbuf[off..off + 4].try_into().unwrap());
                assert_ne!(w & 0x7e00_0000, 0x3600_0000, "{name}: hot tbz/tbnz at {off:#x} is forbidden");
            }
        }

        // Verify mixed-width StoreRun across every byte offset around page boundary + deferred AddReg!
        let page = (((ram.va(0x1000) + 4095) & !4095) - ram.va(0)) as usize;
        for start in (page - 24)..=(page + 8) {
            let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
            st.gpr[0] = 0x1122_3344_5566_770f;
            st.gpr[2] = 0x0000_0000_0000_0001; // 0x5566770f + 1 = 0x55667710 (AF=1!)
            st.gpr[1] = 0xdead_beef;
            st.gpr[3] = ram.va(start);
            let want_rax = u64::from(0x5566_770fu32.wrapping_add(1));
            let want_add_flags = arithmetic(&lazy(op::ADD, 4, 0x5566_770f, 1, want_rax, false));
            for off in 0..24 {
                ram.write_u8(start + off, 0xcc);
            }
            arena.run(&b_mixed_run, &mut st);
            let splits = [
                (0usize, 8usize, 2u32),
                (12, 4, 9),
                (16, 4, 12),
            ];
            if let Some(&(off, w, go)) = splits.iter().find(|&&(o, w, _)| ((ram.va(start + o) as usize) & 4095) > 4096 - w) {
                assert!(st.exit_tag >= TAG_SITE_BASE, "expected split at start={start:#x} off={off}");
                let sp = b_mixed_run.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!((sp.kind, sp.guest_offset, sp.width as usize), (kind::SPLIT, go, w));
                assert_eq!(DeferredFlags::from_site(&sp), DeferredFlags::AddReg { dst: 0, rhs: 2 });
                assert_eq!(bank_site_flags(&st, &sp), want_add_flags, "deferred flags at StoreRun split");
                let v = st.read_a64_reg(sp.data_reg[0]);
                for b in 0..w {
                    ram.write_u8(start + off + b, (v >> (8 * b)) as u8);
                }
                let mut tail = b_mixed_run.clone();
                tail.entry_off += sp.guest_offset2 as usize;
                arena.run(&tail, &mut st);
            }
            assert_eq!(st.exit_tag, 0, "start={start:#x}");
            assert_eq!(ram.read_u64(start), want_rax);
            assert_eq!(ram.read_u8(start + 8), 0x5a);
            assert_eq!(ram.read_u32(start + 12), 0xdead_beef);
            assert_eq!(ram.read_u32(start + 16), 0x1234_5678);
        }

        // Verify large-disp (>4096) ColdStub::Split exactness.
        let page2 = page + 0x1000;
        for delta in 0..16usize {
            let base_off = page2 - 0x10 - 0x1000 + delta; // EA = page2 - 8 + delta
            let ea_off = base_off + 0x1008;
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = 0xfeed_face_cafe_babe;
            st.gpr[3] = ram.va(base_off);
            ram.write_u64(ea_off, 0);
            arena.run(&b_large_split, &mut st);
            let should_split = (ram.va(ea_off) & 4095) > 4088;
            if should_split {
                assert!(st.exit_tag >= TAG_SITE_BASE);
                let sp = b_large_split.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
                assert_eq!((sp.kind, sp.imm), (kind::SPLIT, 0x1008));
                assert_eq!(ram.read_u64(ea_off), 0);
            } else {
                assert_eq!(st.exit_tag, 0);
                assert_eq!(ram.read_u64(ea_off), 0xfeed_face_cafe_babe);
            }
        }

        // Verify TEST + Jcc taken flags exactness (without tbz/tbnz).
        let mut st = init_state_with_flags(2 | CF | OF | AF | ZF | PF, &mut fb);
        st.gpr[0] = 0x80;
        arena.run(&b_test_b7, &mut st);
        assert_eq!(st.exit_tag, 1);
        assert_eq!(st.exit_rip, CODE + 4 + 0x10);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, SF);

        let mut st = init_state_with_flags(2 | CF | OF | AF | ZF | SF, &mut fb);
        st.gpr[3] = 0x100;
        arena.run(&b_test_b8, &mut st);
        assert_eq!(st.exit_rip, CODE + 8 + 0x10);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, PF);

        let mut st = init_state_with_flags(2 | CF | OF | AF | SF, &mut fb);
        st.gpr[0] = 0x0000; // AH bit 2 is 0 -> JE taken
        arena.run(&b_test_je, &mut st);
        assert_eq!(st.exit_rip, CODE + 5 + 0x10);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ZF | PF);

        // Verify CMP [rbx], 0 + JE taken flags exactness (cbz + FullZero).
        ram.write_u8(0x200, 0);
        let mut st = init_state_with_flags(2 | CF | OF | AF | SF, &mut fb);
        st.gpr[3] = ram.va(0x200);
        arena.run(&b_cmp_m8_0, &mut st);
        assert_eq!(st.exit_rip, CODE + 5 + 0x10);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ZF | PF);

        // Verify idioms block (SIB+disp, ldrsw/ldrsb, shl adds, SETcc+MOVZX, MOV+NOT, fs:[0x28]).
        ram.write_u32(0x300 + 8 + 0x10, 0xffff_fffe); // -2i32
        ram.write_u8(0x300 + 4, 0xfe); // -2i8
        ram.write_u64(0x400 + 0x28, 0x1357_9bdf_2468_ace0);
        let mut st = init_state_with_flags(2, &mut fb);
        fb[crate::execution::frame::FS_BASE as usize..crate::execution::frame::FS_BASE as usize + 8]
            .copy_from_slice(&ram.va(0x400).to_le_bytes());
        st.gpr[1] = 2; // rcx = 2 -> rcx*4 = 8
        st.gpr[3] = ram.va(0x300);
        st.gpr[6] = 0xffff_ffff_ffff_ff00; // rsi upper bits must be cleared by SETcc+MOVZX!
        st.gpr[7] = 0x0f0f_0f0f; // edi
        arena.run(&b_idioms, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.gpr[0], (-2i64 as u64).wrapping_shl(6));
        assert_eq!(st.gpr[2], !0x0f0f_0f0fu32 as u64); // 32-bit NOT zero-extends!
        assert_eq!(st.gpr[6], 1); // SF=1 -> sets sil; movzx esi, sil -> 1
        assert_eq!(st.gpr[5], 0x1357_9bdf_2468_ace0); // fs:[0x28]

        // Verify SETcc+MOVZX after FullTest and AddReg!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x8000_0000_0000_0002; // SF=1; + 1 = 0x03 (even parity -> PF=1!)
        st.gpr[2] = 1;
        arena.run(&b_setcc_deferred, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.gpr[1], 1, "sets+movzx must see SF=1 from FullTest");
        assert_eq!(st.gpr[6], 1, "setp+movzx must see PF=1 from AddReg");

        // Verify MOV+NOT clobbering deferred FullTest GPR flushes BEFORE clobbering!
        let split_va = ram.va(page - 4);
        let orig = 0x8000_0000_0000_0001u64;
        let mut st = init_state_with_flags(2 | ARITHMETIC, &mut fb);
        st.gpr[0] = orig;
        st.gpr[3] = 0; // not rbx -> !0
        st.gpr[7] = split_va;
        arena.run(&b_mov_not_clobber, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let sp = b_mov_not_clobber.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!(st.gpr[0], !0u64);
        assert_eq!(bank_site_flags(&st, &sp), szp(orig, 8), "MOV+NOT must flush deferred FullTest before clobbering RAX");

        // Verify MOV+INC preserves CF=0 from deferred FullTest (even when entry CF=1)!
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 5;
        st.gpr[3] = 0xffff_ffff; // inc wraps to 0 (would set C if not preserving CF=0!)
        arena.run(&b_mov_inc_cf, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.gpr[0], 0);
        assert_eq!(st.gpr[1], 0, "MOV+INC must preserve CF=0 from FullTest");
    }

    #[test]
    fn exec_split_store_cold_filter_and_push_run_coalescing() {
        use crate::code_object::{SEG_DS, SEG_SS, WB_POST, WB_PRE, kind};

        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig { push_run_ok: false, ..EmitConfig::default() };
        let cfg_stack = EmitConfig::default();

        // 1. Case A (`imm = -8` and `imm = -16`) & Case B (`imm = 0`, `imm = +16`, `imm = -16`) split stores.
        let b_case_a = arena.stage(CODE, &[0x48, 0x89, 0x45, 0xf8], &cfg); // mov [rbp - 8], rax
        let b_case_a_vec = arena.stage(CODE, &[0x0f, 0x11, 0x45, 0xf0], &cfg); // movups [rbp - 16], xmm0
        let b_case_b_zero = arena.stage(CODE, &[0x48, 0x89, 0x03], &cfg); // mov [rbx], rax
        let b_case_b_pos = arena.stage(CODE, &[0x48, 0x89, 0x43, 0x10], &cfg); // mov [rbx + 16], rax
        let b_case_b_neg = arena.stage(CODE, &[0x48, 0x89, 0x43, 0xf0], &cfg); // mov [rbx - 16], rax (size 8, imm -16)

        // 2. Coalesced PUSH-run (4 pushes: rbx, r12, r13, rbp) followed by add rax, 1 + 4 POPs.
        let b_push_run = arena.stage(
            CODE,
            &[
                0x53,       // push rbx
                0x41, 0x54, // push r12
                0x41, 0x55, // push r13
                0x55,       // push rbp
                0x48, 0x83, 0xc0, 0x01, // add rax, 1 (after_hot_run target!)
            ],
            &cfg,
        );
        let b_push_stack = arena.stage(
            CODE,
            &[
                0x53,       // push rbx
                0x41, 0x54, // push r12
                0x41, 0x55, // push r13
                0x55,       // push rbp
                0x48, 0x89, 0xe5, // mov rbp, rsp
                0x48, 0x83, 0xec, 0x20, // sub rsp, 0x20
                0x48, 0x89, 0x45, 0xf8, // mov [rbp - 8], rax
                0x48, 0x89, 0x4c, 0x24, 0x08, // mov [rsp + 8], rcx
            ],
            &cfg_stack,
        );
        let b_pop_run = arena.stage(
            CODE,
            &[
                0x5d,       // pop rbp
                0x41, 0x5d, // pop r13
                0x41, 0x5c, // pop r12
                0x5b,       // pop rbx
            ],
            &cfg,
        );
        // 3. CALL rel32 & CALL rax using WB_PRE (`str_pre`)
        let b_call_rel = arena.stage(CODE, &[0xe8, 0x20, 0x00, 0x00, 0x00], &cfg);
        let b_call_reg = arena.stage(CODE, &[0xff, 0xd0], &cfg);

        arena.seal();
        let mut fb = [0u8; 0x500];
        let page1 = (ram.va(0x1000) + 0xfff) & !0xfff;
        let page1_off = (page1 - ram.va(0)) as usize;

        // Test Case A (`mov [rbp - 8], rax`):
        // - rbp == page1 (off == 0) -> triggers hot cbz to cold, cold `and w0, w_rbp, #7` == 0 -> `b resume_store` -> completes natively!
        let mut st = init_state_with_flags(2 | ARITHMETIC_FLAGS, &mut fb);
        st.gpr[0] = 0x1122_3344_5566_7788;
        st.gpr[5] = page1;
        arena.run(&b_case_a, &mut st);
        assert_eq!(st.exit_tag, 0, "rbp & 0xfff == 0 must NOT false-trap in Case A");
        assert_eq!(ram.read_u64(page1_off - 8), 0x1122_3344_5566_7788);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ARITHMETIC_FLAGS);

        // - rbp == page1 + 4 -> real split!
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0xdead_beef_cafe_babe;
        st.gpr[5] = page1 + 4;
        arena.run(&b_case_a, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let s = b_case_a.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((s.kind, s.width, s.imm, s.segment), (kind::SPLIT, 8, -8, SEG_SS));
        assert_eq!(st.read_a64_reg(s.base_reg), page1 + 4);
        assert_eq!(st.read_a64_reg(s.data_reg[0]), 0xdead_beef_cafe_babe);

        // Test Case A vector (`movups [rbp - 16], xmm0`):
        // - rbp == page1 (off == 0) -> completes natively via `b resume_store`!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[5] = page1;
        st.xmm[0] = [0x0102_0304_0506_0708, 0x1112_1314_1516_1718];
        arena.run(&b_case_a_vec, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(ram.read_u64(page1_off - 16), 0x0102_0304_0506_0708);
        assert_eq!(ram.read_u64(page1_off - 8), 0x1112_1314_1516_1718);
        // - rbp == page1 + 8 -> real split!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[5] = page1 + 8;
        arena.run(&b_case_a_vec, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let sv = b_case_a_vec.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((sv.kind, sv.width, sv.imm), (kind::SPLIT, 16, -16));

        // Test Case B (`mov [rbx], rax`, `mov [rbx + 16], rax`, `mov [rbx - 16], rax`):
        // Unaligned non-crossing (`page1 + 0x103`) -> cold filter returns via `b resume_store`!
        for (blk, disp) in [(&b_case_b_zero, 0isize), (&b_case_b_pos, 16), (&b_case_b_neg, -16)] {
            let mut st = init_state_with_flags(2 | ZF | OF, &mut fb);
            st.gpr[0] = 0xfeed_face_1234_5678u64.wrapping_add(disp as u64);
            st.gpr[3] = page1 + 0x103;
            arena.run(blk, &mut st);
            assert_eq!(st.exit_tag, 0, "unaligned intra-page store (disp={disp}) must return natively");
            assert_eq!(ram.read_u64((page1_off as isize + 0x103 + disp) as usize), st.gpr[0]);
            assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ZF | OF);

            // Real split when `[rbx + disp]` crosses `page1 + 0x1000` (e.g. `rbx + disp == page1 + 0xffc`).
            let rbx_split = ((page1 as isize) + 0xffc - disp) as u64;
            let mut st = init_state_with_flags(2, &mut fb);
            st.gpr[0] = 0x9988_7766_5544_3322;
            st.gpr[3] = rbx_split;
            arena.run(blk, &mut st);
            assert!(st.exit_tag >= TAG_SITE_BASE, "disp={disp} must trap on real page crossing");
            let sb = blk.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
            assert_eq!((sb.kind, sb.width, sb.imm, sb.segment), (kind::SPLIT, 8, disp as i32, SEG_DS));
            assert_eq!(st.read_a64_reg(sb.base_reg), rbx_split);
        }

        // Test Coalesced PUSH-run + POP post-index:
        // (a) Aligned RSP (hot path) + POP round-trip
        let mut st = init_state_with_flags(2 | CF | PF | AF | ZF | SF | OF, &mut fb);
        st.gpr[4] = page1 + 0x400;
        st.gpr[3] = 0x1111;
        st.gpr[12] = 0x2222;
        st.gpr[13] = 0x3333;
        st.gpr[5] = 0x4444;
        st.gpr[0] = 10;
        arena.run(&b_push_run, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.gpr[4], page1 + 0x3e0);
        assert_eq!(st.gpr[0], 11);
        assert_eq!(ram.read_u64(page1_off + 0x3f8), 0x1111);
        assert_eq!(ram.read_u64(page1_off + 0x3f0), 0x2222);
        assert_eq!(ram.read_u64(page1_off + 0x3e8), 0x3333);
        assert_eq!(ram.read_u64(page1_off + 0x3e0), 0x4444);

        st.gpr[3] = 0;
        st.gpr[12] = 0;
        st.gpr[13] = 0;
        st.gpr[5] = 0;
        arena.run(&b_pop_run, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!((st.gpr[3], st.gpr[12], st.gpr[13], st.gpr[5], st.gpr[4]), (0x1111, 0x2222, 0x3333, 0x4444, page1 + 0x400));
        assert_eq!(b_pop_run.sites.len(), 4);
        for ps in &b_pop_run.sites {
            assert_eq!((ps.kind, ps.writeback, ps.writeback_delta, ps.imm), (kind::POP, WB_POST, 8, 0));
        }

        // (b) Misaligned RSP non-crossing (cold_run completes all 4 pushes and resumes at `add rax, 1`!)
        let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
        st.gpr[4] = page1 + 0x403;
        st.gpr[3] = 0xaaaa;
        st.gpr[12] = 0xbbbb;
        st.gpr[13] = 0xcccc;
        st.gpr[5] = 0xdddd;
        st.gpr[0] = 99;
        arena.run(&b_push_run, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!((st.gpr[4], st.gpr[0]), (page1 + 0x3e3, 100));
        assert_eq!(ram.read_u64(page1_off + 0x3fb), 0xaaaa);
        assert_eq!(ram.read_u64(page1_off + 0x3f3), 0xbbbb);
        assert_eq!(ram.read_u64(page1_off + 0x3eb), 0xcccc);
        assert_eq!(ram.read_u64(page1_off + 0x3e3), 0xdddd);

        // (c) Misaligned RSP crossing mid-run: RSP = page1 + 12 -> push 0 (`rbx` -> +4..+12) commits,
        // push 1 (`r12` -> -4..+4) crosses page1 boundary and traps at `split_1` BEFORE modifying RSP!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = page1 + 12;
        st.gpr[3] = 0x1010_2020_3030_4040;
        st.gpr[12] = 0x5050_6060_7070_8080;
        arena.run(&b_push_run, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let ps1 = b_push_run.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((ps1.kind, ps1.writeback, ps1.writeback_delta, ps1.imm), (kind::SPLIT, WB_PRE, -8, -8));
        assert_eq!(ps1.guest_offset, 1, "must report push #1's exact guest_offset");
        assert_eq!(st.gpr[4], page1 + 4, "push #0 committed, push #1 did NOT decrement RSP yet");
        assert_eq!(ram.read_u64(page1_off + 4), 0x1010_2020_3030_4040);
        assert_eq!(st.read_a64_reg(ps1.data_reg[0]), 0x5050_6060_7070_8080);

        // Test CALL rel32 & CALL rax WB_PRE (`str_pre`): aligned completes, crossing traps at SPLIT before RSP -= 8!
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = page1 + 0x200;
        arena.run(&b_call_rel, &mut st);
        assert_eq!((st.exit_tag, st.exit_rip, st.gpr[4]), (0, CODE + 5 + 0x20, page1 + 0x1f8));
        assert_eq!(ram.read_u64(page1_off + 0x1f8), CODE + 5);

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[4] = page1 + 4;
        st.gpr[0] = CODE + 0x100;
        arena.run(&b_call_reg, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let cs = b_call_reg.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((cs.kind, cs.writeback, cs.writeback_delta, cs.imm), (kind::SPLIT, WB_PRE, -8, -8));
        assert_eq!(st.gpr[4], page1 + 4);

        // Test `push_run_ok = true` stack check + alignment propagation:
        // (a) Aligned RSP completes all 4 pushes + frame stores natively with 1 STACK site and 0 SPLIT sites.
        assert_eq!(b_push_stack.sites.iter().filter(|s| s.kind == kind::STACK).count(), 1);
        assert_eq!(b_push_stack.sites.iter().filter(|s| s.kind == kind::SPLIT).count(), 0);
        let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
        st.gpr[4] = page1 + 0x500;
        st.gpr[3] = 0x1111;
        st.gpr[12] = 0x2222;
        st.gpr[13] = 0x3333;
        st.gpr[5] = 0x4444;
        st.gpr[0] = 0x5555;
        st.gpr[1] = 0x6666;
        arena.run(&b_push_stack, &mut st);
        assert_eq!(st.exit_tag, 0);
        assert_eq!(st.gpr[5], page1 + 0x4e0);
        assert_eq!(st.gpr[4], page1 + 0x4c0);
        assert_eq!(ram.read_u64(page1_off + 0x4f8), 0x1111);
        assert_eq!(ram.read_u64(page1_off + 0x4e0), 0x4444);
        assert_eq!(ram.read_u64(page1_off + 0x4d8), 0x5555);
        assert_eq!(ram.read_u64(page1_off + 0x4c8), 0x6666);

        // (b) Misaligned RSP traps at kind::STACK (brk #10) BEFORE mutating RSP or memory.
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[4] = page1 + 0x504;
        st.gpr[3] = 0xdead_beef;
        ram.write_u64(page1_off + 0x4fc, 0x0bad_f00d);
        arena.run(&b_push_stack, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        let ss = b_push_stack.sites[(st.exit_tag - TAG_SITE_BASE) as usize];
        assert_eq!((ss.kind, ss.guest_offset, ss.imm), (kind::STACK, 0, 0));
        assert_eq!(st.gpr[4], page1 + 0x504, "RSP must be untouched when STACK check traps");
        assert_eq!(ram.read_u64(page1_off + 0x4fc), 0x0bad_f00d, "stack memory must be untouched");
    }

    #[test]
    fn exec_32bit_and_integer_sweep() {
        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(128 * 1024);
        let cfg64 = EmitConfig::default();
        let cfg32 = EmitConfig { bits32: true, ..EmitConfig::default() };

        // 1. DIV / IDIV (8-, 16-, 32-bit inline + #DE trap preserving flags)
        let b_div8 = arena.stage(CODE, &[0xf6, 0xf1], &cfg64);          // div cl
        let b_idiv8 = arena.stage(CODE, &[0xf6, 0xf9], &cfg64);         // idiv cl
        let b_div16 = arena.stage(CODE, &[0x66, 0xf7, 0xf1], &cfg64);   // div cx
        let b_idiv16 = arena.stage(CODE, &[0x66, 0xf7, 0xf9], &cfg64);  // idiv cx
        let b_div32 = arena.stage(CODE, &[0xf7, 0xf1], &cfg64);         // div ecx
        let b_idiv32 = arena.stage(CODE, &[0xf7, 0xf9], &cfg64);        // idiv ecx

        // 2. SHLD / SHRD (16/32/64 imm8 & CL)
        let b_shld32_imm = arena.stage(CODE, &[0x0f, 0xa4, 0xc8, 0x05], &cfg64);       // shld eax, ecx, 5
        let b_shrd32_imm = arena.stage(CODE, &[0x0f, 0xac, 0xc8, 0x05], &cfg64);       // shrd eax, ecx, 5
        let b_shld64_cl = arena.stage(CODE, &[0x48, 0x0f, 0xa5, 0xd0], &cfg64);        // shld rax, rdx, cl
        let b_shrd64_cl = arena.stage(CODE, &[0x48, 0x0f, 0xad, 0xd0], &cfg64);        // shrd rax, rdx, cl
        let b_shld16_16 = arena.stage(CODE, &[0x66, 0x0f, 0xa4, 0xc8, 0x10], &cfg64);  // shld ax, cx, 16
        let b_shrd16_16 = arena.stage(CODE, &[0x66, 0x0f, 0xac, 0xc8, 0x10], &cfg64);  // shrd ax, cx, 16

        // 3. RCL / RCR (8/16/32/64 imm & CL)
        let b_rcl8_1 = arena.stage(CODE, &[0xd0, 0xd0], &cfg64);            // rcl al, 1
        let b_rcr8_cl = arena.stage(CODE, &[0xd2, 0xd8], &cfg64);           // rcr al, cl
        let b_rcl32_cl = arena.stage(CODE, &[0xd3, 0xd0], &cfg64);          // rcl eax, cl
        let b_rcr32_1 = arena.stage(CODE, &[0xd1, 0xd8], &cfg64);           // rcr eax, 1
        let b_rcl64_cl = arena.stage(CODE, &[0x48, 0xd3, 0xd0], &cfg64);    // rcl rax, cl
        let b_rcr64_cl = arena.stage(CODE, &[0x48, 0xd3, 0xd8], &cfg64);    // rcr rax, cl

        // 4. POPCNT (16/32/64)
        let b_popcnt16 = arena.stage(CODE, &[0x66, 0xf3, 0x0f, 0xb8, 0xc1], &cfg64);
        let b_popcnt32 = arena.stage(CODE, &[0xf3, 0x0f, 0xb8, 0xc1], &cfg64);
        let b_popcnt64 = arena.stage(CODE, &[0xf3, 0x48, 0x0f, 0xb8, 0xc1], &cfg64);

        // 5. LAHF / SAHF / PUSHF / XLAT / FENCE / MOVNTI
        let b_lahf = arena.stage(CODE, &[0x9f], &cfg64);
        let b_sahf = arena.stage(CODE, &[0x9e], &cfg64);
        let b_pushf64 = arena.stage(CODE, &[0x9c], &cfg64);
        let b_xlat = arena.stage(CODE, &[0xd7], &cfg64);
        let b_fences = arena.stage(CODE, &[0x0f, 0xae, 0xe8, 0x0f, 0xae, 0xf0, 0x0f, 0xae, 0xf8], &cfg64);
        let b_movnti = arena.stage(CODE, &[0x48, 0x0f, 0xc3, 0x03], &cfg64); // movnti [rbx], rax

        // 6. LOOP / LOOPE / LOOPNE / JRCXZ
        let b_loop = arena.stage(CODE, &[0xe2, 0x10], &cfg64);
        let b_loope = arena.stage(CODE, &[0xe1, 0x10], &cfg64);
        let b_jrcxz = arena.stage(CODE, &[0xe3, 0x10], &cfg64);

        // 7. CMPXCHG8B & CMPXCHG16B
        let b_cx8b = arena.stage(CODE, &[0xf0, 0x0f, 0xc7, 0x0e], &cfg64);       // lock cmpxchg8b [rsi]
        let b_cx16b = arena.stage(CODE, &[0xf0, 0x48, 0x0f, 0xc7, 0x0e], &cfg64); // lock cmpxchg16b [rsi]

        // 8. 32-bit block: 1-byte INC/DEC (40..4f), PUSH/POP/LEAVE/RET, 32-bit wrapping
        let b_32_inc_dec = arena.stage(CODE, &[0x40, 0x40, 0x49], &cfg32); // inc eax; inc eax; dec ecx
        let b_32_stack = arena.stage(
            CODE,
            &[
                0x50,             // push eax
                0x51,             // push ecx
                0x5a,             // pop edx
                0x5b,             // pop ebx
            ],
            &cfg32,
        );

        arena.seal();
        let mut fb = [0u8; 0x500];

        // --- DIV / IDIV ---
        let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
        st.gpr[0] = 1000;
        st.gpr[1] = 7;
        arena.run(&b_div8, &mut st);
        assert_eq!((st.exit_tag, st.gpr[0] & 0xff, (st.gpr[0] >> 8) & 0xff), (0, 142, 6));
        assert_eq!(guest_flags(2 | CF | OF, st.nzcv, st.pf, st.af, true), 2 | CF | OF);

        // DIV8 overflow (1000 / 2 = 500 > 255 -> brk #3, flags untouched)
        let mut st = init_state_with_flags(2 | CF | ZF | OF, &mut fb);
        st.gpr[0] = 1000;
        st.gpr[1] = 2;
        arena.run(&b_div8, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        assert_eq!(b_div8.sites[(st.exit_tag - TAG_SITE_BASE) as usize].kind, kind::DIVIDE);
        assert_eq!(guest_flags(2 | CF | ZF | OF, st.nzcv, st.pf, st.af, true), 2 | CF | ZF | OF);

        // IDIV8 (-128 / -1 -> +128 overflows i8 -> #DE; -100 / 7 = -14 rem -2)
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = (-100i16) as u16 as u64;
        st.gpr[1] = 7;
        arena.run(&b_idiv8, &mut st);
        assert_eq!((st.exit_tag, (st.gpr[0] as u8) as i8, ((st.gpr[0] >> 8) as u8) as i8), (0, -14, -2));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = (-128i16) as u16 as u64;
        st.gpr[1] = 0xff;
        arena.run(&b_idiv8, &mut st);
        assert!(st.exit_tag >= TAG_SITE_BASE);
        assert_eq!(b_idiv8.sites[(st.exit_tag - TAG_SITE_BASE) as usize].kind, kind::DIVIDE);

        // DIV16 & IDIV16
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[2] = 0x0001;
        st.gpr[0] = 0x0005; // 0x10005 = 65541
        st.gpr[1] = 10;
        arena.run(&b_div16, &mut st);
        assert_eq!((st.exit_tag, st.gpr[0] & 0xffff, st.gpr[2] & 0xffff), (0, 6554, 1));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[2] = 0xffff;
        st.gpr[0] = (-1000i16) as u16 as u64;
        st.gpr[1] = 13;
        arena.run(&b_idiv16, &mut st);
        assert_eq!((st.exit_tag, (st.gpr[0] as u16) as i16, (st.gpr[2] as u16) as i16), (0, -76, -12));

        // DIV32 & IDIV32
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[2] = 1;
        st.gpr[0] = 7; // (1<<32)+7
        st.gpr[1] = 3;
        arena.run(&b_div32, &mut st);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, 0x5555_5557, 2));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[2] = 0xffff_ffff;
        st.gpr[0] = (-1_000_000i32) as u32 as u64;
        st.gpr[1] = 1000;
        arena.run(&b_idiv32, &mut st);
        assert_eq!((st.exit_tag, (st.gpr[0] as u32) as i32, (st.gpr[2] as u32) as i32), (0, -1000, 0));

        // --- SHLD / SHRD ---
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x8000_0001;
        st.gpr[1] = 0xf000_0000;
        arena.run(&b_shld32_imm, &mut st);
        assert_eq!(st.gpr[0], u64::from((0x8000_0001u32 << 5) | (0xf000_0000u32 >> 27)));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & CF, 0); // bit 27 of 0x8000_0001 is 0

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x0000_0010;
        st.gpr[1] = 0x0000_0005;
        arena.run(&b_shrd32_imm, &mut st);
        assert_eq!(st.gpr[0], u64::from((0x10u32 >> 5) | (0x5u32 << 27)));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & CF, CF); // bit 4 of 0x10 is 1

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1234_5678_9abc_def0;
        st.gpr[2] = 0xfedc_ba98_7654_3210;
        st.gpr[1] = 12;
        arena.run(&b_shld64_cl, &mut st);
        assert_eq!(st.gpr[0], 0x4567_89ab_cdef_0fed);
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1234_5678_9abc_def0;
        st.gpr[2] = 0xfedc_ba98_7654_3210;
        st.gpr[1] = 12;
        arena.run(&b_shrd64_cl, &mut st);
        assert_eq!(st.gpr[0], 0x2101_2345_6789_abcd);

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1235;
        st.gpr[1] = 0xabcd;
        arena.run(&b_shld16_16, &mut st);
        assert_eq!((st.gpr[0] & 0xffff, guest_flags(2, st.nzcv, st.pf, st.af, true) & CF), (0xabcd, CF));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x8234;
        st.gpr[1] = 0xabcd;
        arena.run(&b_shrd16_16, &mut st);
        assert_eq!((st.gpr[0] & 0xffff, guest_flags(2, st.nzcv, st.pf, st.af, true) & CF), (0xabcd, CF));

        // --- RCL / RCR ---
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0x81;
        arena.run(&b_rcl8_1, &mut st);
        assert_eq!((st.gpr[0] & 0xff, guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | OF)), (0x03, CF | OF));

        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0x80;
        st.gpr[1] = 10; // 10 % 9 == 1
        arena.run(&b_rcr8_cl, &mut st);
        assert_eq!((st.gpr[0] & 0xff, guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | OF)), (0xc0, 0));

        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0x8000_0001;
        st.gpr[1] = 1;
        arena.run(&b_rcl32_cl, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | OF)), (0x0000_0003, CF | OF));

        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0x0000_0003;
        arena.run(&b_rcr32_1, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | OF)), (0x8000_0001, CF | OF));

        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0x8000_0000_0000_0001;
        st.gpr[1] = 2;
        arena.run(&b_rcl64_cl, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true) & CF), (0x0000_0000_0000_0007, 0));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x0000_0000_0000_0007;
        st.gpr[1] = 2;
        arena.run(&b_rcr64_cl, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true) & CF), (0x8000_0000_0000_0001, CF));

        // --- POPCNT ---
        let mut st = init_state_with_flags(2 | ARITHMETIC_FLAGS, &mut fb);
        st.gpr[1] = 0x0000;
        arena.run(&b_popcnt16, &mut st);
        assert_eq!((st.gpr[0] & 0xffff, guest_flags(2, st.nzcv, st.pf, st.af, true)), (0, 2 | ZF));
        let mut st = init_state_with_flags(2 | ARITHMETIC_FLAGS, &mut fb);
        st.gpr[1] = 0x5555_aaaa;
        arena.run(&b_popcnt32, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true)), (16, 2));
        let mut st = init_state_with_flags(2 | ARITHMETIC_FLAGS, &mut fb);
        st.gpr[1] = u64::MAX;
        arena.run(&b_popcnt64, &mut st);
        assert_eq!((st.gpr[0], guest_flags(2, st.nzcv, st.pf, st.af, true)), (64, 2));

        // --- LAHF / SAHF round-trip across all 64 arithmetic flag combos ---
        for bits in 0..64u64 {
            let f_in = 2 | all_flags(bits);
            let mut st = init_state_with_flags(f_in, &mut fb);
            arena.run(&b_lahf, &mut st);
            let ah = (st.gpr[0] >> 8) & 0xff;
            let expected_ah = (f_in & 0xd5) | 0x02;
            assert_eq!(ah, expected_ah, "LAHF bits={bits:#x}");

            // SAHF restores SF/ZF/AF/PF/CF from AH while preserving OF!
            let of_keep = if bits & 1 != 0 { OF } else { 0 };
            let mut st2 = init_state_with_flags(2 | of_keep, &mut fb);
            st2.gpr[0] = ah << 8;
            arena.run(&b_sahf, &mut st2);
            let f_out = guest_flags(2, st2.nzcv, st2.pf, st2.af, true);
            assert_eq!(f_out, (f_in & !OF) | of_keep, "SAHF bits={bits:#x}");
        }

        // --- PUSHF ---
        let pushf_in = 2 | CF | PF | ZF | OF | (1 << 9) | DF | (3 << 12) | (1 << 18) | (1 << 21);
        let mut st = init_state_with_flags(pushf_in, &mut fb);
        frame::flag_bytes(pushf_in, |off, b| fb[off as usize] = b);
        st.gpr[4] = ram.va(0x800);
        arena.run(&b_pushf64, &mut st);
        assert_eq!(st.gpr[4], ram.va(0x7f8));
        assert_eq!(ram.read_u64(0x7f8), pushf_in);

        // --- XLAT, FENCES, MOVNTI ---
        ram.write_u64(0x100, 0x7766_5544_3322_1100);
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[3] = ram.va(0x100);
        st.gpr[0] = 0x1234_0005;
        arena.run(&b_xlat, &mut st);
        assert_eq!(st.gpr[0], 0x1234_0055);

        let mut st = init_state_with_flags(2, &mut fb);
        arena.run(&b_fences, &mut st);
        assert_eq!(st.exit_tag, 0);

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[3] = ram.va(0x200);
        st.gpr[0] = 0xdead_beef_cafe_babe;
        arena.run(&b_movnti, &mut st);
        assert_eq!(ram.read_u64(0x200), 0xdead_beef_cafe_babe);

        // --- LOOP / LOOPE / JRCXZ ---
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[1] = 2;
        arena.run(&b_loop, &mut st);
        assert_eq!((st.gpr[1], st.exit_rip), (1, CODE + 2 + 0x10));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[1] = 1;
        arena.run(&b_loop, &mut st);
        assert_eq!((st.gpr[1], st.exit_rip), (0, CODE + 2));
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[1] = 2;
        arena.run(&b_loope, &mut st);
        assert_eq!((st.gpr[1], st.exit_rip), (1, CODE + 2 + 0x10));
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[1] = 0;
        arena.run(&b_jrcxz, &mut st);
        assert_eq!(st.exit_rip, CODE + 2 + 0x10);

        // --- CMPXCHG8B & CMPXCHG16B ---
        ram.write_u64(0x300, 0x2222_2222_1111_1111);
        let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
        st.gpr[6] = ram.va(0x300); // rsi
        st.gpr[0] = 0x1111_1111;   // eax
        st.gpr[2] = 0x2222_2222;   // edx
        st.gpr[3] = 0x3333_3333;   // ebx (new lo)
        st.gpr[1] = 0x4444_4444;   // ecx (new hi)
        arena.run(&b_cx8b, &mut st);
        assert_eq!(ram.read_u64(0x300), 0x4444_4444_3333_3333);
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | ZF | OF), CF | ZF | OF);
        // Mismatch loads old into EAX:EDX and clears ZF while keeping CF | OF!
        st.gpr[0] = 0x9999_9999;
        arena.run(&b_cx8b, &mut st);
        assert_eq!((st.gpr[0], st.gpr[2]), (0x3333_3333, 0x4444_4444));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | ZF | OF), CF | OF);

        ram.write_u64(0x320, 0xaaaa_bbbb_cccc_dddd);
        ram.write_u64(0x328, 0x1111_2222_3333_4444);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[6] = ram.va(0x320);
        st.gpr[0] = 0xaaaa_bbbb_cccc_dddd;
        st.gpr[2] = 0x1111_2222_3333_4444;
        st.gpr[3] = 0x5555_6666_7777_8888;
        st.gpr[1] = 0x9999_aaaa_bbbb_cccc;
        arena.run(&b_cx16b, &mut st);
        assert_eq!((ram.read_u64(0x320), ram.read_u64(0x328)), (0x5555_6666_7777_8888, 0x9999_aaaa_bbbb_cccc));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & (CF | ZF), CF | ZF);

        // --- 32-bit 1-byte INC/DEC & 4-byte PUSH/POP ---
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[0] = 0xffff_ffff;
        st.gpr[1] = 0;
        arena.run(&b_32_inc_dec, &mut st);
        assert_eq!((st.gpr[0], st.gpr[1]), (1, 0xffff_ffff));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & CF, CF); // INC/DEC preserve CF

        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 0x1234_5678;
        st.gpr[1] = 0x9abc_def0;
        st.gpr[4] = ram.va(0x900);
        arena.run(&b_32_stack, &mut st);
        assert_eq!((st.gpr[2], st.gpr[3], st.gpr[4]), (0x9abc_def0, 0x1234_5678, ram.va(0x900)));
    }

    #[test]
    fn exec_div64_and_idiv64() {
        use core::sync::atomic::Ordering;
        let mut ram = HostRam::new(DATA, 16 * 1024);
        let mut arena = ExecArena::new(64 * 1024);
        let cfg64 = EmitConfig::default();

        // Unsigned DIV r64 / m64
        let b_div_rcx = arena.stage(CODE, &[0x48, 0xf7, 0xf1], &cfg64); // div rcx
        let b_div_rax = arena.stage(CODE, &[0x48, 0xf7, 0xf0], &cfg64); // div rax
        let b_div_rdx = arena.stage(CODE, &[0x48, 0xf7, 0xf2], &cfg64); // div rdx
        let b_div_mem = arena.stage(CODE, &[0x48, 0xf7, 0x37], &cfg64); // div qword [rdi]

        // Signed IDIV r64 / m64
        let b_idiv_rcx = arena.stage(CODE, &[0x48, 0xf7, 0xf9], &cfg64); // idiv rcx
        let b_idiv_rax = arena.stage(CODE, &[0x48, 0xf7, 0xf8], &cfg64); // idiv rax
        let b_idiv_rdx = arena.stage(CODE, &[0x48, 0xf7, 0xfa], &cfg64); // idiv rdx
        let b_idiv_mem = arena.stage(CODE, &[0x48, 0xf7, 0x3f], &cfg64); // idiv qword [rdi]

        arena.seal();
        let mut fb = [0u8; 0x500];
        let sentinel_flags = 2 | CF | PF | AF | ZF | SF | OF;

        let check_de = |blk: &StagedBlock, st: &JitState, want_flags: u64| {
            assert!(st.exit_tag >= TAG_SITE_BASE, "expected #DE trap, got tag={}", st.exit_tag);
            assert_eq!(blk.sites[(st.exit_tag - TAG_SITE_BASE) as usize].kind, kind::DIVIDE);
            assert_eq!(guest_flags(want_flags, st.nzcv, st.pf, st.af, true), want_flags);
        };

        // --- Unsigned DIV rcx ---
        // 1. RDX == 0 (including dividend >= 2^63), preserving all flags via svc::DIV_U.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 0xffff_ffff_ffff_fff5;
        st.gpr[1] = 17;
        arena.run(&b_div_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1, "64-bit DIV routes via svc::DIV_U");
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, 0xffff_ffff_ffff_fff5u64 / 17, 0xffff_ffff_ffff_fff5u64 % 17));
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        // 2. RDX != 0: 128/64 exact quot/rem via svc::DIV_U, preserving flags.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = 5;
        st.gpr[0] = 0x1234_5678_9abc_def0;
        st.gpr[1] = 7;
        arena.run(&b_div_rcx, &mut st);
        let n128 = (5u128 << 64) | 0x1234_5678_9abc_def0u128;
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, (n128 / 7) as u64, (n128 % 7) as u64));
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        // 3. Overflow (RDX >= divisor -> #DE).
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF | ZF, &mut fb);
        st.gpr[2] = 7;
        st.gpr[0] = 0;
        st.gpr[1] = 7;
        arena.run(&b_div_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_rcx, &st, 2 | CF | ZF);

        // 4. Divisor 0 -> #DE, flags untouched.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 42;
        st.gpr[1] = 0;
        arena.run(&b_div_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_rcx, &st, sentinel_flags);

        // 5. `div rax`: RDX == 0, RDX != 0, and divisor 0.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | SF | OF, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 0xdead_beef_cafe_babe;
        arena.run(&b_div_rax, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, 1, 0));
        assert_eq!(guest_flags(2 | SF | OF, st.nzcv, st.pf, st.af, true), 2 | SF | OF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[2] = 3;
        st.gpr[0] = 10;
        arena.run(&b_div_rax, &mut st);
        let n_rax = (3u128 << 64) | 10u128;
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, (n_rax / 10) as u64, (n_rax % 10) as u64));

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 0;
        arena.run(&b_div_rax, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_rax, &st, 2 | CF);

        // 6. `div rdx`: RDX == 0 -> #DE; RDX != 0 -> high == divisor -> #DE.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 99;
        arena.run(&b_div_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_rdx, &st, 2 | ZF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[2] = 5;
        st.gpr[0] = 99;
        arena.run(&b_div_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_rdx, &st, 2 | ZF);

        // 7. `div qword [rdi]`: RDX == 0, RDX != 0, divisor 0.
        ram.write_u64(0x400, 13);
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[7] = ram.va(0x400);
        st.gpr[2] = 0;
        st.gpr[0] = 1_000_000_000_000;
        arena.run(&b_div_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, 1_000_000_000_000u64 / 13, 1_000_000_000_000u64 % 13));
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF | OF, &mut fb);
        st.gpr[7] = ram.va(0x400);
        st.gpr[2] = 4;
        st.gpr[0] = 999;
        arena.run(&b_div_mem, &mut st);
        let n_mem = (4u128 << 64) | 999u128;
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0], st.gpr[2]), (0, (n_mem / 13) as u64, (n_mem % 13) as u64));

        ram.write_u64(0x408, 0);
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | OF, &mut fb);
        st.gpr[7] = ram.va(0x408);
        st.gpr[2] = 0;
        st.gpr[0] = 123;
        arena.run(&b_div_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_div_mem, &st, 2 | OF);

        // --- Signed IDIV rcx ---
        // 1. Positive (RDX == 0, RAX >= 0), preserving all flags via svc::DIV_S.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 0x7fff_ffff_ffff_fffe;
        st.gpr[1] = (-19i64) as u64;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1, "64-bit IDIV routes via svc::DIV_S");
        assert_eq!(
            (st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64),
            (0, 0x7fff_ffff_ffff_fffei64 / -19, 0x7fff_ffff_ffff_fffei64 % -19)
        );
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        // 2. Negative (RDX == -1, RAX < 0), verifying remainder keeps dividend sign.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = (-1_000_000_000_003i64) as u64;
        st.gpr[1] = 17;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(
            (st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64),
            (0, -1_000_000_000_003i64 / 17, -1_000_000_000_003i64 % 17)
        );
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        // 3. INT64_MIN / -1 (RDX == -1) -> #DE.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = i64::MIN as u64;
        st.gpr[1] = u64::MAX;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rcx, &st, sentinel_flags);

        // 4. INT64_MIN / 2 (RDX == -1) -> -2^62 rem 0.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF | SF, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = i64::MIN as u64;
        st.gpr[1] = 2;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, -(1i64 << 62), 0));
        assert_eq!(guest_flags(2 | CF | SF, st.nzcv, st.pf, st.af, true), 2 | CF | SF);

        // 5. (+2^63) / -1 (RAX == INT64_MIN, RDX == 0, div == -1): exact INT64_MIN, NOT #DE.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = i64::MIN as u64; // +2^63 when paired with RDX = 0
        st.gpr[1] = u64::MAX;        // -1
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, i64::MIN, 0));
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        // 6. General 128/64 signed division, overflow, and divisor 0.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | PF | AF, &mut fb);
        st.gpr[2] = (-3i64) as u64;
        st.gpr[0] = 0x1234_5678_9abc_def0;
        st.gpr[1] = 11;
        arena.run(&b_idiv_rcx, &mut st);
        let s128 = (((-3i64 as u64) as u128) << 64 | 0x1234_5678_9abc_def0u128) as i128;
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, (s128 / 11) as i64, (s128 % 11) as i64));
        assert_eq!(guest_flags(2 | PF | AF, st.nzcv, st.pf, st.af, true), 2 | PF | AF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = i64::MIN as u64; // (+2^63) / +1 -> +2^63 overflows i64 -> #DE
        st.gpr[1] = 1;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rcx, &st, 2 | CF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = (-5i64) as u64;
        st.gpr[1] = 0;
        arena.run(&b_idiv_rcx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rcx, &st, sentinel_flags);

        // 7. `idiv rax`: negative, 128/64.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = (-777i64) as u64;
        arena.run(&b_idiv_rax, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, 1, 0));

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[2] = 1;
        st.gpr[0] = 10;
        arena.run(&b_idiv_rax, &mut st);
        let s_rax = ((1u128 << 64) | 10u128) as i128;
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, (s_rax / 10) as i64, (s_rax % 10) as i64));

        // 8. `idiv rdx`: -100 / -1 = 100, INT64_MIN / -1 -> #DE, RDX==0 -> #DE, overflow -> #DE.
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | OF, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = (-100i64) as u64;
        arena.run(&b_idiv_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, 100, 0));

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | OF, &mut fb);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = i64::MIN as u64;
        arena.run(&b_idiv_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rdx, &st, 2 | OF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | OF, &mut fb);
        st.gpr[2] = 0;
        st.gpr[0] = 123;
        arena.run(&b_idiv_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rdx, &st, 2 | OF);

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | OF, &mut fb);
        st.gpr[2] = 1;
        st.gpr[0] = 0;
        arena.run(&b_idiv_rdx, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_rdx, &st, 2 | OF);

        // 9. `idiv qword [rdi]`: negative, (+2^63)/-1, INT64_MIN/-1 #DE, divisor 0 #DE.
        ram.write_u64(0x410, (-7i64) as u64);
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(sentinel_flags, &mut fb);
        st.gpr[7] = ram.va(0x410);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = (-1000i64) as u64;
        arena.run(&b_idiv_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, -1000i64 / -7, -1000i64 % -7));
        assert_eq!(guest_flags(sentinel_flags, st.nzcv, st.pf, st.af, true), sentinel_flags);

        ram.write_u64(0x418, u64::MAX); // -1
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[7] = ram.va(0x418);
        st.gpr[2] = 0;
        st.gpr[0] = i64::MIN as u64;
        arena.run(&b_idiv_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!((st.exit_tag, st.gpr[0] as i64, st.gpr[2] as i64), (0, i64::MIN, 0));

        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | CF, &mut fb);
        st.gpr[7] = ram.va(0x418);
        st.gpr[2] = u64::MAX;
        st.gpr[0] = i64::MIN as u64;
        arena.run(&b_idiv_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_mem, &st, 2 | CF);

        ram.write_u64(0x420, 0);
        DIV_SLOW_CALLS.store(0, Ordering::Relaxed);
        let mut st = init_state_with_flags(2 | ZF, &mut fb);
        st.gpr[7] = ram.va(0x420);
        st.gpr[2] = 0;
        st.gpr[0] = 55;
        arena.run(&b_idiv_mem, &mut st);
        assert_eq!(DIV_SLOW_CALLS.load(Ordering::Relaxed), 1);
        check_de(&b_idiv_mem, &st, 2 | ZF);
    }

    #[test]
    fn exec_same_page_flag_lookahead_two_block() {
        let mut ram = HostRam::new(DATA, 8192);
        let mut fb = [0u8; 0x500];
        let mut arena = ExecArena::new(64 * 1024);
        let cfg = EmitConfig::default();
        let page_base = CODE & !0xfff;

        // Build one 4 KiB page containing four two-block sequences:
        // 1) +0x000: add rax, rcx (48 01 c8); jmp +0x10 (eb 0b) -> +0x010: mov rdx, rax (48 89 c2); cmp rdx, rbx (48 39 da)
        // 2) +0x040: add rax, rcx (48 01 c8); jz +0x0d (74 0b)  [max_insns=2]
        //            fallthrough +0x045: sub r9, r10 (4d 29 d1)
        //            taken       +0x050: xor r8d, r8d (45 31 c0)
        // 3) +0x080: add rax, rcx (48 01 c8); jmp +0x0b (eb 0b) -> +0x090: adc rdx, rbx (48 11 da)
        // 4) +0x0c0: add rax, rcx (48 01 c8); jmp +0x0b (eb 0b) -> +0x0d0: mov rdx, [rdi] (48 8b 17); xor eax, eax (31 c0)
        let mut page = [0x90u8; 4096];
        page[0x000..0x005].copy_from_slice(&[0x48, 0x01, 0xc8, 0xeb, 0x0b]);
        page[0x010..0x016].copy_from_slice(&[0x48, 0x89, 0xc2, 0x48, 0x39, 0xda]);

        page[0x040..0x045].copy_from_slice(&[0x48, 0x01, 0xc8, 0x74, 0x0b]);
        page[0x045..0x048].copy_from_slice(&[0x4d, 0x29, 0xd1]);
        page[0x050..0x053].copy_from_slice(&[0x45, 0x31, 0xc0]);

        page[0x080..0x085].copy_from_slice(&[0x48, 0x01, 0xc8, 0xeb, 0x0b]);
        page[0x090..0x093].copy_from_slice(&[0x48, 0x11, 0xda]);

        page[0x0c0..0x0c5].copy_from_slice(&[0x48, 0x01, 0xc8, 0xeb, 0x0b]);
        page[0x0d0..0x0d5].copy_from_slice(&[0x48, 0x8b, 0x17, 0x31, 0xc0]);

        let cfg2 = EmitConfig { max_insns: 2, ..cfg };
        let b1_a = arena.stage_in_page(page_base + 0x000, &page, &cfg);
        let b1_b = arena.stage_in_page(page_base + 0x010, &page, &cfg2);

        let b2_a = arena.stage_in_page(page_base + 0x040, &page, &cfg2);
        let b2_fall = arena.stage_in_page(page_base + 0x045, &page, &EmitConfig { max_insns: 1, ..cfg });
        let b2_taken = arena.stage_in_page(page_base + 0x050, &page, &EmitConfig { max_insns: 1, ..cfg });

        let b3_a = arena.stage_in_page(page_base + 0x080, &page, &cfg);
        let b3_b = arena.stage_in_page(page_base + 0x090, &page, &EmitConfig { max_insns: 1, ..cfg });

        let b4_a = arena.stage_in_page(page_base + 0x0c0, &page, &cfg);
        let b4_b = arena.stage_in_page(page_base + 0x0d0, &page, &cfg2);
        arena.seal();

        // 1) add -> jmp -> mov; cmp: end-to-end result & flags match exact cmp(rax+rcx, rbx)
        let mut st = init_state_with_flags(2, &mut fb);
        st.gpr[0] = 10;
        st.gpr[1] = 25;
        st.gpr[3] = 35;
        arena.run(&b1_a, &mut st);
        assert_eq!(st.exit_rip, page_base + 0x010);
        arena.run(&b1_b, &mut st);
        assert_eq!((st.gpr[0], st.gpr[2]), (35, 35));
        assert_eq!(guest_flags(2, st.nzcv, st.pf, st.af, true) & ARITHMETIC_FLAGS, ZF | PF);

        // 2) add -> jz -> taken (xor r8d, r8d) & fallthrough (sub r9, r10)
        let mut st_t = init_state_with_flags(2, &mut fb);
        st_t.gpr[0] = u64::MAX;
        st_t.gpr[1] = 1;
        st_t.gpr[8] = 0xdead_beef;
        arena.run(&b2_a, &mut st_t);
        assert_eq!(st_t.exit_rip, page_base + 0x050);
        arena.run(&b2_taken, &mut st_t);
        assert_eq!((st_t.gpr[0], st_t.gpr[8]), (0, 0));
        assert_eq!(guest_flags(2, st_t.nzcv, st_t.pf, st_t.af, true) & ARITHMETIC_FLAGS, ZF | PF);

        let mut st_f = init_state_with_flags(2, &mut fb);
        st_f.gpr[0] = 3;
        st_f.gpr[1] = 4;
        st_f.gpr[9] = 10;
        st_f.gpr[10] = 15;
        arena.run(&b2_a, &mut st_f);
        assert_eq!(st_f.exit_rip, page_base + 0x045);
        arena.run(&b2_fall, &mut st_f);
        assert_eq!((st_f.gpr[0], st_f.gpr[9]), (7, (-5i64) as u64));
        // 10 - 15 = -5 (low byte 0xfb has 7 ones -> PF=0; borrow -> CF=1, AF=1, SF=1)
        assert_eq!(guest_flags(2, st_f.nzcv, st_f.pf, st_f.af, true) & ARITHMETIC_FLAGS, CF | AF | SF);

        // 3) add (sets CF=1) -> jmp -> adc rdx, rbx: CF MUST survive!
        let mut st_c = init_state_with_flags(2, &mut fb);
        st_c.gpr[0] = u64::MAX;
        st_c.gpr[1] = 2; // wraps to 1 with CF=1
        st_c.gpr[2] = 100;
        st_c.gpr[3] = 50;
        arena.run(&b3_a, &mut st_c);
        assert_eq!(st_c.exit_rip, page_base + 0x090);
        arena.run(&b3_b, &mut st_c);
        assert_eq!((st_c.gpr[0], st_c.gpr[2]), (1, 151));

        // 4) add (sets AF=1, PF=0, CF=0, ZF=0, SF=0, OF=0 for 0x0f + 0x02 = 0x11) -> jmp -> mov rdx, [rdi]
        // Faulting memory load at target MUST keep all 6 architectural flags exact at block 1 exit!
        ram.write_u64(0x100, 0x1234_5678_9abc_def0);
        let mut st_m = init_state_with_flags(2, &mut fb);
        st_m.gpr[0] = 0x0f;
        st_m.gpr[1] = 0x02;
        st_m.gpr[7] = ram.va(0x100);
        arena.run(&b4_a, &mut st_m);
        assert_eq!(st_m.exit_rip, page_base + 0x0d0);
        // 0x0f + 0x02 = 0x11 (popcount=2 -> PF=1, low nibble 0xf+0x2=0x11 -> AF=1, CF=ZF=SF=OF=0)
        assert_eq!(guest_flags(2, st_m.nzcv, st_m.pf, st_m.af, true) & ARITHMETIC_FLAGS, PF | AF);
        arena.run(&b4_b, &mut st_m);
        assert_eq!((st_m.gpr[0], st_m.gpr[2]), (0, 0x1234_5678_9abc_def0));
    }
}

#[test]
fn rip_store_checks_follow_the_page_offset() {
    let cfg = EmitConfig::default();
    // mov [rip + 0xff1], rax. Relative to page base the effective address is 0xff8.
    let store = [0x48, 0x89, 0x05, 0xf1, 0x0f, 0, 0];
    for base in [CODE, CODE + 0x4000] {
        for (delta, sites) in [(0, 1), (1, 2), (7, 2), (8, 1), (9, 1)] {
            let e = check_emitted_invariants(base + delta, &store, &cfg);
            assert!(e.relocatable);
            assert_eq!(e.sites_len, sites);
        }
    }
    let imm = [0xc7, 0x05, 0, 0, 0, 0, 3, 0, 0, 0];
    assert_eq!(check_emitted_invariants(CODE, &imm, &cfg).sites_len, 1);
    for seg in [0x64, 0x65] {
        let seq = [&[seg][..], &imm].concat();
        assert_eq!(check_emitted_invariants(CODE, &seq, &cfg).sites_len, 2);
    }
}

#[test]
fn mov_store_run_eligibility() {
    let cfg = EmitConfig::default();
    let pair = [0x89, 0x03, 0x89, 0x4b, 4]; // [rbx] = eax, [rbx+4] = ecx
    assert_eq!(check_emitted_invariants(CODE, &pair, &cfg).sites_len, 5);
    let mut sites = [unsafe { core::mem::zeroed() }; 4];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let e = compile_block(CODE, &pair, &cfg, &mut [0; 256], &mut sites, &mut links).unwrap();
    assert_eq!(e.sites_len, 4); // tight buffer falls back to separate checks
    for second in [
        &[0x89, 0x0a][..],          // different base
        &[0x89, 0x4b, 2],           // misaligned displacement
        &[0x89, 0x0c, 0x03],        // index
        &[0x64, 0x89, 0x0b],        // FS
        &[0x65, 0x89, 0x0b],        // GS
    ] {
        let seq = [&pair[..2], second].concat();
        let e = check_emitted_invariants(CODE, &seq, &cfg);
        assert_eq!((e.guest_insns, e.sites_len), (2, 4));
    }
    // Mixed width and nonzero immediate now coalesce into one StoreRun (5 sites: 2 hot + 1 cold + 2 split).
    for second in [
        &[0x48, 0x89, 0x4b, 0x08][..], // mixed width (4B + 8B)
        &[0xc7, 0x43, 0x04, 1, 0, 0, 0], // nonzero immediate
        &[0xf3, 0x0f, 0x11, 0x43, 0x04], // unaligned SSE store (movss)
    ] {
        let seq = [&pair[..2], second].concat();
        let e = check_emitted_invariants(CODE, &seq, &cfg);
        assert_eq!((e.guest_insns, e.sites_len), (2, 5));
    }
}

#[test]
fn emit_split_store_and_push_run_site_invariants() {
    use crate::code_object::{WB_NONE, WB_POST, WB_PRE, kind};

    let cfg = EmitConfig { push_run_ok: false, ..EmitConfig::default() };
    let cfg_stack = EmitConfig::default();
    let mut code = [0u8; 8192];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];

    // 1. 7 consecutive 64-bit PUSHes:
    // - with push_run_ok = false: coalesced into run of 6 + single PUSH (6*3 + 1*2 = 20 sites).
    // - with push_run_ok = true: 1 STACK + 7 PUSH = 8 sites, 0 SPLIT!
    let seven_pushes = [0x50, 0x53, 0x51, 0x52, 0x41, 0x54, 0x41, 0x55, 0x56];
    let e7 = compile_block(CODE, &seven_pushes, &cfg, &mut code, &mut sites, &mut links).unwrap();
    let s7 = &sites[..e7.sites_len];
    assert_eq!(s7.len(), 6 * 3 + 2);
    assert_eq!(s7.iter().filter(|s| s.kind == kind::PUSH).count(), 6 + 1 + 6);
    assert_eq!(s7.iter().filter(|s| s.kind == kind::SPLIT).count(), 6 + 1);
    assert!(s7.iter().all(|s| s.writeback == WB_PRE && s.writeback_delta == -8 && s.imm == -8));
    check_emitted_invariants(CODE, &seven_pushes, &cfg);

    let e7s = compile_block(CODE, &seven_pushes, &cfg_stack, &mut code, &mut sites, &mut links).unwrap();
    let s7s = &sites[..e7s.sites_len];
    assert_eq!(s7s.len(), 8);
    assert_eq!(s7s.iter().filter(|s| s.kind == kind::PUSH).count(), 7);
    assert_eq!(s7s.iter().filter(|s| s.kind == kind::STACK).count(), 1);
    assert_eq!(s7s.iter().filter(|s| s.kind == kind::SPLIT).count(), 0);
    assert!(e7s.code_len < e7.code_len);
    check_emitted_invariants(CODE, &seven_pushes, &cfg_stack);

    // 2. PUSH RSP (`0x54`) & 16-bit PUSH (`66 50`) break a run cleanly without WB_PRE.
    let mixed_pushes = [0x53, 0x55, 0x54, 0x66, 0x50, 0x56, 0x57];
    check_emitted_invariants(CODE, &mixed_pushes, &cfg);
    let e_mix = compile_block(CODE, &mixed_pushes, &cfg, &mut code, &mut sites, &mut links).unwrap();
    let push_sites: Vec<_> = sites[..e_mix.sites_len].iter().filter(|s| s.kind == kind::PUSH).collect();
    assert_eq!(push_sites.len(), 10);
    assert_eq!(push_sites.iter().filter(|s| s.writeback == WB_NONE).count(), 2);
    assert_eq!(push_sites.iter().filter(|s| s.writeback == WB_PRE).count(), 8);

    // 3. POP r (`r != 4`) uses WB_POST; POP RSP (`0x5c`) and 16-bit POP (`66 58`) stay WB_NONE.
    let pops = [0x58, 0x5c, 0x66, 0x5b, 0x41, 0x5f];
    check_emitted_invariants(CODE, &pops, &cfg);
    let e_pops = compile_block(CODE, &pops, &cfg, &mut code, &mut sites, &mut links).unwrap();
    let pop_sites = &sites[..e_pops.sites_len];
    assert_eq!(pop_sites.len(), 4);
    assert_eq!((pop_sites[0].writeback, pop_sites[0].writeback_delta), (WB_POST, 8));
    assert_eq!((pop_sites[1].writeback, pop_sites[1].writeback_delta), (WB_NONE, 0));
    assert_eq!((pop_sites[2].writeback, pop_sites[2].writeback_delta), (WB_NONE, 0));
    assert_eq!((pop_sites[3].writeback, pop_sites[3].writeback_delta), (WB_POST, 8));

    // 4. Multi-byte stores (`size = 2, 4, 8, 16`) with Case A (`-size`), Case B (`0`, `+offset`, `-offset`).
    let stores: &[&[u8]] = &[
        &[0x66, 0x89, 0x43, 0xfe], // mov [rbx - 2], ax (Case A, size=2)
        &[0x89, 0x43, 0xfc],       // mov [rbx - 4], eax (Case A, size=4)
        &[0x48, 0x89, 0x43, 0xf8], // mov [rbx - 8], rax (Case A, size=8)
        &[0x0f, 0x11, 0x43, 0xf0], // movups [rbx - 16], xmm0 (Case A, size=16)
        &[0x48, 0x89, 0x43, 0x18], // mov [rbx + 0x18], rax (Case B, imm=24)
        &[0x48, 0x89, 0x43, 0xf0], // mov [rbx - 16], rax (Case B, imm=-16)
        &[0x0f, 0x11, 0x43, 0x20], // movups [rbx + 0x20], xmm0 (Case B, imm=32)
    ];
    for &seq in stores {
        check_emitted_invariants(CODE, seq, &cfg);
    }

    // 5. `max_insns` truncation mid-run and tight `sites` buffer fallback still emit valid ascending sites.
    let mut cfg_trunc = EmitConfig::default();
    cfg_trunc.max_insns = 3;
    check_emitted_invariants(CODE, &seven_pushes, &cfg_trunc);
    let mut small_sites = [unsafe { core::mem::zeroed() }; 12];
    let e_small = compile_block(CODE, &seven_pushes[..5], &cfg, &mut code, &mut small_sites, &mut links).unwrap();
    let mut prev = None;
    for s in &small_sites[..e_small.sites_len] {
        if let Some(p) = prev {
            assert!(s.native_offset > p);
        }
        prev = Some(s.native_offset);
    }
}

#[test]
fn deferred_flags_stay_on_the_taken_edge() {
    let words = |bytes: &[u8]| {
        let mut code = [0; 256];
        let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
        let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
        let e = compile_block(CODE, bytes, &EmitConfig::default(), &mut code, &mut sites, &mut links).unwrap();
        assert_eq!(e.guest_bytes as usize, bytes.len());
        let start = e.body_offset as usize;
        let first = u32::from_le_bytes(code[start..start + 4].try_into().unwrap());
        (first, (links[0].offset - e.body_offset) / 4)
    };
    // TEST EAX,EAX / JZ / CMP EDX,ECX. The last CMP contributes two instructions.
    let (first, n) = words(&[0x85, 0xc0, 0x74, 32, 0x39, 0xca]);
    assert_eq!((first >> 24, n), (0x34, 3)); // CBZ Wn
    let (first, n) = words(&[0x48, 0x85, 0xc0, 0x0f, 0x85, 32, 0, 0, 0, 0x39, 0xca]);
    assert_eq!((first >> 24, n), (0xb5, 3)); // CBNZ Xn
    assert_eq!(words(&[0x39, 0xc8, 0x72, 32, 0x39, 0xca]).1, 4); // SUBS, B.CC, CMP pair
    for tail in [
        &[][..], &[0x8b, 0x07], &[0x0f, 0x9a, 0xc1, 0x39, 0xca], &[0x11, 0xca],
    ] {
        // Block end, a fault site, SETP and ADC need flags on fallthrough.
        let seq = [&[0x85, 0xc0, 0x74, 32][..], tail].concat();
        assert_ne!(words(&seq).0 >> 24, 0x34);
    }
    let two = [0x85, 0xc0, 0x74, 32, 0x83, 0xf9, 16, 0x72, 32, 0x39, 0xca];
    let e = check_emitted_invariants(CODE, &two, &EmitConfig::default());
    assert_eq!(e.links_len, 3);
    let e = check_emitted_invariants(NONCANONICAL - 16, &two, &EmitConfig::default());
    assert!(!e.relocatable);
}

#[test]
fn direct_operand_and_mov_pair_footprints() {
    let mut code = [0u8; 256];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    // A trailing CMP kills the preceding flags and contributes two instructions.
    let cases: &[(&[u8], u32)] = &[
        (&[0x83, 0x38, 1], 3),                         // cmp dword [rax],1
        (&[0xf6, 0xc2, 0x10], 3),                      // test dl,16
        (&[0x48, 0x39, 0xca], 2),                      // cmp rdx,rcx
        (&[0xc1, 0xc8, 8, 0x39, 0xc8], 3),             // ror eax,8 / cmp
        (&[0x89, 0xd8, 0xc1, 0xe8, 4, 0x39, 0xc8], 3), // mov eax,ebx / shr eax,4 / cmp
        (&[0x89, 0xd8, 0x03, 0xc1, 0x39, 0xc8], 3),    // mov eax,ebx / add eax,ecx / cmp
        (&[0x89, 0xd8, 0x83, 0xe0, 7, 0x39, 0xc8], 3), // mov eax,ebx / and eax,7 / cmp
    ];
    for &(bytes, words) in cases {
        let e = compile_block(CODE, bytes, &EmitConfig::default(), &mut code, &mut sites, &mut links).unwrap();
        assert_eq!(e.guest_bytes as usize, bytes.len());
        assert!(links[0].offset - e.body_offset <= words * 4, "{bytes:x?}");
    }
    // A fault on the second instruction must observe the copied destination.
    let bytes = [0x89, 0xd8, 0x03, 0x07]; // mov eax,ebx / add eax,[rdi]
    let e = compile_block(CODE, &bytes, &EmitConfig::default(), &mut code, &mut sites, &mut links).unwrap();
    assert_eq!(e.sites_len, 1);
    assert_eq!((sites[0].guest_offset, sites[0].native_offset), (2, e.body_offset + 4));
}

#[test]
fn tier0_footprint_sample() {
    let cfg = EmitConfig::default();
    let sample: &[(&str, &[u8])] = &[
        ("prologue", &[0x55, 0x48, 0x89, 0xe5, 0x41, 0x54, 0x53, 0x48, 0x83, 0xec, 0x20]),
        ("epilogue_ret", &[0x48, 0x83, 0xc4, 0x20, 0x5b, 0x41, 0x5c, 0x5d, 0xc3]),
        ("loop_body", &[0x8b, 0x04, 0x8f, 0x48, 0x01, 0xc2, 0x48, 0xff, 0xc1, 0x48, 0x39, 0xf1, 0x75, 0xf0]),
        ("test_cmp_jcc", &[0x48, 0x85, 0xc0, 0x74, 0x18, 0x48, 0x83, 0xf9, 0xff, 0x74, 0x20]),
        ("load_movzx_test", &[0x48, 0x8b, 0x5f, 0x10, 0x0f, 0xb6, 0x43, 0x05, 0xa8, 0x10, 0x75, 0x12]),
        ("lea_sub_store", &[0x48, 0x8d, 0x4c, 0x90, 0x08, 0x4c, 0x29, 0xc1, 0x48, 0x89, 0x4e, 0x18]),
        ("arg_zero_call", &[0x48, 0x89, 0xdf, 0x31, 0xf6, 0xe8, 0x20, 0x01, 0x00, 0x00]),
        ("spill_cmov_reload", &[0x48, 0x89, 0x44, 0x24, 0x10, 0x83, 0xfa, 0x04, 0x41, 0x0f, 0x42, 0xc8, 0x4c, 0x8b, 0x4c, 0x24, 0x10]),
        ("bt_shl_neg_store", &[0x48, 0x0f, 0xba, 0xe7, 0x03, 0x72, 0x10, 0xc1, 0xe0, 0x03, 0xf7, 0xda, 0x89, 0x16]),
        ("alu_setg_ret", &[0x83, 0xc0, 0x01, 0x29, 0xd1, 0x39, 0xc8, 0x0f, 0x9f, 0xc0, 0x0f, 0xb6, 0xc0, 0xc3]),
    ];
    let mut code = [0u8; 4096];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let mut total = 0u32;
    for &(name, bytes) in sample {
        let e = compile_block(CODE, bytes, &cfg, &mut code, &mut sites, &mut links).unwrap();
        total += e.code_len;
        std::eprintln!("FOOTPRINT {name}: {} B (insns={})", e.code_len, e.guest_insns);
    }
    let avg = f64::from(total) / sample.len() as f64;
    std::eprintln!("FOOTPRINT total={total} B, avg={avg:.2} B/block");
    assert!(total <= 1288, "footprint regressed above 1288 B: {total}");
}

#[test]
fn sse_enabled_gating_and_site_metadata() {
    use crate::code_object::{CLASS_FPR, NONE32, end_reason, kind};

    let sse_seqs: &[&[u8]] = &[
        &[0x0f, 0x57, 0xc1],             // xorps xmm0, xmm1
        &[0x66, 0x0f, 0x57, 0xc1],       // xorpd xmm0, xmm1
        &[0x66, 0x0f, 0xef, 0xc1],       // pxor xmm0, xmm1
        &[0x0f, 0x10, 0x03],             // movups xmm0, [rbx]
        &[0x66, 0x0f, 0x11, 0x03],       // movupd [rbx], xmm0
        &[0xf3, 0x0f, 0x10, 0x03],       // movss xmm0, [rbx]
        &[0xf2, 0x0f, 0x11, 0x03],       // movsd [rbx], xmm0
        &[0x0f, 0x28, 0x03],             // movaps xmm0, [rbx]
        &[0x66, 0x0f, 0x29, 0x03],       // movapd [rbx], xmm0
        &[0x66, 0x0f, 0x6f, 0x03],       // movdqa xmm0, [rbx]
        &[0xf3, 0x0f, 0x6f, 0x03],       // movdqu xmm0, [rbx]
        &[0x66, 0x0f, 0x7f, 0x03],       // movdqa [rbx], xmm0
        &[0xf3, 0x0f, 0x7f, 0x03],       // movdqu [rbx], xmm0
        &[0x66, 0x0f, 0x6e, 0xc0],       // movd xmm0, eax
        &[0x66, 0x48, 0x0f, 0x7e, 0xc0], // movq rax, xmm0
        &[0xf3, 0x0f, 0x7e, 0xc1],       // movq xmm0, xmm1
        &[0x66, 0x0f, 0xd6, 0xc8],       // movq xmm0, xmm1
    ];

    let mut cfg_off = EmitConfig::default();
    cfg_off.sse_enabled = false;
    let mut cfg_on = EmitConfig::default();
    cfg_on.sse_enabled = true;

    for &seq in sse_seqs {
        let stop0 = decode_block(CODE, seq, &cfg_off).unwrap_err();
        assert_eq!(stop0.reason, StopReason::Unsupported, "{seq:02x?}");
        assert!(!stop0.is_system);

        // Preceded by NOP: cuts cleanly at SSE boundary with UNSUPPORTED_FORM.
        let mut with_nop = vec![0x90];
        with_nop.extend_from_slice(seq);
        let plan = decode_block(CODE, &with_nop, &cfg_off).unwrap();
        assert_eq!((plan.count, plan.end_reason), (1, end_reason::UNSUPPORTED_FORM), "{seq:02x?}");

        // With sse_enabled=true, compiles and satisfies all emitted invariants.
        check_emitted_invariants(CODE, seq, &cfg_on);
    }

    // Verify exact ALIGN, SPLIT, and CLASS_FPR Site metadata for aligned vs unaligned SIMD memory ops.
    let mut code = [0u8; 4096];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];

    // 1. movaps [rbx + 0x20], xmm2 -> 1 STORE(16, CLASS_FPR) + 1 ALIGN(16, CLASS_FPR, imm=0x20), NO SPLIT.
    let e_aps = compile_block(CODE, &[0x0f, 0x29, 0x53, 0x20], &cfg_on, &mut code, &mut sites, &mut links).unwrap();
    let s_aps = &sites[..e_aps.sites_len];
    assert_eq!(s_aps.len(), 2);
    assert_eq!((s_aps[0].kind, s_aps[0].width, s_aps[0].data_class, s_aps[0].data_reg[0], s_aps[0].imm), (kind::STORE, 16, CLASS_FPR, 18, 0x20));
    assert_eq!((s_aps[1].kind, s_aps[1].width, s_aps[1].data_class, s_aps[1].guest_offset2, s_aps[1].imm), (kind::ALIGN, 16, CLASS_FPR, s_aps[0].native_offset, 0x20));

    // 2. xorps xmm1, [rbx] -> LOAD(16, CLASS_FPR, reg=q0) + ALIGN(16, CLASS_FPR, reg=q0).
    let e_xor = compile_block(CODE, &[0x0f, 0x57, 0x0b], &cfg_on, &mut code, &mut sites, &mut links).unwrap();
    let s_xor = &sites[..e_xor.sites_len];
    assert_eq!(s_xor.len(), 2);
    assert_eq!((s_xor[0].kind, s_xor[0].width, s_xor[0].data_class, s_xor[0].data_reg[0]), (kind::LOAD, 16, CLASS_FPR, 0));
    assert_eq!((s_xor[1].kind, s_xor[1].guest_offset2, s_xor[1].data_reg[0]), (kind::ALIGN, s_xor[0].native_offset, 0));

    // 3. movdqu [rbx], xmm9 -> STORE(16, CLASS_FPR, reg=q25) + SPLIT(16, CLASS_FPR, reg=q25), NO ALIGN.
    let e_dqu = compile_block(CODE, &[0xf3, 0x44, 0x0f, 0x7f, 0x0b], &cfg_on, &mut code, &mut sites, &mut links).unwrap();
    let s_dqu = &sites[..e_dqu.sites_len];
    assert_eq!(s_dqu.len(), 2);
    assert_eq!((s_dqu[0].kind, s_dqu[0].width, s_dqu[0].data_class, s_dqu[0].data_reg[0]), (kind::STORE, 16, CLASS_FPR, 25));
    assert_eq!((s_dqu[1].kind, s_dqu[1].width, s_dqu[1].data_class, s_dqu[1].guest_offset2), (kind::SPLIT, 16, CLASS_FPR, s_dqu[0].native_offset));
    assert_eq!(NONE32, u32::MAX);
}

#[test]
fn aligned_mask_propagation_clearing_and_stack_fallback() {
    use crate::code_object::kind;

    let mut code = [0u8; 4096];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let cfg_on = EmitConfig::default();
    let cfg_off = EmitConfig { push_run_ok: false, ..cfg_on };

    let counts = |bytes: &[u8], cfg: &EmitConfig| -> (u32, usize, usize, usize) {
        let mut code = [0u8; 4096];
        let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
        let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
        let e = compile_block(CODE, bytes, cfg, &mut code, &mut sites, &mut links).unwrap();
        check_emitted_invariants(CODE, bytes, cfg);
        let s = &sites[..e.sites_len];
        let stacks = s.iter().filter(|x| x.kind == kind::STACK).count();
        let splits = s.iter().filter(|x| x.kind == kind::SPLIT).count();
        (e.code_len, e.sites_len, stacks, splits)
    };

    // 1. Typical prologue: push rbp; mov rbp, rsp; sub rsp, 0x30; mov [rbp-8], rdi; mov [rbp-16], rsi; call +0x20.
    let prologue = [
        0x55,                         // push rbp
        0x48, 0x89, 0xe5,             // mov rbp, rsp
        0x48, 0x83, 0xec, 0x30,       // sub rsp, 0x30
        0x48, 0x89, 0x7d, 0xf8,       // mov [rbp - 8], rdi
        0x48, 0x89, 0x75, 0xf0,       // mov [rbp - 16], rsi
        0xe8, 0x20, 0x00, 0x00, 0x00, // call +0x20
    ];
    let (len_on, sites_on, stacks_on, splits_on) = counts(&prologue, &cfg_on);
    let (len_off, sites_off, stacks_off, splits_off) = counts(&prologue, &cfg_off);
    assert_eq!((stacks_on, splits_on, sites_on), (1, 0, 5)); // 2 PUSH + 2 STORE + 1 STACK
    assert_eq!(stacks_off, 0);
    assert!(splits_off >= 3, "fallback must keep split checks when push_run_ok=false");
    assert!(len_on + 64 <= len_off, "prologue must save >=64 B ({len_on} vs {len_off})");
    assert!(sites_on < sites_off);

    // 2. Soundness: clobbering RBP clears alignment -> subsequent [rbp-8] store MUST emit SPLIT!
    // push rbp; mov rbp, rsp; mov rbp, rdi; mov [rbp-8], rax
    let rbp_clobber = [
        0x55,
        0x48, 0x89, 0xe5,
        0x48, 0x89, 0xfd,       // mov rbp, rdi (unaligned!)
        0x48, 0x89, 0x45, 0xf8, // mov [rbp-8], rax -> MUST emit SPLIT
    ];
    let (_, _, stacks, splits) = counts(&rbp_clobber, &cfg_on);
    assert_eq!((stacks, splits), (1, 1));

    // 3. Soundness: 32-bit partial write `mov ebp, esp` clears RBP alignment -> [rbp-8] MUST emit SPLIT!
    let partial32 = [
        0x55,
        0x89, 0xe5,             // mov ebp, esp (32-bit!)
        0x48, 0x89, 0x45, 0xf8, // mov [rbp-8], rax -> MUST emit SPLIT
    ];
    let (_, _, stacks, splits) = counts(&partial32, &cfg_on);
    assert_eq!((stacks, splits), (1, 1));

    // 4. Soundness: `sub rsp, 4` clears RSP alignment -> next `push rax` re-checks STACK or SPLIT (here STACK
    // since push_run_ok=true), and with push_run_ok=false emits SPLIT; `pop rbp` clears RBP alignment.
    let pop_rbp = [
        0x55,
        0x48, 0x89, 0xe5,       // mov rbp, rsp (rbp aligned)
        0x5d,                   // pop rbp (clears rbp!)
        0x48, 0x89, 0x45, 0xf8, // mov [rbp-8], rax -> MUST emit SPLIT
    ];
    let (_, _, stacks, splits) = counts(&pop_rbp, &cfg_on);
    assert_eq!((stacks, splits), (1, 1));

    // 5. Soundness: 16-bit `push ax` clears RSP alignment; unaligned disp `[rbp-4]` for 8B store keeps SPLIT;
    // unaligned index `[rbp + rcx*4]` for 8B store keeps SPLIT; FS override keeps SPLIT; 16B movups keeps SPLIT!
    let unaligned_disp = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x89, 0x45, 0xfc]; // mov [rbp-4], rax
    assert_eq!(counts(&unaligned_disp, &cfg_on).3, 1);
    let unaligned_idx = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x89, 0x44, 0x8d, 0x00]; // mov [rbp+rcx*4], rax
    assert_eq!(counts(&unaligned_idx, &cfg_on).3, 1);
    let aligned_idx = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x89, 0x44, 0xcd, 0x08]; // mov [rbp+rcx*8+8], rax
    assert_eq!(counts(&aligned_idx, &cfg_on).3, 0);
    let fs_store = [0x55, 0x48, 0x89, 0xe5, 0x64, 0x48, 0x89, 0x45, 0xf8]; // mov fs:[rbp-8], rax
    assert_eq!(counts(&fs_store, &cfg_on).3, 1);
    let vec16_store = [0x55, 0x0f, 0x11, 0x04, 0x24]; // push rbp; movups [rsp], xmm0 (16B != 8B aligned!)
    assert_eq!(counts(&vec16_store, &cfg_on).3, 1);
    let push16 = [0x55, 0x66, 0x50, 0x48, 0x89, 0x04, 0x24]; // push rbp; push ax; mov [rsp], rax
    // push rbp sets aligned(4); push ax skips split (rsp was 8B aligned) and clears aligned(4);
    // mov [rsp], rax sees aligned(4)==0 and emits a second STACK check (or with cfg_off, SPLIT).
    assert_eq!(counts(&push16, &cfg_on).2, 2);
    assert_eq!(counts(&push16, &cfg_off).2, 0);
    assert_eq!(counts(&push16, &cfg_off).3, 3);

    // 6. `try_emit_mov_pair` interaction: `mov rbp, rsp; sub rbp, 0x10` preserves alignment,
    // `mov rbp, rsp; sub rbp, 4` clears alignment, `mov ebp, esp; sub ebp, 0x10` clears alignment.
    let pair_ok = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xed, 0x10, 0x48, 0x89, 0x45, 0x00];
    assert_eq!(counts(&pair_ok, &cfg_on).3, 0);
    let pair_misaligned = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xed, 0x04, 0x48, 0x89, 0x45, 0x00];
    assert_eq!(counts(&pair_misaligned, &cfg_on).3, 1);
    let pair_32 = [0x55, 0x89, 0xe5, 0x83, 0xed, 0x10, 0x48, 0x89, 0x45, 0x00];
    assert_eq!(counts(&pair_32, &cfg_on).3, 1);

    // 7. `and rsp, -16` aligns RSP deterministically even when `push_run_ok == false` (0 STACK, 0 SPLIT!).
    let and_rsp = [0x48, 0x83, 0xe4, 0xf0, 0x48, 0x89, 0x44, 0x24, 0x08]; // and rsp, -16; mov [rsp+8], rax
    assert_eq!(counts(&and_rsp, &cfg_off).2, 0);
    assert_eq!(counts(&and_rsp, &cfg_off).3, 0);

    // 8. `lea rdi, [rbp - 0x20]` propagates alignment; `lea rdi, [rbp - 4]` does not.
    let lea_ok = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x8d, 0x7d, 0xe0, 0x48, 0x89, 0x07]; // mov [rdi], rax
    assert_eq!(counts(&lea_ok, &cfg_on).3, 0);
    let lea_bad = [0x55, 0x48, 0x89, 0xe5, 0x48, 0x8d, 0x7d, 0xfc, 0x48, 0x89, 0x07];
    assert_eq!(counts(&lea_bad, &cfg_on).3, 1);

    // 9. Verify exact `and x0, x8, #7` encoding (`0x9240_0900`) on first stack check.
    let e = compile_block(CODE, &prologue, &cfg_on, &mut code, &mut sites, &mut links).unwrap();
    assert_eq!(u32::from_le_bytes(code[4..8].try_into().unwrap()), 0x9240_0900);
    assert!(e.code_len > 8);
}

#[test]
fn hot_body_end_and_cold_return_invariants() {
    use crate::code_object::kind;
    use crate::execution::{ENTRY_OFFSET, exit_offsets, falls_through, moved_word};

    let mut code = [0u8; 4096];
    let mut sites = [unsafe { core::mem::zeroed() }; MAX_SITES];
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];

    // Shapes covering fallthrough, CALL rel, JMP rel, RET, indirect CALL, sunk-flag Jcc,
    // ColdStub::Split, ColdStub::StoreRun, and ColdStub::PushRun (push_run_ok=false).
    let cases: &[(&str, &[u8], bool)] = &[
        ("fallthrough_sunk_jcc", &[0x48, 0x85, 0xc0, 0x74, 0x10, 0x48, 0x83, 0xc0, 0x01], true),
        ("single_jmp", &[0xeb, 0x10], true),
        ("ret", &[0x48, 0x83, 0xc0, 0x01, 0xc3], true),
        ("call_rel", &[0x55, 0xe8, 0x20, 0x00, 0x00, 0x00], true),
        ("call_reg", &[0xff, 0xd0], true),
        ("split_stub", &[0x48, 0x89, 0x03, 0x48, 0x83, 0xc0, 0x01], true),
        ("store_run", &[0x48, 0x89, 0x03, 0x48, 0x89, 0x4b, 0x08, 0xc3], true),
        ("push_run_cold", &[0x53, 0x41, 0x54, 0x48, 0x83, 0xc0, 0x01], false),
        ("push_run_at_exit", &[0x53, 0x41, 0x54], false),
    ];

    for &(name, bytes, push_run_ok) in cases {
        let cfg = EmitConfig { push_run_ok, ..EmitConfig::default() };
        let e = compile_block(CODE, bytes, &cfg, &mut code, &mut sites, &mut links).unwrap();
        check_emitted_invariants(CODE, bytes, &cfg);
        let h = e.hot_body_end;
        assert!(h >= ENTRY_OFFSET && h < e.code_len, "{name}: h={h} code_len={}", e.code_len);
        let word = |o: u32| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
        let mut lp_arr = [LinkPoint::NONE; MAX_LINK_POINTS];
        lp_arr[..e.links_len].copy_from_slice(&links[..e.links_len]);
        let (exits, n) = exit_offsets(&lp_arr, e.dispatch_exit);
        let exit_at_h = exits[..n].contains(&h);
        assert!(
            exit_at_h || (h > ENTRY_OFFSET && !falls_through(word(h - 4))),
            "{name}: hot_body_end={h} must end at an exit or non-fallthrough branch"
        );
        // No cold exit or cold stub site may be swallowed into [ENTRY_OFFSET..h).
        for lp in &links[..e.links_len] {
            assert!(lp.offset >= h, "{name}: link point at {} inside hot body < {h}", lp.offset);
        }
        for s in &sites[..e.sites_len] {
            if matches!(s.kind, kind::GUARD | kind::ALIGN | kind::STACK | kind::SPLIT | kind::DIVIDE) {
                assert!(s.native_offset >= h, "{name}: cold stub site {:?} inside hot body < {h}", s.kind);
            }
        }
        // Every word in [ENTRY_OFFSET..h) must be movable by `moved_word`.
        let fake_code = 0x4000u64;
        let fake_hot = 0x0100u64;
        for o in (ENTRY_OFFSET..h).step_by(4) {
            assert!(
                moved_word(word(o), fake_code + u64::from(o), fake_hot + u64::from(o), |t| t).is_some(),
                "{name}: unmovable hot word at {o:#x}"
            );
        }
        // Every cold SPLIT site preceded by a cold-to-hot return branch (`b`, `cbz`, or `cbnz`) must target
        // an offset in [ENTRY_OFFSET..=h] (and == h only when exit_at_h), and round-trip cleanly through
        // `tier0_cold_returns` (rewrite to hot) -> `admitted_tier0_return` (restore for `cache::copy` / `share`).
        for s in &sites[..e.sites_len] {
            if s.kind == kind::SPLIT && s.native_offset >= h + 4 {
                let ret_off = s.native_offset - 4;
                let w = word(ret_off);
                let target = if w & 0xfc00_0000 == 0x1400_0000 {
                    let imm = ((w << 6) as i32 >> 6) as i64;
                    Some((i64::from(ret_off) + imm * 4) as u32)
                } else if w & 0x7e00_0000 == 0x3400_0000 {
                    let imm = (((w >> 5) & 0x7_ffff) << 13) as i32 >> 13;
                    Some((i64::from(ret_off) + i64::from(imm) * 4) as u32)
                } else {
                    None
                };
                if let Some(t) = target && t <= h {
                    assert!(t >= ENTRY_OFFSET && (t < h || exit_at_h), "{name}: bad cold return {t} (h={h})");
                    let at = fake_code + u64::from(ret_off);
                    let hot_t = fake_hot + u64::from(t - ENTRY_OFFSET);
                    let rewritten = moved_word(w, at, at, |_| hot_t).expect("cold-to-hot rewrite");
                    let restored = moved_word(rewritten, at, at, |_| fake_code + u64::from(t))
                        .expect("admitted_tier0_return restore");
                    assert_eq!(restored, w, "{name}: cold return restore mismatch at {ret_off:#x}");
                }
            }
        }
    }
}

#[test]
fn tier0_direct_pic_all_reloc_sites_and_pic_reach_fallback() {
    use crate::execution::{ENTRY_OFFSET, LinkPoint, MAX_LINK_POINTS};
    use crate::pic;

    let base_rip = 0x7f12_3456_7040u64;
    let base_page = base_rip & !0xfff;
    let cfg_pic = EmitConfig { pic: true, ..EmitConfig::default() };
    let mut code = [0u8; 4096];
    let mut sites: [Site; MAX_SITES] = unsafe { core::mem::zeroed() };
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];

    // 1. All 6 RIP-relative codegen forms within +-16 MiB:
    //    - RIP-rel load (`mov rax, [rip + 0x200]`)
    //    - LEA r64 `[rip + 0x2000]` (cross-page 3-word form)
    //    - LEA r32 `[rip + 0x10]` (same-page 2-word form)
    //    - Jcc rel32 to cross-page target (`+0x20000`, 3-word exit)
    //    - CALL rel32 to same-page target (`+0x80`, 2-word return push + 2-word exit)
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[0x48, 0x8b, 0x05, 0x00, 0x02, 0x00, 0x00]); // mov rax, [rip+0x200]
    bytes.extend_from_slice(&[0x48, 0x8d, 0x0d, 0x00, 0x20, 0x00, 0x00]); // lea rcx, [rip+0x2000]
    bytes.extend_from_slice(&[0x8d, 0x15, 0x10, 0x00, 0x00, 0x00]);       // lea edx, [rip+0x10]
    bytes.extend_from_slice(&[0x48, 0x85, 0xc0]);                         // test rax, rax
    bytes.extend_from_slice(&[0x0f, 0x84, 0x00, 0x00, 0x02, 0x00]);       // je +0x20000
    bytes.extend_from_slice(&[0xe8, 0x80, 0x00, 0x00, 0x00]);             // call +0x80

    let e = compile_block(base_rip, &bytes, &cfg_pic, &mut code, &mut sites, &mut links).unwrap();
    assert!(e.pic);
    assert!(!e.relocatable);
    assert_eq!(e.relocs_len, 0);
    let word = |o: u64| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
    assert_eq!(word(0), pic::STORE_BASE);
    assert!(e.hot_body_end >= ENTRY_OFFSET && e.hot_body_end < e.code_len);
    assert_eq!(e.links_len, 2);
    for lp in &links[..e.links_len] {
        assert_eq!(lp.word, pic::load_base(0));
        assert!(
            pic::link_point(word, e.code_len, lp, base_page, false),
            "invalid PIC link point {lp:?}"
        );
    }

    // 2. Indirect CALL r/m64 (`call rbx`: ff d3) return push + dispatch_exit.
    let e_icall = compile_block(base_rip, &[0xff, 0xd3], &cfg_pic, &mut code, &mut sites, &mut links).unwrap();
    assert!(e_icall.pic);
    assert_eq!(u32::from_le_bytes(code[0..4].try_into().unwrap()), pic::STORE_BASE);
    assert_ne!(e_icall.dispatch_exit, 0);

    // 3. Wide 4-word PIC forms (16 MiB <= |k| < 2 GiB, positive and negative) emit valid pic::form_wide
    //    sequences verified by pic::link_point and pic::svc_slot.
    //    `jmp +0x0100_0000` (+16 MiB) and `jmp -0x0640_0000` (-100 MiB) and `mov rax, [rip + 0x0c80_0000]` (+200 MiB)
    for &(name, insn) in &[
        ("wide_pos_jmp", &[0xe9, 0x00, 0x00, 0x00, 0x01][..]),
        ("wide_neg_jmp", &[0xe9, 0x00, 0x00, 0xc0, 0xf9][..]),
    ] {
        let ew = compile_block(base_rip, insn, &cfg_pic, &mut code, &mut sites, &mut links).expect(name);
        assert!(ew.pic, "{name}");
        assert_eq!(ew.links_len, 1, "{name}");
        let w = |o: u64| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
        assert!(pic::link_point(w, ew.code_len, &links[0], base_page, false), "{name}: invalid wide link point");
        assert_eq!(pic::svc_slot(w, &links[0]), u64::from(links[0].offset) + 16, "{name}: svc_slot");
    }
    let e_wide_ea = compile_block(
        base_rip,
        &[0x48, 0x8b, 0x05, 0x00, 0x00, 0x80, 0x0c, 0xc3], // mov rax, [rip+200MiB]; ret
        &cfg_pic,
        &mut code,
        &mut sites,
        &mut links,
    )
    .expect("wide_pos_ea");
    assert!(e_wide_ea.pic);

    // 3b. |k| >= 2 GiB (`pic::WIDE_REACH`) triggers StopReason::PicReach (not BufferTooSmall).
    //     At page offset 0xff0, `jmp +0x7fff_fff0` has k = 0xff0 + 5 + 0x7fff_fff0 = 0x8000_0fe5 >= 2 GiB!
    let high_off_rip = base_page + 0xff0;
    let err_reach = compile_block(high_off_rip, &[0xe9, 0xf0, 0xff, 0xff, 0x7f], &cfg_pic, &mut code, &mut sites, &mut links)
        .unwrap_err();
    assert_eq!(err_reach.reason, StopReason::PicReach);
    let err_ea = compile_block(high_off_rip, &[0x48, 0x8b, 0x05, 0xf0, 0xff, 0xff, 0x7f], &cfg_pic, &mut code, &mut sites, &mut links)
        .unwrap_err();
    assert_eq!(err_ea.reason, StopReason::PicReach);

    // 4. Non-canonical branch targets at Jcc, JMP, and CALL rel32 must abort PIC with StopReason::PicReach
    //    (never baking a ColdStub::Guard into a shared PIC block).
    let near_hole = 0x0000_7fff_ffff_f000u64;
    for &(name, insn) in &[
        ("jcc_noncanon", &[0x0f, 0x84, 0x00, 0x20, 0x00, 0x00][..]),
        ("jmp_noncanon", &[0xe9, 0x00, 0x20, 0x00, 0x00][..]),
        ("call_noncanon", &[0xe8, 0x00, 0x20, 0x00, 0x00][..]),
    ] {
        let err = compile_block(near_hole, insn, &cfg_pic, &mut code, &mut sites, &mut links)
            .expect_err(name);
        assert_eq!(err.reason, StopReason::PicReach, "{name}");
        // Retrying with pic = false succeeds cleanly.
        let abs = compile_block(near_hole, insn, &EmitConfig::default(), &mut code, &mut sites, &mut links)
            .expect(name);
        assert!(!abs.pic);
        assert!(!abs.relocatable);
    }
}

#[test]
fn compat32_decode_reloc_pic_and_segments() {
    use crate::code_object::{SEG_DS, SEG_FS, SEG_GS, kind};
    use crate::execution::{link_point, relocate_code_mode};
    use crate::pic;

    // 1. 32-bit decode specifics: 0x40..0x4f are INC/DEC, [disp32] is absolute (not RIP-rel),
    //    MOFFS is 4-byte, ARPL/PUSHA/POPA/BOUND/AAM are System, last segment prefix wins.
    let i_inc = decode::decode_in_page_mode(&[0x40], 0x1000, true).unwrap();
    assert_eq!((i_inc.op, i_inc.rex, i_inc.opreg()), (0x40, 0, 0));
    let i_dec = decode::decode_in_page_mode(&[0x4f], 0x1000, true).unwrap();
    assert_eq!((i_dec.op, i_dec.rex, i_dec.opreg()), (0x4f, 0, 7));
    let i_disp = decode::decode_in_page_mode(&[0x8b, 0x05, 0x78, 0x56, 0x34, 0x12], 0x1000, true).unwrap();
    assert_eq!((i_disp.base, i_disp.disp), (NONE, 0x1234_5678));
    let i_moffs = decode::decode_in_page_mode(&[0xa1, 0x10, 0x20, 0x30, 0x40], 0x1000, true).unwrap();
    assert_eq!((i_moffs.len, i_moffs.imm), (5, 0x4030_2010));
    let i_seg = decode::decode_in_page_mode(&[0x64, 0x3e, 0x8b, 0x03], 0x1000, true).unwrap();
    assert_eq!(i_seg.seg, Seg::Ds);
    for &sys in &[&[0x60][..], &[0x61][..], &[0x62, 0x03][..], &[0x63, 0xc0][..], &[0xd4, 0x0a][..]] {
        assert_eq!(decode::decode_in_page_mode(sys, 0x1000, true), Err(DecodeOutcome::System), "{sys:02x?}");
    }

    // 2. 32-bit block: relocation (`relocate_code_mode(..., true)`), `link_point(..., true)`, and `pic::rewrite(..., true)`.
    let cfg32 = EmitConfig { bits32: true, ..EmitConfig::default() };
    let rip32 = 0x0804_8040u64;
    let seq = [
        0x40,                         // inc eax
        0x53,                         // push ebx (4-byte stack + `and x0, x8, #3`)
        0x74, 0x20,                   // je +0x20
        0xe8, 0x10, 0x01, 0x00, 0x00, // call +0x110
    ];
    let mut code = [0u8; 4096];
    let mut sites: [Site; MAX_SITES] = unsafe { core::mem::zeroed() };
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let mut relocs = [0u32; crate::execution::cache::MAX_RELOCS as usize];
    let e = compile_block_with_relocs(rip32, &seq, &cfg32, &mut code, &mut sites, &mut links, &mut relocs).unwrap();
    assert!(e.relocatable);
    assert_eq!(e.links_len, 2);
    let word = |o: u64| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
    for lp in &links[..e.links_len] {
        assert!(link_point(word, e.code_len, lp, true), "32-bit link_point failed: {lp:?}");
    }
    // Check 4-byte push site and 4-byte stack check (`and x0, x8, #3` = `0x9240_0400 | 8 << 5`).
    assert!(sites[..e.sites_len].iter().any(|s| s.kind == kind::PUSH && s.width == 4 && s.writeback_delta == -4));
    assert!(sites[..e.sites_len].iter().any(|s| s.kind == kind::STACK && s.width == 4));
    assert!((0..e.code_len).step_by(4).any(|o| word(u64::from(o)) == (0x9240_0400 | (8 << 5))));

    // Relocate to another 32-bit page & rewrite to 32-bit PIC.
    let mut reloc_code = code[..e.code_len as usize].to_vec();
    let mut reloc_links = links;
    relocate_code_mode(&mut reloc_code, &relocs[..e.relocs_len], &mut reloc_links, rip32, 0x5655_5040, e.guest_bytes, true).unwrap();
    let mut pic_code = code[..e.code_len as usize].to_vec();
    let mut pic_links = links;
    pic::rewrite(&mut pic_code, &relocs[..e.relocs_len], &mut pic_links, rip32, true).unwrap();

    // Direct 32-bit PIC emission also passes `pic::link_point(..., true)`.
    let cfg32_pic = EmitConfig { bits32: true, pic: true, ..EmitConfig::default() };
    let ep = compile_block(rip32, &seq, &cfg32_pic, &mut code, &mut sites, &mut links).unwrap();
    assert!(ep.pic);
    let pword = |o: u64| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
    for lp in &links[..ep.links_len] {
        assert!(pic::link_point(pword, ep.code_len, lp, rip32 & !0xfff, true));
    }

    // 3. 32-bit segments: flat GS tags SEG_GS; limited FS emits kind::SEGMENT (brk #14); null FS emits kind::GUARD (brk #1).
    let fs_load = [0x64, 0xa1, 0x18, 0x00, 0x00, 0x00]; // mov eax, fs:[0x18]
    let gs_load = [0x65, 0x8b, 0x03];                   // mov eax, gs:[ebx]
    let eg = compile_block(rip32, &gs_load, &cfg32, &mut code, &mut sites, &mut links).unwrap();
    assert!(sites[..eg.sites_len].iter().any(|s| s.kind == kind::LOAD && s.segment == SEG_GS));

    let cfg32_lim = EmitConfig { bits32: true, seg_limited: SEG_LIM_FS, ..EmitConfig::default() };
    let el = compile_block(rip32, &fs_load, &cfg32_lim, &mut code, &mut sites, &mut links).unwrap();
    let seg_site = sites[..el.sites_len].iter().find(|s| s.kind == kind::SEGMENT).expect("kind::SEGMENT");
    assert_eq!((seg_site.segment, seg_site.width, seg_site.intent), (SEG_FS, 4, 0));
    assert_eq!(u32::from_le_bytes(code[seg_site.native_offset as usize..seg_site.native_offset as usize + 4].try_into().unwrap()), 0xd420_0000 | (14 << 5));
    assert!(sites[..el.sites_len].iter().any(|s| s.kind == kind::LOAD && s.segment == SEG_FS));

    let cfg32_null = EmitConfig { bits32: true, seg_null: SEG_NULL_FS, ..EmitConfig::default() };
    let en = compile_block(rip32, &fs_load, &cfg32_null, &mut code, &mut sites, &mut links).unwrap();
    let gsite = sites[..en.sites_len].iter().find(|s| s.kind == kind::GUARD).expect("null FS -> GUARD");
    assert_eq!(gsite.segment, SEG_DS);
    // LEA with null FS does NOT access memory and must NOT emit GUARD!
    let fs_lea = [0x64, 0x8d, 0x43, 0x10]; // lea eax, fs:[ebx+0x10]
    let elea = compile_block(rip32, &fs_lea, &cfg32_null, &mut code, &mut sites, &mut links).unwrap();
    assert!(sites[..elea.sites_len].iter().all(|s| s.kind != kind::GUARD));

    // 4. String / REP instructions decline to fexc (zero-trap native EL0 loops rather than EL1 traps).
    let rep_movsb = [0xf3, 0xa4];
    assert!(matches!(
        compile_block(rip32, &rep_movsb, &cfg32, &mut code, &mut sites, &mut links),
        Err(EmitStop { reason: StopReason::Unsupported, .. })
    ));
    let movsb = [0xa4];
    assert!(matches!(
        compile_block(0x401000, &[0x90, 0xa4], &EmitConfig::default(), &mut code, &mut sites, &mut links),
        Err(EmitStop { reason: StopReason::Handoff, .. })
    ));
    let rep_stosb = [0x90, 0xf3, 0xaa];
    let er = compile_block(0x401000, &rep_stosb, &EmitConfig::default(), &mut code, &mut sites, &mut links).unwrap();
    assert_eq!(er.guest_bytes, 1);
    assert!(matches!(
        compile_block(0x401000, &movsb, &EmitConfig::default(), &mut code, &mut sites, &mut links),
        Err(EmitStop { reason: StopReason::Unsupported, .. })
    ));
}

#[test]
fn same_page_flag_lookahead() {
    use liveness::{F_ALL, F_CF, F_OF, F_PF, F_SF, F_ZF, FlagInfo, analyze_decoded_into_in_page, analyze_decoded_into_with_exit, lookahead_flags};

    // 1. Direct `lookahead_flags` unit checks.
    assert_eq!(lookahead_flags(&[0x31, 0xc0], 0, false), 0); // xor eax, eax -> kills all flags
    assert_eq!(lookahead_flags(&[0x48, 0x89, 0xc2, 0x48, 0x39, 0xda], 0, false), 0); // mov rdx, rax; cmp rdx, rbx
    assert_eq!(lookahead_flags(&[0x48, 0x11, 0xda], 0, false), F_CF); // adc rdx, rbx -> reads CF, kills rest
    assert_eq!(lookahead_flags(&[0x48, 0x0f, 0x44, 0xc1, 0x31, 0xc0], 0, false), F_ZF); // cmove rax, rcx; xor eax, eax
    assert_eq!(lookahead_flags(&[0x9c, 0x31, 0xc0], 0, false), F_ALL); // pushf -> site barrier + reads all
    assert_eq!(lookahead_flags(&[0x48, 0x8b, 0x07, 0x31, 0xc0], 0, false), F_ALL); // mov rax, [rdi] -> faulting load barrier!
    assert_eq!(lookahead_flags(&[0x48, 0xff, 0xc0, 0x48, 0x8b, 0x07], 0, false), F_CF); // inc rax; mov rax, [rdi] -> CF survives to fault!
    assert_eq!(lookahead_flags(&[0x74, 0x10], 0, false), F_ALL); // jz +0x10 -> stop conservatively
    assert_eq!(lookahead_flags(&[0x48, 0xff, 0xc0, 0x74, 0x10], 0, false), F_CF); // inc rax; jz +0x10 -> only CF unwritten
    assert_eq!(lookahead_flags(&[0x66, 0x0f, 0xef, 0xc0, 0x31, 0xc0], 0, false), F_ALL); // pxor xmm0, xmm0 -> SSE barrier!
    assert_eq!(lookahead_flags(&[0xeb, 0xfe], 0, false), F_ALL); // self-JMP cycle -> bounded & conservative
    assert_eq!(lookahead_flags(&[0xeb, 0x02, 0xcc, 0xcc, 0x31, 0xc0], 0, false), 0); // JMP skips int3 to xor eax, eax
    assert_eq!(lookahead_flags(&[0x31, 0xc0], 2, false), F_ALL); // start_off >= len -> F_ALL

    // 8/16-bit rotate zero effective count leaves CF/OF unchanged; multi-bit rotates leave OF undefined (kept live).
    assert_eq!(lookahead_flags(&[0xc0, 0xc0, 0x08, 0x48, 0x8b, 0x17], 0, false), F_ALL); // rol al, 8; mov rdx, [rdi]
    assert_eq!(lookahead_flags(&[0x66, 0xc1, 0xc8, 0x10, 0x48, 0x8b, 0x17], 0, false), F_ALL); // ror ax, 16; mov rdx, [rdi]
    assert_eq!(lookahead_flags(&[0xc0, 0xd0, 0x09, 0x48, 0x8b, 0x17], 0, false), F_ALL); // rcl al, 9; mov rdx, [rdi]
    assert_eq!(lookahead_flags(&[0x66, 0xc1, 0xd8, 0x11, 0x48, 0x8b, 0x17], 0, false), F_ALL); // rcr ax, 17; mov rdx, [rdi]
    assert_eq!(lookahead_flags(&[0xc1, 0xc0, 0x02, 0x48, 0x8b, 0x17], 0, false), F_ALL & !F_CF); // rol eax, 2; mov rdx, [rdi] (OF stays live!)
    assert_eq!(lookahead_flags(&[0xd1, 0xc0, 0x48, 0x8b, 0x17], 0, false), F_ALL & !(F_CF | F_OF)); // rol eax, 1; mov rdx, [rdi]
    assert_eq!(lookahead_flags(&[0xc1, 0xd0, 0x02, 0x48, 0x8b, 0x17], 0, false), F_ALL); // rcl eax, 2 reads CF, OF stays live!

    // 16-instruction cap: 15 NOPs + xor eax, eax => 0; 16 NOPs + xor eax, eax => F_ALL.
    let mut nops15 = [0x90u8; 17];
    nops15[15..17].copy_from_slice(&[0x31, 0xc0]);
    assert_eq!(lookahead_flags(&nops15, 0, false), 0);
    let mut nops16 = [0x90u8; 18];
    nops16[16..18].copy_from_slice(&[0x31, 0xc0]);
    assert_eq!(lookahead_flags(&nops16, 0, false), F_ALL);

    // 2. `analyze_decoded_into_with_exit` on a block ending in `add; jz`:
    // before `jz`, live MUST be `exit_live | F_ZF`, NOT `F_ALL`!
    let add_jz = [0x48, 0x01, 0xc8, 0x74, 0x20];
    let plan = decode_block(CODE, &add_jz, &EmitConfig { max_insns: 2, ..EmitConfig::default() }).unwrap();
    let mut live_uninit = [const { core::mem::MaybeUninit::<FlagInfo>::uninit() }; 2];
    analyze_decoded_into_with_exit(&plan.insns[..2], 0, &mut live_uninit);
    let live_out0 = unsafe { live_uninit[0].assume_init() }.live_out;
    let live_out1 = unsafe { live_uninit[1].assume_init() }.live_out;
    assert_eq!(live_out1, 0);
    assert_eq!(live_out0, F_ZF);

    // 3. Same-page lookahead across JMP, Jcc, fallthrough, backward loop header, and conservative barriers.
    let page_base = CODE & !0xfff;
    let mut page = [0x90u8; 4096];
    // +0x000: loop header: xor eax, eax (31 c0); add rdx, rcx (48 01 ca); dec rbx (48 ff cb); jnz -7 (75 f7)
    // +0x00a: fallthrough: mov rdx, rcx (48 89 ca); cmp rdx, r8 (4c 39 c2)
    page[0x000..0x00a].copy_from_slice(&[0x31, 0xc0, 0x48, 0x01, 0xca, 0x48, 0xff, 0xcb, 0x75, 0xf6]);
    page[0x00a..0x010].copy_from_slice(&[0x48, 0x89, 0xca, 0x4c, 0x39, 0xc2]);
    let cfg4 = EmitConfig { max_insns: 4, ..EmitConfig::default() };
    let lp = decode_block(page_base, &page[0x000..0x010], &cfg4).unwrap();
    assert_eq!(lp.count, 4);
    let mut lp_live = [const { core::mem::MaybeUninit::<FlagInfo>::uninit() }; 4];
    analyze_decoded_into_in_page(page_base, lp.guest_bytes, &page, 0, false, false, &lp.insns[..4], &mut lp_live);
    let dec_live = unsafe { lp_live[2].assume_init() }.live_out;
    let jnz_live = unsafe { lp_live[3].assume_init() }.live_out;
    assert_eq!(jnz_live, 0, "fallthrough mov;cmp kills all flags");
    assert_eq!(dec_live, F_ZF, "dec before jnz to xor+fallthrough only needs ZF (no CF/PF/AF!)");

    // Step block (max_insns == 1) MUST keep F_ALL even when fallthrough is `xor eax, eax`!
    let mut step_live = [const { core::mem::MaybeUninit::<FlagInfo>::uninit() }; 1];
    let step_p = decode_block(page_base + 0x002, &page[0x002..0x010], &EmitConfig { max_insns: 1, ..EmitConfig::default() }).unwrap();
    analyze_decoded_into_in_page(page_base + 0x002, step_p.guest_bytes, &page, 0, false, true, &step_p.insns[..1], &mut step_live);
    assert_eq!(unsafe { step_live[0].assume_init() }.live_out, F_ALL);

    // Codegen size check: `add rax, rcx; jmp +0x0b` -> target `xor eax, eax` emits fewer bytes than -> target `mov rax, [rdi]`.
    let mut page_dead = [0x90u8; 4096];
    page_dead[0x000..0x005].copy_from_slice(&[0x48, 0x01, 0xc8, 0xeb, 0x0b]);
    page_dead[0x010..0x012].copy_from_slice(&[0x31, 0xc0]); // xor eax, eax

    let mut page_live = [0x90u8; 4096];
    page_live[0x000..0x005].copy_from_slice(&[0x48, 0x01, 0xc8, 0xeb, 0x0b]);
    page_live[0x010..0x013].copy_from_slice(&[0x48, 0x8b, 0x07]); // mov rax, [rdi]

    let mut code_dead = [0u8; 4096];
    let mut code_live = [0u8; 4096];
    let mut sites: [Site; MAX_SITES] = unsafe { core::mem::zeroed() };
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let e_dead = compile_block_in_page(page_base, &page_dead, &EmitConfig::default(), &mut code_dead, &mut sites, &mut links).unwrap();
    let e_live = compile_block_in_page(page_base, &page_live, &EmitConfig::default(), &mut code_live, &mut sites, &mut links).unwrap();
    assert!(
        e_dead.code_len < e_live.code_len,
        "dead flags across JMP should drop flag materialization ({} vs {})",
        e_dead.code_len,
        e_live.code_len
    );
    // Unused imports guard check for flag constants:
    assert_eq!(F_CF | F_PF | F_ZF | F_SF | F_OF | liveness::F_AF, F_ALL);
}

#[test]
fn deferred_flags_encode_decode_and_algebraic_exactness() {
    use super::flags::{AF, ARITHMETIC, DeferredFlags, PF, ZF, arithmetic, lazy, op, szp};

    // 1. Round-trip encode/decode for every variant and boundary field value.
    let samples = [
        DeferredFlags::Live,
        DeferredFlags::ConstPfAf { pf: false, af: false },
        DeferredFlags::ConstPfAf { pf: true, af: false },
        DeferredFlags::ConstPfAf { pf: false, af: true },
        DeferredFlags::ConstPfAf { pf: true, af: true },
        DeferredFlags::FullZero,
        DeferredFlags::LogicReg { reg: 0 },
        DeferredFlags::LogicReg { reg: 15 },
        DeferredFlags::LogicPfReg,
        DeferredFlags::AddReg { dst: 3, rhs: 14 },
        DeferredFlags::AddImm { dst: 7, imm8: 0xff },
        DeferredFlags::AddSelf { dst: 12 },
        DeferredFlags::SubReg { dst: 15, rhs: 0 },
        DeferredFlags::SubImm { dst: 4, imm8: 0x10 },
        DeferredFlags::NegReg { dst: 9 },
        DeferredFlags::CmpReg { lhs: 2, rhs: 11 },
        DeferredFlags::CmpImm { lhs: 6, imm8: 0x80 },
        DeferredFlags::CmpMemImm { imm8: 0xab },
        DeferredFlags::CmpMemReg { rhs: 13 },
        DeferredFlags::CmpRegMem { lhs: 5 },
        DeferredFlags::FullTest { reg: 0, wide: false },
        DeferredFlags::FullTest { reg: 15, wide: true },
    ];
    assert_eq!(DeferredFlags::Live.encode(), 0);
    for &d in &samples {
        let raw = d.encode();
        assert_eq!(DeferredFlags::decode(raw), d, "round-trip failed for {d:?} ({raw:#06x})");
    }

    // 2. Exhaustive 256 x 256 byte-pair algebraic proof for all ADD/SUB/CMP/NEG/LOGIC modes!
    let mut gpr = [0u64; 16];
    for a in 0u8..=255 {
        // AddSelf: a + a
        let res_self = a.wrapping_add(a);
        gpr[2] = u64::from(res_self) | 0xdead_beef_1234_5600;
        let want_self = arithmetic(&lazy(op::ADD, 1, u64::from(a), u64::from(a), u64::from(res_self), false)) & (PF | AF);
        assert_eq!(DeferredFlags::AddSelf { dst: 2 }.apply(0, &gpr, 0) & (PF | AF), want_self);

        // NegReg: 0 - a
        let res_neg = 0u8.wrapping_sub(a);
        gpr[3] = u64::from(res_neg) | 0xfeed_face_cafe_ba00;
        let want_neg = arithmetic(&lazy(op::SUB, 1, 0, u64::from(a), u64::from(res_neg), false)) & (PF | AF);
        assert_eq!(DeferredFlags::NegReg { dst: 3 }.apply(0, &gpr, 0) & (PF | AF), want_neg);

        // LogicReg / LogicPfReg
        gpr[4] = u64::from(a) | 0x1111_2222_3333_4400;
        let want_log = szp(u64::from(a), 1) & (PF | AF);
        assert_eq!(DeferredFlags::LogicReg { reg: 4 }.apply(PF | AF, &gpr, 0) & (PF | AF), want_log);
        assert_eq!(DeferredFlags::LogicPfReg.apply(PF | AF, &gpr, u64::from(a)) & (PF | AF), want_log);

        for b in 0u8..=255 {
            let sum = a.wrapping_add(b);
            let diff = a.wrapping_sub(b);
            let want_add = arithmetic(&lazy(op::ADD, 1, u64::from(a), u64::from(b), u64::from(sum), false)) & (PF | AF);
            let want_sub = arithmetic(&lazy(op::SUB, 1, u64::from(a), u64::from(b), u64::from(diff), false)) & (PF | AF);

            gpr[0] = u64::from(sum);
            gpr[1] = u64::from(b);
            assert_eq!(DeferredFlags::AddReg { dst: 0, rhs: 1 }.apply(0, &gpr, 0) & (PF | AF), want_add);
            assert_eq!(DeferredFlags::AddImm { dst: 0, imm8: b }.apply(0, &gpr, 0) & (PF | AF), want_add);

            gpr[0] = u64::from(diff);
            assert_eq!(DeferredFlags::SubReg { dst: 0, rhs: 1 }.apply(0, &gpr, 0) & (PF | AF), want_sub);
            assert_eq!(DeferredFlags::SubImm { dst: 0, imm8: b }.apply(0, &gpr, 0) & (PF | AF), want_sub);

            gpr[0] = u64::from(a);
            assert_eq!(DeferredFlags::CmpReg { lhs: 0, rhs: 1 }.apply(0, &gpr, 0) & (PF | AF), want_sub);
            assert_eq!(DeferredFlags::CmpImm { lhs: 0, imm8: b }.apply(0, &gpr, 0) & (PF | AF), want_sub);
            assert_eq!(DeferredFlags::CmpMemImm { imm8: b }.apply(0, &gpr, u64::from(diff)) & (PF | AF), want_sub);
            assert_eq!(DeferredFlags::CmpMemReg { rhs: 1 }.apply(0, &gpr, u64::from(diff)) & (PF | AF), want_sub);
            assert_eq!(DeferredFlags::CmpRegMem { lhs: 0 }.apply(0, &gpr, u64::from(diff)) & (PF | AF), want_sub);
        }
    }

    // 3. FullZero & FullTest
    assert_eq!(DeferredFlags::FullZero.apply(ARITHMETIC, &gpr, 0) & ARITHMETIC, ZF | PF);
    for &v in &[0u64, 1, 3, 0x8000_0000, 0x8000_0000_0000_0000, 0xffff_ffff_0000_0000, u64::MAX] {
        gpr[5] = v;
        assert_eq!(DeferredFlags::FullTest { reg: 5, wide: false }.apply(ARITHMETIC, &gpr, 0) & ARITHMETIC, szp(v, 4));
        assert_eq!(DeferredFlags::FullTest { reg: 5, wide: true }.apply(ARITHMETIC, &gpr, 0) & ARITHMETIC, szp(v, 8));
    }
}
