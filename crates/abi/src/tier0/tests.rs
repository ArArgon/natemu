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
        &[0x67, 0x8b, 0x03],       // address-size prefix
        &[0xd9, 0xc0],             // x87
        &[0x0f, 0x10, 0xc0],       // SSE
        &[0xc5, 0xf8, 0x77],       // VEX
        &[0x9d],                   // POPF
        &[0x66, 0x74, 0x02],       // 66 Jcc (near branch)
        &[0x0f, 0x38, 0x00, 0xc0], // PSHUFB
        &[0x06],                   // invalid in 64-bit mode
        &[0x8e, 0xd8],             // MOV DS
        &[0xe2, 0xfe],             // LOOP
        &[0xc8, 0, 0, 0],          // ENTER
        &[0xf7, 0xc8, 0, 0, 0, 0], // TEST r/m32, imm32 as F7 /1
        &[0xf6, 0xc8, 0],          // TEST r/m8, imm8 as F6 /1
        &[0xf3, 0xff, 0xc0],       // REP before INC
        &[0xf2, 0xa4],             // REPNE MOVSB
        &[0xf2, 0xc3],             // F2 before RET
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
