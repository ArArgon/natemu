//! Forward AArch64 template emitter for Tier-0 basic blocks (`no_std`, zero allocation).

use core::mem::MaybeUninit;

use super::a64::{AtomicOp, CodeBuf, Cond, Extend, Shift, XZR};
use super::decode::{Insn, NONE, RIP, Seg, canonical};
use super::liveness::{F_CF, F_NZCV, F_OF, F_PF, F_SF, F_ZF, FlagInfo};
use super::{
    BlockHeader, BlockPlan, DecodedInsn, EmitConfig, EmitStop, EmittedBlock, MAX_LINK_POINTS,
    SEG_LIM_FS, SEG_LIM_GS, SEG_NULL_DS, SEG_NULL_ES, SEG_NULL_FS, SEG_NULL_GS, StopReason,
};
use crate::code_object::{
    CLASS_FPR, CLASS_GPR, EFFECTS_NONE, EXT_NONE, INTENT_READ, INTENT_WRITE, NONE32, NO_REG,
    ORD_PLAIN, RMW_LOAD, RMW_NONE, RMW_STORE, SEG_DS, SEG_FS, SEG_GS, SEG_SS, STRING_REP,
    STRING_REPNE, STRING_REP_NONE, Site, StringCompletion, StringOp, WB_NONE, WB_POST, WB_PRE,
    kind,
};
use crate::execution::{
    LinkPoint, RELOC_MOVE, SRA, SREG_CS, SREG_DS, SREG_ES, SREG_FS, SREG_GS, SREG_SS, XMM_VREG,
    cache::{MAX_RELOCS, SEGMENT_SLOTS},
    frame, logical_immediate, svc,
};

const SCR_ADDR: u8 = 20;
const SCR_T1: u8 = 21;
const SCR_T2: u8 = 22;
const SCR_T3: u8 = 23;
const SCR_T4: u8 = 24;
const PF_REG: u8 = SRA[16];
const AF_REG: u8 = SRA[17];
const STATE_REG: u8 = 28;

#[inline(always)]
const fn gpr(x86: u8) -> u8 {
    SRA[(x86 & 15) as usize]
}

#[inline(always)]
const fn xmm(x86: u8) -> u8 {
    (XMM_VREG as u8) + (x86 & 15)
}

#[inline(always)]
const fn is_high8(size: u8, rex: u8, r: u8) -> bool {
    size == 1 && rex == 0 && r >= 4 && r < 8
}

#[inline(always)]
const fn wide(size: u8) -> bool {
    size == 8
}

#[inline(always)]
const fn shift_amt(size: u8) -> u8 {
    match size {
        1 => 24,
        2 => 16,
        _ => 0,
    }
}

#[inline(always)]
const fn size_mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

#[derive(Clone, Copy)]
enum AluOp {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Cmp,
}

impl AluOp {
    const fn from_bits(v: u8) -> Self {
        match v & 7 {
            0 => Self::Add,
            1 => Self::Or,
            2 => Self::Adc,
            3 => Self::Sbb,
            4 => Self::And,
            5 => Self::Sub,
            6 => Self::Xor,
            _ => Self::Cmp,
        }
    }

    const fn writes_dst(self) -> bool {
        !matches!(self, Self::Cmp)
    }
}

#[derive(Clone, Copy)]
enum ExitFlags {
    Ready,
    Test { src: u8, cmp_wide: Option<bool> },
    CmpReg { lhs: u8, rhs: u8 },
    CmpImm { lhs: u8, bit4: bool },
}

#[derive(Clone, Copy)]
struct ExitStub {
    branch_off: u32,
    target: u64,
    needs_cfinv: bool,
    flags: ExitFlags,
}

#[derive(Clone, Copy)]
enum ColdStub {
    Guard {
        branch_off: u32,
        site: Site,
    },
    Divide {
        branch_off: u32,
        branch_off2: Option<u32>,
        site: Site,
    },
    Segment {
        branch_off: u32,
        site: Site,
    },
    Align {
        branch_off: u32,
        site: Site,
    },
    Stack {
        branch_off: u32,
        site: Site,
    },
    Split {
        branch_off: u32,
        resume_off: u32,
        base_reg: u8,
        size: u8,
        imm: i32,
        site: Site,
    },
    StoreRun {
        branch_off: u32,
        first_site: usize,
        len: usize,
    },
    PushRun {
        branch_off: u32,
        after_hot_off: u32,
        len: u8,
        size: u8,
        cf_inv: u8,
        regs: [u8; 6],
        guest_offs: [u32; 6],
    },
}

#[derive(Clone, Copy)]
enum EaMode {
    /// Direct `[base, #imm]` with no index register (valid for loads, 1-byte stores, or `imm == 0` for any).
    DirectImm { base: u8, imm: i32 },
    /// Direct `[base, index, lsl #shift]` with `imm == 0`.
    DirectIndex { base: u8, index: u8, shift: u8 },
}

const MAX_COLD_STUBS: usize = 48;

pub fn emit_block(
    plan: &BlockPlan,
    live: &[FlagInfo],
    cfg: &EmitConfig,
    code_buf: &mut [u8],
    sites_buf: &mut [Site],
    links_buf: &mut [LinkPoint],
) -> Result<EmittedBlock, EmitStop> {
    let header = BlockHeader {
        rip: plan.rip,
        count: plan.count,
        guest_bytes: plan.guest_bytes,
        end_reason: plan.end_reason,
        next_stop_index: plan.next_stop_index,
    };
    let mut relocs = [0u32; MAX_RELOCS as usize];
    emit_block_parts(
        &header,
        &plan.insns[..plan.count],
        live,
        cfg,
        code_buf,
        sites_buf,
        links_buf,
        &mut relocs,
    )
}

/// Emits an AArch64 Tier-0 block directly from decoded slices, avoiding `BlockPlan` copies and
/// stack zero-initialization of internal stub tables.
#[allow(clippy::too_many_arguments)]
pub fn emit_block_parts(
    header: &BlockHeader,
    insns: &[DecodedInsn],
    live: &[FlagInfo],
    cfg: &EmitConfig,
    code_buf: &mut [u8],
    sites_buf: &mut [Site],
    links_buf: &mut [LinkPoint],
    relocs_buf: &mut [u32],
) -> Result<EmittedBlock, EmitStop> {
    let mut e = Emitter {
        rip: header.rip,
        code: CodeBuf::new(code_buf),
        sites: sites_buf,
        sites_len: 0,
        links: links_buf,
        links_len: 0,
        relocs: relocs_buf,
        relocs_len: 0,
        relocs_min_off: 0,
        relocatable: !cfg.pic,
        pic: cfg.pic,
        pic_reach: false,
        bits32: cfg.bits32,
        seg_null: if cfg.bits32 { cfg.seg_null } else { 0 },
        seg_limited: if cfg.bits32 { cfg.seg_limited } else { 0 },
        sse_enabled: cfg.sse_enabled,
        push_run_ok: cfg.push_run_ok,
        aligned_mask: 0,
        cf_inv: true,
        exits: [const { MaybeUninit::uninit() }; MAX_LINK_POINTS],
        exits_len: 0,
        cold_stubs: [const { MaybeUninit::uninit() }; MAX_COLD_STUBS],
        cold_len: 0,
        dispatch_exit: 0,
    };

    e.emit_all(header, insns, live, cfg).map_err(|_| EmitStop {
        stop_index: 0,
        is_system: false,
        reason: if e.pic_reach {
            StopReason::PicReach
        } else {
            StopReason::BufferTooSmall
        },
    })
}

struct Emitter<'a> {
    rip: u64,
    code: CodeBuf<'a>,
    sites: &'a mut [Site],
    sites_len: usize,
    links: &'a mut [LinkPoint],
    links_len: usize,
    relocs: &'a mut [u32],
    relocs_len: usize,
    relocs_min_off: u32,
    relocatable: bool,
    pic: bool,
    pic_reach: bool,
    bits32: bool,
    seg_null: u8,
    seg_limited: u8,
    sse_enabled: bool,
    push_run_ok: bool,
    /// Bitmask of x86 GPRs (`0..16`) currently proven stack-slot aligned (8-byte in 64-bit, 4-byte in 32-bit).
    aligned_mask: u16,
    cf_inv: bool,
    exits: [MaybeUninit<ExitStub>; MAX_LINK_POINTS],
    exits_len: usize,
    cold_stubs: [MaybeUninit<ColdStub>; MAX_COLD_STUBS],
    cold_len: usize,
    dispatch_exit: u32,
}

impl<'a> Emitter<'a> {
    #[inline(always)]
    const fn ptr_size(&self) -> u8 {
        if self.bits32 { 4 } else { 8 }
    }

    #[inline(always)]
    const fn ptr_wide(&self) -> bool {
        !self.bits32
    }

    #[inline(always)]
    const fn slot_mask(&self) -> u64 {
        if self.bits32 { 3 } else { 7 }
    }

    #[inline(always)]
    const fn wrap_rip(&self, addr: u64) -> u64 {
        if self.bits32 { addr & 0xffff_ffff } else { addr }
    }

    #[inline(always)]
    const fn valid_branch_target(&self, addr: u64) -> bool {
        self.bits32 || canonical(addr)
    }

    #[inline(always)]
    const fn is_null_seg_default_ds(&self, seg: Seg) -> bool {
        if !self.bits32 || self.seg_null == 0 {
            return false;
        }
        match seg {
            Seg::Fs => self.seg_null & SEG_NULL_FS != 0,
            Seg::Gs => self.seg_null & SEG_NULL_GS != 0,
            Seg::Es => self.seg_null & SEG_NULL_ES != 0,
            Seg::Ds | Seg::None => self.seg_null & SEG_NULL_DS != 0,
            Seg::Cs | Seg::Ss => false,
        }
    }

    #[inline(always)]
    const fn is_null_mem_seg(&self, i: &Insn) -> bool {
        if !self.bits32 || self.seg_null == 0 {
            return false;
        }
        match i.seg {
            Seg::Fs => self.seg_null & SEG_NULL_FS != 0,
            Seg::Gs => self.seg_null & SEG_NULL_GS != 0,
            Seg::Es => self.seg_null & SEG_NULL_ES != 0,
            Seg::Ds => self.seg_null & SEG_NULL_DS != 0,
            Seg::None => !matches!(i.base, 4 | 5) && (self.seg_null & SEG_NULL_DS != 0),
            Seg::Cs | Seg::Ss => false,
        }
    }

    #[inline(always)]
    const fn is_limited_seg(&self, seg: Seg) -> bool {
        if !self.bits32 || self.seg_limited == 0 {
            return false;
        }
        match seg {
            Seg::Fs => self.seg_limited & SEG_LIM_FS != 0,
            Seg::Gs => self.seg_limited & SEG_LIM_GS != 0,
            _ => false,
        }
    }

    fn emit_null_seg_gp(&mut self, guest_off: u32, insn_nat_off: u32, insn_cf_inv: bool) -> Result<bool, ()> {
        let br = self.code.b(0)?;
        self.push_cold(ColdStub::Guard {
            branch_off: br,
            site: self.guard_site(guest_off, insn_nat_off, insn_cf_inv, NO_REG),
        })?;
        Ok(true)
    }

    fn push_site(&mut self, site: Site) -> Result<(), ()> {
        if self.sites_len >= self.sites.len() {
            return Err(());
        }
        self.sites[self.sites_len] = site;
        self.sites_len += 1;
        Ok(())
    }

    fn push_cold(&mut self, stub: ColdStub) -> Result<(), ()> {
        if self.cold_len >= MAX_COLD_STUBS {
            return Err(());
        }
        self.cold_stubs[self.cold_len].write(stub);
        self.cold_len += 1;
        Ok(())
    }

    fn push_exit_stub(&mut self, branch_off: u32, target: u64, flags: ExitFlags) -> Result<(), ()> {
        if self.exits_len >= MAX_LINK_POINTS {
            return Err(());
        }
        self.exits[self.exits_len].write(ExitStub {
            branch_off,
            target,
            needs_cfinv: !self.cf_inv,
            flags,
        });
        self.exits_len += 1;
        Ok(())
    }

    fn mark_non_relocatable(&mut self) {
        self.relocatable = false;
        self.relocs_len = 0;
        if self.pic {
            self.pic_reach = true;
        }
    }

    fn load_rip_reloc(&mut self, rd: u8, val: u64) -> Result<u32, ()> {
        let val = self.wrap_rip(val);
        if self.pic {
            let base = self.rip & !0xfff;
            let reg = u32::from(rd & 31);
            if self.bits32 {
                let k = (val.wrapping_sub(base) as i32) as i64;
                if reg == 28 || k.unsigned_abs() >= crate::pic::REACH {
                    self.pic_reach = true;
                    return Err(());
                }
                let Some(words) = crate::pic::form(3, reg, k, true) else {
                    self.pic_reach = true;
                    return Err(());
                };
                let at_off = self.code.offset();
                for &w in &words[..3] {
                    self.code.emit(w)?;
                }
                return Ok(at_off);
            }
            let k = val.wrapping_sub(base) as i64;
            let abs = k.unsigned_abs();
            let (n, words) = if abs < crate::pic::REACH {
                if reg == 28 {
                    self.pic_reach = true;
                    return Err(());
                }
                let n = if abs < 4096 || (abs & 0xfff) == 0 { 2 } else { 3 };
                let Some(words) = crate::pic::form(n, reg, k, false) else {
                    self.pic_reach = true;
                    return Err(());
                };
                (n, words)
            } else if abs < crate::pic::WIDE_REACH {
                let Some(words) = crate::pic::form_wide(reg, k) else {
                    self.pic_reach = true;
                    return Err(());
                };
                (4, words)
            } else {
                self.pic_reach = true;
                return Err(());
            };
            let at_off = self.code.offset();
            for &w in &words[..n] {
                self.code.emit(w)?;
            }
            return Ok(at_off);
        }
        let (at_off, n_words) = if self.bits32 {
            (self.code.load_rip_u32(rd, val)?, 3u32)
        } else {
            (self.code.load_rip_u64(rd, val)?, if val >> 48 != 0 { 4 } else { 3 })
        };
        if self.relocatable {
            let cap = self.relocs.len().min(MAX_RELOCS as usize);
            if (at_off & 3) == 0
                && at_off >= self.relocs_min_off
                && (at_off >> 2) < (1u32 << 26)
                && self.relocs_len < cap
            {
                self.relocs[self.relocs_len] = ((at_off >> 2) << 6) | RELOC_MOVE | u32::from(rd & 31);
                self.relocs_len += 1;
                self.relocs_min_off = at_off + 4 * n_words;
            } else {
                self.mark_non_relocatable();
            }
        }
        Ok(at_off)
    }

    fn emit_link_point(&mut self, target: u64) -> Result<(), ()> {
        if self.links_len >= self.links.len() {
            return Err(());
        }
        let target = self.wrap_rip(target);
        let lp_off = self.load_rip_reloc(0, target)?;
        let word = self.code.word_at(lp_off)?;
        self.code.svc(svc::LINK)?;
        self.links[self.links_len] = LinkPoint {
            offset: lp_off,
            word,
            target,
        };
        self.links_len += 1;
        Ok(())
    }

    fn ensure_cf_inverted(&mut self, want: bool) -> Result<(), ()> {
        if self.cf_inv != want {
            self.code.cfinv()?;
            self.cf_inv = want;
        }
        Ok(())
    }

    fn emit_all(
        &mut self,
        header: &BlockHeader,
        insns: &[DecodedInsn],
        live: &[FlagInfo],
        cfg: &EmitConfig,
    ) -> Result<EmittedBlock, ()> {
        // 4-byte JITCodeHeader slot (0..4): `STORE_BASE` for PIC, `0` for absolute; entry body begins at `ENTRY_OFFSET` (4).
        self.code.emit(if self.pic { crate::pic::STORE_BASE } else { 0 })?;
        let body_offset = self.code.offset();

        let mut idx = 0usize;
        let insn_cap = header.count.min(cfg.max_insns);
        let mut ended_by_insn = false;
        while idx < insn_cap {
            if matches!(insns[idx].insn.op, 0x89 | 0x8b) && idx + 1 < insn_cap
                && self.try_emit_mov_pair(&insns[idx].insn, &insns[idx + 1].insn, live[idx + 1])?
            {
                self.update_aligned_after_insn(&insns[idx].insn);
                self.update_aligned_after_insn(&insns[idx + 1].insn);
                idx += 2;
                continue;
            }
            if !self.push_run_ok && !self.is_aligned(4)
                && let Some(run_len) = self.try_emit_push_run(insns, idx, insn_cap)?
            {
                idx += run_len;
                continue;
            }
            let dec = &insns[idx];
            if matches!(dec.insn.op, 0x89 | 0xc7)
                && let Some(len) = self.try_emit_store_run(&insns[idx..insn_cap])?
            {
                idx += len;
                continue;
            }
            if idx + 1 < insn_cap && matches!(insns[idx + 1].insn.op, 0x70..=0x7f | 0x180..=0x18f)
                && !live[idx + 1].need_pf_or_af()
                && !(dec.insn.mem() && self.is_null_mem_seg(&dec.insn))
                && self.try_emit_flag_exit(dec, &insns[idx + 1], live[idx + 1])?
            {
                idx += 2;
                continue;
            }
            let fl = live[idx];
            let next_rip = self.wrap_rip(
                self.rip
                    .wrapping_add(u64::from(dec.guest_offset))
                    .wrapping_add(u64::from(dec.insn.len)),
            );
            ended_by_insn = self.emit_insn(&dec.insn, u32::from(dec.guest_offset), next_rip, fl)?;
            if ended_by_insn {
                break;
            }
            self.update_aligned_after_insn(&dec.insn);
            idx += 1;
        }

        let hot_body_end = if !ended_by_insn {
            self.ensure_cf_inverted(true)?;
            let lp_off = self.code.offset();
            let raw_fall = self.rip.wrapping_add(u64::from(header.guest_bytes));
            if self.bits32 && raw_fall >= (1u64 << 32) && !self.pic {
                self.mark_non_relocatable();
            }
            let fall_target = self.wrap_rip(raw_fall);
            self.emit_link_point(fall_target)?;
            lp_off
        } else if self.dispatch_exit != 0 {
            self.dispatch_exit
        } else if self.links_len != 0 {
            self.links[self.links_len - 1].offset
        } else {
            self.code.offset()
        };

        // Cold literal exit stubs for conditional branches.
        for k in 0..self.exits_len {
            // SAFETY: `exits[..exits_len]` was initialized via `push_exit_stub`.
            let ex = unsafe { self.exits[k].assume_init_read() };
            let stub_off = self.code.offset();
            self.code.patch_branch(ex.branch_off, stub_off)?;
            // Restore the taken edge before its patchable link, including on direct links.
            match ex.flags {
                ExitFlags::Ready => {}
                ExitFlags::Test { src, cmp_wide } => {
                    if let Some(w) = cmp_wide {
                        self.code.cmp_imm(w, src, 0, false)?;
                    }
                    if src != PF_REG {
                        self.code.mov_reg(false, PF_REG, src)?;
                    }
                    self.code.mov_reg(false, AF_REG, src)?;
                }
                ExitFlags::CmpReg { lhs, rhs } => {
                    self.code.eor_shifted(false, AF_REG, lhs, rhs, Shift::Lsl, 0)?;
                }
                ExitFlags::CmpImm { lhs, bit4 } => {
                    self.emit_af_imm(lhs, bit4)?;
                }
            }
            if ex.needs_cfinv {
                self.code.cfinv()?;
            }
            self.emit_link_point(ex.target)?;
        }

        // Guard (`brk #1`), alignment (`brk #4`), cold-filtered split (`brk #2`), and cold push-run
        // stubs emitted in exact queue order -> `self.sites` stays strictly ascending.
        for k in 0..self.cold_len {
            // SAFETY: `cold_stubs[..cold_len]` was initialized via `push_cold`.
            let stub = unsafe { self.cold_stubs[k].assume_init_read() };
            match stub {
                ColdStub::Guard { branch_off, mut site } => {
                    let off = self.code.brk(1)?;
                    self.code.patch_branch(branch_off, off)?;
                    site.native_offset = off;
                    self.push_site(site)?;
                }
                ColdStub::Divide { branch_off, branch_off2, mut site } => {
                    let off = self.code.brk(3)?;
                    self.code.patch_branch(branch_off, off)?;
                    if let Some(br2) = branch_off2 {
                        self.code.patch_branch(br2, off)?;
                    }
                    site.native_offset = off;
                    self.push_site(site)?;
                }
                ColdStub::Segment { branch_off, mut site } => {
                    let off = self.code.brk(14)?;
                    self.code.patch_branch(branch_off, off)?;
                    site.native_offset = off;
                    self.push_site(site)?;
                }
                ColdStub::Align { branch_off, mut site } => {
                    let off = self.code.brk(4)?;
                    self.code.patch_branch(branch_off, off)?;
                    site.native_offset = off;
                    self.push_site(site)?;
                }
                ColdStub::Stack { branch_off, mut site } => {
                    let off = self.code.brk(10)?;
                    self.code.patch_branch(branch_off, off)?;
                    site.native_offset = off;
                    self.push_site(site)?;
                }
                ColdStub::Split {
                    branch_off,
                    resume_off,
                    base_reg,
                    size,
                    imm,
                    mut site,
                } => {
                    let cold_entry = self.code.offset();
                    self.code.patch_branch(branch_off, cold_entry)?;
                    let split_br = if imm == -i32::from(size) {
                        self.code.and_imm(false, 0, base_reg, u64::from(size) - 1)?;
                        self.code.cbnz(false, 0, 0)?
                    } else if imm == 0 {
                        self.code.add_imm(true, 0, base_reg, u16::from(size - 1), false)?;
                        self.code.eor_shifted(true, 0, 0, base_reg, Shift::Lsl, 0)?;
                        self.code.tbnz(0, 12, 0)?
                    } else {
                        if imm > 0 {
                            self.code.add_imm(true, 0, base_reg, imm as u16, false)?;
                        } else {
                            self.code.sub_imm(true, 0, base_reg, (-imm) as u16, false)?;
                        }
                        self.code.add_imm(true, 1, 0, u16::from(size - 1), false)?;
                        self.code.eor_shifted(true, 0, 0, 1, Shift::Lsl, 0)?;
                        self.code.tbnz(0, 12, 0)?
                    };
                    let b_resume = self.code.b(0)?;
                    self.code.patch_branch(b_resume, resume_off)?;
                    let split_off = self.code.brk(2)?;
                    self.code.patch_branch(split_br, split_off)?;
                    site.native_offset = split_off;
                    self.push_site(site)?;
                }
                ColdStub::StoreRun { branch_off, first_site, len } => {
                    self.code.patch_branch(branch_off, self.code.offset())?;
                    self.emit_unaligned_stores(first_site, len)?;
                }
                ColdStub::PushRun {
                    branch_off,
                    after_hot_off,
                    len,
                    size,
                    cf_inv,
                    regs,
                    guest_offs,
                } => {
                    let cold_entry = self.code.offset();
                    self.code.patch_branch(branch_off, cold_entry)?;
                    let mut split_info = [(0u32, 0u32); 6];
                    let rsp = gpr(4);
                    let delta = -i16::from(size);
                    let mask = 0x1000u64 - u64::from(size);
                    for j in 0..usize::from(len) {
                        self.code.and_imm(false, 0, rsp, mask)?;
                        let split_br = self.code.cbz(false, 0, 0)?;
                        let rt = gpr(regs[j]);
                        let str_off = self.code.str_pre(size, rt, rsp, delta)?;
                        self.push_site(Site {
                            native_offset: str_off,
                            guest_offset: guest_offs[j],
                            guest_offset2: NONE32,
                            insn_native_offset: str_off,
                            imm: i32::from(delta),
                            kind: kind::PUSH,
                            width: size,
                            intent: INTENT_WRITE,
                            rmw: RMW_NONE,
                            segment: SEG_SS,
                            base_reg: rsp,
                            index_reg: NO_REG,
                            extend: EXT_NONE,
                            shift: 0,
                            writeback: WB_PRE,
                            writeback_delta: delta as i8,
                            data_reg: [rt, 0],
                            data_class: CLASS_GPR,
                            nzcv: 0,
                            cf_inverted: cf_inv,
                            flags_written_before: 0,
                            ordering: ORD_PLAIN,
                            completed_effects: EFFECTS_NONE,
                            located: 1,
                        })?;
                        split_info[j] = (split_br, str_off);
                    }
                    let b_ret = self.code.b(0)?;
                    self.code.patch_branch(b_ret, after_hot_off)?;
                    for j in 0..usize::from(len) {
                        let (split_br, str_off) = split_info[j];
                        let split_off = self.code.brk(2)?;
                        self.code.patch_branch(split_br, split_off)?;
                        self.push_site(Site {
                            native_offset: split_off,
                            guest_offset: guest_offs[j],
                            guest_offset2: str_off,
                            insn_native_offset: str_off,
                            imm: i32::from(delta),
                            kind: kind::SPLIT,
                            width: size,
                            intent: INTENT_WRITE,
                            rmw: RMW_NONE,
                            segment: SEG_SS,
                            base_reg: rsp,
                            index_reg: NO_REG,
                            extend: EXT_NONE,
                            shift: 0,
                            writeback: WB_PRE,
                            writeback_delta: delta as i8,
                            data_reg: [gpr(regs[j]), 0],
                            data_class: CLASS_GPR,
                            nzcv: 0,
                            cf_inverted: cf_inv,
                            flags_written_before: 0,
                            ordering: ORD_PLAIN,
                            completed_effects: EFFECTS_NONE,
                            located: 1,
                        })?;
                    }
                }
            }
        }

        if self.pic_reach {
            return Err(());
        }
        Ok(EmittedBlock {
            code_len: self.code.offset(),
            body_offset,
            hot_body_end,
            sites_len: self.sites_len,
            links_len: self.links_len,
            relocs_len: if self.relocatable { self.relocs_len } else { 0 },
            relocatable: self.relocatable,
            dispatch_exit: self.dispatch_exit,
            guest_bytes: header.guest_bytes,
            guest_insns: header.count as u32,
            end_reason: header.end_reason,
            next_stop_index: header.next_stop_index,
            pic: self.pic,
        })
    }

    // ---- 8-Byte Alignment Tracking & Stack Check Helpers ----

    #[inline(always)]
    fn is_aligned(&self, x86_reg: u8) -> bool {
        x86_reg < 16 && (self.aligned_mask & (1u16 << x86_reg)) != 0
    }

    #[inline(always)]
    fn set_aligned(&mut self, x86_reg: u8) {
        if x86_reg < 16 {
            self.aligned_mask |= 1u16 << x86_reg;
        }
    }

    #[inline(always)]
    fn clear_aligned(&mut self, x86_reg: u8) {
        if x86_reg < 16 {
            self.aligned_mask &= !(1u16 << x86_reg);
        }
    }

    #[inline(always)]
    fn copy_aligned(&mut self, dst: u8, src: u8) {
        if self.is_aligned(src) {
            self.set_aligned(dst);
        } else {
            self.clear_aligned(dst);
        }
    }

    #[inline(always)]
    fn clear_x86_reg(&mut self, r: u8, size: u8, rex: u8) {
        let real = if is_high8(size, rex, r) { r - 4 } else { r };
        self.clear_aligned(real);
    }

    fn store_has_aligned_offset(&self, i: &Insn, size: u8) -> bool {
        matches!(size, 2 | 4 | 8)
            && size <= self.ptr_size()
            && !matches!(i.seg, Seg::Fs | Seg::Gs)
            && (i.disp & u64::from(size - 1)) == 0
            && (i.index == NONE
                || (i.index < 16
                    && (((1u8 << i.scale) & (size - 1)) == 0 || self.is_aligned(i.index))))
    }

    fn store_known_aligned(&self, i: &Insn, size: u8) -> bool {
        self.store_has_aligned_offset(i, size) && i.base < 16 && self.is_aligned(i.base)
    }

    fn store_can_stack_check(&self, i: &Insn, size: u8) -> bool {
        self.push_run_ok && i.base == 4 && !self.is_aligned(4) && self.store_has_aligned_offset(i, size)
    }

    fn push_need_split(
        &mut self,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<bool, ()> {
        if self.is_aligned(4) {
            return Ok(false);
        }
        if size == self.ptr_size() && self.push_run_ok {
            self.emit_stack_check(guest_off, insn_nat_off, insn_cf_inv, size)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Emits `and x0, xRSP, #7|#3; cbnz x0, cold_stack` (`kind::STACK`, `brk #10`) and marks `RSP`/`ESP`
    /// slot-aligned on the fall-through path.
    fn emit_stack_check(
        &mut self,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        size: u8,
    ) -> Result<(), ()> {
        let rsp = gpr(4);
        self.code.and_imm(true, 0, rsp, self.slot_mask())?;
        let branch_off = self.code.cbnz(true, 0, 0)?;
        self.push_cold(ColdStub::Stack {
            branch_off,
            site: Site {
                native_offset: 0,
                guest_offset: guest_off,
                guest_offset2: NONE32,
                insn_native_offset: insn_nat_off,
                imm: 0,
                kind: kind::STACK,
                width: size,
                intent: INTENT_WRITE,
                rmw: RMW_NONE,
                segment: SEG_SS,
                base_reg: rsp,
                index_reg: NO_REG,
                extend: EXT_NONE,
                shift: 0,
                writeback: WB_NONE,
                writeback_delta: 0,
                data_reg: [0, 0],
                data_class: CLASS_GPR,
                nzcv: 0,
                cf_inverted: insn_cf_inv as u8,
                flags_written_before: 0,
                ordering: ORD_PLAIN,
                completed_effects: EFFECTS_NONE,
                located: 1,
            },
        })?;
        self.set_aligned(4);
        Ok(())
    }

    fn resolve_store_split_check(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<bool, ()> {
        if size <= 1 || self.store_known_aligned(i, size) {
            return Ok(false);
        }
        if self.store_can_stack_check(i, size) {
            self.emit_stack_check(guest_off, insn_nat_off, insn_cf_inv, size)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn update_alu_reg(
        &mut self,
        alu: AluOp,
        size: u8,
        dst: u8,
        rex: u8,
        rhs_reg: Option<u8>,
        rhs_imm: Option<u64>,
    ) {
        if size != self.ptr_size() {
            self.clear_x86_reg(dst, size, rex);
            return;
        }
        let mask = self.slot_mask();
        let aligned = match (alu, rhs_reg, rhs_imm) {
            (AluOp::Add | AluOp::Sub, _, Some(imm)) => self.is_aligned(dst) && (imm & mask) == 0,
            (AluOp::Add | AluOp::Sub, Some(r), _) => self.is_aligned(dst) && self.is_aligned(r),
            (AluOp::And, _, Some(imm)) => (imm & mask) == 0 || self.is_aligned(dst),
            (AluOp::And, Some(r), _) => self.is_aligned(dst) || self.is_aligned(r),
            (AluOp::Or | AluOp::Xor, _, Some(imm)) => self.is_aligned(dst) && (imm & mask) == 0,
            (AluOp::Or | AluOp::Xor, Some(r), _) => self.is_aligned(dst) && self.is_aligned(r),
            _ => false,
        };
        if aligned {
            self.set_aligned(dst);
        } else {
            self.clear_aligned(dst);
        }
    }

    /// Updates `aligned_mask` after executing non-terminating instruction `i`.
    /// Any write not guaranteed to preserve slot alignment clears the destination bit;
    /// any unrecognized opcode conservatively clears the entire mask.
    fn update_aligned_after_insn(&mut self, i: &Insn) {
        let osz = i.osz();
        let bsize = if i.op & 1 == 0 { 1 } else { osz };
        let psize = self.ptr_size();
        let smask = self.slot_mask();
        match i.op {
            0x00..=0x3f => {
                let alu = AluOp::from_bits(i.op as u8 >> 3);
                if !alu.writes_dst() {
                    return;
                }
                match i.op & 7 {
                    0 | 1 => {
                        if !i.mem() {
                            self.update_alu_reg(alu, bsize, i.rm, i.rex, Some(i.reg), None);
                        }
                    }
                    2 | 3 => {
                        if i.mem() {
                            self.clear_x86_reg(i.reg, bsize, i.rex);
                        } else {
                            self.update_alu_reg(alu, bsize, i.reg, i.rex, Some(i.rm), None);
                        }
                    }
                    _ => {
                        self.update_alu_reg(alu, bsize, 0, 1, None, Some(i.imm & size_mask(bsize)));
                    }
                }
            }
            0x40..=0x4f => self.clear_aligned(i.opreg()),
            0x80 | 0x81 | 0x83 => {
                let alu = AluOp::from_bits(i.group());
                if !i.mem() && alu.writes_dst() {
                    let size = if i.op == 0x80 { 1 } else { osz };
                    self.update_alu_reg(alu, size, i.rm, i.rex, None, Some(i.imm & size_mask(size)));
                }
            }
            0x84 | 0x85 | 0xa8 | 0xa9 => {}
            0x50..=0x57 | 0x68 | 0x6a | 0x9c => {
                if i.opsize && !i.w() {
                    self.clear_aligned(4);
                }
            }
            0x58..=0x5f => {
                self.clear_aligned(i.opreg());
                if i.opsize && !i.w() {
                    self.clear_aligned(4);
                }
            }
            0x8f => {
                if !i.mem() {
                    self.clear_aligned(i.rm);
                }
                if i.opsize && !i.w() {
                    self.clear_aligned(4);
                }
            }
            0x63 | 0x69 | 0x6b | 0x1af | 0x140..=0x14f | 0x1b6 | 0x1b7 | 0x1b8 | 0x1be | 0x1bf | 0x1bc | 0x1bd => {
                self.clear_aligned(i.reg);
            }
            0x70..=0x7f | 0x180..=0x18f | 0x9e | 0xe3 | 0x1ae | 0x1c3 => {}
            0x9f | 0xd7 => self.clear_aligned(0),
            0xe0..=0xe2 => self.clear_aligned(1),
            0x86 | 0x87 => {
                self.clear_x86_reg(i.reg, bsize, i.rex);
                if !i.mem() {
                    self.clear_x86_reg(i.rm, bsize, i.rex);
                }
            }
            0x88 | 0x89 => {
                if !i.mem() {
                    if bsize == psize {
                        self.copy_aligned(i.rm, i.reg);
                    } else {
                        self.clear_x86_reg(i.rm, bsize, i.rex);
                    }
                }
            }
            0x8a | 0x8b => {
                if !i.mem() && bsize == psize {
                    self.copy_aligned(i.reg, i.rm);
                } else {
                    self.clear_x86_reg(i.reg, bsize, i.rex);
                }
            }
            0x8d => {
                let min_scale = if self.bits32 { 2 } else { 3 };
                let aligned = osz == psize
                    && !matches!(i.seg, Seg::Fs | Seg::Gs)
                    && i.base < 16
                    && self.is_aligned(i.base)
                    && (i.disp & smask) == 0
                    && (i.index == NONE || i.scale >= min_scale || (i.index < 16 && self.is_aligned(i.index)));
                if aligned {
                    self.set_aligned(i.reg);
                } else {
                    self.clear_aligned(i.reg);
                }
            }
            0x90..=0x97 => {
                let r = i.opreg();
                if r != 0 {
                    self.clear_aligned(0);
                    self.clear_aligned(r);
                }
            }
            0x98 => self.clear_aligned(0),
            0x99 => self.clear_aligned(2),
            0xa0..=0xa3 => {
                if i.op < 0xa2 {
                    self.clear_aligned(0);
                }
            }
            0xa4..=0xa7 | 0xaa..=0xaf => {
                self.clear_aligned(0);
                self.clear_aligned(1);
                self.clear_aligned(6);
                self.clear_aligned(7);
            }
            0xb0..=0xb7 => self.clear_x86_reg(i.opreg(), 1, i.rex),
            0xb8..=0xbf => self.clear_aligned(i.opreg()),
            0xc6 | 0xc7 | 0xc0 | 0xc1 | 0xd0..=0xd3 => {
                if !i.mem() {
                    self.clear_x86_reg(i.rm, bsize, i.rex);
                }
            }
            0xc9 => {
                // LEAVE: RSP = RBP + ptr_size; RBP = [RBP].
                self.copy_aligned(4, 5);
                self.clear_aligned(5);
            }
            0xf5 | 0xf8 | 0xf9 | 0xfc | 0xfd | 0x10d | 0x118..=0x11f => {}
            0xf6 | 0xf7 => match i.group() {
                0 | 1 => {}
                2 | 3 => {
                    if !i.mem() {
                        self.clear_x86_reg(i.rm, bsize, i.rex);
                    }
                }
                4 | 5 | 6 | 7 => {
                    self.clear_aligned(0);
                    self.clear_aligned(2);
                }
                _ => self.aligned_mask = 0,
            },
            0xfe | 0xff => match i.group() {
                0 | 1 => {
                    if !i.mem() {
                        self.clear_x86_reg(i.rm, bsize, i.rex);
                    }
                }
                6 => {
                    if i.opsize && !i.w() {
                        self.clear_aligned(4);
                    }
                }
                _ => self.aligned_mask = 0,
            },
            0x110 | 0x111 | 0x128 | 0x129 | 0x157 | 0x16e | 0x16f | 0x17f | 0x1d6 | 0x1ef => {}
            0x17e => {
                if i.rep != 0xf3 && !i.mem() {
                    self.clear_aligned(i.rm);
                }
            }
            0x190..=0x19f => {
                if !i.mem() {
                    self.clear_x86_reg(i.rm, 1, i.rex);
                }
            }
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => {
                let writes = i.op != 0x1a3 && !(i.op == 0x1ba && i.group() == 4);
                if writes && !i.mem() {
                    self.clear_aligned(i.rm);
                }
            }
            0x1a4 | 0x1a5 | 0x1ac | 0x1ad => {
                if !i.mem() {
                    self.clear_aligned(i.rm);
                }
            }
            0x1b0 | 0x1b1 => {
                self.clear_aligned(0);
                if !i.mem() {
                    self.clear_x86_reg(i.rm, bsize, i.rex);
                }
            }
            0x1c0 | 0x1c1 => {
                self.clear_x86_reg(i.reg, bsize, i.rex);
                if !i.mem() {
                    self.clear_x86_reg(i.rm, bsize, i.rex);
                }
            }
            0x1c7 => {
                self.clear_aligned(0);
                self.clear_aligned(2);
            }
            0x1c8..=0x1cf => self.clear_aligned(i.opreg()),
            _ => self.aligned_mask = 0,
        }
    }

    // ---- Register Read / Write ----

    fn read_reg(&mut self, dst: u8, r: u8, size: u8, rex: u8, mask_narrow: bool) -> Result<(), ()> {
        if is_high8(size, rex, r) {
            self.code.ubfx(false, dst, gpr(r - 4), 8, 8)?;
            return Ok(());
        }
        let s = gpr(r);
        match size {
            1 if mask_narrow => {
                self.code.uxtb(false, dst, s)?;
            }
            2 if mask_narrow => {
                self.code.uxth(false, dst, s)?;
            }
            8 => {
                if dst != s {
                    self.code.mov_reg(true, dst, s)?;
                }
            }
            _ => {
                if dst != s {
                    self.code.mov_reg(false, dst, s)?;
                }
            }
        }
        Ok(())
    }

    /// Returns a register holding the operand (preferring `SRA` directly when unmasked/compatible,
    /// otherwise copying into `scratch`).
    fn reg_or_tmp(&mut self, scratch: u8, r: u8, size: u8, rex: u8, mask_narrow: bool) -> Result<u8, ()> {
        if is_high8(size, rex, r) || (mask_narrow && size < 4) {
            self.read_reg(scratch, r, size, rex, mask_narrow)?;
            Ok(scratch)
        } else {
            Ok(gpr(r))
        }
    }

    fn write_reg(&mut self, r: u8, size: u8, rex: u8, src: u8) -> Result<(), ()> {
        if is_high8(size, rex, r) {
            self.code.bfi(true, gpr(r - 4), src, 8, 8)?;
            return Ok(());
        }
        let d = gpr(r);
        match size {
            1 => {
                self.code.bfi(true, d, src, 0, 8)?;
            }
            2 => {
                self.code.bfi(true, d, src, 0, 16)?;
            }
            4 => {
                self.code.mov_reg(false, d, src)?;
            }
            _ => {
                if d != src {
                    self.code.mov_reg(true, d, src)?;
                }
            }
        }
        Ok(())
    }

    // ---- Effective Address & Site Helpers ----

    /// Segment tag for an explicit memory operand (`SEG_FS`/`SEG_GS` in 32-bit mode, else `SEG_SS` for SS/RSP/RBP or `SEG_DS`).
    const fn mem_segment(&self, i: &Insn) -> u8 {
        if self.bits32 {
            match i.seg {
                Seg::Fs => SEG_FS,
                Seg::Gs => SEG_GS,
                Seg::Ss => SEG_SS,
                Seg::Cs | Seg::Ds | Seg::Es => SEG_DS,
                Seg::None => if matches!(i.base, 4 | 5) { SEG_SS } else { SEG_DS },
            }
        } else if matches!(i.seg, Seg::Fs | Seg::Gs) {
            SEG_DS
        } else if matches!(i.base, 4 | 5) {
            SEG_SS
        } else {
            SEG_DS
        }
    }

    /// Applies FS/GS base (and 32-bit limited-segment `kind::SEGMENT` check when `self.is_limited_seg(seg)`)
    /// to an offset register, returning the final address register (`SCR_ADDR` when FS/GS is active).
    /// Never touches `NZCV`, `PF_REG`, `AF_REG`, `SCR_T1`, or `SCR_T2`.
    #[allow(clippy::too_many_arguments)]
    fn apply_seg_base(
        &mut self,
        offset_reg: Option<u8>,
        seg: Seg,
        width: u8,
        write: bool,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<u8, ()> {
        if !matches!(seg, Seg::Fs | Seg::Gs) {
            return Ok(offset_reg.unwrap_or(SCR_ADDR));
        }
        if self.is_limited_seg(seg) {
            // Ensure 32-bit offset lives in `SCR_ADDR` (`x20`, valid `3..31 && != 28` for `kind::SEGMENT`).
            match offset_reg {
                Some(r) if r == SCR_ADDR => {}
                Some(r) => {
                    self.code.mov_reg(false, SCR_ADDR, r)?;
                }
                None => {
                    self.code.movz(false, SCR_ADDR, 0, 0)?;
                }
            }
            let seg_code = if seg == Seg::Fs { SEG_FS } else { SEG_GS };
            let slot = SEGMENT_SLOTS[usize::from(seg_code - SEG_FS)] as u32 * 16;
            let start = self.code.offset();
            let head = [
                0x926b_ab81,
                0xd355_7782,
                0x9100_0442,
                0xd349_fc42,
                0x9148_0021,
                0xcb02_5821,
                0xf940_0021 | (slot / 8) << 10,
                0xd360_fc22,
                0xd100_0042 | u32::from(width) << 10,
                0xcb20_4042 | u32::from(SCR_ADDR) << 16,
            ];
            for w in head {
                self.code.emit(w)?;
            }
            let sub_off = start + 32;
            let br = self.code.tbnz(2, 63, 0)?;
            let back = self.code.mov_reg(false, SCR_T3, 1)?;
            self.push_cold(ColdStub::Segment {
                branch_off: br,
                site: Site {
                    native_offset: 0,
                    guest_offset: guest_off,
                    guest_offset2: sub_off,
                    insn_native_offset: insn_nat_off,
                    imm: back as i32,
                    kind: kind::SEGMENT,
                    width,
                    intent: u8::from(write),
                    rmw: RMW_NONE,
                    segment: seg_code,
                    base_reg: SCR_ADDR,
                    index_reg: NO_REG,
                    extend: EXT_NONE,
                    shift: 0,
                    writeback: WB_NONE,
                    writeback_delta: 0,
                    data_reg: [0, 0],
                    data_class: CLASS_GPR,
                    nzcv: 0,
                    cf_inverted: insn_cf_inv as u8,
                    flags_written_before: 0,
                    ordering: ORD_PLAIN,
                    completed_effects: EFFECTS_NONE,
                    located: 1,
                },
            })?;
            self.code.add_shifted(false, SCR_ADDR, SCR_ADDR, SCR_T3, Shift::Lsl, 0)?;
            return Ok(SCR_ADDR);
        }

        let off = if seg == Seg::Fs {
            frame::FS_BASE
        } else {
            frame::GS_BASE
        };
        let pw = self.ptr_wide();
        self.code.ldr_uimm(self.ptr_size(), SCR_T3, STATE_REG, off)?;
        if let Some(base) = offset_reg {
            self.code.add_shifted(pw, SCR_ADDR, base, SCR_T3, Shift::Lsl, 0)?;
        } else {
            self.code.mov_reg(pw, SCR_ADDR, SCR_T3)?;
        }
        Ok(SCR_ADDR)
    }

    /// Computes EA (`offset` alone when `seg_ctx.is_none()`, or `offset + seg_base` with optional
    /// 32-bit limited-segment check when `seg_ctx = Some((width, write, guest_off, insn_nat_off, insn_cf_inv))`)
    /// into `SCR_ADDR` (`x20`), adding `extra_disp` (used by `POP [RSP+disp]`).
    /// Never touches `NZCV`, `PF_REG`, `AF_REG`, `SCR_T1`, or `SCR_T2`.
    fn compute_ea_raw(
        &mut self,
        i: &Insn,
        next_rip: u64,
        extra_disp: u64,
        seg_ctx: Option<(u8, bool, u32, u32, bool)>,
    ) -> Result<u8, ()> {
        let pw = self.ptr_wide();
        let mut cur: Option<u8> = match i.base {
            NONE => None,
            RIP => {
                let target = next_rip.wrapping_add(i.disp).wrapping_add(extra_disp);
                self.load_rip_reloc(SCR_ADDR, target)?;
                Some(SCR_ADDR)
            }
            b => Some(gpr(b)),
        };

        if i.index != NONE {
            let idx = gpr(i.index);
            if let Some(base) = cur {
                self.code
                    .add_shifted(pw, SCR_ADDR, base, idx, Shift::Lsl, i.scale)?;
            } else if i.scale == 0 {
                self.code.mov_reg(pw, SCR_ADDR, idx)?;
            } else {
                self.code.lsl_imm(pw, SCR_ADDR, idx, i.scale)?;
            }
            cur = Some(SCR_ADDR);
        }

        if i.base != RIP {
            let disp = i.disp.wrapping_add(extra_disp);
            let disp_eff = if self.bits32 { disp & 0xffff_ffff } else { disp };
            if let Some(base) = cur {
                if disp_eff != 0 {
                    let sdisp = if self.bits32 {
                        (disp_eff as u32 as i32) as i64
                    } else {
                        disp_eff as i64
                    };
                    if (1..=4095).contains(&sdisp) {
                        self.code.add_imm(pw, SCR_ADDR, base, sdisp as u16, false)?;
                    } else if (-4095..=-1).contains(&sdisp) {
                        self.code.sub_imm(pw, SCR_ADDR, base, (-sdisp) as u16, false)?;
                    } else if sdisp > 0 && (sdisp & 0xfff) == 0 && (sdisp >> 12) <= 4095 {
                        self.code
                            .add_imm(pw, SCR_ADDR, base, (sdisp >> 12) as u16, true)?;
                    } else if sdisp < 0 && ((-sdisp) & 0xfff) == 0 && ((-sdisp) >> 12) <= 4095 {
                        self.code
                            .sub_imm(pw, SCR_ADDR, base, ((-sdisp) >> 12) as u16, true)?;
                    } else {
                        if self.bits32 {
                            self.code.load_u32(SCR_T3, disp_eff as u32)?;
                        } else {
                            self.code.load_u64(SCR_T3, disp_eff)?;
                        }
                        self.code
                            .add_shifted(pw, SCR_ADDR, base, SCR_T3, Shift::Lsl, 0)?;
                    }
                    cur = Some(SCR_ADDR);
                }
            } else {
                if self.bits32 {
                    self.code.load_u32(SCR_ADDR, disp_eff as u32)?;
                } else {
                    self.code.load_u64(SCR_ADDR, disp_eff)?;
                }
                cur = Some(SCR_ADDR);
            }
        }

        let reg = if let Some((width, write, guest_off, insn_nat_off, insn_cf_inv)) = seg_ctx {
            self.apply_seg_base(cur, i.seg, width, write, guest_off, insn_nat_off, insn_cf_inv)?
        } else {
            cur.unwrap_or(SCR_ADDR)
        };
        if reg != SCR_ADDR && i.base == NONE {
            self.code.mov_reg(pw, SCR_ADDR, reg)?;
        }
        Ok(reg)
    }

    /// Chooses direct `[base, #imm]` / `[base, index, lsl #s]` when legal, else computes EA into `SCR_ADDR`.
    #[allow(clippy::too_many_arguments)]
    fn prepare_ea(
        &mut self,
        i: &Insn,
        size: u8,
        next_rip: u64,
        allow_offset: bool,
        allow_index: bool,
        write: bool,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<EaMode, ()> {
        if !matches!(i.seg, Seg::Fs | Seg::Gs) && i.base < 16 {
            let base = gpr(i.base);
            if i.index == NONE {
                if i.disp == 0 {
                    return Ok(EaMode::DirectImm { base, imm: 0 });
                }
                if allow_offset {
                    let sd = if self.bits32 {
                        (i.disp as u32 as i32) as i64
                    } else {
                        i.disp as i64
                    };
                    let sz = i64::from(size);
                    if sd >= 0 && sd % sz == 0 && (sd / sz) < 4096 {
                        return Ok(EaMode::DirectImm {
                            base,
                            imm: sd as i32,
                        });
                    }
                    if (-256..=255).contains(&sd) {
                        return Ok(EaMode::DirectImm {
                            base,
                            imm: sd as i32,
                        });
                    }
                }
            } else if allow_index
                && i.disp == 0
                && !(self.bits32 && i.base == i.index)
                && (i.scale == 0 || i.scale == size.trailing_zeros() as u8)
            {
                return Ok(EaMode::DirectIndex {
                    base,
                    index: gpr(i.index),
                    shift: i.scale,
                });
            }
        }
        let reg = self.compute_ea_raw(i, next_rip, 0, Some((size, write, guest_off, insn_nat_off, insn_cf_inv)))?;
        Ok(EaMode::DirectImm { base: reg, imm: 0 })
    }

    /// Chooses direct `[base, #imm]` when legal for stores (allowing `imm == -size` or
    /// `imm % size == 0` with `imm in -256..4096` when `base` is a guest GPR), else computes EA into `SCR_ADDR`.
    #[allow(clippy::too_many_arguments)]
    fn prepare_ea_store(
        &mut self,
        i: &Insn,
        size: u8,
        next_rip: u64,
        allow_offset: bool,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<EaMode, ()> {
        if size == 1 {
            return self.prepare_ea(i, 1, next_rip, allow_offset, allow_offset, true, guest_off, insn_nat_off, insn_cf_inv);
        }
        if !matches!(i.seg, Seg::Fs | Seg::Gs) && i.base < 16 && i.index == NONE {
            let base = gpr(i.base);
            let sd = if self.bits32 {
                (i.disp as u32 as i32) as i64
            } else {
                i.disp as i64
            };
            let sz = i64::from(size);
            if sd == 0 || (allow_offset && sd % sz == 0 && (-256..4096).contains(&sd)) {
                return Ok(EaMode::DirectImm {
                    base,
                    imm: sd as i32,
                });
            }
        }
        let reg = self.compute_ea_raw(i, next_rip, 0, Some((size, true, guest_off, insn_nat_off, insn_cf_inv)))?;
        Ok(EaMode::DirectImm { base: reg, imm: 0 })
    }

    /// Chooses `[base, #imm]` with `imm % 16 == 0` when encodable for 16-byte aligned SSE operands,
    /// else computes EA into `SCR_ADDR`.
    #[allow(clippy::too_many_arguments)]
    fn prepare_ea_aligned16(
        &mut self,
        i: &Insn,
        next_rip: u64,
        write: bool,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<EaMode, ()> {
        if !matches!(i.seg, Seg::Fs | Seg::Gs) && i.base < 16 && i.index == NONE {
            let base = gpr(i.base);
            let sd = if self.bits32 {
                (i.disp as u32 as i32) as i64
            } else {
                i.disp as i64
            };
            if sd % 16 == 0 {
                if sd == 0 {
                    return Ok(EaMode::DirectImm { base, imm: 0 });
                }
                if sd > 0 && (sd / 16) < 4096 {
                    return Ok(EaMode::DirectImm { base, imm: sd as i32 });
                }
                if (-256..=255).contains(&sd) {
                    return Ok(EaMode::DirectImm { base, imm: sd as i32 });
                }
            }
        }
        let reg = self.compute_ea_raw(i, next_rip, 0, Some((16, write, guest_off, insn_nat_off, insn_cf_inv)))?;
        Ok(EaMode::DirectImm { base: reg, imm: 0 })
    }

    fn emit_align16_check(&mut self, base: u8) -> Result<u32, ()> {
        self.code.and_imm(true, 0, base, 15)?;
        self.code.cbnz(true, 0, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_load_ea(
        &mut self,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        intent: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
    ) -> Result<u32, ()> {
        self.emit_load_ea_raw(
            ea, rt, size, guest_off, insn_nat_off, insn_cf_inv, site_kind, intent, rmw, segment,
            guest_offset2, false,
        )
        .map(|s| s.native_offset)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_load_ea_raw(
        &mut self,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        intent: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
        is_fpr: bool,
    ) -> Result<Site, ()> {
        let (nat_off, base_reg, index_reg, shift, imm) = match ea {
            EaMode::DirectImm { base, imm } => {
                let off = if imm == 0 {
                    if is_fpr {
                        self.code.ldr_fp_uimm(size, rt, base, 0)?
                    } else {
                        self.code.ldr_uimm(size, rt, base, 0)?
                    }
                } else if imm > 0
                    && (imm as u32) % u32::from(size) == 0
                    && ((imm as u32) / u32::from(size)) < 4096
                {
                    if is_fpr {
                        self.code.ldr_fp_uimm(size, rt, base, imm as u32)?
                    } else {
                        self.code.ldr_uimm(size, rt, base, imm as u32)?
                    }
                } else if is_fpr {
                    self.code.ldur_fp(size, rt, base, imm as i16)?
                } else {
                    self.code.ldur(size, rt, base, imm as i16)?
                };
                (off, base, NO_REG, 0, imm)
            }
            EaMode::DirectIndex { base, index, shift } => {
                let off = if is_fpr {
                    self.code.ldr_fp_reg(size, rt, base, index, shift)?
                } else {
                    self.code.ldr_reg(size, rt, base, index, shift)?
                };
                (off, base, index, shift, 0)
            }
        };
        let site = Site {
            native_offset: nat_off,
            guest_offset: guest_off,
            guest_offset2,
            insn_native_offset: insn_nat_off,
            imm,
            kind: site_kind,
            width: size,
            intent,
            rmw,
            segment,
            base_reg,
            index_reg,
            extend: EXT_NONE,
            shift,
            writeback: WB_NONE,
            writeback_delta: 0,
            data_reg: [rt, 0],
            data_class: if is_fpr { CLASS_FPR } else { CLASS_GPR },
            nzcv: 0,
            cf_inverted: insn_cf_inv as u8,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        };
        self.push_site(site)?;
        Ok(site)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_store_ea(
        &mut self,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
    ) -> Result<u32, ()> {
        self.emit_store_ea_raw(
            ea, rt, size, guest_off, insn_nat_off, insn_cf_inv, site_kind, rmw, segment,
            guest_offset2, false, size > 1,
        )
        .map(|s| s.native_offset)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_store_ea_raw(
        &mut self,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
        is_fpr: bool,
        emit_split_check: bool,
    ) -> Result<Site, ()> {
        self.emit_store_ea_inner(
            ea, rt, size, guest_off, insn_nat_off, insn_cf_inv, site_kind, rmw, segment,
            guest_offset2, is_fpr, emit_split_check, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_store_ea_inner(
        &mut self,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
        is_fpr: bool,
        emit_split_check: bool,
        pre_index: bool,
    ) -> Result<Site, ()> {
        let mut split_branch = None;
        let (base_reg, index_reg, shift, imm) = match ea {
            EaMode::DirectImm { base, imm } => {
                if emit_split_check && size > 1 {
                    debug_assert!(matches!(size, 2 | 4 | 8 | 16));
                    debug_assert!(is_fpr || rt > 1);
                    debug_assert!(base > 1);
                    debug_assert!(
                        imm == -i32::from(size)
                            || (imm % i32::from(size) == 0 && (-256..4096).contains(&imm))
                    );
                    if imm == -i32::from(size) {
                        self.code
                            .and_imm(false, 0, base, u64::from(0x1000 - u32::from(size)))?;
                        split_branch = Some(self.code.cbz(false, 0, 0)?);
                    } else {
                        self.code.and_imm(false, 0, base, u64::from(size - 1))?;
                        split_branch = Some(self.code.cbnz(false, 0, 0)?);
                    }
                }
                (base, NO_REG, 0, imm)
            }
            EaMode::DirectIndex { base, index, shift } => {
                debug_assert_eq!(size, 1);
                (base, index, shift, 0)
            }
        };

        let nat_off = match ea {
            EaMode::DirectImm { base, imm } => {
                if pre_index {
                    debug_assert!(!is_fpr && (size == 4 || size == 8) && imm == -i32::from(size) && base != rt);
                    self.code.str_pre(size, rt, base, -i16::from(size))?
                } else if imm == 0 {
                    if is_fpr {
                        self.code.str_fp_uimm(size, rt, base, 0)?
                    } else {
                        self.code.str_uimm(size, rt, base, 0)?
                    }
                } else if imm > 0
                    && (imm as u32) % u32::from(size) == 0
                    && ((imm as u32) / u32::from(size)) < 4096
                {
                    if is_fpr {
                        self.code.str_fp_uimm(size, rt, base, imm as u32)?
                    } else {
                        self.code.str_uimm(size, rt, base, imm as u32)?
                    }
                } else if is_fpr {
                    self.code.stur_fp(size, rt, base, imm as i16)?
                } else {
                    self.code.stur(size, rt, base, imm as i16)?
                }
            }
            EaMode::DirectIndex { base, index, shift } => {
                if is_fpr {
                    self.code.str_fp_reg(size, rt, base, index, shift)?
                } else {
                    self.code.str_reg(size, rt, base, index, shift)?
                }
            }
        };

        let site = Site {
            native_offset: nat_off,
            guest_offset: guest_off,
            guest_offset2,
            insn_native_offset: insn_nat_off,
            imm,
            kind: site_kind,
            width: size,
            intent: INTENT_WRITE,
            rmw,
            segment,
            base_reg,
            index_reg,
            extend: EXT_NONE,
            shift,
            writeback: if pre_index { WB_PRE } else { WB_NONE },
            writeback_delta: if pre_index { -(size as i8) } else { 0 },
            data_reg: [rt, 0],
            data_class: if is_fpr { CLASS_FPR } else { CLASS_GPR },
            nzcv: 0,
            cf_inverted: insn_cf_inv as u8,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        };
        self.push_site(site)?;

        if let Some(br) = split_branch {
            let split_site = Site {
                kind: kind::SPLIT,
                guest_offset2: nat_off,
                index_reg: NO_REG,
                shift: 0,
                ..site
            };
            self.push_cold(ColdStub::Split {
                branch_off: br,
                resume_off: nat_off,
                base_reg,
                size,
                imm,
                site: split_site,
            })?;
        }
        Ok(site)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_store_ea_for_insn(
        &mut self,
        i: &Insn,
        ea: EaMode,
        rt: u8,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        site_kind: u8,
        rmw: u8,
        segment: u8,
        guest_offset2: u32,
        is_fpr: bool,
    ) -> Result<Site, ()> {
        let need_split = self.resolve_store_split_check(i, size, guest_off, insn_nat_off, insn_cf_inv)?;
        self.emit_store_ea_raw(
            ea,
            rt,
            size,
            guest_off,
            insn_nat_off,
            insn_cf_inv,
            site_kind,
            rmw,
            segment,
            guest_offset2,
            is_fpr,
            need_split,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_mov_store(
        &mut self, i: &Insn, ea: EaMode, rt: u8, size: u8, next_rip: u64,
        guest_off: u32, insn_nat_off: u32, insn_cf_inv: bool,
    ) -> Result<(), ()> {
        // Both cache_s1::find_template and shared PIC preserve RIP's page offset.
        // Hence the last byte stays on this page at every alias of a RIP-relative MOV.
        let within_page = i.base == RIP && i.index == NONE && !matches!(i.seg, Seg::Fs | Seg::Gs)
            && (next_rip.wrapping_add(i.disp) & 4095) <= 4096 - u64::from(size);
        let need_split = if size <= 1 || within_page {
            false
        } else {
            self.resolve_store_split_check(i, size, guest_off, insn_nat_off, insn_cf_inv)?
        };
        let seg = self.mem_segment(i);
        self.emit_store_ea_raw(
            ea, rt, size, guest_off, insn_nat_off, insn_cf_inv, kind::STORE, RMW_NONE,
            seg, Self::completion_store(i.len, size), false, need_split,
        )?;
        Ok(())
    }

    /// Consecutive MOV stores leave the common base and all sources unchanged. A single
    /// alignment check proves that none of these naturally spaced stores can straddle a page.
    fn try_emit_store_run(&mut self, insns: &[DecodedInsn]) -> Result<Option<usize>, ()> {
        let first = &insns[0].insn;
        let size = first.osz();
        if size < 4
            || first.base >= 16
            || self.is_aligned(first.base)
            || (first.base == 4 && self.push_run_ok)
            || insns.len() < 2
            || self.cold_len == MAX_COLD_STUBS
        {
            return Ok(None);
        }
        let mut len = 0;
        for dec in insns.iter().take(4) {
            let i = &dec.insn;
            let disp = if self.bits32 {
                (i.disp as u32 as i32) as i64
            } else {
                i.disp as i64
            };
            if !(i.op == 0x89 || (i.op == 0xc7 && i.imm == 0))
                || !i.mem() || i.lock || i.osz() != size || i.base != first.base
                || i.index != NONE || matches!(i.seg, Seg::Fs | Seg::Gs)
                || self.is_null_mem_seg(i)
                || disp & i64::from(size - 1) != 0 || !(-256..4096).contains(&disp)
            {
                break;
            }
            len += 1;
        }
        // Hot stores, cold stores (except the last), and one split trap per access.
        if len < 2 || self.sites.len() - self.sites_len < 3 * len - 1 {
            return Ok(None);
        }
        let first_site = self.sites_len;
        let base = gpr(first.base);
        self.code.and_imm(false, 0, base, u64::from(size - 1))?;
        let branch_off = self.code.cbnz(false, 0, 0)?;
        for dec in &insns[..len] {
            let i = &dec.insn;
            let disp = if self.bits32 { i.disp as u32 as i32 } else { i.disp as i32 };
            let seg = self.mem_segment(i);
            self.emit_store_ea_raw(
                EaMode::DirectImm { base, imm: disp },
                if i.op == 0x89 { gpr(i.reg) } else { XZR },
                size, u32::from(dec.guest_offset), self.code.offset(), self.cf_inv,
                kind::STORE, RMW_NONE, seg, Self::completion_store(i.len, size),
                false, false,
            )?;
        }
        self.push_cold(ColdStub::StoreRun { branch_off, first_site, len })?;
        Ok(Some(len))
    }

    fn emit_unaligned_stores(&mut self, first: usize, len: usize) -> Result<(), ()> {
        for j in 0..len {
            let hot = self.sites[first + j];
            let start = self.code.offset();
            // The guard proved EA % width != 0. The access splits iff the exclusive
            // end is in the first width bytes of a page. Only its low 12 bits matter.
            let add = ((hot.imm + i32::from(hot.width)) & 4095) as u16;
            let mut end = hot.base_reg;
            if add != 0 {
                self.code.add_imm(false, 0, end, add, false)?;
                end = 0;
            }
            self.code.and_imm(false, 0, end, 4096 - u64::from(hot.width))?;
            let safe = self.code.cbnz(false, 0, 0)?;
            let trap = self.code.brk(2)?;
            // A completed split resumes after its paired STR. Keep all but the last
            // store here so that every later access still executes its own check.
            let last = j + 1 == len;
            let store = if last { hot.native_offset } else { self.code.offset() };
            self.code.patch_branch(safe, store)?;
            self.push_site(Site {
                native_offset: trap, insn_native_offset: start, kind: kind::SPLIT,
                guest_offset2: store, ..hot
            })?;
            if !last {
                self.code.emit(self.code.word_at(hot.native_offset)?)?;
                self.push_site(Site { native_offset: store, insn_native_offset: start, ..hot })?;
            }
        }
        Ok(())
    }

    fn emit_push_pre(
        &mut self,
        rt: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<(), ()> {
        let psize = self.ptr_size();
        let emit_split = self.push_need_split(psize, guest_off, insn_nat_off, insn_cf_inv)?;
        self.emit_store_ea_inner(
            EaMode::DirectImm {
                base: gpr(4),
                imm: -i32::from(psize),
            },
            rt,
            psize,
            guest_off,
            insn_nat_off,
            insn_cf_inv,
            kind::PUSH,
            RMW_NONE,
            SEG_SS,
            NONE32,
            false,
            emit_split,
            true,
        )?;
        Ok(())
    }

    #[inline(always)]
    const fn is_push_slot_gpr(i: &Insn) -> Option<u8> {
        if matches!(i.op, 0x50..=0x57) && (!i.opsize || i.w()) {
            let r = i.opreg();
            if r != 4 {
                return Some(r);
            }
        }
        None
    }

    fn try_emit_push_run(
        &mut self,
        insns: &[DecodedInsn],
        idx: usize,
        limit: usize,
    ) -> Result<Option<usize>, ()> {
        let max_k = (limit - idx).min(6);
        let mut regs = [0u8; 6];
        let mut guest_offs = [0u32; 6];
        let mut k = 0usize;
        while k < max_k {
            let Some(r) = Self::is_push_slot_gpr(&insns[idx + k].insn) else {
                break;
            };
            regs[k] = r;
            guest_offs[k] = u32::from(insns[idx + k].guest_offset);
            k += 1;
        }
        let rem_sites = self.sites.len().saturating_sub(self.sites_len);
        while k >= 2 && rem_sites < 3 * k + 8 {
            k -= 1;
        }
        if k < 2 || self.cold_len >= MAX_COLD_STUBS {
            return Ok(None);
        }
        let psize = self.ptr_size();
        let delta = -i16::from(psize);
        let rsp = gpr(4);
        let cf_inv = self.cf_inv as u8;
        self.code.and_imm(false, 0, rsp, self.slot_mask())?;
        let branch_off = self.code.cbnz(false, 0, 0)?;
        for j in 0..k {
            let rt = gpr(regs[j]);
            let nat_off = self.code.str_pre(psize, rt, rsp, delta)?;
            self.push_site(Site {
                native_offset: nat_off,
                guest_offset: guest_offs[j],
                guest_offset2: NONE32,
                insn_native_offset: nat_off,
                imm: i32::from(delta),
                kind: kind::PUSH,
                width: psize,
                intent: INTENT_WRITE,
                rmw: RMW_NONE,
                segment: SEG_SS,
                base_reg: rsp,
                index_reg: NO_REG,
                extend: EXT_NONE,
                shift: 0,
                writeback: WB_PRE,
                writeback_delta: delta as i8,
                data_reg: [rt, 0],
                data_class: CLASS_GPR,
                nzcv: 0,
                cf_inverted: cf_inv,
                flags_written_before: 0,
                ordering: ORD_PLAIN,
                completed_effects: EFFECTS_NONE,
                located: 1,
            })?;
        }
        let after_hot_off = self.code.offset();
        self.push_cold(ColdStub::PushRun {
            branch_off,
            after_hot_off,
            len: k as u8,
            size: psize,
            cf_inv,
            regs,
            guest_offs,
        })?;
        Ok(Some(k))
    }

    const fn completion_load(len: u8, reg: u8, high: bool, dest: u8, width: u8, signed: bool) -> u32 {
        (len as u32)
            | (((reg & 15) as u32) << 5)
            | ((high as u32) << 9)
            | (dest.trailing_zeros() << 10)
            | (width.trailing_zeros() << 12)
            | (((signed && dest > width) as u32) << 14)
            | (1u32 << 31)
    }

    const fn completion_store(len: u8, width: u8) -> u32 {
        (len as u32) | (1u32 << 4) | (width.trailing_zeros() << 12) | (1u32 << 31)
    }

    // ---- Flag Materialization Helpers ----

    fn emit_pf_af_arith(&mut self, fl: FlagInfo, res: u8, lhs: u8, rhs: u8) -> Result<(), ()> {
        if !fl.need_pf_or_af() {
            return Ok(());
        }
        self.code.mov_reg(false, PF_REG, res)?;
        if fl.need_af() {
            self.code.eor_shifted(false, AF_REG, lhs, rhs, Shift::Lsl, 0)?;
        }
        Ok(())
    }

    fn emit_pf_af_logic(&mut self, fl: FlagInfo, res: u8) -> Result<(), ()> {
        if !fl.need_pf_or_af() {
            return Ok(());
        }
        if res != PF_REG {
            self.code.mov_reg(false, PF_REG, res)?;
        }
        if fl.need_af() {
            self.code.mov_reg(false, AF_REG, PF_REG)?;
        }
        Ok(())
    }

    fn emit_pf_af_inc_dec(&mut self, fl: FlagInfo, res: u8, old: u8) -> Result<(), ()> {
        if !fl.need_pf_or_af() {
            return Ok(());
        }
        self.code.mov_reg(false, PF_REG, res)?;
        if fl.need_af() {
            self.code.eor_imm(false, AF_REG, old, 1)?;
        }
        Ok(())
    }

    /// Computes arithmetic `op(lhs, rhs)` into `res_out`, committing flags according to `fl`.
    /// `lhs` and `rhs` must survive until `AF` is captured (so when `size < 4`, `res_out` must not alias `lhs`/`rhs`;
    /// when `size >= 4`, `res_out` may alias `lhs` or `rhs`).
    fn emit_alu_compute(
        &mut self,
        op: AluOp,
        size: u8,
        lhs: u8,
        rhs: u8,
        res_out: u8,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let w = wide(size);
        let sh = shift_amt(size);
        match op {
            AluOp::Add | AluOp::Sub | AluOp::Cmp => {
                let is_sub = !matches!(op, AluOp::Add);
                let need_res = op.writes_dst() || fl.need_pf_or_af();
                if size < 4 {
                    self.code.lsl_imm(false, SCR_T4, lhs, sh)?;
                    if is_sub {
                        if fl.need_nzcv() {
                            self.code.subs_shifted(false, res_out, SCR_T4, rhs, Shift::Lsl, sh)?;
                            self.cf_inv = true;
                        } else if need_res {
                            self.code.sub_shifted(false, res_out, SCR_T4, rhs, Shift::Lsl, sh)?;
                        }
                    } else if fl.need_nzcv() {
                        self.code.adds_shifted(false, res_out, SCR_T4, rhs, Shift::Lsl, sh)?;
                        self.cf_inv = false;
                    } else {
                        self.code.add_shifted(false, res_out, SCR_T4, rhs, Shift::Lsl, sh)?;
                    }
                    if need_res {
                        self.code.lsr_imm(false, res_out, res_out, sh)?;
                    }
                    self.emit_pf_af_arith(fl, res_out, lhs, rhs)?;
                } else {
                    // CMP has no guest destination. Keep the difference directly in the
                    // PF register (AF also uses its bit 4), or discard it for NZCV alone.
                    let res_out = if op.writes_dst() { res_out } else if need_res { PF_REG } else { XZR };
                    if fl.need_af() {
                        self.code.eor_shifted(false, AF_REG, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    if is_sub {
                        if fl.need_nzcv() {
                            self.code.subs_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                            self.cf_inv = true;
                        } else if need_res {
                            self.code.sub_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                        }
                    } else if fl.need_nzcv() {
                        self.code.adds_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                        self.cf_inv = false;
                    } else {
                        self.code.add_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    if op.writes_dst() && fl.need_pf_or_af() {
                        self.code.mov_reg(false, PF_REG, res_out)?;
                    }
                }
            }
            AluOp::Adc => {
                self.ensure_cf_inverted(false)?;
                if size < 4 {
                    // Fill low `sh` bits of shifted lhs with 1s iff C==1 so `adcs` adds carry at bit `sh`.
                    self.code.csetm(false, SCR_T4, Cond::Cs)?;
                    self.code.lsr_imm(false, SCR_T4, SCR_T4, 32 - sh)?;
                    self.code.orr_shifted(false, SCR_T4, SCR_T4, lhs, Shift::Lsl, sh)?;
                    self.code.lsl_imm(false, res_out, rhs, sh)?;
                    if fl.need_nzcv() {
                        self.code.adcs(false, res_out, SCR_T4, res_out)?;
                        self.cf_inv = false;
                    } else {
                        self.code.adc(false, res_out, SCR_T4, res_out)?;
                    }
                    self.code.lsr_imm(false, res_out, res_out, sh)?;
                    self.emit_pf_af_arith(fl, res_out, lhs, rhs)?;
                } else {
                    if fl.need_af() {
                        self.code.eor_shifted(false, AF_REG, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    if fl.need_nzcv() {
                        self.code.adcs(w, res_out, lhs, rhs)?;
                        self.cf_inv = false;
                    } else {
                        self.code.adc(w, res_out, lhs, rhs)?;
                    }
                    if fl.need_pf_or_af() {
                        self.code.mov_reg(false, PF_REG, res_out)?;
                    }
                }
            }
            AluOp::Sbb => {
                self.ensure_cf_inverted(true)?;
                if size < 4 {
                    // Fill low `sh` bits of shifted rhs with 1s iff C==0 (borrow=1) so `sbcs` subtracts borrow at bit `sh`.
                    self.code.csetm(false, SCR_T4, Cond::Cc)?;
                    self.code.lsr_imm(false, SCR_T4, SCR_T4, 32 - sh)?;
                    self.code.orr_shifted(false, SCR_T4, SCR_T4, rhs, Shift::Lsl, sh)?;
                    self.code.lsl_imm(false, res_out, lhs, sh)?;
                    if fl.need_nzcv() {
                        self.code.sbcs(false, res_out, res_out, SCR_T4)?;
                        self.cf_inv = true;
                    } else {
                        self.code.sbc(false, res_out, res_out, SCR_T4)?;
                    }
                    self.code.lsr_imm(false, res_out, res_out, sh)?;
                    self.emit_pf_af_arith(fl, res_out, lhs, rhs)?;
                } else {
                    if fl.need_af() {
                        self.code.eor_shifted(false, AF_REG, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    if fl.need_nzcv() {
                        self.code.sbcs(w, res_out, lhs, rhs)?;
                        self.cf_inv = true;
                    } else {
                        self.code.sbc(w, res_out, lhs, rhs)?;
                    }
                    if fl.need_pf_or_af() {
                        self.code.mov_reg(false, PF_REG, res_out)?;
                    }
                }
            }
            AluOp::And | AluOp::Or | AluOp::Xor => {
                match op {
                    AluOp::And => {
                        self.code.and_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    AluOp::Or => {
                        self.code.orr_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                    }
                    _ => {
                        self.code.eor_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                    }
                }
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, res_out, sh)?;
                        self.code.cmp_imm(false, SCR_T4, 0, false)?;
                    } else {
                        self.code.cmp_imm(w, res_out, 0, false)?;
                    }
                    self.cf_inv = true;
                }
                self.emit_pf_af_logic(fl, res_out)?;
            }
        }
        Ok(())
    }

    fn encode_add_sub_imm12(wide: bool, imm: u64) -> Option<(bool, u16, bool)> {
        if imm <= 4095 {
            return Some((false, imm as u16, false));
        }
        if (imm & 0xfff) == 0 && (imm >> 12) <= 4095 {
            return Some((false, (imm >> 12) as u16, true));
        }
        let s_imm = if wide { imm as i64 } else { (imm as i32) as i64 };
        if (-4095..=-1).contains(&s_imm) {
            return Some((true, (-s_imm) as u16, false));
        }
        if s_imm < 0 {
            let abs = -s_imm;
            if (abs & 0xfff) == 0 && (abs >> 12) <= 4095 {
                return Some((true, (abs >> 12) as u16, true));
            }
        }
        None
    }

    fn emit_alu_reg_imm(
        &mut self,
        alu: AluOp,
        size: u8,
        dst_x86: u8,
        rex: u8,
        imm: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let src = self.reg_or_tmp(SCR_T1, dst_x86, size, rex, size < 4)?;
        let dst = if size >= 4 { gpr(dst_x86) } else { SCR_T2 };
        self.emit_alu_imm(alu, size, src, dst, imm, fl)?;
        if size < 4 && alu.writes_dst() {
            self.write_reg(dst_x86, size, rex, dst)?;
        }
        Ok(())
    }

    // Native input and output may differ for a folded MOV. CMP ignores the output.
    fn emit_alu_imm(
        &mut self,
        alu: AluOp,
        size: u8,
        src: u8,
        d: u8,
        imm: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let w = wide(size);
        if size >= 4 {
            if matches!(alu, AluOp::Add | AluOp::Sub | AluOp::Cmp)
                && let Some((neg, imm12, shift12)) = Self::encode_add_sub_imm12(w, imm)
            {
                if fl.need_af() {
                    self.emit_af_imm(src, imm & 0x10 != 0)?;
                }
                let dst = if alu.writes_dst() { d } else if fl.need_pf_or_af() { PF_REG } else { XZR };
                let sub = !matches!(alu, AluOp::Add);
                if fl.need_nzcv() {
                    if sub ^ neg {
                        self.code.subs_imm(w, dst, src, imm12, shift12)?;
                    } else {
                        self.code.adds_imm(w, dst, src, imm12, shift12)?;
                    }
                    self.cf_inv = sub;
                } else if dst != XZR {
                    if sub ^ neg {
                        self.code.sub_imm(w, dst, src, imm12, shift12)?;
                    } else {
                        self.code.add_imm(w, dst, src, imm12, shift12)?;
                    }
                }
                if alu.writes_dst() && fl.need_pf_or_af() {
                    self.code.mov_reg(false, PF_REG, d)?;
                }
                return Ok(());
            }
            if matches!(alu, AluOp::And | AluOp::Or | AluOp::Xor) {
                let all_ones = size_mask(size);
                if imm == 0 || imm == all_ones {
                    match (alu, imm == 0) {
                        (AluOp::And, true) => {
                            self.code.mov_reg(w, d, XZR)?;
                            if fl.need_nzcv() {
                                self.code.cmp_shifted(w, XZR, XZR, Shift::Lsl, 0)?;
                                self.cf_inv = true;
                            }
                            if fl.need_pf_or_af() {
                                self.code.mov_reg(false, PF_REG, XZR)?;
                                if fl.need_af() {
                                    self.code.mov_reg(false, AF_REG, XZR)?;
                                }
                            }
                        }
                        (AluOp::Xor, false) => {
                            self.code.mvn_reg(w, d, src)?;
                            if fl.need_nzcv() {
                                self.code.cmp_imm(w, d, 0, false)?;
                                self.cf_inv = true;
                            }
                            self.emit_pf_af_logic(fl, d)?;
                        }
                        (AluOp::Or, false) => {
                            self.code.movn(w, d, 0, 0)?;
                            if fl.need_nzcv() {
                                self.code.cmp_imm(w, d, 0, false)?;
                                self.cf_inv = true;
                            }
                            self.emit_pf_af_logic(fl, d)?;
                        }
                        _ => {
                            if !w || d != src {
                                self.code.mov_reg(w, d, src)?;
                            }
                            if fl.need_nzcv() {
                                self.code.cmp_imm(w, d, 0, false)?;
                                self.cf_inv = true;
                            }
                            self.emit_pf_af_logic(fl, d)?;
                        }
                    }
                    return Ok(());
                }
                if logical_immediate(imm, if w { 64 } else { 32 }).is_some() {
                    match alu {
                        AluOp::And => {
                            self.code.and_imm(w, d, src, imm)?;
                        }
                        AluOp::Or => {
                            self.code.orr_imm(w, d, src, imm)?;
                        }
                        _ => {
                            self.code.eor_imm(w, d, src, imm)?;
                        }
                    }
                    if fl.need_nzcv() {
                        self.code.cmp_imm(w, d, 0, false)?;
                        self.cf_inv = true;
                    }
                    self.emit_pf_af_logic(fl, d)?;
                    return Ok(());
                }
            }
        }

        let rhs = if imm == 0 {
            XZR
        } else {
            self.code.load_u64(SCR_T3, imm)?;
            SCR_T3
        };
        self.emit_alu_compute(alu, size, src, rhs, d, fl)
    }

    fn emit_test_imm(&mut self, size: u8, lhs: u8, imm: u64, fl: FlagInfo) -> Result<(), ()> {
        if imm == 0 {
            if fl.need_nzcv() {
                self.code.cmp_shifted(false, XZR, XZR, Shift::Lsl, 0)?;
                self.cf_inv = true;
            }
            if fl.need_pf_or_af() {
                self.code.mov_reg(false, PF_REG, XZR)?;
                if fl.need_af() {
                    self.code.mov_reg(false, AF_REG, XZR)?;
                }
            }
            return Ok(());
        }
        let w = wide(size);
        if size >= 4 && logical_immediate(imm, if w { 64 } else { 32 }).is_some() {
            if fl.need_pf_or_af() {
                self.code.ands_imm(w, PF_REG, lhs, imm)?;
                self.cf_inv = false;
                self.emit_pf_af_logic(fl, PF_REG)?;
            } else if fl.need_nzcv() {
                self.code.tst_imm(w, lhs, imm)?;
                self.cf_inv = false;
            }
            return Ok(());
        }
        if size < 4 {
            let sh = shift_amt(size);
            if logical_immediate(imm, 32).is_some() {
                // The immediate masks off all higher bits. SF is already clear when it
                // also masks off the guest sign bit.
                let res = if fl.need_pf_or_af() { PF_REG } else { SCR_T2 };
                self.code.and_imm(false, res, lhs, imm)?;
                if fl.need_nzcv() {
                    if imm & (1 << (31 - sh)) != 0 {
                        self.code.lsl_imm(false, SCR_T4, res, sh)?;
                        self.code.cmp_imm(false, SCR_T4, 0, false)?;
                    } else {
                        self.code.cmp_imm(false, res, 0, false)?;
                    }
                    self.cf_inv = true;
                }
                self.emit_pf_af_logic(fl, res)?;
                return Ok(());
            }
        }
        let rhs = {
            self.code.load_u64(SCR_T3, imm)?;
            SCR_T3
        };
        self.emit_alu_compute(AluOp::And, size, lhs, rhs, SCR_T2, fl)
    }

    /// Computes arithmetic `op(lhs, rhs)` into `res_out` *without* touching `NZCV`, `PF`, or `AF`
    /// (for commit-after-memory RMW stores).
    fn emit_alu_value_only(
        &mut self,
        op: AluOp,
        size: u8,
        lhs: u8,
        rhs: u8,
        res_out: u8,
    ) -> Result<(), ()> {
        let w = wide(size);
        match op {
            AluOp::Add => {
                self.code.add_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
            }
            AluOp::Sub => {
                self.code.sub_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
            }
            AluOp::Adc => {
                let cond = if self.cf_inv { Cond::Cc } else { Cond::Cs };
                self.code.cset(w, SCR_T4, cond)?;
                self.code.add_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                self.code.add_shifted(w, res_out, res_out, SCR_T4, Shift::Lsl, 0)?;
            }
            AluOp::Sbb => {
                let cond = if self.cf_inv { Cond::Cc } else { Cond::Cs };
                self.code.cset(w, SCR_T4, cond)?;
                self.code.sub_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
                self.code.sub_shifted(w, res_out, res_out, SCR_T4, Shift::Lsl, 0)?;
            }
            AluOp::And => {
                self.code.and_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
            }
            AluOp::Or => {
                self.code.orr_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
            }
            AluOp::Xor => {
                self.code.eor_shifted(w, res_out, lhs, rhs, Shift::Lsl, 0)?;
            }
            AluOp::Cmp => {}
        }
        Ok(())
    }

    fn emit_inc_dec_flags(&mut self, is_dec: bool, size: u8, old: u8, res_out: u8, fl: FlagInfo) -> Result<(), ()> {
        let w = wide(size);
        let sh = shift_amt(size);
        let save_cf = fl.need_cf();
        if size >= 4 {
            if fl.need_af() {
                self.code.eor_imm(false, AF_REG, old, 1)?;
            }
            if fl.need_nzcv() {
                if save_cf {
                    self.code.mrs_nzcv(0)?;
                }
                if is_dec {
                    self.code.subs_imm(w, res_out, old, 1, false)?;
                } else {
                    self.code.adds_imm(w, res_out, old, 1, false)?;
                }
                if save_cf {
                    self.code.rmif(0, 28, 2)?;
                } else {
                    self.cf_inv = is_dec;
                }
            } else if is_dec {
                self.code.sub_imm(w, res_out, old, 1, false)?;
            } else {
                self.code.add_imm(w, res_out, old, 1, false)?;
            }
            if fl.need_pf_or_af() {
                self.code.mov_reg(false, PF_REG, res_out)?;
            }
            return Ok(());
        }
        if fl.need_nzcv() {
            if save_cf {
                self.code.mrs_nzcv(0)?;
            }
            self.code.lsl_imm(false, SCR_T4, old, sh)?;
            self.code.movz(false, res_out, if size == 1 { 0x0100 } else { 1 }, 1)?;
            if is_dec {
                self.code.subs_shifted(false, res_out, SCR_T4, res_out, Shift::Lsl, 0)?;
            } else {
                self.code.adds_shifted(false, res_out, SCR_T4, res_out, Shift::Lsl, 0)?;
            }
            self.code.lsr_imm(false, res_out, res_out, sh)?;
            if save_cf {
                self.code.rmif(0, 28, 2)?;
            } else {
                self.cf_inv = is_dec;
            }
        } else if is_dec {
            self.code.sub_imm(false, res_out, old, 1, false)?;
        } else {
            self.code.add_imm(false, res_out, old, 1, false)?;
        }
        self.emit_pf_af_inc_dec(fl, res_out, old)?;
        Ok(())
    }

    fn emit_neg_flags(&mut self, size: u8, src: u8, res_out: u8, fl: FlagInfo) -> Result<(), ()> {
        let w = wide(size);
        let sh = shift_amt(size);
        if size < 4 {
            self.code.lsl_imm(false, SCR_T4, src, sh)?;
            if fl.need_nzcv() {
                self.code.negs(false, res_out, SCR_T4)?;
                self.cf_inv = true;
            } else {
                self.code.neg(false, res_out, SCR_T4)?;
            }
            self.code.lsr_imm(false, res_out, res_out, sh)?;
            if fl.need_pf_or_af() {
                self.code.mov_reg(false, PF_REG, res_out)?;
                if fl.need_af() {
                    self.code.mov_reg(false, AF_REG, src)?;
                }
            }
        } else {
            if fl.need_af() {
                self.code.mov_reg(false, AF_REG, src)?;
            }
            if fl.need_nzcv() {
                self.code.negs(w, res_out, src)?;
                self.cf_inv = true;
            } else {
                self.code.neg(w, res_out, src)?;
            }
            if fl.need_pf_or_af() {
                self.code.mov_reg(false, PF_REG, res_out)?;
            }
        }
        Ok(())
    }

    /// Sets `w23` bit 0 = parity_odd (`PF == 0`), so `bit 0 == 0` iff `PF == 1`, without touching `NZCV`.
    fn compute_pf_bit_in_t3(&mut self) -> Result<(), ()> {
        self.code.eor_shifted(false, SCR_T3, PF_REG, PF_REG, Shift::Lsr, 4)?;
        self.code.eor_shifted(false, SCR_T3, SCR_T3, SCR_T3, Shift::Lsr, 2)?;
        self.code.eor_shifted(false, SCR_T3, SCR_T3, SCR_T3, Shift::Lsr, 1)?;
        Ok(())
    }

    /// Maps non-PF x86 condition `cc` to AArch64 `Cond`. Caller ensures `self.cf_inv == true` for `cc == 6 | 7`.
    fn cond_a64(&self, cc: u8) -> Cond {
        match cc & 15 {
            0 => Cond::Vs,
            1 => Cond::Vc,
            2 => if self.cf_inv { Cond::Cc } else { Cond::Cs },
            3 => if self.cf_inv { Cond::Cs } else { Cond::Cc },
            4 => Cond::Eq,
            5 => Cond::Ne,
            6 => Cond::Ls,
            7 => Cond::Hi,
            8 => Cond::Mi,
            9 => Cond::Pl,
            12 => Cond::Lt,
            13 => Cond::Ge,
            14 => Cond::Le,
            15 => Cond::Gt,
            _ => Cond::Al,
        }
    }

    /// Computes 0/1 into `dst` for x86 condition `cc` without modifying `NZCV` or `self.cf_inv`.
    fn emit_cond_byte_no_nzcv(&mut self, cc: u8, dst: u8) -> Result<(), ()> {
        let cc = cc & 15;
        if cc == 10 || cc == 11 {
            self.compute_pf_bit_in_t3()?;
            if cc == 10 {
                self.code.eor_imm(false, dst, SCR_T3, 1)?;
                self.code.and_imm(false, dst, dst, 1)?;
            } else {
                self.code.and_imm(false, dst, SCR_T3, 1)?;
            }
            return Ok(());
        }
        if (cc == 6 || cc == 7) && !self.cf_inv {
            if cc == 6 {
                // CF == 1 || ZF == 1 when C == CF
                self.code.cset(false, dst, Cond::Cs)?;
                self.code.cset(false, SCR_T3, Cond::Eq)?;
                self.code.orr_shifted(false, dst, dst, SCR_T3, Shift::Lsl, 0)?;
            } else {
                // CF == 0 && ZF == 0 when C == CF
                self.code.cset(false, dst, Cond::Cc)?;
                self.code.cset(false, SCR_T3, Cond::Ne)?;
                self.code.and_shifted(false, dst, dst, SCR_T3, Shift::Lsl, 0)?;
            }
            return Ok(());
        }
        let cond = self.cond_a64(cc);
        self.code.cset(false, dst, cond)?;
        Ok(())
    }

    // ---- Main Instruction Dispatcher ----

    fn emit_af_imm(&mut self, src: u8, bit4: bool) -> Result<(), ()> {
        if bit4 {
            self.code.eor_imm(false, AF_REG, src, 0x10)?;
        } else {
            self.code.mov_reg(false, AF_REG, src)?;
        }
        Ok(())
    }

    /// The caller checked that neither PF nor AF is live on fallthrough. Only the
    /// adjacent taken edge can observe the deferred values, before any register reuse.
    fn try_emit_flag_exit(&mut self, dec: &DecodedInsn, jcc: &DecodedInsn, fall: FlagInfo) -> Result<bool, ()> {
        let i = &dec.insn;
        let cc = jcc.insn.op as u8 & 15;
        if matches!(cc, 10 | 11) {
            return Ok(false);
        }
        let next = self.wrap_rip(self.rip.wrapping_add(u64::from(jcc.guest_offset)));
        let target = self.wrap_rip(next.wrapping_add(u64::from(jcc.insn.len)).wrapping_add(jcc.insn.imm));
        if !self.valid_branch_target(target) {
            return Ok(false);
        }

        let size = i.osz();
        let flags = match i.op {
            0x85 if !i.mem() && i.reg == i.rm && size >= 4 => {
                let src = gpr(i.rm);
                // CBZ leaves NZCV untouched. Only the taken path needs the TEST flags.
                if matches!(cc, 4 | 5) && fall.live_out == 0 {
                    let br = if cc == 4 {
                        self.code.cbz(wide(size), src, 0)?
                    } else {
                        self.code.cbnz(wide(size), src, 0)?
                    };
                    self.cf_inv = true; // taken CMP sets C = !CF, fallthrough carry is dead
                    self.push_exit_stub(br, target, ExitFlags::Test { src, cmp_wide: Some(wide(size)) })?;
                    return Ok(true);
                }
                self.code.cmp_imm(wide(size), src, 0, false)?;
                self.cf_inv = true;
                self.emit_cond_exit(cc, target, ExitFlags::Test { src, cmp_wide: None })?;
                return Ok(true);
            }
            0x84 | 0x85 | 0xa8 | 0xa9 => ExitFlags::Test { src: PF_REG, cmp_wide: None },
            0xf6 | 0xf7 if i.group() == 0 => ExitFlags::Test { src: PF_REG, cmp_wide: None },
            0x39 | 0x3b if size >= 4 => ExitFlags::CmpReg {
                lhs: gpr(i.reg),
                rhs: if i.mem() { SCR_T1 } else { gpr(i.rm) },
            },
            0x3d | 0x81 | 0x83 if size >= 4 && (i.op == 0x3d || i.group() == 7) => ExitFlags::CmpImm {
                lhs: if i.op == 0x3d { gpr(0) } else if i.mem() { SCR_T1 } else { gpr(i.rm) },
                bit4: i.imm & 0x10 != 0,
            },
            _ => return Ok(false),
        };
        // A wide CMP writes its difference straight into PF_REG. Memory forms keep
        // the one original load (and its Site) in SCR_T1 across the adjacent branch.
        self.emit_insn(i, u32::from(dec.guest_offset), next, FlagInfo { live_out: F_NZCV | F_PF })?;
        self.emit_cond_exit(cc, target, flags)?;
        Ok(true)
    }

    fn emit_cond_exit(&mut self, cc: u8, target: u64, flags: ExitFlags) -> Result<(), ()> {
        if matches!(cc, 6 | 7) {
            self.ensure_cf_inverted(true)?;
        }
        let br = self.code.b_cond(self.cond_a64(cc), 0)?;
        self.push_exit_stub(br, target, flags)
    }

    /// Fold a register copy into a matching full-width write. Neither instruction
    /// has a fault site or an exit, so there is no observable intermediate state.
    fn try_emit_mov_pair(&mut self, mov: &Insn, i: &Insn, fl: FlagInfo) -> Result<bool, ()> {
        let size = mov.osz();
        if size < 4 || mov.mem() || i.mem() || i.osz() != size {
            return Ok(false);
        }
        let (dst, src) = if mov.op == 0x89 { (mov.rm, mov.reg) } else { (mov.reg, mov.rm) };
        if matches!(i.op, 0xc1 | 0xd1) && !matches!(i.group(), 2 | 3) && i.rm == dst {
            self.emit_wide_shift(i, size, gpr(src), fl)?;
            return Ok(true);
        }
        let (alu, out, rhs) = match i.op {
            0x81 | 0x83 => (AluOp::from_bits(i.group()), i.rm, None),
            0x00..=0x35 => {
                let alu = AluOp::from_bits(i.op as u8 >> 3);
                match i.op & 7 {
                    1 => (alu, i.rm, Some(i.reg)),
                    3 => (alu, i.reg, Some(i.rm)),
                    5 => (alu, 0, None),
                    _ => return Ok(false),
                }
            }
            _ => return Ok(false),
        };
        if out != dst || matches!(alu, AluOp::Adc | AluOp::Sbb | AluOp::Cmp) {
            return Ok(false);
        }
        if let Some(rhs) = rhs {
            // Both reads see the copied value for e.g. MOV EAX,EBX / ADD EAX,EAX.
            let rhs = if rhs == dst { src } else { rhs };
            self.emit_alu_compute(alu, size, gpr(src), gpr(rhs), gpr(dst), fl)?;
        } else {
            self.emit_alu_imm(alu, size, gpr(src), gpr(dst), i.imm & size_mask(size), fl)?;
        }
        Ok(true)
    }

    /// Emits one instruction. Returns `Ok(true)` if the instruction unconditionally ends the block.
    fn emit_insn(
        &mut self,
        i: &Insn,
        guest_off: u32,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<bool, ()> {
        let insn_nat_off = self.code.offset();
        let insn_cf_inv = self.cf_inv;
        let osz = i.osz();
        let bsize = if i.op & 1 == 0 { 1 } else { osz };
        let psize = self.ptr_size();
        let pw = self.ptr_wide();

        // In 32-bit mode, a memory access through a null segment raises #GP(0) before any side effect
        // (except LEA/PREFETCH/NOP which do not access memory, POP [mem] which pops the stack first,
        // and string ops which the resident validates).
        if i.mem()
            && !matches!(i.op, 0x8d | 0x8f | 0x10d | 0x118..=0x11f)
            && self.is_null_mem_seg(i)
        {
            return self.emit_null_seg_gp(guest_off, insn_nat_off, insn_cf_inv);
        }

        match i.op {
            // ALU: 00..3F (op & 7 in 0..=5)
            0x00..=0x3f => {
                let alu = AluOp::from_bits(i.op as u8 >> 3);
                match i.op & 7 {
                    0 | 1 => {
                        if i.mem() {
                            self.emit_alu_mem_dst(alu, i, bsize, true, None, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
                        } else if bsize >= 4 && i.reg == i.rm && matches!(alu, AluOp::Xor | AluOp::Sub | AluOp::Or | AluOp::And) {
                            let d = gpr(i.rm);
                            if matches!(alu, AluOp::Xor | AluOp::Sub) {
                                self.code.mov_reg(wide(bsize), d, XZR)?;
                                if fl.need_nzcv() {
                                    self.code.cmp_shifted(wide(bsize), XZR, XZR, Shift::Lsl, 0)?;
                                    self.cf_inv = true;
                                }
                                if fl.need_pf_or_af() {
                                    self.code.mov_reg(false, PF_REG, XZR)?;
                                    if fl.need_af() {
                                        self.code.mov_reg(false, AF_REG, XZR)?;
                                    }
                                }
                            } else {
                                if bsize == 4 {
                                    self.code.mov_reg(false, d, d)?;
                                }
                                if fl.need_nzcv() {
                                    self.code.cmp_imm(wide(bsize), d, 0, false)?;
                                    self.cf_inv = true;
                                }
                                self.emit_pf_af_logic(fl, d)?;
                            }
                        } else {
                            let rhs = self.reg_or_tmp(SCR_T3, i.reg, bsize, i.rex, bsize < 4)?;
                            let lhs = self.reg_or_tmp(SCR_T1, i.rm, bsize, i.rex, bsize < 4)?;
                            let direct = alu.writes_dst() && bsize >= 4;
                            let res_out = if direct { gpr(i.rm) } else { SCR_T2 };
                            self.emit_alu_compute(alu, bsize, lhs, rhs, res_out, fl)?;
                            if alu.writes_dst() && !direct {
                                self.write_reg(i.rm, bsize, i.rex, SCR_T2)?;
                            }
                        }
                    }
                    2 | 3 => {
                        let rhs = if i.mem() {
                            let ea = self.prepare_ea(i, bsize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                            let seg = self.mem_segment(i);
                            self.emit_load_ea(
                                ea,
                                SCR_T1,
                                bsize,
                                guest_off,
                                insn_nat_off,
                                insn_cf_inv,
                                kind::LOAD,
                                INTENT_READ,
                                RMW_NONE,
                                seg,
                                NONE32,
                            )?;
                            SCR_T1
                        } else if bsize >= 4 && i.reg == i.rm && matches!(alu, AluOp::Xor | AluOp::Sub | AluOp::Or | AluOp::And) {
                            let d = gpr(i.reg);
                            if matches!(alu, AluOp::Xor | AluOp::Sub) {
                                self.code.mov_reg(wide(bsize), d, XZR)?;
                                if fl.need_nzcv() {
                                    self.code.cmp_shifted(wide(bsize), XZR, XZR, Shift::Lsl, 0)?;
                                    self.cf_inv = true;
                                }
                                if fl.need_pf_or_af() {
                                    self.code.mov_reg(false, PF_REG, XZR)?;
                                    if fl.need_af() {
                                        self.code.mov_reg(false, AF_REG, XZR)?;
                                    }
                                }
                            } else {
                                if bsize == 4 {
                                    self.code.mov_reg(false, d, d)?;
                                }
                                if fl.need_nzcv() {
                                    self.code.cmp_imm(wide(bsize), d, 0, false)?;
                                    self.cf_inv = true;
                                }
                                self.emit_pf_af_logic(fl, d)?;
                            }
                            return Ok(false);
                        } else {
                            self.reg_or_tmp(SCR_T1, i.rm, bsize, i.rex, bsize < 4)?
                        };
                        let lhs = self.reg_or_tmp(SCR_T3, i.reg, bsize, i.rex, bsize < 4)?;
                        let direct = alu.writes_dst() && bsize >= 4;
                        let res_out = if direct { gpr(i.reg) } else { SCR_T2 };
                        self.emit_alu_compute(alu, bsize, lhs, rhs, res_out, fl)?;
                        if alu.writes_dst() && !direct {
                            self.write_reg(i.reg, bsize, i.rex, SCR_T2)?;
                        }
                    }
                    _ => {
                        let imm = i.imm & size_mask(bsize);
                        self.emit_alu_reg_imm(alu, bsize, 0, 1, imm, fl)?;
                    }
                }
            }

            // 32-bit 1-byte INC r16/32 (40..47) / DEC r16/32 (48..4F)
            0x40..=0x4f => {
                let is_dec = i.op >= 0x48;
                let r = i.opreg();
                let old = self.reg_or_tmp(SCR_T1, r, osz, 0, osz < 4)?;
                let direct = osz >= 4;
                let res_out = if direct { gpr(r) } else { SCR_T2 };
                self.emit_inc_dec_flags(is_dec, osz, old, res_out, fl)?;
                if !direct {
                    self.write_reg(r, osz, 0, SCR_T2)?;
                }
            }

            // Group 1: 80 / 81 / 83 (ALU r/m, imm)
            0x80 | 0x81 | 0x83 => {
                let size = if i.op == 0x80 { 1 } else { osz };
                let alu = AluOp::from_bits(i.group());
                let imm = i.imm & size_mask(size);
                if i.mem() {
                    self.emit_alu_mem_dst(alu, i, size, false, Some(imm), guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
                } else {
                    self.emit_alu_reg_imm(alu, size, i.rm, i.rex, imm, fl)?;
                }
            }

            // TEST r/m, r (84 / 85) and TEST AL/rAX, imm (A8 / A9)
            0x84 | 0x85 => {
                if i.mem() {
                    let ea = self.prepare_ea(i, bsize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let seg = self.mem_segment(i);
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        bsize,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                    let rhs = self.reg_or_tmp(SCR_T3, i.reg, bsize, i.rex, bsize < 4)?;
                    self.emit_alu_compute(AluOp::And, bsize, SCR_T1, rhs, SCR_T2, fl)?;
                } else if i.rm == i.reg && !(is_high8(bsize, i.rex, i.rm) && !fl.need_nzcv() && !fl.need_pf_or_af()) {
                    if bsize >= 4 {
                        let lhs = gpr(i.rm);
                        if fl.need_nzcv() {
                            self.code.cmp_imm(wide(bsize), lhs, 0, false)?;
                            self.cf_inv = true;
                        }
                        self.emit_pf_af_logic(fl, lhs)?;
                    } else {
                        let lhs = self.reg_or_tmp(SCR_T1, i.rm, bsize, i.rex, true)?;
                        if fl.need_nzcv() {
                            self.code.lsl_imm(false, SCR_T4, lhs, shift_amt(bsize))?;
                            self.code.cmp_imm(false, SCR_T4, 0, false)?;
                            self.cf_inv = true;
                        }
                        self.emit_pf_af_logic(fl, lhs)?;
                    }
                } else {
                    let lhs = self.reg_or_tmp(SCR_T1, i.rm, bsize, i.rex, bsize < 4)?;
                    let rhs = self.reg_or_tmp(SCR_T3, i.reg, bsize, i.rex, bsize < 4)?;
                    self.emit_alu_compute(AluOp::And, bsize, lhs, rhs, SCR_T2, fl)?;
                }
            }
            0xa8 | 0xa9 => {
                let imm = i.imm & size_mask(bsize);
                let lhs = gpr(0);
                self.emit_test_imm(bsize, lhs, imm, fl)?;
            }

            // PUSH r (50..57)
            0x50..=0x57 => {
                let size = if i.opsize && !i.w() { 2 } else { psize };
                let r = i.opreg();
                if size == psize && r != 4 {
                    self.emit_push_pre(gpr(r), guest_off, insn_nat_off, insn_cf_inv)?;
                } else {
                    let val_reg = self.reg_or_tmp(SCR_T2, r, size, i.rex, false)?;
                    let need_split = self.push_need_split(size, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.code.sub_imm(pw, SCR_ADDR, gpr(4), u16::from(size), false)?;
                    let ea = EaMode::DirectImm {
                        base: SCR_ADDR,
                        imm: 0,
                    };
                    self.emit_store_ea_raw(
                        ea,
                        val_reg,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::PUSH,
                        RMW_NONE,
                        SEG_SS,
                        NONE32,
                        false,
                        need_split,
                    )?;
                    self.code.mov_reg(pw, gpr(4), SCR_ADDR)?;
                }
            }

            // POP r (58..5F)
            0x58..=0x5f => {
                let size = if i.opsize && !i.w() { 2 } else { psize };
                let r = i.opreg();
                if size == psize && r != 4 {
                    let nat_off = self.code.ldr_post(psize, gpr(r), gpr(4), i16::from(psize))?;
                    self.push_site(Site {
                        native_offset: nat_off,
                        guest_offset: guest_off,
                        guest_offset2: NONE32,
                        insn_native_offset: insn_nat_off,
                        imm: 0,
                        kind: kind::POP,
                        width: psize,
                        intent: INTENT_READ,
                        rmw: RMW_NONE,
                        segment: SEG_SS,
                        base_reg: gpr(4),
                        index_reg: NO_REG,
                        extend: EXT_NONE,
                        shift: 0,
                        writeback: WB_POST,
                        writeback_delta: psize as i8,
                        data_reg: [gpr(r), 0],
                        data_class: CLASS_GPR,
                        nzcv: 0,
                        cf_inverted: insn_cf_inv as u8,
                        flags_written_before: 0,
                        ordering: ORD_PLAIN,
                        completed_effects: EFFECTS_NONE,
                        located: 1,
                    })?;
                } else {
                    let ea = EaMode::DirectImm {
                        base: gpr(4),
                        imm: 0,
                    };
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::POP,
                        INTENT_READ,
                        RMW_NONE,
                        SEG_SS,
                        NONE32,
                    )?;
                    if r != 4 {
                        self.code.add_imm(pw, gpr(4), gpr(4), u16::from(size), false)?;
                    }
                    self.write_reg(r, size, i.rex, SCR_T1)?;
                }
            }

            // PUSH imm (68 / 6A)
            0x68 | 0x6a => {
                let size = if i.opsize && !i.w() { 2 } else { psize };
                let val = i.imm & size_mask(size);
                let val_reg = if val == 0 {
                    XZR
                } else {
                    self.code.load_u64(SCR_T2, val)?;
                    SCR_T2
                };
                if size == psize {
                    self.emit_push_pre(val_reg, guest_off, insn_nat_off, insn_cf_inv)?;
                } else {
                    let need_split = !self.is_aligned(4);
                    self.code.sub_imm(pw, SCR_ADDR, gpr(4), u16::from(size), false)?;
                    let ea = EaMode::DirectImm {
                        base: SCR_ADDR,
                        imm: 0,
                    };
                    self.emit_store_ea_raw(
                        ea,
                        val_reg,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::PUSH,
                        RMW_NONE,
                        SEG_SS,
                        NONE32,
                        false,
                        need_split,
                    )?;
                    self.code.mov_reg(pw, gpr(4), SCR_ADDR)?;
                }
            }

            // POP r/m (8F /0)
            0x8f => {
                let size = if i.opsize && !i.w() { 2 } else { psize };
                let stack_ea = EaMode::DirectImm {
                    base: gpr(4),
                    imm: 0,
                };
                self.emit_load_ea(
                    stack_ea,
                    SCR_T2,
                    size,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                    kind::POP,
                    crate::code_object::INTENT_READ,
                    RMW_NONE,
                    SEG_SS,
                    NONE32,
                )?;
                if i.mem() {
                    if self.is_null_mem_seg(i) {
                        return self.emit_null_seg_gp(guest_off, insn_nat_off, insn_cf_inv);
                    }
                    let extra = if i.base == 4 { u64::from(size) } else { 0 };
                    let dst_base = self.compute_ea_raw(
                        i,
                        next_rip,
                        extra,
                        Some((size, true, guest_off, insn_nat_off, insn_cf_inv)),
                    )?;
                    let dst_ea = EaMode::DirectImm {
                        base: dst_base,
                        imm: 0,
                    };
                    let seg = self.mem_segment(i);
                    self.emit_store_ea_for_insn(
                        i,
                        dst_ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_NONE,
                        seg,
                        NONE32,
                        false,
                    )?;
                    self.code.add_imm(pw, gpr(4), gpr(4), u16::from(size), false)?;
                } else {
                    if i.rm != 4 {
                        self.code.add_imm(pw, gpr(4), gpr(4), u16::from(size), false)?;
                    }
                    self.write_reg(i.rm, size, i.rex, SCR_T2)?;
                }
            }

            // MOVSXD / MOV (0x63, 64-bit only)
            0x63 => {
                let (src_sz, dst_sz, signed) = if i.w() { (4, 8, true) } else { (osz, osz, false) };
                let src = if i.mem() {
                    let ea = self.prepare_ea(i, src_sz, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let seg = self.mem_segment(i);
                    let comp = Self::completion_load(i.len, i.reg, false, dst_sz, src_sz, signed);
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        src_sz,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        comp,
                    )?;
                    SCR_T1
                } else {
                    gpr(i.rm)
                };
                if signed {
                    self.code.sxtw(gpr(i.reg), src)?;
                } else {
                    self.write_reg(i.reg, dst_sz, i.rex, src)?;
                }
            }

            // IMUL 2-op (0F AF) and 3-op (69 / 6B)
            0x69 | 0x6b | 0x1af => {
                let seg = self.mem_segment(i);
                let lhs = if i.op == 0x1af {
                    self.reg_or_tmp(SCR_T1, i.reg, osz, i.rex, false)?
                } else if i.mem() {
                    let ea = self.prepare_ea(i, osz, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        osz,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                    SCR_T1
                } else {
                    self.reg_or_tmp(SCR_T1, i.rm, osz, i.rex, false)?
                };
                let rhs = if i.op == 0x1af {
                    if i.mem() {
                        let ea = self.prepare_ea(i, osz, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                        self.emit_load_ea(
                            ea,
                            SCR_T3,
                            osz,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::LOAD,
                            crate::code_object::INTENT_READ,
                            RMW_NONE,
                            seg,
                            NONE32,
                        )?;
                        SCR_T3
                    } else {
                        self.reg_or_tmp(SCR_T3, i.rm, osz, i.rex, false)?
                    }
                } else {
                    self.code.load_u64(SCR_T3, i.imm)?;
                    SCR_T3
                };
                self.emit_imul_2op(osz, lhs, rhs, i.reg, i.rex, fl)?;
            }

            // Jcc rel8 (70..7F) and rel32 (0F 80..8F)
            0x70..=0x7f | 0x180..=0x18f => {
                let cc = (i.op & 15) as u8;
                let target = self.wrap_rip(next_rip.wrapping_add(i.imm));
                if self.valid_branch_target(target) {
                    if cc == 10 || cc == 11 {
                        self.compute_pf_bit_in_t3()?;
                        let br = if cc == 10 {
                            self.code.tbz(SCR_T3, 0, 0)?
                        } else {
                            self.code.tbnz(SCR_T3, 0, 0)?
                        };
                        self.push_exit_stub(br, target, ExitFlags::Ready)?;
                    } else {
                        self.emit_cond_exit(cc, target, ExitFlags::Ready)?;
                    }
                } else {
                    if self.pic {
                        self.pic_reach = true;
                        return Err(());
                    }
                    if cc == 6 || cc == 7 {
                        self.ensure_cf_inverted(true)?;
                    }
                    let inv_br = if cc == 10 || cc == 11 {
                        self.compute_pf_bit_in_t3()?;
                        if cc == 10 {
                            self.code.tbnz(SCR_T3, 0, 0)?
                        } else {
                            self.code.tbz(SCR_T3, 0, 0)?
                        }
                    } else {
                        let inv_cond = self.cond_a64(cc).invert();
                        self.code.b_cond(inv_cond, 0)?
                    };
                    self.mark_non_relocatable();
                    self.code.load_u64(SCR_T1, target)?;
                    let gbr = self.code.b(0)?;
                    self.push_cold(ColdStub::Guard {
                        branch_off: gbr,
                        site: self.guard_site(guest_off, insn_nat_off, self.cf_inv, SCR_T1),
                    })?;
                    let skip = self.code.offset();
                    self.code.patch_branch(inv_br, skip)?;
                }
            }

            // XCHG r/m, r (86 / 87)
            0x86 | 0x87 => {
                if i.mem() {
                    let ea = self.prepare_ea(i, bsize, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let base = match ea {
                        EaMode::DirectImm { base, .. } => base,
                        EaMode::DirectIndex { .. } => unreachable!(),
                    };
                    let seg = self.mem_segment(i);
                    self.read_reg(SCR_T1, i.reg, bsize, i.rex, bsize < 4)?;
                    let nat_off = self.code.swpal(bsize, SCR_T1, SCR_T2, base)?;
                    self.push_site(Site {
                        native_offset: nat_off,
                        guest_offset: guest_off,
                        guest_offset2: NONE32,
                        insn_native_offset: insn_nat_off,
                        imm: 0,
                        kind: kind::SWAP,
                        width: bsize,
                        intent: crate::code_object::INTENT_WRITE,
                        rmw: RMW_NONE,
                        segment: seg,
                        base_reg: base,
                        index_reg: NO_REG,
                        extend: EXT_NONE,
                        shift: 0,
                        writeback: WB_NONE,
                        writeback_delta: 0,
                        data_reg: [SCR_T2, SCR_T1],
                        data_class: CLASS_GPR,
                        nzcv: 0,
                        cf_inverted: insn_cf_inv as u8,
                        flags_written_before: 0,
                        ordering: ORD_PLAIN,
                        completed_effects: EFFECTS_NONE,
                        located: 1,
                    })?;
                    self.write_reg(i.reg, bsize, i.rex, SCR_T2)?;
                } else {
                    self.read_reg(SCR_T1, i.reg, bsize, i.rex, false)?;
                    self.read_reg(SCR_T2, i.rm, bsize, i.rex, false)?;
                    self.write_reg(i.reg, bsize, i.rex, SCR_T2)?;
                    self.write_reg(i.rm, bsize, i.rex, SCR_T1)?;
                }
            }

            // MOV r/m, r (88 / 89)
            0x88 | 0x89 => {
                if i.mem() {
                    let ea = self.prepare_ea_store(i, bsize, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let val_reg = self.reg_or_tmp(SCR_T2, i.reg, bsize, i.rex, false)?;
                    self.emit_mov_store(i, ea, val_reg, bsize, next_rip, guest_off, insn_nat_off, insn_cf_inv)?;
                } else {
                    let src = self.reg_or_tmp(SCR_T1, i.reg, bsize, i.rex, false)?;
                    self.write_reg(i.rm, bsize, i.rex, src)?;
                }
            }

            // MOV r, r/m (8A / 8B)
            0x8a | 0x8b => {
                if i.mem() {
                    let ea = self.prepare_ea(i, bsize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let seg = self.mem_segment(i);
                    let comp = Self::completion_load(
                        i.len,
                        if is_high8(bsize, i.rex, i.reg) { i.reg - 4 } else { i.reg },
                        is_high8(bsize, i.rex, i.reg),
                        bsize,
                        bsize,
                        false,
                    );
                    let direct_dst = !is_high8(bsize, i.rex, i.reg) && bsize >= 4;
                    let rt = if direct_dst { gpr(i.reg) } else { SCR_T1 };
                    self.emit_load_ea(
                        ea,
                        rt,
                        bsize,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        comp,
                    )?;
                    if !direct_dst {
                        self.write_reg(i.reg, bsize, i.rex, SCR_T1)?;
                    }
                } else {
                    let src = self.reg_or_tmp(SCR_T1, i.rm, bsize, i.rex, false)?;
                    self.write_reg(i.reg, bsize, i.rex, src)?;
                }
            }

            // LEA r, m (8D)
            0x8d => {
                if osz >= 4 {
                    let d = gpr(i.reg);
                    let w = osz == 8;
                    if i.base == NONE && i.index == NONE {
                        self.code.load_u64(d, i.disp & size_mask(osz))?;
                        return Ok(false);
                    }
                    if i.base == RIP && i.index == NONE {
                        let target = next_rip.wrapping_add(i.disp);
                        if w {
                            self.load_rip_reloc(d, target)?;
                        } else {
                            self.load_rip_reloc(SCR_ADDR, target)?;
                            self.code.mov_reg(false, d, SCR_ADDR)?;
                        }
                        return Ok(false);
                    }
                    if i.base < 16 && i.index == NONE {
                        let b = gpr(i.base);
                        let disp = i.disp & size_mask(osz);
                        if disp == 0 {
                            if !w || d != b {
                                self.code.mov_reg(w, d, b)?;
                            }
                            return Ok(false);
                        }
                        if let Some((neg, imm12, shift12)) = Self::encode_add_sub_imm12(w, i.disp) {
                            if neg {
                                self.code.sub_imm(w, d, b, imm12, shift12)?;
                            } else {
                                self.code.add_imm(w, d, b, imm12, shift12)?;
                            }
                            return Ok(false);
                        }
                        self.code.load_u64(SCR_T3, disp)?;
                        self.code.add_shifted(w, d, b, SCR_T3, Shift::Lsl, 0)?;
                        return Ok(false);
                    }
                    if (i.disp & size_mask(osz)) == 0 {
                        if i.base < 16 && i.index != NONE {
                            self.code.add_shifted(w, d, gpr(i.base), gpr(i.index), Shift::Lsl, i.scale)?;
                            return Ok(false);
                        }
                        if i.base == NONE && i.index != NONE {
                            self.code.lsl_imm(w, d, gpr(i.index), i.scale)?;
                            return Ok(false);
                        }
                    } else if i.base < 16 && i.index != NONE {
                        if let Some((neg, imm12, shift12)) = Self::encode_add_sub_imm12(w, i.disp) {
                            self.code.add_shifted(w, SCR_ADDR, gpr(i.base), gpr(i.index), Shift::Lsl, i.scale)?;
                            if neg {
                                self.code.sub_imm(w, d, SCR_ADDR, imm12, shift12)?;
                            } else {
                                self.code.add_imm(w, d, SCR_ADDR, imm12, shift12)?;
                            }
                            return Ok(false);
                        }
                    }
                }
                let ea_reg = self.compute_ea_raw(i, next_rip, 0, None)?;
                self.write_reg(i.reg, osz, i.rex, ea_reg)?;
            }

            // NOP / XCHG rAX, r (90..97)
            0x90..=0x97 => {
                let r = i.opreg();
                if r != 0 {
                    self.read_reg(SCR_T1, 0, osz, 1, false)?;
                    self.read_reg(SCR_T2, r, osz, i.rex, false)?;
                    self.write_reg(0, osz, 1, SCR_T2)?;
                    self.write_reg(r, osz, i.rex, SCR_T1)?;
                }
            }

            // CBW / CWDE / CDQE (98)
            0x98 => {
                match osz {
                    2 => {
                        self.code.sxtb(false, SCR_T1, gpr(0))?;
                        self.code.bfi(true, gpr(0), SCR_T1, 0, 16)?;
                    }
                    4 => {
                        self.code.sxth(false, gpr(0), gpr(0))?;
                    }
                    _ => {
                        self.code.sxtw(gpr(0), gpr(0))?;
                    }
                }
            }

            // CWD / CDQ / CQO (99)
            0x99 => {
                match osz {
                    2 => {
                        self.code.lsl_imm(false, SCR_T1, gpr(0), 16)?;
                        self.code.asr_imm(false, SCR_T1, SCR_T1, 31)?;
                        self.code.bfi(true, gpr(2), SCR_T1, 0, 16)?;
                    }
                    4 => {
                        self.code.asr_imm(false, gpr(2), gpr(0), 31)?;
                    }
                    _ => {
                        self.code.asr_imm(true, gpr(2), gpr(0), 63)?;
                    }
                }
            }

            // PUSHF / PUSHFD / PUSHFQ (9C)
            0x9c => {
                self.emit_pushf(i, guest_off, insn_nat_off, insn_cf_inv)?;
            }

            // SAHF (9E) / LAHF (9F)
            0x9e => {
                self.emit_sahf()?;
            }
            0x9f => {
                self.emit_lahf()?;
            }

            // MOV moffs (A0..A3)
            0xa0..=0xa3 => {
                if self.is_null_seg_default_ds(i.seg) {
                    return self.emit_null_seg_gp(guest_off, insn_nat_off, insn_cf_inv);
                }
                let is_write = i.op >= 0xa2;
                let seg = if self.bits32 {
                    match i.seg {
                        Seg::Fs => SEG_FS,
                        Seg::Gs => SEG_GS,
                        Seg::Ss => SEG_SS,
                        _ => SEG_DS,
                    }
                } else if matches!(i.seg, Seg::Ss) {
                    SEG_SS
                } else {
                    SEG_DS
                };
                if self.bits32 {
                    self.code.load_u32(SCR_ADDR, i.imm as u32)?;
                } else {
                    self.code.load_u64(SCR_ADDR, i.imm)?;
                }
                let base = self.apply_seg_base(
                    Some(SCR_ADDR),
                    i.seg,
                    bsize,
                    is_write,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                )?;
                let ea = EaMode::DirectImm { base, imm: 0 };
                if !is_write {
                    let comp = Self::completion_load(i.len, 0, false, bsize, bsize, false);
                    let direct_dst = bsize >= 4;
                    let rt = if direct_dst { gpr(0) } else { SCR_T1 };
                    self.emit_load_ea(
                        ea,
                        rt,
                        bsize,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        comp,
                    )?;
                    if !direct_dst {
                        self.write_reg(0, bsize, 1, SCR_T1)?;
                    }
                } else {
                    let comp = Self::completion_store(i.len, bsize);
                    self.emit_store_ea(
                        ea,
                        gpr(0),
                        bsize,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_NONE,
                        seg,
                        comp,
                    )?;
                }
            }

            // String ops: MOVS (A4/A5), CMPS (A6/A7), STOS (AA/AB), LODS (AC/AD), SCAS (AE/AF)
            0xa4..=0xa7 | 0xaa..=0xaf => {
                self.emit_string_op(i, bsize, guest_off, insn_nat_off)?;
            }

            // MOV r8, imm8 (B0..B7) / MOV r, imm (B8..BF)
            0xb0..=0xb7 => {
                let r = i.opreg();
                let imm8 = (i.imm & 0xff) as u32;
                if imm8 == 0 {
                    if is_high8(1, i.rex, r) {
                        self.code.bfi(true, gpr(r - 4), XZR, 8, 8)?;
                    } else {
                        self.code.bfi(true, gpr(r), XZR, 0, 8)?;
                    }
                } else {
                    self.code.load_u32(SCR_T1, imm8)?;
                    self.write_reg(r, 1, i.rex, SCR_T1)?;
                }
            }
            0xb8..=0xbf => {
                let r = i.opreg();
                let val = i.imm & size_mask(osz);
                if osz == 8 {
                    self.code.load_u64(gpr(r), val)?;
                } else if osz == 4 {
                    self.code.load_u32(gpr(r), val as u32)?;
                } else {
                    self.code.load_u32(SCR_T1, val as u32)?;
                    self.write_reg(r, 2, i.rex, SCR_T1)?;
                }
            }

            // MOV r/m, imm (C6 / C7 /0)
            0xc6 | 0xc7 => {
                let val = i.imm & size_mask(bsize);
                if i.mem() {
                    let ea = self.prepare_ea_store(i, bsize, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let rt = if val == 0 {
                        XZR
                    } else {
                        self.code.load_u64(SCR_T2, val)?;
                        SCR_T2
                    };
                    self.emit_mov_store(i, ea, rt, bsize, next_rip, guest_off, insn_nat_off, insn_cf_inv)?;
                } else {
                    if bsize >= 4 {
                        self.code.load_u64(gpr(i.rm), val)?;
                    } else {
                        self.code.load_u32(SCR_T1, val as u32)?;
                        self.write_reg(i.rm, bsize, i.rex, SCR_T1)?;
                    }
                }
            }

            // Shifts and rotates (C0, C1, D0..D3)
            0xc0 | 0xc1 | 0xd0..=0xd3 => {
                self.emit_shift_rotate(i, bsize, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // RET (C2 / C3)
            0xc2 | 0xc3 => {
                let ea = EaMode::DirectImm {
                    base: gpr(4),
                    imm: 0,
                };
                self.emit_load_ea(
                    ea,
                    SCR_T1,
                    psize,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                    kind::LOAD,
                    crate::code_object::INTENT_READ,
                    RMW_NONE,
                    SEG_SS,
                    NONE32,
                )?;
                if !self.bits32 {
                    self.emit_canonical_guard(SCR_T1, guest_off, insn_nat_off, insn_cf_inv)?;
                }
                let release = u64::from(psize) + if i.op == 0xc2 { i.imm & 0xffff } else { 0 };
                if release <= 4095 {
                    self.code.add_imm(pw, gpr(4), gpr(4), release as u16, false)?;
                } else {
                    self.code.load_u64(SCR_T3, release)?;
                    self.code.add_shifted(pw, gpr(4), gpr(4), SCR_T3, Shift::Lsl, 0)?;
                }
                self.ensure_cf_inverted(true)?;
                self.code.mov_reg(pw, 0, SCR_T1)?;
                self.dispatch_exit = self.code.b(0)?;
                return Ok(true);
            }

            // LEAVE (C9)
            0xc9 => {
                let ea = EaMode::DirectImm {
                    base: gpr(5),
                    imm: 0,
                };
                self.emit_load_ea(
                    ea,
                    SCR_T1,
                    psize,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                    kind::LOAD,
                    crate::code_object::INTENT_READ,
                    RMW_NONE,
                    SEG_SS,
                    NONE32,
                )?;
                self.code.add_imm(pw, gpr(4), gpr(5), u16::from(psize), false)?;
                self.code.mov_reg(pw, gpr(5), SCR_T1)?;
            }

            // XLAT (D7): AL = [seg : rBX + zero_ext(AL)]
            0xd7 => {
                if self.is_null_seg_default_ds(i.seg) {
                    return self.emit_null_seg_gp(guest_off, insn_nat_off, insn_cf_inv);
                }
                let seg = if self.bits32 {
                    match i.seg {
                        Seg::Fs => SEG_FS,
                        Seg::Gs => SEG_GS,
                        Seg::Ss => SEG_SS,
                        _ => SEG_DS,
                    }
                } else if matches!(i.seg, Seg::Ss) {
                    SEG_SS
                } else {
                    SEG_DS
                };
                self.code.uxtb(false, SCR_T3, gpr(0))?;
                self.code.add_shifted(pw, SCR_ADDR, gpr(3), SCR_T3, Shift::Lsl, 0)?;
                let base = self.apply_seg_base(
                    Some(SCR_ADDR),
                    i.seg,
                    1,
                    false,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                )?;
                self.emit_load_ea(
                    EaMode::DirectImm { base, imm: 0 },
                    SCR_T1,
                    1,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                    kind::LOAD,
                    INTENT_READ,
                    RMW_NONE,
                    seg,
                    NONE32,
                )?;
                self.code.bfi(true, gpr(0), SCR_T1, 0, 8)?;
            }

            // LOOPNE (E0), LOOPE (E1), LOOP (E2), JECXZ/JRCXZ (E3)
            0xe0..=0xe3 => {
                let target = self.wrap_rip(next_rip.wrapping_add(i.imm));
                let rcx = gpr(1);
                if self.valid_branch_target(target) {
                    if i.op != 0xe3 {
                        self.code.sub_imm(pw, rcx, rcx, 1, false)?;
                    }
                    match i.op {
                        0xe3 => {
                            let br = self.code.cbz(pw, rcx, 0)?;
                            self.push_exit_stub(br, target, ExitFlags::Ready)?;
                        }
                        0xe2 => {
                            let br = self.code.cbnz(pw, rcx, 0)?;
                            self.push_exit_stub(br, target, ExitFlags::Ready)?;
                        }
                        _ => {
                            let skip = self.code.cbz(pw, rcx, 0)?;
                            let cond = if i.op == 0xe1 { Cond::Eq } else { Cond::Ne };
                            let br = self.code.b_cond(cond, 0)?;
                            self.push_exit_stub(br, target, ExitFlags::Ready)?;
                            let after = self.code.offset();
                            self.code.patch_branch(skip, after)?;
                        }
                    }
                } else {
                    if self.pic {
                        self.pic_reach = true;
                        return Err(());
                    }
                    // Fault-class #GP(0) on a non-canonical taken target must leave RCX unmodified.
                    let cnt = if i.op != 0xe3 {
                        self.code.sub_imm(pw, SCR_T2, rcx, 1, false)?;
                        SCR_T2
                    } else {
                        rcx
                    };
                    let inv1 = match i.op {
                        0xe3 => self.code.cbnz(pw, cnt, 0)?,
                        _ => self.code.cbz(pw, cnt, 0)?,
                    };
                    let inv2 = match i.op {
                        0xe1 => Some(self.code.b_cond(Cond::Ne, 0)?),
                        0xe0 => Some(self.code.b_cond(Cond::Eq, 0)?),
                        _ => None,
                    };
                    self.mark_non_relocatable();
                    self.code.load_u64(SCR_T1, target)?;
                    let gbr = self.code.b(0)?;
                    self.push_cold(ColdStub::Guard {
                        branch_off: gbr,
                        site: self.guard_site(guest_off, insn_nat_off, self.cf_inv, SCR_T1),
                    })?;
                    let skip = self.code.offset();
                    self.code.patch_branch(inv1, skip)?;
                    if let Some(b2) = inv2 {
                        self.code.patch_branch(b2, skip)?;
                    }
                    if i.op != 0xe3 {
                        self.code.mov_reg(pw, rcx, SCR_T2)?;
                    }
                }
            }

            // CALL rel32 (E8)
            0xe8 => {
                let target = self.wrap_rip(next_rip.wrapping_add(i.imm));
                if self.valid_branch_target(target) {
                    self.load_rip_reloc(SCR_T2, next_rip)?;
                    self.emit_push_pre(SCR_T2, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.ensure_cf_inverted(true)?;
                    self.emit_link_point(target)?;
                } else {
                    if self.pic {
                        self.pic_reach = true;
                        return Err(());
                    }
                    self.mark_non_relocatable();
                    self.code.load_u64(SCR_T1, target)?;
                    let br = self.code.b(0)?;
                    self.push_cold(ColdStub::Guard {
                        branch_off: br,
                        site: self.guard_site(guest_off, insn_nat_off, insn_cf_inv, SCR_T1),
                    })?;
                }
                return Ok(true);
            }

            // JMP rel32 / rel8 (E9 / EB)
            0xe9 | 0xeb => {
                let target = self.wrap_rip(next_rip.wrapping_add(i.imm));
                if self.valid_branch_target(target) {
                    self.ensure_cf_inverted(true)?;
                    self.emit_link_point(target)?;
                } else {
                    if self.pic {
                        self.pic_reach = true;
                        return Err(());
                    }
                    self.mark_non_relocatable();
                    self.code.load_u64(SCR_T1, target)?;
                    let br = self.code.b(0)?;
                    self.push_cold(ColdStub::Guard {
                        branch_off: br,
                        site: self.guard_site(guest_off, insn_nat_off, insn_cf_inv, SCR_T1),
                    })?;
                }
                return Ok(true);
            }

            // CMC (F5), CLC (F8), STC (F9)
            0xf5 => {
                self.cf_inv = !self.cf_inv;
            }
            0xf8 => {
                if fl.need_cf() {
                    self.code.rmif(XZR, 63, 2)?;
                    self.cf_inv = false;
                }
            }
            0xf9 => {
                if fl.need_cf() {
                    self.code.rmif(XZR, 63, 2)?;
                    self.cf_inv = true;
                }
            }

            // CLD (FC), STD (FD)
            0xfc | 0xfd => {
                self.code.movz(false, SCR_ADDR, if i.op == 0xfd { 0xff } else { 1 }, 0)?;
                self.code.str_uimm(1, SCR_ADDR, STATE_REG, frame::DF)?;
            }

            // Group 3: F6 / F7 (/0 TEST, /2 NOT, /3 NEG, /4 MUL, /5 IMUL, /6 DIV, /7 IDIV)
            0xf6 | 0xf7 => {
                self.emit_group3(i, bsize, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // Group 4/5: FE / FF
            0xfe | 0xff => {
                return self.emit_fe_ff(i, bsize, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl);
            }

            // PREFETCH* / hint NOPs (0F 0D, 0F 18..1F)
            0x10d | 0x118..=0x11f => {}

            // Leaf SSE moves & bitwise XORs
            0x110 | 0x111 | 0x128 | 0x129 | 0x157 | 0x16e | 0x16f | 0x17e | 0x17f | 0x1d6 | 0x1ef => {
                self.emit_sse(i, guest_off, insn_nat_off, insn_cf_inv, next_rip)?;
            }

            // CMOVcc (0F 40..4F)
            0x140..=0x14f => {
                let cc = (i.op & 15) as u8;
                let src = if i.mem() {
                    let ea = self.prepare_ea(i, osz, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let seg = self.mem_segment(i);
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        osz,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                    SCR_T1
                } else {
                    self.reg_or_tmp(SCR_T1, i.rm, osz, i.rex, false)?
                };
                if cc == 10 || cc == 11 {
                    self.compute_pf_bit_in_t3()?;
                    let skip_br = if cc == 10 {
                        self.code.tbnz(SCR_T3, 0, 0)?
                    } else {
                        self.code.tbz(SCR_T3, 0, 0)?
                    };
                    self.write_reg(i.reg, osz, i.rex, src)?;
                    let after_br = if osz == 4 {
                        Some(self.code.b(0)?)
                    } else {
                        None
                    };
                    let skip_target = self.code.offset();
                    self.code.patch_branch(skip_br, skip_target)?;
                    if let Some(br) = after_br {
                        self.code.mov_reg(false, gpr(i.reg), gpr(i.reg))?;
                        let done = self.code.offset();
                        self.code.patch_branch(br, done)?;
                    }
                } else {
                    if cc == 6 || cc == 7 {
                        self.ensure_cf_inverted(true)?;
                    }
                    let cond = self.cond_a64(cc);
                    let dst = gpr(i.reg);
                    if osz == 8 {
                        self.code.csel(true, dst, src, dst, cond)?;
                    } else if osz == 4 {
                        self.code.csel(false, dst, src, dst, cond)?;
                    } else {
                        self.code.csel(false, SCR_T2, src, dst, cond)?;
                        self.code.bfi(true, dst, SCR_T2, 0, 16)?;
                    }
                }
            }

            // SETcc (0F 90..9F)
            0x190..=0x19f => {
                let cc = (i.op & 15) as u8;
                if i.mem() {
                    self.emit_cond_byte_no_nzcv(cc, SCR_T2)?;
                    let ea = self.prepare_ea(i, 1, next_rip, true, true, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let seg = self.mem_segment(i);
                    self.emit_store_ea(
                        ea,
                        SCR_T2,
                        1,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                } else {
                    self.emit_cond_byte_no_nzcv(cc, SCR_T2)?;
                    self.write_reg(i.rm, 1, i.rex, SCR_T2)?;
                }
            }

            // BT / BTS / BTR / BTC (0F A3 / AB / B3 / BB / BA)
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => {
                self.emit_bit_test(i, osz, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // SHLD / SHRD (0F A4 / A5 / AC / AD)
            0x1a4 | 0x1a5 | 0x1ac | 0x1ad => {
                self.emit_shld_shrd(i, osz, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // LFENCE / MFENCE / SFENCE (0F AE /5..7, reg-only)
            0x1ae => {
                match i.group() {
                    5 => {
                        self.code.dmb_ishld()?;
                    }
                    6 => {
                        self.code.dmb_ish()?;
                    }
                    7 => {
                        self.code.dmb_ishst()?;
                    }
                    _ => return Err(()),
                }
            }

            // CMPXCHG (0F B0 / B1)
            0x1b0 | 0x1b1 => {
                self.emit_cmpxchg(i, bsize, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // MOVZX / MOVSX (0F B6 / B7 / BE / BF)
            0x1b6 | 0x1b7 | 0x1be | 0x1bf => {
                let ssize = if i.op & 1 == 0 { 1 } else { 2 };
                let signed = i.op >= 0x1be;
                let seg = self.mem_segment(i);
                if !signed {
                    if i.mem() {
                        let ea = self.prepare_ea(i, ssize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                        let comp = Self::completion_load(i.len, i.reg, false, osz, ssize, false);
                        let direct_dst = osz >= 4;
                        let rt = if direct_dst { gpr(i.reg) } else { SCR_T1 };
                        self.emit_load_ea(
                            ea,
                            rt,
                            ssize,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::LOAD,
                            INTENT_READ,
                            RMW_NONE,
                            seg,
                            comp,
                        )?;
                        if !direct_dst {
                            self.write_reg(i.reg, osz, i.rex, SCR_T1)?;
                        }
                    } else {
                        let dst = if osz >= 4 { gpr(i.reg) } else { SCR_T2 };
                        if is_high8(ssize, i.rex, i.rm) {
                            self.code.ubfx(false, dst, gpr(i.rm - 4), 8, 8)?;
                        } else if ssize == 1 {
                            self.code.uxtb(false, dst, gpr(i.rm))?;
                        } else {
                            self.code.uxth(false, dst, gpr(i.rm))?;
                        }
                        if osz < 4 {
                            self.write_reg(i.reg, osz, i.rex, dst)?;
                        }
                    }
                } else {
                    let src = if i.mem() {
                        let ea = self.prepare_ea(i, ssize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                        let comp = Self::completion_load(i.len, i.reg, false, osz, ssize, true);
                        self.emit_load_ea(
                            ea,
                            SCR_T1,
                            ssize,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::LOAD,
                            INTENT_READ,
                            RMW_NONE,
                            seg,
                            comp,
                        )?;
                        SCR_T1
                    } else {
                        self.reg_or_tmp(SCR_T1, i.rm, ssize, i.rex, false)?
                    };
                    let dst = if osz >= 4 { gpr(i.reg) } else { SCR_T2 };
                    let w64 = osz == 8;
                    if ssize == 1 {
                        self.code.sxtb(w64, dst, src)?;
                    } else {
                        self.code.sxth(w64, dst, src)?;
                    }
                    if osz < 4 {
                        self.write_reg(i.reg, osz, i.rex, dst)?;
                    }
                }
            }

            // POPCNT (F3 0F B8)
            0x1b8 => {
                self.emit_popcnt(i, osz, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // BSF / BSR / TZCNT / LZCNT (0F BC / BD)
            0x1bc | 0x1bd => {
                self.emit_bit_scan(i, osz, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // XADD (0F C0 / C1)
            0x1c0 | 0x1c1 => {
                self.emit_xadd(i, bsize, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // MOVNTI (0F C3)
            0x1c3 => {
                let msize = if i.w() { 8u8 } else { 4u8 };
                let ea = self.prepare_ea_store(i, msize, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                self.emit_mov_store(i, ea, gpr(i.reg), msize, next_rip, guest_off, insn_nat_off, insn_cf_inv)?;
            }

            // CMPXCHG8B / CMPXCHG16B (0F C7 /1)
            0x1c7 => {
                self.emit_cmpxchg8b_16b(i, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl)?;
            }

            // BSWAP r32 / r64 (0F C8..CF)
            0x1c8..=0x1cf => {
                let r = i.opreg();
                self.code.rev(osz == 8, gpr(r), gpr(r))?;
            }

            _ => return Err(()),
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_alu_mem_dst(
        &mut self,
        alu: AluOp,
        i: &Insn,
        size: u8,
        rhs_is_reg: bool,
        imm_opt: Option<u64>,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        if i.lock {
            // LOCK {ADD, OR, AND, SUB, XOR} [mem], src
            let ea = self.prepare_ea(i, size, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
            let base = match ea {
                EaMode::DirectImm { base, .. } => base,
                EaMode::DirectIndex { .. } => unreachable!(),
            };
            if rhs_is_reg {
                self.read_reg(SCR_T3, i.reg, size, i.rex, size < 4)?;
            } else {
                self.code.load_u64(SCR_T3, imm_opt.unwrap())?;
            }
            let (aop, rs_reg) = match alu {
                AluOp::Add => (AtomicOp::Add, SCR_T3),
                AluOp::Sub => {
                    self.code.neg(wide(size), SCR_T1, SCR_T3)?;
                    (AtomicOp::Add, SCR_T1)
                }
                AluOp::And => {
                    self.code.mvn_reg(wide(size), SCR_T1, SCR_T3)?;
                    (AtomicOp::Clr, SCR_T1)
                }
                AluOp::Or => (AtomicOp::Set, SCR_T3),
                AluOp::Xor => (AtomicOp::Eor, SCR_T3),
                _ => return Err(()),
            };
            let nat_off = self.code.ld_atomic_al(aop, size, rs_reg, SCR_T2, base)?;
            self.push_site(Site {
                native_offset: nat_off,
                guest_offset: guest_off,
                guest_offset2: NONE32,
                insn_native_offset: insn_nat_off,
                imm: 0,
                kind: kind::ATOMIC,
                width: size,
                intent: crate::code_object::INTENT_WRITE,
                rmw: RMW_NONE,
                segment: seg,
                base_reg: base,
                index_reg: NO_REG,
                extend: EXT_NONE,
                shift: 0,
                writeback: WB_NONE,
                writeback_delta: 0,
                data_reg: [SCR_T2, rs_reg],
                data_class: CLASS_GPR,
                nzcv: 0,
                cf_inverted: insn_cf_inv as u8,
                flags_written_before: 0,
                ordering: ORD_PLAIN,
                completed_effects: EFFECTS_NONE,
                located: 1,
            })?;
            // Commit flags from `old` (`SCR_T2`) and `rhs` (`SCR_T3`).
            if fl.live_out != 0 {
                self.emit_alu_compute(alu, size, SCR_T2, SCR_T3, SCR_T1, fl)?;
            }
            return Ok(());
        }

        // Unlocked RMW or CMP [mem], rhs
        let ea = if alu.writes_dst() {
            self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?
        } else {
            self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?
        };
        let intent = if alu.writes_dst() {
            crate::code_object::INTENT_WRITE
        } else {
            crate::code_object::INTENT_READ
        };
        let rmw_load = if alu.writes_dst() { RMW_LOAD } else { RMW_NONE };
        self.emit_load_ea(
            ea,
            SCR_T1,
            size,
            guest_off,
            insn_nat_off,
            insn_cf_inv,
            kind::LOAD,
            intent,
            rmw_load,
            seg,
            NONE32,
        )?;
        if matches!(alu, AluOp::Cmp) && let Some(imm) = imm_opt {
            return self.emit_alu_imm(alu, size, SCR_T1, SCR_T2, imm, fl);
        }
        let rhs = if rhs_is_reg {
            self.reg_or_tmp(SCR_T3, i.reg, size, i.rex, size < 4)?
        } else {
            self.code.load_u64(SCR_T3, imm_opt.unwrap())?;
            SCR_T3
        };
        if alu.writes_dst() {
            self.emit_alu_value_only(alu, size, SCR_T1, rhs, SCR_T2)?;
            self.emit_store_ea_for_insn(
                i,
                ea,
                SCR_T2,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::STORE,
                RMW_STORE,
                seg,
                NONE32,
                false,
            )?;
            if fl.live_out != 0 {
                self.emit_alu_compute(alu, size, SCR_T1, rhs, SCR_T2, fl)?;
            }
        } else {
            self.emit_alu_compute(alu, size, SCR_T1, rhs, SCR_T2, fl)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_group3(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        match i.group() {
            0 | 1 => {
                // TEST r/m, imm
                let imm = i.imm & size_mask(size);
                let lhs = if i.mem() {
                    let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                    SCR_T1
                } else {
                    self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, false)?
                };
                self.emit_test_imm(size, lhs, imm, fl)?;
            }
            2 => {
                // NOT r/m (no flags)
                if i.mem() && i.lock {
                    let ea = self.prepare_ea(i, size, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let base = match ea {
                        EaMode::DirectImm { base, .. } => base,
                        EaMode::DirectIndex { .. } => unreachable!(),
                    };
                    self.code.movn(wide(size), SCR_T1, 0, 0)?;
                    let nat_off = self.code.ld_atomic_al(AtomicOp::Eor, size, SCR_T1, SCR_T2, base)?;
                    self.push_site(Site {
                        native_offset: nat_off,
                        guest_offset: guest_off,
                        guest_offset2: NONE32,
                        insn_native_offset: insn_nat_off,
                        imm: 0,
                        kind: kind::ATOMIC,
                        width: size,
                        intent: crate::code_object::INTENT_WRITE,
                        rmw: RMW_NONE,
                        segment: seg,
                        base_reg: base,
                        index_reg: NO_REG,
                        extend: EXT_NONE,
                        shift: 0,
                        writeback: WB_NONE,
                        writeback_delta: 0,
                        data_reg: [SCR_T2, SCR_T1],
                        data_class: CLASS_GPR,
                        nzcv: 0,
                        cf_inverted: insn_cf_inv as u8,
                        flags_written_before: 0,
                        ordering: ORD_PLAIN,
                        completed_effects: EFFECTS_NONE,
                        located: 1,
                    })?;
                } else if i.mem() {
                    let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_WRITE,
                        RMW_LOAD,
                        seg,
                        NONE32,
                    )?;
                    self.code.mvn_reg(wide(size), SCR_T2, SCR_T1)?;
                    self.emit_store_ea_for_insn(
                        i,
                        ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                        false,
                    )?;
                } else {
                    let src = self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, false)?;
                    self.code.mvn_reg(wide(size), SCR_T2, src)?;
                    self.write_reg(i.rm, size, i.rex, SCR_T2)?;
                }
            }
            3 => {
                // NEG r/m
                if i.mem() {
                    let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_WRITE,
                        RMW_LOAD,
                        seg,
                        NONE32,
                    )?;
                    self.code.neg(wide(size), SCR_T2, SCR_T1)?;
                    self.emit_store_ea_for_insn(
                        i,
                        ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                        false,
                    )?;
                    if fl.live_out != 0 {
                        self.emit_neg_flags(size, SCR_T1, SCR_T2, fl)?;
                    }
                } else {
                    let src = self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, size < 4)?;
                    let direct = size >= 4;
                    let res_out = if direct { gpr(i.rm) } else { SCR_T2 };
                    self.emit_neg_flags(size, src, res_out, fl)?;
                    if !direct {
                        self.write_reg(i.rm, size, i.rex, SCR_T2)?;
                    }
                }
            }
            4 | 5 => {
                // 1-op MUL / IMUL
                let signed = i.group() == 5;
                let src = if i.mem() {
                    let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                    SCR_T1
                } else {
                    self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, false)?
                };
                self.emit_mul_1op(signed, size, src, fl)?;
            }
            6 | 7 => {
                // 1-op DIV / IDIV
                self.emit_div(i, i.group() == 7, size, guest_off, insn_nat_off, insn_cf_inv, next_rip)?;
            }
            _ => return Err(()),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fe_ff(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<bool, ()> {
        let seg = self.mem_segment(i);
        let psize = self.ptr_size();
        let pw = self.ptr_wide();
        match i.group() {
            0 | 1 => {
                // INC / DEC
                let is_dec = i.group() == 1;
                if i.mem() && i.lock {
                    let ea = self.prepare_ea(i, size, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    let base = match ea {
                        EaMode::DirectImm { base, .. } => base,
                        EaMode::DirectIndex { .. } => unreachable!(),
                    };
                    if is_dec {
                        self.code.movn(wide(size), SCR_T1, 0, 0)?;
                    } else {
                        self.code.movz(wide(size), SCR_T1, 1, 0)?;
                    }
                    let nat_off = self
                        .code
                        .ld_atomic_al(AtomicOp::Add, size, SCR_T1, SCR_T2, base)?;
                    self.push_site(Site {
                        native_offset: nat_off,
                        guest_offset: guest_off,
                        guest_offset2: NONE32,
                        insn_native_offset: insn_nat_off,
                        imm: 0,
                        kind: kind::ATOMIC,
                        width: size,
                        intent: crate::code_object::INTENT_WRITE,
                        rmw: RMW_NONE,
                        segment: seg,
                        base_reg: base,
                        index_reg: NO_REG,
                        extend: EXT_NONE,
                        shift: 0,
                        writeback: WB_NONE,
                        writeback_delta: 0,
                        data_reg: [SCR_T2, SCR_T1],
                        data_class: CLASS_GPR,
                        nzcv: 0,
                        cf_inverted: insn_cf_inv as u8,
                        flags_written_before: 0,
                        ordering: ORD_PLAIN,
                        completed_effects: EFFECTS_NONE,
                        located: 1,
                    })?;
                    if fl.live_out != 0 {
                        self.emit_inc_dec_flags(is_dec, size, SCR_T2, SCR_T1, fl)?;
                    }
                } else if i.mem() {
                    let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_WRITE,
                        RMW_LOAD,
                        seg,
                        NONE32,
                    )?;
                    if is_dec {
                        self.code.sub_imm(wide(size), SCR_T2, SCR_T1, 1, false)?;
                    } else {
                        self.code.add_imm(wide(size), SCR_T2, SCR_T1, 1, false)?;
                    }
                    self.emit_store_ea_for_insn(
                        i,
                        ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                        false,
                    )?;
                    if fl.live_out != 0 {
                        self.emit_inc_dec_flags(is_dec, size, SCR_T1, SCR_T2, fl)?;
                    }
                } else {
                    let old = self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, size < 4)?;
                    let direct = size >= 4;
                    let res_out = if direct { gpr(i.rm) } else { SCR_T2 };
                    self.emit_inc_dec_flags(is_dec, size, old, res_out, fl)?;
                    if !direct {
                        self.write_reg(i.rm, size, i.rex, SCR_T2)?;
                    }
                }
                Ok(false)
            }
            2 | 4 => {
                // CALL r/m (2) / JMP r/m (4)
                if i.mem() {
                    let ea = self.prepare_ea(i, psize, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T1,
                        psize,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                } else {
                    self.code.mov_reg(pw, SCR_T1, gpr(i.rm))?;
                }
                if !self.bits32 {
                    self.emit_canonical_guard(SCR_T1, guest_off, insn_nat_off, insn_cf_inv)?;
                }
                if i.group() == 2 {
                    self.load_rip_reloc(SCR_T2, next_rip)?;
                    self.emit_push_pre(SCR_T2, guest_off, insn_nat_off, insn_cf_inv)?;
                }
                self.ensure_cf_inverted(true)?;
                self.code.mov_reg(pw, 0, SCR_T1)?;
                self.dispatch_exit = self.code.b(0)?;
                Ok(true)
            }
            6 => {
                // PUSH r/m
                let push_sz = if i.opsize && !i.w() { 2 } else { psize };
                if i.mem() {
                    let ea = self.prepare_ea(i, push_sz, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea(
                        ea,
                        SCR_T2,
                        push_sz,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        crate::code_object::INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                    )?;
                } else {
                    self.read_reg(SCR_T2, i.rm, push_sz, i.rex, false)?;
                }
                if push_sz == psize {
                    self.emit_push_pre(SCR_T2, guest_off, insn_nat_off, insn_cf_inv)?;
                } else {
                    let need_split = !self.is_aligned(4);
                    self.code.sub_imm(pw, SCR_ADDR, gpr(4), u16::from(push_sz), false)?;
                    let push_ea = EaMode::DirectImm {
                        base: SCR_ADDR,
                        imm: 0,
                    };
                    self.emit_store_ea_raw(
                        push_ea,
                        SCR_T2,
                        push_sz,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::PUSH,
                        RMW_NONE,
                        SEG_SS,
                        NONE32,
                        false,
                        need_split,
                    )?;
                    self.code.mov_reg(pw, gpr(4), SCR_ADDR)?;
                }
                Ok(false)
            }
            _ => Err(()),
        }
    }

    fn emit_canonical_guard(
        &mut self,
        target_reg: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<(), ()> {
        self.code.sbfx(true, 0, target_reg, 0, 48)?;
        self.code.eor_shifted(true, 0, 0, target_reg, Shift::Lsl, 0)?;
        let br = self.code.cbnz(true, 0, 0)?;
        self.push_cold(ColdStub::Guard {
            branch_off: br,
            site: self.guard_site(guest_off, insn_nat_off, insn_cf_inv, target_reg),
        })
    }

    const fn guard_site(
        &self,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        target_reg: u8,
    ) -> Site {
        Site {
            native_offset: 0,
            guest_offset: guest_off,
            guest_offset2: NONE32,
            insn_native_offset: insn_nat_off,
            imm: 0,
            kind: kind::GUARD,
            width: 0,
            intent: crate::code_object::INTENT_READ,
            rmw: RMW_NONE,
            segment: SEG_DS,
            base_reg: target_reg,
            index_reg: NO_REG,
            extend: EXT_NONE,
            shift: 0,
            writeback: WB_NONE,
            writeback_delta: 0,
            data_reg: [0, 0],
            data_class: CLASS_GPR,
            nzcv: 0,
            cf_inverted: insn_cf_inv as u8,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        }
    }

    // ---- IMUL / MUL ----

    fn emit_imul_2op(
        &mut self,
        size: u8,
        lhs: u8,
        rhs: u8,
        dst_reg: u8,
        rex: u8,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let need_ov = fl.need_cf() || fl.need_of();
        let need_zf_sf = fl.need_zf_or_sf();
        match size {
            2 => {
                self.code.sxth(true, SCR_T4, lhs)?;
                self.code.sxth(true, SCR_T3, rhs)?;
                self.code.mul(true, SCR_T2, SCR_T4, SCR_T3)?;
                if need_ov {
                    self.code.cmp_ext(true, SCR_T2, SCR_T2, Extend::Sxth, 0)?;
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.lsl_imm(false, SCR_T3, SCR_T2, 16)?;
                    self.code.tst_shifted(false, SCR_T3, SCR_T3, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
            }
            4 => {
                self.code.sxtw(SCR_T4, lhs)?;
                self.code.sxtw(SCR_T3, rhs)?;
                self.code.mul(true, SCR_T2, SCR_T4, SCR_T3)?;
                if need_ov {
                    self.code.cmp_ext(true, SCR_T2, SCR_T2, Extend::Sxtw, 0)?;
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.tst_shifted(false, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
            }
            _ => {
                if need_ov {
                    self.code.smulh(SCR_T4, lhs, rhs)?;
                    self.code.mul(true, SCR_T2, lhs, rhs)?;
                    self.code.cmp_shifted(true, SCR_T4, SCR_T2, Shift::Asr, 63)?;
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                    self.code.tst_shifted(true, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                    self.code.rmif(SCR_T4, 0, 3)?;
                } else {
                    self.code.mul(true, SCR_T2, lhs, rhs)?;
                    if need_zf_sf {
                        self.code.tst_shifted(true, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                        self.cf_inv = false;
                    }
                }
            }
        }
        self.emit_pf_af_logic(fl, SCR_T2)?;
        self.write_reg(dst_reg, size, rex, SCR_T2)?;
        Ok(())
    }

    fn emit_mul_1op(&mut self, signed: bool, size: u8, src: u8, fl: FlagInfo) -> Result<(), ()> {
        let need_ov = fl.need_cf() || fl.need_of();
        let need_zf_sf = fl.need_zf_or_sf();
        let rax = gpr(0);
        let rdx = gpr(2);
        match size {
            1 => {
                if signed {
                    self.code.sxtb(true, SCR_T4, rax)?;
                    self.code.sxtb(true, SCR_T3, src)?;
                } else {
                    self.code.uxtb(false, SCR_T4, rax)?;
                    self.code.uxtb(false, SCR_T3, src)?;
                }
                self.code.mul(false, SCR_T2, SCR_T4, SCR_T3)?;
                if need_ov {
                    if signed {
                        self.code.cmp_ext(false, SCR_T2, SCR_T2, Extend::Sxtb, 0)?;
                    } else {
                        self.code.lsr_imm(false, SCR_T4, SCR_T2, 8)?;
                        self.code.cmp_imm(false, SCR_T4, 0, false)?;
                    }
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.lsl_imm(false, SCR_T3, SCR_T2, 24)?;
                    self.code.tst_shifted(false, SCR_T3, SCR_T3, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
                self.emit_pf_af_logic(fl, SCR_T2)?;
                self.code.bfi(true, rax, SCR_T2, 0, 16)?;
            }
            2 => {
                if signed {
                    self.code.sxth(true, SCR_T4, rax)?;
                    self.code.sxth(true, SCR_T3, src)?;
                } else {
                    self.code.uxth(false, SCR_T4, rax)?;
                    self.code.uxth(false, SCR_T3, src)?;
                }
                self.code.mul(true, SCR_T2, SCR_T4, SCR_T3)?;
                if need_ov {
                    if signed {
                        self.code.cmp_ext(true, SCR_T2, SCR_T2, Extend::Sxth, 0)?;
                    } else {
                        self.code.lsr_imm(false, SCR_T4, SCR_T2, 16)?;
                        self.code.cmp_imm(false, SCR_T4, 0, false)?;
                    }
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.lsl_imm(false, SCR_T3, SCR_T2, 16)?;
                    self.code.tst_shifted(false, SCR_T3, SCR_T3, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
                self.emit_pf_af_logic(fl, SCR_T2)?;
                self.code.bfi(true, rax, SCR_T2, 0, 16)?;
                self.code.lsr_imm(false, SCR_T3, SCR_T2, 16)?;
                self.code.bfi(true, rdx, SCR_T3, 0, 16)?;
            }
            4 => {
                if signed {
                    self.code.sxtw(SCR_T4, rax)?;
                    self.code.sxtw(SCR_T3, src)?;
                } else {
                    self.code.mov_reg(false, SCR_T4, rax)?;
                    self.code.mov_reg(false, SCR_T3, src)?;
                }
                self.code.mul(true, SCR_T2, SCR_T4, SCR_T3)?;
                if need_ov {
                    if signed {
                        self.code.cmp_ext(true, SCR_T2, SCR_T2, Extend::Sxtw, 0)?;
                    } else {
                        self.code.lsr_imm(true, SCR_T4, SCR_T2, 32)?;
                        self.code.cmp_imm(true, SCR_T4, 0, false)?;
                    }
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.tst_shifted(false, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
                self.emit_pf_af_logic(fl, SCR_T2)?;
                self.code.mov_reg(false, rax, SCR_T2)?;
                self.code.lsr_imm(true, rdx, SCR_T2, 32)?;
            }
            _ => {
                if signed {
                    self.code.smulh(SCR_T3, rax, src)?;
                } else {
                    self.code.umulh(SCR_T3, rax, src)?;
                }
                self.code.mul(true, SCR_T2, rax, src)?;
                if need_ov {
                    if signed {
                        self.code.cmp_shifted(true, SCR_T3, SCR_T2, Shift::Asr, 63)?;
                    } else {
                        self.code.cmp_imm(true, SCR_T3, 0, false)?;
                    }
                    self.code.cset(false, SCR_T4, Cond::Ne)?;
                }
                if need_zf_sf || need_ov {
                    self.code.tst_shifted(true, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                    self.cf_inv = false;
                    if need_ov {
                        self.code.orr_shifted(false, SCR_T4, SCR_T4, SCR_T4, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T4, 0, 3)?;
                    }
                }
                self.emit_pf_af_logic(fl, SCR_T2)?;
                self.code.mov_reg(true, rax, SCR_T2)?;
                self.code.mov_reg(true, rdx, SCR_T3)?;
            }
        }
        Ok(())
    }

    // ---- Shifts & Rotates ----

    /// Constant-count register shifts and rotates, optionally reading a folded MOV.
    fn emit_wide_shift(&mut self, i: &Insn, size: u8, src: u8, fl: FlagInfo) -> Result<(), ()> {
        let count = if i.op == 0xd1 { 1 } else { i.imm as u32 & if size == 8 { 63 } else { 31 } };
        let dst = gpr(i.rm);
        if count == 0 {
            // Even a masked zero count clears the high half of a 32-bit destination.
            return self.write_reg(i.rm, size, i.rex, src);
        }
        // Rotates compute flags from the result alone. Shifts may still need the input.
        let g = i.group();
        let res = if src == dst && g >= 4 && fl.need_nzcv() { SCR_T2 } else { dst };
        self.emit_shift_const_val(g, size, count, src, res)?;
        if fl.live_out != 0 {
            self.emit_shift_const_flags(g, size, count, src, res, fl)?;
        }
        if res != dst {
            self.code.mov_reg(wide(size), dst, res)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_shift_rotate(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let g = i.group();
        if matches!(g, 2 | 3) {
            return self.emit_rcl_rcr(i, g == 3, size, guest_off, insn_nat_off, insn_cf_inv, next_rip, fl);
        }
        let seg = self.mem_segment(i);
        let cmask: u32 = if size == 8 { 63 } else { 31 };
        let by_cl = matches!(i.op, 0xd2 | 0xd3);
        if !by_cl && !i.mem() && size >= 4 {
            return self.emit_wide_shift(i, size, gpr(i.rm), fl);
        }
        let const_cnt = if by_cl {
            0
        } else if matches!(i.op, 0xd0 | 0xd1) {
            1
        } else {
            (i.imm as u32) & cmask
        };

        // Read destination (memory or register) into SCR_T1 before checking count == 0
        // because RMW memory still faults on read-only/unmapped pages when count == 0.
        let mem_ea = if i.mem() {
            let ea = self.prepare_ea_store(i, size, next_rip, !by_cl, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_WRITE,
                RMW_LOAD,
                seg,
                NONE32,
            )?;
            Some(ea)
        } else {
            self.read_reg(SCR_T1, i.rm, size, i.rex, size < 4)?;
            None
        };

        if !by_cl {
            if const_cnt == 0 {
                if let Some(ea) = mem_ea {
                    self.emit_store_ea_for_insn(
                        i,
                        ea,
                        SCR_T1,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                        false,
                    )?;
                } else if size == 4 {
                    self.write_reg(i.rm, size, i.rex, SCR_T1)?;
                }
                return Ok(());
            }
            self.emit_shift_const_val(g, size, const_cnt, SCR_T1, SCR_T2)?;
            if let Some(ea) = mem_ea {
                self.emit_store_ea_for_insn(
                    i,
                    ea,
                    SCR_T2,
                    size,
                    guest_off,
                    insn_nat_off,
                    insn_cf_inv,
                    kind::STORE,
                    RMW_STORE,
                    seg,
                    NONE32,
                    false,
                )?;
                if fl.live_out != 0 {
                    self.emit_shift_const_flags(g, size, const_cnt, SCR_T1, SCR_T2, fl)?;
                }
            } else {
                if fl.live_out != 0 {
                    self.emit_shift_const_flags(g, size, const_cnt, SCR_T1, SCR_T2, fl)?;
                }
                self.write_reg(i.rm, size, i.rex, SCR_T2)?;
            }
            return Ok(());
        }

        // Dynamic CL count: compute masked count in w1 (x1 is free scratch; cl is RCX = gpr(1),
        // and emit_store_ea clobbers w0 during size > 1 page-split checks).
        // If memory, compute value and store first (commit-after-memory), then update flags if w1 != 0.
        self.code.and_imm(false, 1, gpr(1), u64::from(cmask))?;
        self.emit_shift_cl_val(g, size, SCR_T1, 1, SCR_T2)?;

        if let Some(ea) = mem_ea {
            self.emit_store_ea_for_insn(
                i,
                ea,
                SCR_T2,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::STORE,
                RMW_STORE,
                seg,
                NONE32,
                false,
            )?;
        }

        if fl.live_out != 0 {
            // Ensure consistent cf_inv across both `w1 == 0` and `w1 != 0` paths!
            if fl.need_cf() {
                self.ensure_cf_inverted(false)?;
            }
            let skip_br = self.code.cbz(false, 1, 0)?;
            self.emit_shift_cl_flags(g, size, SCR_T1, 1, SCR_T2, fl)?;
            if !fl.need_cf() {
                self.cf_inv = false;
            }
            let end_lbl = self.code.offset();
            self.code.patch_branch(skip_br, end_lbl)?;
        }

        if mem_ea.is_none() {
            self.write_reg(i.rm, size, i.rex, SCR_T2)?;
        }
        Ok(())
    }

    fn emit_shift_const_val(&mut self, g: u8, size: u8, n: u32, src: u8, dst: u8) -> Result<(), ()> {
        let bits = u32::from(size) * 8;
        let w = wide(size);
        match g {
            0 | 1 => {
                // ROL / ROR
                let k = n % bits;
                if k == 0 {
                    self.code.mov_reg(w, dst, src)?;
                } else if size >= 4 {
                    let ror_k = if g == 0 { bits - k } else { k };
                    self.code.rorv_or_ext(w, dst, src, ror_k as u8)?;
                } else {
                    let rk = if g == 0 { bits - k } else { k };
                    self.code.lsr_imm(false, SCR_T3, src, rk as u8)?;
                    self.code.lsl_imm(false, SCR_T4, src, (bits - rk) as u8)?;
                    self.code.orr_shifted(false, dst, SCR_T3, SCR_T4, Shift::Lsl, 0)?;
                    if size == 1 {
                        self.code.uxtb(false, dst, dst)?;
                    } else {
                        self.code.uxth(false, dst, dst)?;
                    }
                }
            }
            4 | 6 => {
                // SHL
                if n >= bits {
                    self.code.movz(false, dst, 0, 0)?;
                } else {
                    self.code.lsl_imm(w, dst, src, n as u8)?;
                    if size == 1 {
                        self.code.uxtb(false, dst, dst)?;
                    } else if size == 2 {
                        self.code.uxth(false, dst, dst)?;
                    }
                }
            }
            5 => {
                // SHR
                if n >= bits {
                    self.code.movz(false, dst, 0, 0)?;
                } else {
                    self.code.lsr_imm(w, dst, src, n as u8)?;
                }
            }
            _ => {
                // SAR
                match size {
                    1 => {
                        self.code.sxtb(true, SCR_T4, src)?;
                        self.code.asr_imm(true, dst, SCR_T4, n as u8)?;
                        self.code.uxtb(false, dst, dst)?;
                    }
                    2 => {
                        self.code.sxth(true, SCR_T4, src)?;
                        self.code.asr_imm(true, dst, SCR_T4, n as u8)?;
                        self.code.uxth(false, dst, dst)?;
                    }
                    _ => {
                        self.code.asr_imm(w, dst, src, n as u8)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_shift_const_flags(
        &mut self,
        g: u8,
        size: u8,
        n: u32,
        src: u8,
        res: u8,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let bits = u32::from(size) * 8;
        let w = wide(size);
        let sh = shift_amt(size);
        match g {
            0 => {
                // ROL: CF = r & 1, OF = msb(r) ^ CF; N, Z, PF, AF unchanged.
                if fl.need_cf() {
                    self.code.rmif(res, 63, 2)?;
                    self.cf_inv = false;
                }
                if fl.need_of() {
                    self.code.eor_shifted(w, SCR_T4, res, res, Shift::Lsr, (bits - 1) as u8)?;
                    self.code.rmif(SCR_T4, 0, 1)?;
                }
            }
            1 => {
                // ROR: CF = msb(r), OF = msb(r) ^ bit(bits-2)(r); N, Z, PF, AF unchanged.
                if fl.need_cf() {
                    self.code.rmif(res, (bits - 2) as u8, 2)?;
                    self.cf_inv = false;
                }
                if fl.need_of() {
                    self.code.eor_shifted(w, SCR_T4, res, res, Shift::Lsl, 1)?;
                    self.code.rmif(SCR_T4, (bits - 1) as u8, 1)?;
                }
            }
            4 | 6 => {
                // SHL
                if n > bits {
                    if fl.need_nzcv() {
                        self.code.tst_shifted(false, XZR, XZR, Shift::Lsl, 0)?;
                        self.cf_inv = false;
                    }
                } else if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, src, (sh as u32 + n - 1) as u8)?;
                        self.code.adds_shifted(false, XZR, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    } else if n == 1 {
                        self.code.adds_shifted(w, XZR, src, src, Shift::Lsl, 0)?;
                    } else {
                        self.code.lsl_imm(w, SCR_T4, src, (n - 1) as u8)?;
                        self.code.adds_shifted(w, XZR, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    }
                    self.cf_inv = false;
                }
                self.emit_pf_af_logic(fl, res)?;
            }
            5 => {
                // SHR
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, res, sh)?;
                        self.code.tst_shifted(false, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    } else {
                        self.code.tst_shifted(w, res, res, Shift::Lsl, 0)?;
                    }
                    self.cf_inv = false;
                    if fl.need_cf() && n <= bits {
                        self.code.rmif(src, (n.wrapping_sub(2) & 63) as u8, 2)?;
                    }
                    if fl.need_of() {
                        self.code.rmif(src, (bits - 1) as u8, 1)?;
                    }
                }
                self.emit_pf_af_logic(fl, res)?;
            }
            _ => {
                // SAR
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, res, sh)?;
                        self.code.tst_shifted(false, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    } else {
                        self.code.tst_shifted(w, res, res, Shift::Lsl, 0)?;
                    }
                    self.cf_inv = false;
                    if fl.need_cf() {
                        if size < 4 {
                            self.code.sxtb_or_h(size, SCR_T4, src)?;
                            self.code.asr_imm(true, SCR_T4, SCR_T4, (n - 1) as u8)?;
                            self.code.rmif(SCR_T4, 63, 2)?;
                        } else {
                            self.code.asr_imm(w, SCR_T4, src, (n - 1) as u8)?;
                            self.code.rmif(SCR_T4, 63, 2)?;
                        }
                    }
                }
                self.emit_pf_af_logic(fl, res)?;
            }
        }
        Ok(())
    }

    fn emit_shift_cl_val(&mut self, g: u8, size: u8, src: u8, cnt: u8, dst: u8) -> Result<(), ()> {
        let w = wide(size);
        match g {
            0 | 1 => {
                // ROL / ROR
                if size == 1 {
                    self.code.orr_shifted(false, SCR_T3, src, src, Shift::Lsl, 8)?;
                    self.code.orr_shifted(false, SCR_T3, SCR_T3, SCR_T3, Shift::Lsl, 16)?;
                    if g == 0 {
                        self.code.neg(false, SCR_T4, cnt)?;
                        self.code.rorv(false, dst, SCR_T3, SCR_T4)?;
                    } else {
                        self.code.rorv(false, dst, SCR_T3, cnt)?;
                    }
                    self.code.uxtb(false, dst, dst)?;
                } else if size == 2 {
                    self.code.orr_shifted(false, SCR_T3, src, src, Shift::Lsl, 16)?;
                    if g == 0 {
                        self.code.neg(false, SCR_T4, cnt)?;
                        self.code.rorv(false, dst, SCR_T3, SCR_T4)?;
                    } else {
                        self.code.rorv(false, dst, SCR_T3, cnt)?;
                    }
                    self.code.uxth(false, dst, dst)?;
                } else if g == 0 {
                    self.code.neg(w, SCR_T4, cnt)?;
                    self.code.rorv(w, dst, src, SCR_T4)?;
                } else {
                    self.code.rorv(w, dst, src, cnt)?;
                }
            }
            4 | 6 => {
                // SHL (note: if size < 4 and cnt >= bits, ARM lslv uses cnt & 31 so shifting > bits can leave high bits in 32-bit, which uxth/uxtb clears; wait: cnt=32 is already masked to 0!)
                self.code.lslv(w, dst, src, cnt)?;
                if size == 1 {
                    self.code.uxtb(false, dst, dst)?;
                } else if size == 2 {
                    self.code.uxth(false, dst, dst)?;
                }
            }
            5 => {
                // SHR (`src` is already zero-extended from `size`, so `lsrv` shifts zeros in even for cnt >= bits!)
                self.code.lsrv(w, dst, src, cnt)?;
            }
            _ => {
                // SAR
                match size {
                    1 => {
                        self.code.sxtb(true, SCR_T4, src)?;
                        self.code.asrv(true, dst, SCR_T4, cnt)?;
                        self.code.uxtb(false, dst, dst)?;
                    }
                    2 => {
                        self.code.sxth(true, SCR_T4, src)?;
                        self.code.asrv(true, dst, SCR_T4, cnt)?;
                        self.code.uxth(false, dst, dst)?;
                    }
                    _ => {
                        self.code.asrv(w, dst, src, cnt)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_shift_cl_flags(
        &mut self,
        g: u8,
        size: u8,
        src: u8,
        cnt: u8,
        res: u8,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let bits = u32::from(size) * 8;
        let w = wide(size);
        let sh = shift_amt(size);
        match g {
            0 => {
                if fl.need_cf() {
                    self.code.rmif(res, 63, 2)?;
                }
                if fl.need_of() {
                    self.code.eor_shifted(w, SCR_T4, res, res, Shift::Lsr, (bits - 1) as u8)?;
                    self.code.rmif(SCR_T4, 0, 1)?;
                }
            }
            1 => {
                if fl.need_cf() {
                    self.code.rmif(res, (bits - 2) as u8, 2)?;
                }
                if fl.need_of() {
                    self.code.eor_shifted(w, SCR_T4, res, res, Shift::Lsl, 1)?;
                    self.code.rmif(SCR_T4, (bits - 1) as u8, 1)?;
                }
            }
            4 | 6 => {
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.cmp_imm(false, cnt, bits as u16, false)?;
                        let le_br = self.code.b_cond(Cond::Ls, 0)?;
                        self.code.tst_shifted(false, XZR, XZR, Shift::Lsl, 0)?;
                        let done_br = self.code.b(0)?;
                        let le_lbl = self.code.offset();
                        self.code.patch_branch(le_br, le_lbl)?;
                        self.code.sub_imm(false, SCR_T3, cnt, 1, false)?;
                        self.code.lsl_imm(false, SCR_T4, src, sh)?;
                        self.code.lslv(false, SCR_T4, SCR_T4, SCR_T3)?;
                        self.code.adds_shifted(false, XZR, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                        let done_lbl = self.code.offset();
                        self.code.patch_branch(done_br, done_lbl)?;
                    } else {
                        self.code.sub_imm(false, SCR_T3, cnt, 1, false)?;
                        self.code.lslv(w, SCR_T4, src, SCR_T3)?;
                        self.code.adds_shifted(w, XZR, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    }
                }
                self.emit_pf_af_logic(fl, res)?;
            }
            5 => {
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, res, sh)?;
                        self.code.tst_shifted(false, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    } else {
                        self.code.tst_shifted(w, res, res, Shift::Lsl, 0)?;
                    }
                    if fl.need_cf() {
                        self.code.sub_imm(false, SCR_T3, cnt, 1, false)?;
                        self.code.lsrv(w, SCR_T4, src, SCR_T3)?;
                        self.code.rmif(SCR_T4, 63, 2)?;
                    }
                    if fl.need_of() {
                        self.code.rmif(src, (bits - 1) as u8, 1)?;
                    }
                }
                self.emit_pf_af_logic(fl, res)?;
            }
            _ => {
                if fl.need_nzcv() {
                    if size < 4 {
                        self.code.lsl_imm(false, SCR_T4, res, sh)?;
                        self.code.tst_shifted(false, SCR_T4, SCR_T4, Shift::Lsl, 0)?;
                    } else {
                        self.code.tst_shifted(w, res, res, Shift::Lsl, 0)?;
                    }
                    if fl.need_cf() {
                        self.code.sub_imm(false, SCR_T3, cnt, 1, false)?;
                        if size < 4 {
                            self.code.sxtb_or_h(size, SCR_T4, src)?;
                            self.code.asrv(true, SCR_T4, SCR_T4, SCR_T3)?;
                        } else {
                            self.code.asrv(w, SCR_T4, src, SCR_T3)?;
                        }
                        self.code.rmif(SCR_T4, 63, 2)?;
                    }
                }
                self.emit_pf_af_logic(fl, res)?;
            }
        }
        Ok(())
    }

    // ---- Bit Test / Modify (BT / BTS / BTR / BTC) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_bit_test(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let kind_op = match i.op {
            0x1a3 => 0,
            0x1ab => 1,
            0x1b3 => 2,
            0x1bb => 3,
            _ => i.group() - 4,
        };
        let bits = u32::from(size) * 8;
        let bit_mask_bits = u64::from(bits - 1);
        let seg = self.mem_segment(i);
        let is_imm = i.op == 0x1ba;

        if i.mem() {
            let writes = kind_op != 0;
            // Compute base offset first, add bit-index word offset if non-immediate, then apply FS/GS base & limit check.
            let mut ea_base = self.compute_ea_raw(i, next_rip, 0, None)?;
            if !is_imm {
                let pw = self.ptr_wide();
                if ea_base != SCR_ADDR {
                    self.code.mov_reg(pw, SCR_ADDR, ea_base)?;
                    ea_base = SCR_ADDR;
                }
                let sh = bits.trailing_zeros() as u8;
                let reg_r = gpr(i.reg);
                match size {
                    2 => {
                        self.code.sxth(true, SCR_T3, reg_r)?;
                    }
                    4 => {
                        self.code.sxtw(SCR_T3, reg_r)?;
                    }
                    _ => {
                        self.code.mov_reg(true, SCR_T3, reg_r)?;
                    }
                }
                self.code.asr_imm(true, SCR_T3, SCR_T3, sh)?;
                self.code
                    .add_shifted(pw, SCR_ADDR, SCR_ADDR, SCR_T3, Shift::Lsl, sh - 3)?;
            }
            ea_base = self.apply_seg_base(
                Some(ea_base),
                i.seg,
                size,
                writes,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
            )?;

            if i.lock {
                if is_imm {
                    let bit_imm = 1u64 << ((i.imm as u32) & (bits - 1));
                    self.code.load_u64(SCR_T1, bit_imm)?;
                } else {
                    self.code.and_imm(false, SCR_T4, gpr(i.reg), bit_mask_bits)?;
                    self.code.movz(true, SCR_T1, 1, 0)?;
                    self.code.lslv(wide(size), SCR_T1, SCR_T1, SCR_T4)?;
                }
                let aop = match kind_op {
                    1 => AtomicOp::Set,
                    2 => AtomicOp::Clr,
                    _ => AtomicOp::Eor,
                };
                let nat_off = self.code.ld_atomic_al(aop, size, SCR_T1, SCR_T2, ea_base)?;
                self.push_site(Site {
                    native_offset: nat_off,
                    guest_offset: guest_off,
                    guest_offset2: NONE32,
                    insn_native_offset: insn_nat_off,
                    imm: 0,
                    kind: kind::ATOMIC,
                    width: size,
                    intent: crate::code_object::INTENT_WRITE,
                    rmw: RMW_NONE,
                    segment: seg,
                    base_reg: ea_base,
                    index_reg: NO_REG,
                    extend: EXT_NONE,
                    shift: 0,
                    writeback: WB_NONE,
                    writeback_delta: 0,
                    data_reg: [SCR_T2, SCR_T1],
                    data_class: CLASS_GPR,
                    nzcv: 0,
                    cf_inverted: insn_cf_inv as u8,
                    flags_written_before: 0,
                    ordering: ORD_PLAIN,
                    completed_effects: EFFECTS_NONE,
                    located: 1,
                })?;
                if fl.need_cf() {
                    if is_imm {
                        self.code.rmif(SCR_T2, (((i.imm as u32) & (bits - 1)).wrapping_sub(1) & 63) as u8, 2)?;
                    } else {
                        self.code.lsrv(wide(size), SCR_T3, SCR_T2, SCR_T4)?;
                        self.code.rmif(SCR_T3, 63, 2)?;
                    }
                    self.cf_inv = false;
                }
                return Ok(());
            }

            // Unlocked BT / BTS / BTR / BTC [mem]
            let ea = EaMode::DirectImm {
                base: ea_base,
                imm: 0,
            };
            let writes = kind_op != 0;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                if writes {
                    crate::code_object::INTENT_WRITE
                } else {
                    crate::code_object::INTENT_READ
                },
                if writes { RMW_LOAD } else { RMW_NONE },
                seg,
                NONE32,
            )?;
            if is_imm {
                let bpos = (i.imm as u32) & (bits - 1);
                if writes {
                    self.code.load_u64(SCR_T3, 1u64 << bpos)?;
                    self.emit_bit_modify(kind_op, size, SCR_T1, SCR_T3, SCR_T2)?;
                    self.emit_store_ea(
                        ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                    )?;
                }
                if fl.need_cf() {
                    self.code.rmif(SCR_T1, (bpos.wrapping_sub(1) & 63) as u8, 2)?;
                    self.cf_inv = false;
                }
            } else {
                self.code.and_imm(false, SCR_T4, gpr(i.reg), bit_mask_bits)?;
                if writes {
                    self.code.movz(true, SCR_T3, 1, 0)?;
                    self.code.lslv(wide(size), SCR_T3, SCR_T3, SCR_T4)?;
                    self.emit_bit_modify(kind_op, size, SCR_T1, SCR_T3, SCR_T2)?;
                    self.emit_store_ea(
                        ea,
                        SCR_T2,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_STORE,
                        seg,
                        NONE32,
                    )?;
                }
                if fl.need_cf() {
                    self.code.lsrv(wide(size), SCR_T3, SCR_T1, SCR_T4)?;
                    self.code.rmif(SCR_T3, 63, 2)?;
                    self.cf_inv = false;
                }
            }
            return Ok(());
        }

        // Register destination
        self.read_reg(SCR_T1, i.rm, size, i.rex, false)?;
        if is_imm {
            let bpos = (i.imm as u32) & (bits - 1);
            if fl.need_cf() {
                self.code.rmif(SCR_T1, (bpos.wrapping_sub(1) & 63) as u8, 2)?;
                self.cf_inv = false;
            }
            if kind_op != 0 {
                self.code.load_u64(SCR_T3, 1u64 << bpos)?;
                self.emit_bit_modify(kind_op, size, SCR_T1, SCR_T3, SCR_T2)?;
                self.write_reg(i.rm, size, i.rex, SCR_T2)?;
            }
        } else {
            self.code.and_imm(false, SCR_T4, gpr(i.reg), bit_mask_bits)?;
            if fl.need_cf() {
                self.code.lsrv(wide(size), SCR_T3, SCR_T1, SCR_T4)?;
                self.code.rmif(SCR_T3, 63, 2)?;
                self.cf_inv = false;
            }
            if kind_op != 0 {
                self.code.movz(true, SCR_T3, 1, 0)?;
                self.code.lslv(wide(size), SCR_T3, SCR_T3, SCR_T4)?;
                self.emit_bit_modify(kind_op, size, SCR_T1, SCR_T3, SCR_T2)?;
                self.write_reg(i.rm, size, i.rex, SCR_T2)?;
            }
        }
        Ok(())
    }

    fn emit_bit_modify(&mut self, kind_op: u8, size: u8, val: u8, mask: u8, dst: u8) -> Result<(), ()> {
        let w = wide(size);
        match kind_op {
            1 => {
                self.code.orr_shifted(w, dst, val, mask, Shift::Lsl, 0)?;
            }
            2 => {
                self.code.mvn_reg(w, SCR_T3, mask)?;
                self.code.and_shifted(w, dst, val, SCR_T3, Shift::Lsl, 0)?;
            }
            _ => {
                self.code.eor_shifted(w, dst, val, mask, Shift::Lsl, 0)?;
            }
        }
        Ok(())
    }

    // ---- CMPXCHG (0F B0 / B1) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_cmpxchg(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let rax = gpr(0);
        let seg = self.mem_segment(i);
        if i.mem() {
            if i.lock {
                let ea = self.prepare_ea(i, size, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
                let base = match ea {
                    EaMode::DirectImm { base, .. } => base,
                    EaMode::DirectIndex { .. } => unreachable!(),
                };
                self.read_reg(SCR_T1, 0, size, 1, size < 4)?; // Rs = acc (expected; old out)
                self.read_reg(SCR_T2, i.reg, size, i.rex, size < 4)?; // Rt = new
                self.code.dmb_ish()?;
                let nat_off = self.code.casal(size, SCR_T1, SCR_T2, base)?;
                self.push_site(Site {
                    native_offset: nat_off,
                    guest_offset: guest_off,
                    guest_offset2: NONE32,
                    insn_native_offset: insn_nat_off,
                    imm: 0,
                    kind: kind::ATOMIC,
                    width: size,
                    intent: crate::code_object::INTENT_WRITE,
                    rmw: RMW_NONE,
                    segment: seg,
                    base_reg: base,
                    index_reg: NO_REG,
                    extend: EXT_NONE,
                    shift: 0,
                    writeback: WB_NONE,
                    writeback_delta: 0,
                    data_reg: [SCR_T2, SCR_T1],
                    data_class: CLASS_GPR,
                    nzcv: 0,
                    cf_inverted: insn_cf_inv as u8,
                    flags_written_before: 0,
                    ordering: ORD_PLAIN,
                    completed_effects: EFFECTS_NONE,
                    located: 1,
                })?;
                // Compare acc (`SCR_T3`) vs old (`SCR_T1`) -> flags (`SUB(acc, old)`)
                self.read_reg(SCR_T3, 0, size, 1, size < 4)?;
                // Always compute ZF from `acc - old` because we use `Cond::Ne` to conditionally write RAX!
                self.emit_alu_compute(
                    AluOp::Cmp,
                    size,
                    SCR_T3,
                    SCR_T1,
                    SCR_T2,
                    FlagInfo { live_out: fl.live_out | F_ZF },
                )?;
                let skip_rax = self.code.b_cond(Cond::Eq, 0)?;
                self.write_reg(0, size, 1, SCR_T1)?;
                let end_lbl = self.code.offset();
                self.code.patch_branch(skip_rax, end_lbl)?;
                return Ok(());
            }

            // Unlocked CMPXCHG [mem], r
            let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_WRITE,
                RMW_LOAD,
                seg,
                NONE32,
            )?;
            // Compare acc vs old without touching PSTATE.NZCV before the store!
            self.read_reg(SCR_T3, 0, size, 1, size < 4)?;
            let src_val = self.reg_or_tmp(SCR_T4, i.reg, size, i.rex, size < 4)?;
            self.code.eor_shifted(wide(size), SCR_T2, SCR_T3, SCR_T1, Shift::Lsl, 0)?;
            let eq_br = self.code.cbz(wide(size), SCR_T2, 0)?;
            self.code.mov_reg(wide(size), SCR_T2, SCR_T1)?;
            let store_br = self.code.b(0)?;
            let eq_lbl = self.code.offset();
            self.code.patch_branch(eq_br, eq_lbl)?;
            self.code.mov_reg(wide(size), SCR_T2, src_val)?;
            let store_lbl = self.code.offset();
            self.code.patch_branch(store_br, store_lbl)?;
            self.emit_store_ea_for_insn(
                i,
                ea,
                SCR_T2,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::STORE,
                RMW_STORE,
                seg,
                NONE32,
                false,
            )?;
            self.emit_alu_compute(
                AluOp::Cmp,
                size,
                SCR_T3,
                SCR_T1,
                SCR_T2,
                FlagInfo { live_out: fl.live_out | F_ZF },
            )?;
            let skip_rax = self.code.b_cond(Cond::Eq, 0)?;
            self.write_reg(0, size, 1, SCR_T1)?;
            let end_lbl = self.code.offset();
            self.code.patch_branch(skip_rax, end_lbl)?;
            return Ok(());
        }

        // Register CMPXCHG r/m, r
        self.read_reg(SCR_T1, i.rm, size, i.rex, size < 4)?;
        self.read_reg(SCR_T3, 0, size, 1, size < 4)?;
        self.emit_alu_compute(
            AluOp::Cmp,
            size,
            SCR_T3,
            SCR_T1,
            SCR_T2,
            FlagInfo { live_out: fl.live_out | F_ZF },
        )?;
        let ne_br = self.code.b_cond(Cond::Ne, 0)?;
        // Read `i.reg` after `emit_alu_compute`: when `size < 4`, `CMP` clobbers `SCR_T4` for shift-up.
        let src_val = self.reg_or_tmp(SCR_T4, i.reg, size, i.rex, size < 4)?;
        self.write_reg(i.rm, size, i.rex, src_val)?;
        let done_br = self.code.b(0)?;
        let ne_lbl = self.code.offset();
        self.code.patch_branch(ne_br, ne_lbl)?;
        self.write_reg(0, size, 1, SCR_T1)?;
        let done_lbl = self.code.offset();
        self.code.patch_branch(done_br, done_lbl)?;
        let _ = rax;
        Ok(())
    }

    // ---- XADD (0F C0 / C1) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_xadd(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        if i.mem() {
            if i.lock {
                let ea = self.prepare_ea(i, size, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
                let base = match ea {
                    EaMode::DirectImm { base, .. } => base,
                    EaMode::DirectIndex { .. } => unreachable!(),
                };
                self.read_reg(SCR_T1, i.reg, size, i.rex, size < 4)?;
                let nat_off = self
                    .code
                    .ld_atomic_al(AtomicOp::Add, size, SCR_T1, SCR_T2, base)?;
                self.push_site(Site {
                    native_offset: nat_off,
                    guest_offset: guest_off,
                    guest_offset2: NONE32,
                    insn_native_offset: insn_nat_off,
                    imm: 0,
                    kind: kind::ATOMIC,
                    width: size,
                    intent: crate::code_object::INTENT_WRITE,
                    rmw: RMW_NONE,
                    segment: seg,
                    base_reg: base,
                    index_reg: NO_REG,
                    extend: EXT_NONE,
                    shift: 0,
                    writeback: WB_NONE,
                    writeback_delta: 0,
                    data_reg: [SCR_T2, SCR_T1],
                    data_class: CLASS_GPR,
                    nzcv: 0,
                    cf_inverted: insn_cf_inv as u8,
                    flags_written_before: 0,
                    ordering: ORD_PLAIN,
                    completed_effects: EFFECTS_NONE,
                    located: 1,
                })?;
                if fl.live_out != 0 {
                    self.emit_alu_compute(AluOp::Add, size, SCR_T2, SCR_T1, SCR_T3, fl)?;
                }
                self.write_reg(i.reg, size, i.rex, SCR_T2)?;
                return Ok(());
            }

            // Unlocked XADD [mem], r
            let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_WRITE,
                RMW_LOAD,
                seg,
                NONE32,
            )?;
            self.read_reg(SCR_T3, i.reg, size, i.rex, size < 4)?;
            self.code.add_shifted(wide(size), SCR_T2, SCR_T1, SCR_T3, Shift::Lsl, 0)?;
            self.emit_store_ea_for_insn(
                i,
                ea,
                SCR_T2,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::STORE,
                RMW_STORE,
                seg,
                NONE32,
                false,
            )?;
            if fl.live_out != 0 {
                self.emit_alu_compute(AluOp::Add, size, SCR_T1, SCR_T3, SCR_T2, fl)?;
            }
            self.write_reg(i.reg, size, i.rex, SCR_T1)?;
            return Ok(());
        }

        // Register XADD dst, src
        self.read_reg(SCR_T1, i.rm, size, i.rex, size < 4)?;
        self.read_reg(SCR_T3, i.reg, size, i.rex, size < 4)?;
        self.emit_alu_compute(AluOp::Add, size, SCR_T1, SCR_T3, SCR_T2, fl)?;
        self.write_reg(i.reg, size, i.rex, SCR_T1)?;
        self.write_reg(i.rm, size, i.rex, SCR_T2)?;
        Ok(())
    }

    // ---- BSF / BSR / TZCNT / LZCNT (0F BC / BD) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_bit_scan(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        let src = if i.mem() {
            let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_READ,
                RMW_NONE,
                seg,
                NONE32,
            )?;
            SCR_T1
        } else {
            let r = self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, false)?;
            if size == 2 {
                self.code.uxth(false, SCR_T1, r)?;
                SCR_T1
            } else {
                r
            }
        };
        if src != SCR_T1 {
            self.code.mov_reg(size == 8, SCR_T1, src)?;
        }
        let w = size == 8;
        let is_forward = i.op == 0x1bc;

        if i.rep == 0xf3 {
            // TZCNT / LZCNT
            if is_forward {
                if size == 2 {
                    self.code.orr_imm(false, SCR_T3, SCR_T1, 0x1_0000)?;
                    self.code.rbit(false, SCR_T2, SCR_T3)?;
                    self.code.clz(false, SCR_T2, SCR_T2)?;
                } else {
                    self.code.rbit(w, SCR_T2, SCR_T1)?;
                    self.code.clz(w, SCR_T2, SCR_T2)?;
                }
            } else if size == 2 {
                self.code.clz(false, SCR_T2, SCR_T1)?;
                self.code.sub_imm(false, SCR_T2, SCR_T2, 16, false)?;
            } else {
                self.code.clz(w, SCR_T2, SCR_T1)?;
            }
            if fl.need_nzcv() {
                if fl.need_cf() {
                    self.code.cmp_imm(w, SCR_T1, 0, false)?;
                    self.code.cset(false, SCR_T3, Cond::Eq)?;
                }
                self.code.tst_shifted(w, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                self.cf_inv = false;
                if fl.need_cf() {
                    self.code.rmif(SCR_T3, 63, 2)?;
                }
            }
            self.emit_pf_af_logic(fl, SCR_T2)?;
            self.write_reg(i.reg, size, i.rex, SCR_T2)?;
            return Ok(());
        }

        // BSF / BSR (rep == 0): when src == 0, ZF=1 and destination is unchanged;
        // when src != 0, ZF=0 and destination gets bit index.
        if is_forward {
            self.code.rbit(w, SCR_T2, SCR_T1)?;
            self.code.clz(w, SCR_T2, SCR_T2)?;
        } else {
            self.code.clz(w, SCR_T2, SCR_T1)?;
            self.code.movz(false, SCR_T3, if w { 63 } else { 31 }, 0)?;
            self.code.sub_shifted(false, SCR_T2, SCR_T3, SCR_T2, Shift::Lsl, 0)?;
        }
        let preserve_other = fl.live_out & (F_CF | F_SF | F_OF) != 0;
        if preserve_other {
            self.code.mrs_nzcv(SCR_T4)?;
        }
        self.code.tst_shifted(w, SCR_T1, SCR_T1, Shift::Lsl, 0)?;
        let zero_br = self.code.b_cond(Cond::Eq, 0)?;
        self.write_reg(i.reg, size, i.rex, SCR_T2)?;
        let zero_lbl = self.code.offset();
        self.code.patch_branch(zero_br, zero_lbl)?;
        if preserve_other {
            // Restore N, C, V from SCR_T4 while keeping new Z (`mask = 0b1011 = 11`).
            self.code.rmif(SCR_T4, 28, 11)?;
        } else if fl.need_nzcv() {
            self.cf_inv = false;
        }
        Ok(())
    }

    // ---- Leaf SSE Moves & Bitwise XORs ----

    fn emit_sse(
        &mut self,
        i: &Insn,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
    ) -> Result<(), ()> {
        if !self.sse_enabled {
            return Err(());
        }
        let seg = self.mem_segment(i);
        match i.op {
            // XORPS (0F 57), XORPD (66 0F 57), PXOR (66 0F EF)
            0x157 | 0x1ef => {
                let vd = xmm(i.reg);
                if i.mem() {
                    let ea = self.prepare_ea_aligned16(i, next_rip, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let base = match ea {
                        EaMode::DirectImm { base, .. } => base,
                        EaMode::DirectIndex { .. } => unreachable!(),
                    };
                    let align_br = self.emit_align16_check(base)?;
                    let ldr_site = self.emit_load_ea_raw(
                        ea,
                        0,
                        16,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                        true,
                    )?;
                    self.push_cold(ColdStub::Align {
                        branch_off: align_br,
                        site: Site {
                            kind: kind::ALIGN,
                            guest_offset2: ldr_site.native_offset,
                            ..ldr_site
                        },
                    })?;
                    self.code.eor_vec16(vd, vd, 0)?;
                } else {
                    self.code.eor_vec16(vd, vd, xmm(i.rm))?;
                }
            }
            // MOVAPS / MOVAPD (0F 28 / 29), MOVDQA (66 0F 6F / 7F), MOVDQU (F3 0F 6F / 7F),
            // MOVUPS / MOVUPD / MOVSS / MOVSD (0F 10 / 11)
            0x110 | 0x111 | 0x128 | 0x129 | 0x16f | 0x17f => {
                let is_store = matches!(i.op, 0x111 | 0x129 | 0x17f);
                let aligned16 = matches!(i.op, 0x128 | 0x129) || (matches!(i.op, 0x16f | 0x17f) && i.opsize);
                let scalar_bytes = if matches!(i.op, 0x110 | 0x111) && i.rep != 0 {
                    if i.rep == 0xf3 { 4u8 } else { 8u8 }
                } else {
                    16u8
                };
                let (dst, src) = if is_store {
                    (xmm(i.rm), xmm(i.reg))
                } else {
                    (xmm(i.reg), xmm(i.rm))
                };
                if !i.mem() {
                    if dst != src {
                        match scalar_bytes {
                            4 => {
                                self.code.ins_s0(dst, src)?;
                            }
                            8 => {
                                self.code.ins_d0(dst, src)?;
                            }
                            _ => {
                                self.code.mov_vec16(dst, src)?;
                            }
                        }
                    }
                } else if is_store {
                    if aligned16 {
                        let ea = self.prepare_ea_aligned16(i, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                        let base = match ea {
                            EaMode::DirectImm { base, .. } => base,
                            EaMode::DirectIndex { .. } => unreachable!(),
                        };
                        let align_br = self.emit_align16_check(base)?;
                        let str_site = self.emit_store_ea_raw(
                            ea,
                            src,
                            16,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::STORE,
                            RMW_NONE,
                            seg,
                            NONE32,
                            true,
                            false,
                        )?;
                        self.push_cold(ColdStub::Align {
                            branch_off: align_br,
                            site: Site {
                                kind: kind::ALIGN,
                                guest_offset2: str_site.native_offset,
                                ..str_site
                            },
                        })?;
                    } else {
                        let ea = self.prepare_ea_store(i, scalar_bytes, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                        self.emit_store_ea_for_insn(
                            i,
                            ea,
                            src,
                            scalar_bytes,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::STORE,
                            RMW_NONE,
                            seg,
                            NONE32,
                            true,
                        )?;
                    }
                } else if aligned16 {
                    let ea = self.prepare_ea_aligned16(i, next_rip, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    let base = match ea {
                        EaMode::DirectImm { base, .. } => base,
                        EaMode::DirectIndex { .. } => unreachable!(),
                    };
                    let align_br = self.emit_align16_check(base)?;
                    let ldr_site = self.emit_load_ea_raw(
                        ea,
                        dst,
                        16,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                        true,
                    )?;
                    self.push_cold(ColdStub::Align {
                        branch_off: align_br,
                        site: Site {
                            kind: kind::ALIGN,
                            guest_offset2: ldr_site.native_offset,
                            ..ldr_site
                        },
                    })?;
                } else {
                    let ea = self.prepare_ea(i, scalar_bytes, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea_raw(
                        ea,
                        dst,
                        scalar_bytes,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                        true,
                    )?;
                }
            }
            // MOVD/MOVQ xmm, r/m32/64 (66 0F 6E)
            0x16e => {
                let size = if i.w() { 8u8 } else { 4u8 };
                let vd = xmm(i.reg);
                if i.mem() {
                    let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_load_ea_raw(
                        ea,
                        vd,
                        size,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::LOAD,
                        INTENT_READ,
                        RMW_NONE,
                        seg,
                        NONE32,
                        true,
                    )?;
                } else if size == 8 {
                    self.code.fmov_d_from_x(vd, gpr(i.rm))?;
                } else {
                    self.code.fmov_s_from_w(vd, gpr(i.rm))?;
                }
            }
            // MOVQ xmm1, xmm2/m64 (F3 0F 7E) or MOVD/MOVQ r/m32/64, xmm (66 0F 7E)
            0x17e => {
                if i.rep == 0xf3 {
                    let vd = xmm(i.reg);
                    if i.mem() {
                        let ea = self.prepare_ea(i, 8, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
                        self.emit_load_ea_raw(
                            ea,
                            vd,
                            8,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::LOAD,
                            INTENT_READ,
                            RMW_NONE,
                            seg,
                            NONE32,
                            true,
                        )?;
                    } else {
                        self.code.fmov_d(vd, xmm(i.rm))?;
                    }
                } else {
                    let size = if i.w() { 8u8 } else { 4u8 };
                    let vs = xmm(i.reg);
                    if i.mem() {
                        let ea = self.prepare_ea_store(i, size, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                        self.emit_store_ea_for_insn(
                            i,
                            ea,
                            vs,
                            size,
                            guest_off,
                            insn_nat_off,
                            insn_cf_inv,
                            kind::STORE,
                            RMW_NONE,
                            seg,
                            NONE32,
                            true,
                        )?;
                    } else if size == 8 {
                        self.code.fmov_x_from_d(gpr(i.rm), vs)?;
                    } else {
                        self.code.fmov_w_from_s(gpr(i.rm), vs)?;
                    }
                }
            }
            // MOVQ xmm2/m64, xmm1 (66 0F D6)
            0x1d6 => {
                let vs = xmm(i.reg);
                if i.mem() {
                    let ea = self.prepare_ea_store(i, 8, next_rip, true, guest_off, insn_nat_off, insn_cf_inv)?;
                    self.emit_store_ea_for_insn(
                        i,
                        ea,
                        vs,
                        8,
                        guest_off,
                        insn_nat_off,
                        insn_cf_inv,
                        kind::STORE,
                        RMW_NONE,
                        seg,
                        NONE32,
                        true,
                    )?;
                } else {
                    self.code.fmov_d(xmm(i.rm), vs)?;
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }

    // ---- DIV / IDIV (F6 /6..7, F7 /6..7) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_div(
        &mut self,
        i: &Insn,
        signed: bool,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        let div_src = if i.mem() {
            let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T3,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_READ,
                RMW_NONE,
                seg,
                NONE32,
            )?;
            SCR_T3
        } else {
            self.reg_or_tmp(SCR_T3, i.rm, size, i.rex, size < 4)?
        };
        let make_div_site = || Site {
            native_offset: 0,
            guest_offset: guest_off,
            guest_offset2: NONE32,
            insn_native_offset: insn_nat_off,
            imm: 0,
            kind: kind::DIVIDE,
            width: 0,
            intent: INTENT_READ,
            rmw: RMW_NONE,
            segment: SEG_DS,
            base_reg: NO_REG,
            index_reg: NO_REG,
            extend: EXT_NONE,
            shift: 0,
            writeback: WB_NONE,
            writeback_delta: 0,
            data_reg: [0, 0],
            data_class: CLASS_GPR,
            nzcv: 0,
            cf_inverted: insn_cf_inv as u8,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        };
        let rax = gpr(0);
        let rdx = gpr(2);

        // 64-bit DIV/IDIV (128/64): call existing in-frame resident helper `svc::DIV_U` / `svc::DIV_S`.
        if size == 8 {
            self.code.mov_reg(true, 0, rdx)?;
            self.code.mov_reg(true, 1, rax)?;
            self.code.mov_reg(true, 2, div_src)?;
            self.code.svc(if signed { svc::DIV_S } else { svc::DIV_U })?;
            let br_de = self.code.cbnz(true, 2, 0)?;
            self.push_cold(ColdStub::Divide {
                branch_off: br_de,
                branch_off2: None,
                site: make_div_site(),
            })?;
            self.code.mov_reg(true, rax, 0)?;
            self.code.mov_reg(true, rdx, 1)?;
            return Ok(());
        }

        // 8-, 16-, and 32-bit DIV/IDIV run inline in 64-bit AArch64 without touching NZCV!
        // Divisor -> SCR_T3 (sign- or zero-extended to 64-bit).
        match (size, signed) {
            (1, false) => {
                self.code.uxtb(false, SCR_T3, div_src)?;
            }
            (1, true) => {
                self.code.sxtb(true, SCR_T3, div_src)?;
            }
            (2, false) => {
                self.code.uxth(false, SCR_T3, div_src)?;
            }
            (2, true) => {
                self.code.sxth(true, SCR_T3, div_src)?;
            }
            (4, false) => {
                self.code.mov_reg(false, SCR_T3, div_src)?;
            }
            _ => {
                self.code.sxtw(SCR_T3, div_src)?;
            }
        }
        let br_zero = self.code.cbz(true, SCR_T3, 0)?;

        // Dividend -> SCR_T1 (sign- or zero-extended to 64-bit).
        match (size, signed) {
            (1, false) => {
                self.code.uxth(false, SCR_T1, rax)?;
            }
            (1, true) => {
                self.code.sxth(true, SCR_T1, rax)?;
            }
            (2, false) => {
                self.code.uxth(false, SCR_T1, rax)?;
                self.code.bfi(false, SCR_T1, rdx, 16, 16)?;
            }
            (2, true) => {
                self.code.uxth(false, SCR_T1, rax)?;
                self.code.bfi(false, SCR_T1, rdx, 16, 16)?;
                self.code.sxtw(SCR_T1, SCR_T1)?;
            }
            _ => {
                // 32-bit: EDX:EAX -> 64-bit xSCR_T1 (signed and unsigned use identical 64-bit two's complement!).
                self.code.mov_reg(false, SCR_T1, rax)?;
                self.code.orr_shifted(true, SCR_T1, SCR_T1, rdx, Shift::Lsl, 32)?;
            }
        }

        // Quotient in SCR_T2, remainder in SCR_T4.
        if signed {
            self.code.sdiv(true, SCR_T2, SCR_T1, SCR_T3)?;
        } else {
            self.code.udiv(true, SCR_T2, SCR_T1, SCR_T3)?;
        }
        // Check quotient fits in `size` without touching NZCV!
        if signed {
            match size {
                1 => {
                    self.code.sxtb(true, SCR_T4, SCR_T2)?;
                }
                2 => {
                    self.code.sxth(true, SCR_T4, SCR_T2)?;
                }
                _ => {
                    self.code.sxtw(SCR_T4, SCR_T2)?;
                }
            }
            self.code.eor_shifted(true, SCR_T4, SCR_T4, SCR_T2, Shift::Lsl, 0)?;
        } else {
            self.code.lsr_imm(true, SCR_T4, SCR_T2, size * 8)?;
        }
        let br_ov = self.code.cbnz(true, SCR_T4, 0)?;
        self.push_cold(ColdStub::Divide {
            branch_off: br_zero,
            branch_off2: Some(br_ov),
            site: make_div_site(),
        })?;

        self.code.msub(true, SCR_T4, SCR_T2, SCR_T3, SCR_T1)?;
        match size {
            1 => {
                self.code.bfi(true, rax, SCR_T2, 0, 8)?;
                self.code.bfi(true, rax, SCR_T4, 8, 8)?;
            }
            2 => {
                self.code.bfi(true, rax, SCR_T2, 0, 16)?;
                self.code.bfi(true, rdx, SCR_T4, 0, 16)?;
            }
            _ => {
                self.code.mov_reg(false, rax, SCR_T2)?;
                self.code.mov_reg(false, rdx, SCR_T4)?;
            }
        }
        Ok(())
    }

    // ---- PUSHF / SAHF / LAHF ----

    fn emit_lahf(&mut self) -> Result<(), ()> {
        // AH = SF(7) | ZF(6) | 0(5) | AF(4) | 0(3) | PF(2) | 1(1) | CF(0). Never touches NZCV.
        self.code.mrs_nzcv(SCR_T1)?;
        self.code.movz(false, SCR_T2, 0x02, 0)?;
        // CF = (NZCV >> 29 & 1) ^ cf_inv
        self.code.ubfx(false, SCR_T3, SCR_T1, 29, 1)?;
        if self.cf_inv {
            self.code.eor_imm(false, SCR_T3, SCR_T3, 1)?;
        }
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 0)?;
        // ZF (bit 30 -> 6) and SF (bit 31 -> 7)
        self.code.ubfx(false, SCR_T3, SCR_T1, 30, 2)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 6)?;
        // AF = (AF_REG ^ PF_REG) & 0x10
        self.code.eor_shifted(false, SCR_T3, AF_REG, PF_REG, Shift::Lsl, 0)?;
        self.code.and_imm(false, SCR_T3, SCR_T3, 0x10)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 0)?;
        // PF = (parity_odd(PF_REG) ^ 1) << 2
        self.compute_pf_bit_in_t3()?;
        self.code.eor_imm(false, SCR_T3, SCR_T3, 1)?;
        self.code.and_imm(false, SCR_T3, SCR_T3, 1)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 2)?;
        self.code.bfi(true, gpr(0), SCR_T2, 8, 8)?;
        Ok(())
    }

    fn emit_sahf(&mut self) -> Result<(), ()> {
        // Load SF(7), ZF(6), AF(4), PF(2), CF(0) from AH; OF preserved.
        self.code.ubfx(false, SCR_T1, gpr(0), 8, 8)?;
        // N = bit 7, Z = bit 6 (`rmif(SCR_T1, 4, 0b1100)` rotates right by 4 so bits 7,6 land on N,Z).
        self.code.rmif(SCR_T1, 4, 12)?;
        // C = bit 0 (`cf_inv = false`).
        self.code.rmif(SCR_T1, 63, 2)?;
        self.cf_inv = false;
        // PF_REG = pf ^ 1 (parity(PF_REG) == pf)
        self.code.ubfx(false, SCR_T2, SCR_T1, 2, 1)?;
        self.code.eor_imm(false, PF_REG, SCR_T2, 1)?;
        // AF_REG = (AH & 0x10) ^ PF_REG
        self.code.and_imm(false, SCR_T2, SCR_T1, 0x10)?;
        self.code.eor_shifted(false, AF_REG, SCR_T2, PF_REG, Shift::Lsl, 0)?;
        Ok(())
    }

    fn emit_pushf(
        &mut self,
        i: &Insn,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
    ) -> Result<(), ()> {
        let psize = self.ptr_size();
        let pw = self.ptr_wide();
        let size = if i.opsize && !i.w() { 2 } else { psize };
        // Build RFLAGS in SCR_T2 without touching NZCV (safe if the stack store faults).
        self.code.mrs_nzcv(SCR_T1)?;
        self.code.movz(false, SCR_T2, 0x02, 0)?;
        // CF -> bit 0
        self.code.ubfx(false, SCR_T3, SCR_T1, 29, 1)?;
        if self.cf_inv {
            self.code.eor_imm(false, SCR_T3, SCR_T3, 1)?;
        }
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 0)?;
        // ZF (bit 30 -> 6), SF (bit 31 -> 7)
        self.code.ubfx(false, SCR_T3, SCR_T1, 30, 2)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 6)?;
        // OF (bit 28 -> 11)
        self.code.ubfx(false, SCR_T3, SCR_T1, 28, 1)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 11)?;
        // AF -> bit 4
        self.code.eor_shifted(false, SCR_T3, AF_REG, PF_REG, Shift::Lsl, 0)?;
        self.code.and_imm(false, SCR_T3, SCR_T3, 0x10)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 0)?;
        // PF -> bit 2
        self.compute_pf_bit_in_t3()?;
        self.code.eor_imm(false, SCR_T3, SCR_T3, 1)?;
        self.code.and_imm(false, SCR_T3, SCR_T3, 1)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 2)?;
        // TF(8), IF(9), DF(10: bit 7 of byte), IOPL(13:12), NT(14) from guest-state page
        self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::FLAGS + 8)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 8)?;
        self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::IF)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 9)?;
        self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::DF)?;
        self.code.lsr_imm(false, SCR_T3, SCR_T3, 7)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 10)?;
        self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::FLAGS + 12)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 12)?;
        self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::FLAGS + 14)?;
        self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 14)?;
        if size > 2 {
            // AC(18), VIF(19), VIP(20), ID(21); RF(16) and VM(17) are always pushed as 0.
            for bit in [18u32, 19, 20, 21] {
                self.code.ldr_uimm(1, SCR_T3, STATE_REG, frame::FLAGS + bit)?;
                self.code.orr_shifted(false, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, bit as u8)?;
            }
        }
        if size == psize {
            self.emit_push_pre(SCR_T2, guest_off, insn_nat_off, insn_cf_inv)?;
        } else {
            let need_split = !self.is_aligned(4);
            self.code.sub_imm(pw, SCR_ADDR, gpr(4), u16::from(size), false)?;
            self.emit_store_ea_raw(
                EaMode::DirectImm { base: SCR_ADDR, imm: 0 },
                SCR_T2,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::PUSH,
                RMW_NONE,
                SEG_SS,
                NONE32,
                false,
                need_split,
            )?;
            self.code.mov_reg(pw, gpr(4), SCR_ADDR)?;
        }
        Ok(())
    }

    // ---- REP / String Helper (A4..A7, AA..AF -> inline brk #18) ----

    fn emit_string_op(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
    ) -> Result<(), ()> {
        let op = match i.op {
            0xa4 | 0xa5 => StringOp::Movs,
            0xa6 | 0xa7 => StringOp::Cmps,
            0xaa | 0xab => StringOp::Stos,
            0xac | 0xad => StringOp::Lods,
            _ => StringOp::Scas,
        };
        let repeat = match i.rep {
            0 => STRING_REP_NONE,
            0xf3 => STRING_REP,
            0xf2 if matches!(op, StringOp::Cmps | StringOp::Scas) => STRING_REPNE,
            _ => STRING_REP,
        };
        let src_seg = if matches!(op, StringOp::Stos | StringOp::Scas) {
            SREG_DS as u8
        } else {
            match i.seg {
                Seg::Es => SREG_ES as u8,
                Seg::Cs => SREG_CS as u8,
                Seg::Ss => SREG_SS as u8,
                Seg::Fs => SREG_FS as u8,
                Seg::Gs => SREG_GS as u8,
                Seg::None | Seg::Ds => SREG_DS as u8,
            }
        };
        let sc = StringCompletion {
            length: i.len,
            op,
            width: size,
            repeat,
            addr32: false,
            src_seg,
        };
        // Canonicalize cf_inv = true before `cbz`/`brk #18` so both the zero-count skip path
        // and the resident `tier0_string_op` resume path agree on cf_inv = true.
        self.ensure_cf_inverted(true)?;
        if repeat != STRING_REP_NONE {
            self.code.cbz(self.ptr_wide(), gpr(1), 2)?;
        }
        let nat_off = self.code.brk(18)?;
        self.push_site(Site {
            native_offset: nat_off,
            guest_offset: guest_off,
            guest_offset2: sc.encode(),
            insn_native_offset: insn_nat_off,
            imm: 0,
            kind: kind::STRING_OP,
            width: size,
            intent: if matches!(op, StringOp::Movs | StringOp::Stos) {
                INTENT_WRITE
            } else {
                INTENT_READ
            },
            rmw: RMW_NONE,
            segment: SEG_DS,
            base_reg: NO_REG,
            index_reg: NO_REG,
            extend: EXT_NONE,
            shift: 0,
            writeback: WB_NONE,
            writeback_delta: 0,
            data_reg: [0, 0],
            data_class: CLASS_GPR,
            nzcv: 0,
            cf_inverted: 1,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        })?;
        Ok(())
    }

    // ---- RCL / RCR (C0/C1/D0..D3 /2../3) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_rcl_rcr(
        &mut self,
        i: &Insn,
        is_rcr: bool,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        let bits = u32::from(size) * 8;
        let cmask: u32 = if size == 8 { 63 } else { 31 };
        let by_cl = matches!(i.op, 0xd2 | 0xd3);

        // Load destination BEFORE checking count == 0 (RMW still faults on RO/unmapped memory).
        let mem_ea = if i.mem() {
            let ea = self.prepare_ea_store(i, size, next_rip, !by_cl, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_WRITE,
                RMW_LOAD,
                seg,
                NONE32,
            )?;
            Some(ea)
        } else {
            self.read_reg(SCR_T1, i.rm, size, i.rex, size < 4)?;
            None
        };

        // Helper: emit RCL/RCR value (SCR_T1 + CF bit in x0 -> result in SCR_T2, new CF bit 0 in SCR_T4)
        // for non-zero effective count `k` (either constant or in w1).
        if !by_cl {
            let raw = if matches!(i.op, 0xd0 | 0xd1) {
                1
            } else {
                (i.imm as u32) & cmask
            };
            let k = match size {
                1 => raw % 9,
                2 => raw % 17,
                _ => raw,
            };
            if k == 0 {
                if let Some(ea) = mem_ea {
                    self.emit_store_ea_for_insn(
                        i, ea, SCR_T1, size, guest_off, insn_nat_off, insn_cf_inv,
                        kind::STORE, RMW_STORE, seg, NONE32, false,
                    )?;
                } else if size == 4 {
                    self.write_reg(i.rm, size, i.rex, SCR_T1)?;
                }
                return Ok(());
            }
            // Read incoming CF without modifying NZCV (important before memory store!).
            let cf_cond = if self.cf_inv { Cond::Cc } else { Cond::Cs };
            self.code.cset(true, SCR_T3, cf_cond)?;
            if size < 8 {
                // Pack `(val | (cf << bits) | (val << (bits + 1)))` in 64-bit xSCR_T4.
                self.code.orr_shifted(true, SCR_T4, SCR_T1, SCR_T3, Shift::Lsl, bits as u8)?;
                self.code.orr_shifted(true, SCR_T4, SCR_T4, SCR_T1, Shift::Lsl, (bits + 1) as u8)?;
                let shift = if is_rcr { k } else { bits + 1 - k };
                self.code.lsr_imm(true, SCR_T2, SCR_T4, shift as u8)?;
                // New CF: for RCR bit `bits` of shifted (i.e. bit `k-1` of val); for RCL bit `bits - k` of val.
                if is_rcr {
                    self.code.lsr_imm(true, SCR_T4, SCR_T2, bits as u8)?;
                } else {
                    self.code.lsr_imm(true, SCR_T4, SCR_T1, (bits - k) as u8)?;
                }
                match size {
                    1 => {
                        self.code.uxtb(false, SCR_T2, SCR_T2)?;
                    }
                    2 => {
                        self.code.uxth(false, SCR_T2, SCR_T2)?;
                    }
                    _ => {
                        self.code.mov_reg(false, SCR_T2, SCR_T2)?;
                    }
                }
            } else if is_rcr {
                // 64-bit RCR by k in 1..=63:
                // res = (val >> k) | (cf << (64 - k)) | ((val << 1) << (64 - k)); new_cf = val >> (k - 1).
                self.code.lsr_imm(true, SCR_T2, SCR_T1, k as u8)?;
                self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, (64 - k) as u8)?;
                if k > 1 {
                    self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T1, Shift::Lsl, (65 - k) as u8)?;
                }
                self.code.lsr_imm(true, SCR_T4, SCR_T1, (k - 1) as u8)?;
            } else {
                // 64-bit RCL by k in 1..=63:
                // res = (val << k) | (cf << (k - 1)) | (val >> (65 - k)); new_cf = val >> (64 - k).
                self.code.lsl_imm(true, SCR_T2, SCR_T1, k as u8)?;
                if k == 1 {
                    self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, 0)?;
                } else {
                    self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T3, Shift::Lsl, (k - 1) as u8)?;
                    self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T1, Shift::Lsr, (65 - k) as u8)?;
                }
                self.code.lsr_imm(true, SCR_T4, SCR_T1, (64 - k) as u8)?;
            }

            if let Some(ea) = mem_ea {
                self.emit_store_ea_for_insn(
                    i, ea, SCR_T2, size, guest_off, insn_nat_off, insn_cf_inv,
                    kind::STORE, RMW_STORE, seg, NONE32, false,
                )?;
            }
            if fl.need_cf() || fl.need_of() {
                if fl.need_cf() {
                    self.code.rmif(SCR_T4, 63, 2)?;
                    self.cf_inv = false;
                }
                if fl.need_of() {
                    if is_rcr {
                        self.code.eor_shifted(wide(size), SCR_T3, SCR_T2, SCR_T2, Shift::Lsl, 1)?;
                        self.code.rmif(SCR_T3, (bits - 1) as u8, 1)?;
                    } else {
                        self.code.eor_shifted(wide(size), SCR_T3, SCR_T4, SCR_T2, Shift::Lsr, (bits - 1) as u8)?;
                        self.code.rmif(SCR_T3, 0, 1)?;
                    }
                }
            }
            if mem_ea.is_none() {
                self.write_reg(i.rm, size, i.rex, SCR_T2)?;
            }
            return Ok(());
        }

        // Dynamic CL count: compute masked + reduced count in w1 without touching NZCV!
        self.code.and_imm(false, 1, gpr(1), u64::from(cmask))?;
        if size == 1 || size == 2 {
            let modulus = if size == 1 { 9u16 } else { 17u16 };
            self.code.movz(false, 2, modulus, 0)?;
            self.code.udiv(false, 3, 1, 2)?;
            self.code.msub(false, 1, 3, 2, 1)?;
        }
        // Default result = old value (for k == 0).
        self.code.mov_reg(wide(size), SCR_T2, SCR_T1)?;
        let skip_calc = self.code.cbz(false, 1, 0)?;

        let cf_cond = if self.cf_inv { Cond::Cc } else { Cond::Cs };
        self.code.cset(true, SCR_T3, cf_cond)?;
        if size < 8 {
            self.code.orr_shifted(true, SCR_T4, SCR_T1, SCR_T3, Shift::Lsl, bits as u8)?;
            self.code.orr_shifted(true, SCR_T4, SCR_T4, SCR_T1, Shift::Lsl, (bits + 1) as u8)?;
            if is_rcr {
                self.code.lsrv(true, SCR_T2, SCR_T4, 1)?;
                self.code.lsr_imm(true, SCR_T4, SCR_T2, bits as u8)?;
            } else {
                self.code.movz(false, 2, (bits + 1) as u16, 0)?;
                self.code.sub_shifted(false, 2, 2, 1, Shift::Lsl, 0)?;
                self.code.lsrv(true, SCR_T2, SCR_T4, 2)?;
                self.code.movz(false, 2, bits as u16, 0)?;
                self.code.sub_shifted(false, 2, 2, 1, Shift::Lsl, 0)?;
                self.code.lsrv(true, SCR_T4, SCR_T1, 2)?;
            }
            match size {
                1 => {
                    self.code.uxtb(false, SCR_T2, SCR_T2)?;
                }
                2 => {
                    self.code.uxth(false, SCR_T2, SCR_T2)?;
                }
                _ => {
                    self.code.mov_reg(false, SCR_T2, SCR_T2)?;
                }
            }
        } else {
            // 64-bit dynamic k in 1..=63 (w2 = 64 - w1, w3 = w1 - 1).
            self.code.movz(false, 2, 64, 0)?;
            self.code.sub_shifted(false, 2, 2, 1, Shift::Lsl, 0)?;
            self.code.sub_imm(false, 3, 1, 1, false)?;
            if is_rcr {
                // res = (val >> k) | (cf << (64 - k)) | ((val << 1) << (64 - k)); new_cf = val >> (k - 1).
                self.code.lsrv(true, SCR_T2, SCR_T1, 1)?;
                self.code.lslv(true, SCR_T4, SCR_T3, 2)?;
                self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.lsl_imm(true, SCR_T4, SCR_T1, 1)?;
                self.code.lslv(true, SCR_T4, SCR_T4, 2)?;
                self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.lsrv(true, SCR_T4, SCR_T1, 3)?;
            } else {
                // res = (val << k) | (cf << (k - 1)) | ((val >> 1) >> (64 - k)); new_cf = val >> (64 - k).
                self.code.lslv(true, SCR_T2, SCR_T1, 1)?;
                self.code.lslv(true, SCR_T4, SCR_T3, 3)?;
                self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.lsr_imm(true, SCR_T4, SCR_T1, 1)?;
                self.code.lsrv(true, SCR_T4, SCR_T4, 2)?;
                self.code.orr_shifted(true, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.lsrv(true, SCR_T4, SCR_T1, 2)?;
            }
        }
        let after_calc = self.code.offset();
        self.code.patch_branch(skip_calc, after_calc)?;

        if let Some(ea) = mem_ea {
            self.emit_store_ea_for_insn(
                i, ea, SCR_T2, size, guest_off, insn_nat_off, insn_cf_inv,
                kind::STORE, RMW_STORE, seg, NONE32, false,
            )?;
        }

        if fl.need_cf() || fl.need_of() {
            if fl.need_cf() {
                self.ensure_cf_inverted(false)?;
            }
            let skip_fl = self.code.cbz(false, 1, 0)?;
            if fl.need_cf() {
                self.code.rmif(SCR_T4, 63, 2)?;
            }
            if fl.need_of() {
                if is_rcr {
                    self.code.eor_shifted(wide(size), SCR_T3, SCR_T2, SCR_T2, Shift::Lsl, 1)?;
                    self.code.rmif(SCR_T3, (bits - 1) as u8, 1)?;
                } else {
                    self.code.eor_shifted(wide(size), SCR_T3, SCR_T4, SCR_T2, Shift::Lsr, (bits - 1) as u8)?;
                    self.code.rmif(SCR_T3, 0, 1)?;
                }
            }
            let end_fl = self.code.offset();
            self.code.patch_branch(skip_fl, end_fl)?;
        }

        if mem_ea.is_none() {
            self.write_reg(i.rm, size, i.rex, SCR_T2)?;
        }
        Ok(())
    }

    // ---- SHLD / SHRD (0F A4 / A5 / AC / AD) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_shld_shrd(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let is_shrd = matches!(i.op, 0x1ac | 0x1ad);
        let by_cl = matches!(i.op, 0x1a5 | 0x1ad);
        let seg = self.mem_segment(i);
        let bits = u32::from(size) * 8;
        let cmask: u32 = if size == 8 { 63 } else { 31 };
        let w = wide(size);
        let sh = shift_amt(size);

        let mem_ea = if i.mem() {
            let ea = self.prepare_ea_store(i, size, next_rip, !by_cl, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_WRITE,
                RMW_LOAD,
                seg,
                NONE32,
            )?;
            Some(ea)
        } else {
            self.read_reg(SCR_T1, i.rm, size, i.rex, size < 4)?;
            None
        };
        let src_reg = self.reg_or_tmp(SCR_T3, i.reg, size, i.rex, size < 4)?;

        if !by_cl {
            let cnt = (i.imm as u32) & cmask;
            if cnt == 0 {
                if let Some(ea) = mem_ea {
                    self.emit_store_ea_for_insn(
                        i, ea, SCR_T1, size, guest_off, insn_nat_off, insn_cf_inv,
                        kind::STORE, RMW_STORE, seg, NONE32, false,
                    )?;
                } else if size == 4 {
                    self.write_reg(i.rm, size, i.rex, SCR_T1)?;
                }
                return Ok(());
            }
            if size == 2 {
                // 16-bit: pack into 64-bit `(dst << 32) | (src << 16) | dst` (SHLD) or `(dst << 32) | (src << 16) | dst` (SHRD).
                if is_shrd {
                    self.code.orr_shifted(true, SCR_T4, SCR_T1, src_reg, Shift::Lsl, 16)?;
                    self.code.orr_shifted(true, SCR_T4, SCR_T4, SCR_T1, Shift::Lsl, 32)?;
                    self.code.lsr_imm(true, SCR_T2, SCR_T4, cnt as u8)?;
                    self.code.uxth(false, SCR_T2, SCR_T2)?;
                    self.code.lsr_imm(true, SCR_T4, SCR_T4, (cnt - 1) as u8)?;
                } else {
                    self.code.orr_shifted(true, SCR_T4, src_reg, SCR_T1, Shift::Lsl, 16)?;
                    self.code.orr_shifted(true, SCR_T4, SCR_T4, src_reg, Shift::Lsl, 32)?;
                    self.code.lsl_imm(true, SCR_T4, SCR_T4, cnt as u8)?;
                    self.code.ubfx(true, SCR_T2, SCR_T4, 16, 16)?;
                    self.code.lsr_imm(true, SCR_T4, SCR_T4, 32)?;
                }
            } else if is_shrd {
                self.code.extr(w, SCR_T2, src_reg, SCR_T1, cnt as u8)?;
                self.code.lsr_imm(w, SCR_T4, SCR_T1, (cnt - 1) as u8)?;
            } else {
                self.code.extr(w, SCR_T2, SCR_T1, src_reg, (bits - cnt) as u8)?;
                self.code.lsr_imm(w, SCR_T4, SCR_T1, (bits - cnt) as u8)?;
            }

            if let Some(ea) = mem_ea {
                self.emit_store_ea_for_insn(
                    i, ea, SCR_T2, size, guest_off, insn_nat_off, insn_cf_inv,
                    kind::STORE, RMW_STORE, seg, NONE32, false,
                )?;
            }
            if fl.live_out != 0 {
                if fl.need_nzcv() {
                    if size == 2 {
                        self.code.lsl_imm(false, 2, SCR_T2, sh)?;
                        self.code.tst_shifted(false, 2, 2, Shift::Lsl, 0)?;
                    } else {
                        self.code.tst_shifted(w, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                    }
                    self.cf_inv = false;
                    if fl.need_cf() {
                        self.code.rmif(SCR_T4, 63, 2)?;
                    }
                    if fl.need_of() {
                        self.code.eor_shifted(w, 2, SCR_T2, SCR_T1, Shift::Lsl, 0)?;
                        self.code.rmif(2, (bits - 1) as u8, 1)?;
                    }
                }
                self.emit_pf_af_logic(fl, SCR_T2)?;
            }
            if mem_ea.is_none() {
                self.write_reg(i.rm, size, i.rex, SCR_T2)?;
            }
            return Ok(());
        }

        // Dynamic CL count: w1 = CL & cmask.
        self.code.and_imm(false, 1, gpr(1), u64::from(cmask))?;
        self.code.mov_reg(w, SCR_T2, SCR_T1)?;
        let skip_calc = self.code.cbz(false, 1, 0)?;
        if size == 2 {
            self.code.sub_imm(false, 2, 1, 1, false)?;
            if is_shrd {
                self.code.orr_shifted(true, SCR_T4, SCR_T1, src_reg, Shift::Lsl, 16)?;
                self.code.orr_shifted(true, SCR_T4, SCR_T4, SCR_T1, Shift::Lsl, 32)?;
                self.code.lsrv(true, SCR_T2, SCR_T4, 1)?;
                self.code.uxth(false, SCR_T2, SCR_T2)?;
                self.code.lsrv(true, SCR_T4, SCR_T4, 2)?;
            } else {
                self.code.orr_shifted(true, SCR_T4, src_reg, SCR_T1, Shift::Lsl, 16)?;
                self.code.orr_shifted(true, SCR_T4, SCR_T4, src_reg, Shift::Lsl, 32)?;
                self.code.lslv(true, SCR_T4, SCR_T4, 1)?;
                self.code.ubfx(true, SCR_T2, SCR_T4, 16, 16)?;
                self.code.lsr_imm(true, SCR_T4, SCR_T4, 32)?;
            }
        } else {
            self.code.movz(false, 2, bits as u16, 0)?;
            self.code.sub_shifted(false, 2, 2, 1, Shift::Lsl, 0)?;
            if is_shrd {
                self.code.lsrv(w, SCR_T2, SCR_T1, 1)?;
                self.code.lslv(w, SCR_T4, src_reg, 2)?;
                self.code.orr_shifted(w, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.sub_imm(false, 2, 1, 1, false)?;
                self.code.lsrv(w, SCR_T4, SCR_T1, 2)?;
            } else {
                self.code.lslv(w, SCR_T2, SCR_T1, 1)?;
                self.code.lsrv(w, SCR_T4, src_reg, 2)?;
                self.code.orr_shifted(w, SCR_T2, SCR_T2, SCR_T4, Shift::Lsl, 0)?;
                self.code.lsrv(w, SCR_T4, SCR_T1, 2)?;
            }
        }
        let after_calc = self.code.offset();
        self.code.patch_branch(skip_calc, after_calc)?;

        if let Some(ea) = mem_ea {
            self.emit_store_ea_for_insn(
                i, ea, SCR_T2, size, guest_off, insn_nat_off, insn_cf_inv,
                kind::STORE, RMW_STORE, seg, NONE32, false,
            )?;
        }
        if fl.live_out != 0 {
            if fl.need_cf() {
                self.ensure_cf_inverted(false)?;
            }
            let skip_fl = self.code.cbz(false, 1, 0)?;
            if fl.need_nzcv() {
                if size == 2 {
                    self.code.lsl_imm(false, 2, SCR_T2, sh)?;
                    self.code.tst_shifted(false, 2, 2, Shift::Lsl, 0)?;
                } else {
                    self.code.tst_shifted(w, SCR_T2, SCR_T2, Shift::Lsl, 0)?;
                }
                if fl.need_cf() {
                    self.code.rmif(SCR_T4, 63, 2)?;
                }
                if fl.need_of() {
                    self.code.eor_shifted(w, 2, SCR_T2, SCR_T1, Shift::Lsl, 0)?;
                    self.code.rmif(2, (bits - 1) as u8, 1)?;
                }
            }
            self.emit_pf_af_logic(fl, SCR_T2)?;
            if !fl.need_cf() {
                self.cf_inv = false;
            }
            let end_fl = self.code.offset();
            self.code.patch_branch(skip_fl, end_fl)?;
        }
        if mem_ea.is_none() {
            self.write_reg(i.rm, size, i.rex, SCR_T2)?;
        }
        Ok(())
    }

    // ---- POPCNT (F3 0F B8) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_popcnt(
        &mut self,
        i: &Insn,
        size: u8,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let seg = self.mem_segment(i);
        let src = if i.mem() {
            let ea = self.prepare_ea(i, size, next_rip, true, true, false, guest_off, insn_nat_off, insn_cf_inv)?;
            self.emit_load_ea(
                ea,
                SCR_T1,
                size,
                guest_off,
                insn_nat_off,
                insn_cf_inv,
                kind::LOAD,
                INTENT_READ,
                RMW_NONE,
                seg,
                NONE32,
            )?;
            SCR_T1
        } else {
            self.reg_or_tmp(SCR_T1, i.rm, size, i.rex, size < 4)?
        };
        if size == 4 {
            self.code.mov_reg(false, SCR_T1, src)?;
            self.code.fmov_d_from_x(0, SCR_T1)?;
        } else {
            self.code.fmov_d_from_x(0, src)?;
        }
        self.code.cnt_8b(0, 0)?;
        self.code.addv_8b(0, 0)?;
        self.code.umov_b0(SCR_T2, 0)?;
        // ZF = (result == 0); CF = OF = SF = AF = PF = 0.
        if fl.need_nzcv() {
            self.code.cmp_imm(false, SCR_T2, 0, false)?;
            self.cf_inv = true; // C = 1 from `subs wzr, wT2, #0` -> CF = !C = 0.
        }
        if fl.need_pf_or_af() {
            // PF = 0 requires odd parity (PF_REG = 1); AF = 0 requires bit4(AF_REG ^ PF_REG) == 0 (AF_REG = 1).
            self.code.movz(false, PF_REG, 1, 0)?;
            if fl.need_af() {
                self.code.movz(false, AF_REG, 1, 0)?;
            }
        }
        self.write_reg(i.reg, size, i.rex, SCR_T2)?;
        Ok(())
    }

    // ---- CMPXCHG8B / CMPXCHG16B (0F C7 /1) ----

    #[allow(clippy::too_many_arguments)]
    fn emit_cmpxchg8b_16b(
        &mut self,
        i: &Insn,
        guest_off: u32,
        insn_nat_off: u32,
        insn_cf_inv: bool,
        next_rip: u64,
        fl: FlagInfo,
    ) -> Result<(), ()> {
        let is16 = i.w() && !self.bits32;
        let width = if is16 { 16u8 } else { 8u8 };
        let seg = self.mem_segment(i);
        let ea = self.prepare_ea(i, width, next_rip, false, false, true, guest_off, insn_nat_off, insn_cf_inv)?;
        let base = match ea {
            EaMode::DirectImm { base, .. } => base,
            EaMode::DirectIndex { .. } => unreachable!(),
        };
        let rax = gpr(0);
        let rcx = gpr(1);
        let rdx = gpr(2);
        let rbx = gpr(3);
        // Expected pair in x2:x3 (Rs = 2), new pair in x0:x1 (Rt = 0).
        self.code.mov_reg(is16, 2, rax)?;
        self.code.mov_reg(is16, 3, rdx)?;
        self.code.mov_reg(is16, 0, rbx)?;
        self.code.mov_reg(is16, 1, rcx)?;
        self.code.dmb_ish()?;
        let nat_off = self.code.caspal(is16, 2, 0, base)?;
        self.push_site(Site {
            native_offset: nat_off,
            guest_offset: guest_off,
            guest_offset2: NONE32,
            insn_native_offset: insn_nat_off,
            imm: 0,
            kind: kind::ATOMIC,
            width,
            intent: INTENT_WRITE,
            rmw: RMW_NONE,
            segment: seg,
            base_reg: base,
            index_reg: NO_REG,
            extend: EXT_NONE,
            shift: 0,
            writeback: WB_NONE,
            writeback_delta: 0,
            data_reg: [0, 2],
            data_class: CLASS_GPR,
            nzcv: 0,
            cf_inverted: insn_cf_inv as u8,
            flags_written_before: 0,
            ordering: ORD_PLAIN,
            completed_effects: EFFECTS_NONE,
            located: 1,
        })?;
        // Check if old (x2:x3) == expected (rax:rdx); update ZF only (preserve N, C, V, cf_inv).
        let preserve_other = fl.live_out & (F_CF | F_SF | F_OF) != 0;
        if preserve_other {
            self.code.mrs_nzcv(SCR_T4)?;
        }
        self.code.eor_shifted(is16, 0, 2, rax, Shift::Lsl, 0)?;
        self.code.eor_shifted(is16, 1, 3, rdx, Shift::Lsl, 0)?;
        self.code.orr_shifted(is16, 0, 0, 1, Shift::Lsl, 0)?;
        self.code.tst_shifted(is16, 0, 0, Shift::Lsl, 0)?;
        // On mismatch (NE): write old pair into RAX:RDX (zero-extending EAX/EDX for 8B; 64-bit CSEL preserves RAX/RDX on match).
        self.code.csel(true, rax, rax, 2, Cond::Eq)?;
        self.code.csel(true, rdx, rdx, 3, Cond::Eq)?;
        if preserve_other {
            self.code.rmif(SCR_T4, 28, 11)?;
        } else if fl.need_nzcv() {
            self.cf_inv = false;
        }
        Ok(())
    }
}

impl<'a> CodeBuf<'a> {
    fn rorv_or_ext(&mut self, wide: bool, rd: u8, rn: u8, ror_imm: u8) -> Result<u32, ()> {
        let bits = if wide { 64 } else { 32 };
        let s = ror_imm & (bits - 1);
        if s == 0 {
            self.mov_reg(wide, rd, rn)
        } else {
            let sf = if wide { 1u32 } else { 0 };
            self.emit(
                0x1380_0000
                    | (sf << 31)
                    | (sf << 22)
                    | (u32::from(rn & 31) << 16)
                    | (u32::from(s) << 10)
                    | (u32::from(rn & 31) << 5)
                    | u32::from(rd & 31),
            )
        }
    }

    fn sxtb_or_h(&mut self, size: u8, rd: u8, rn: u8) -> Result<u32, ()> {
        if size == 1 {
            self.sxtb(true, rd, rn)
        } else {
            self.sxth(true, rd, rn)
        }
    }
}

impl FlagInfo {
    #[inline(always)]
    const fn need_of(self) -> bool {
        self.live_out & F_OF != 0
    }
    #[inline(always)]
    const fn need_zf_or_sf(self) -> bool {
        self.live_out & (F_ZF | F_SF) != 0
    }
}
