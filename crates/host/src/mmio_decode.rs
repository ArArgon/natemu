//! Host-side `iced-x86` MMIO instruction decoder for [`natemu_abi::mmio::REQUEST_DECODE`].
//!
//! Decodes a single 64-bit or 32-bit guest instruction from the bytes sent by the EL1 resident in
//! `STAGING_VA + REQ_OFFSET` into a compact [`MmioInsn`] written at `STAGING_VA + REPLY_OFFSET`.
//! Invalid, truncated, or outside-scope instructions return [`MmioInsn::UNSUPPORTED`].

use crate::{Result, execution::Area};
use iced_x86::{Code, Decoder, DecoderOptions, EncodingKind, Instruction, Mnemonic, OpKind, Register};
use natemu_abi::execution::{
    SREG_CS, SREG_DS, SREG_ES, SREG_FS, SREG_GS, SREG_SS, STAGING_OFFSET, State,
};
use natemu_abi::mmio::{
    MmioDecodeReq, MmioInsn, NO_REG, REPLY_DECODE, REPLY_OFFSET, REQ_OFFSET, RIP_REG, flags, op,
};

/// Serves [`natemu_abi::mmio::REQUEST_DECODE`]: reads [`MmioDecodeReq`] from staging, decodes it,
/// writes [`MmioInsn`] to staging, and sets `state.reply = REPLY_DECODE`.
pub(crate) fn serve(area: Area, state: &mut State) -> Result<()> {
    let req: MmioDecodeReq = area.read_record(STAGING_OFFSET + REQ_OFFSET);
    if !matches!(req.bits, 32 | 64) || req.len > 15 {
        return Err(format!(
            "MMIO decode request with bits {}, len {}",
            req.bits, req.len
        ));
    }
    let insn = decode(&req.bytes[..req.len as usize], req.bits);
    area.write_record(STAGING_OFFSET + REPLY_OFFSET, insn);
    state.reply = REPLY_DECODE;
    Ok(())
}

/// Decodes one instruction at the start of `bytes` in `bits`-bit mode (`64` or `32`) into an
/// [`MmioInsn`], returning [`MmioInsn::UNSUPPORTED`] if invalid, truncated, or unsupported.
pub(crate) fn decode(bytes: &[u8], bits: u32) -> MmioInsn {
    if !matches!(bits, 32 | 64) || bytes.is_empty() {
        return MmioInsn::UNSUPPORTED;
    }
    // Pad to 15 bytes so iced distinguishes truncated encodings from valid short ones.
    let n = bytes.len().min(15);
    let mut padded = [0u8; 15];
    padded[..n].copy_from_slice(&bytes[..n]);
    let mut decoder = Decoder::with_ip(bits, &padded, 0, DecoderOptions::NONE);
    let i = decoder.decode();
    if i.is_invalid() || i.len() == 0 || i.len() > n {
        return MmioInsn::UNSUPPORTED;
    }
    if i.has_rep_prefix() || i.has_repne_prefix() {
        return MmioInsn::UNSUPPORTED;
    }
    let insn_bytes = &padded[..i.len()];
    decode_insn(&i, insn_bytes, bits).unwrap_or(MmioInsn::UNSUPPORTED)
}

fn decode_insn(i: &Instruction, bytes: &[u8], bits: u32) -> Option<MmioInsn> {
    let mut out = MmioInsn {
        len: u8::try_from(i.len()).ok()?,
        ..MmioInsn::UNSUPPORTED
    };

    if matches!(
        i.mnemonic(),
        Mnemonic::Movd
            | Mnemonic::Movq
            | Mnemonic::Movss
            | Mnemonic::Movsd
            | Mnemonic::Movups
            | Mnemonic::Movupd
            | Mnemonic::Movaps
            | Mnemonic::Movapd
            | Mnemonic::Movdqu
            | Mnemonic::Movdqa
            | Mnemonic::Movntps
            | Mnemonic::Movntpd
            | Mnemonic::Movntdq
            | Mnemonic::Movntdqa
            | Mnemonic::Vmovd
            | Mnemonic::Vmovq
            | Mnemonic::Vmovss
            | Mnemonic::Vmovsd
            | Mnemonic::Vmovups
            | Mnemonic::Vmovupd
            | Mnemonic::Vmovaps
            | Mnemonic::Vmovapd
            | Mnemonic::Vmovdqu
            | Mnemonic::Vmovdqa
            | Mnemonic::Vmovntps
            | Mnemonic::Vmovntpd
            | Mnemonic::Vmovntdq
            | Mnemonic::Vmovntdqa
            | Mnemonic::Movlps
            | Mnemonic::Movlpd
            | Mnemonic::Movhps
            | Mnemonic::Movhpd
    ) {
        return decode_sse_mov(i, bytes, bits, out);
    }

    if i.encoding() != EncodingKind::Legacy {
        return None;
    }

    match i.mnemonic() {
        Mnemonic::Mov => {
            out.op = op::MOV;
            if i.op_count() != 2 {
                return None;
            }
            match (i.op_kind(0), i.op_kind(1)) {
                (OpKind::Memory, OpKind::Register) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(1), &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::MEM_DST | flags::WRITE_MEM;
                }
                (OpKind::Register, OpKind::Memory) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(0), &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::READ_MEM;
                }
                (OpKind::Memory, _) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                        return None;
                    }
                    out.reg_width = out.mem_width;
                    out.imm = decode_imm(i, 1)?;
                    out.flags |= flags::MEM_DST | flags::WRITE_MEM | flags::IMM_SRC;
                }
                _ => return None,
            }
        }

        Mnemonic::Movzx => {
            out.op = op::MOV;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Register
                || i.op_kind(1) != OpKind::Memory
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(0), &mut out)?;
            if !matches!(out.mem_width, 1 | 2)
                || !matches!(out.reg_width, 2 | 4 | 8)
                || out.mem_width > out.reg_width
            {
                return None;
            }
            out.flags |= flags::READ_MEM;
        }

        Mnemonic::Movsx | Mnemonic::Movsxd => {
            out.op = op::MOV;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Register
                || i.op_kind(1) != OpKind::Memory
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(0), &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4)
                || !matches!(out.reg_width, 2 | 4 | 8)
                || out.mem_width > out.reg_width
            {
                return None;
            }
            out.flags |= flags::READ_MEM | flags::SIGNED;
        }

        Mnemonic::Movnti => {
            out.op = op::MOV;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Memory
                || i.op_kind(1) != OpKind::Register
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(1), &mut out)?;
            if !matches!(out.mem_width, 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::MEM_DST | flags::WRITE_MEM;
        }

        Mnemonic::Movbe => {
            out.op = op::MOV;
            out.aux = 1;
            if i.op_count() != 2 {
                return None;
            }
            match (i.op_kind(0), i.op_kind(1)) {
                (OpKind::Register, OpKind::Memory) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(0), &mut out)?;
                    if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::READ_MEM;
                }
                (OpKind::Memory, OpKind::Register) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(1), &mut out)?;
                    if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::MEM_DST | flags::WRITE_MEM;
                }
                _ => return None,
            }
        }

        Mnemonic::Add
        | Mnemonic::Or
        | Mnemonic::Adc
        | Mnemonic::Sbb
        | Mnemonic::And
        | Mnemonic::Sub
        | Mnemonic::Xor
        | Mnemonic::Cmp => {
            out.op = op::ALU;
            out.aux = match i.mnemonic() {
                Mnemonic::Add => 0,
                Mnemonic::Or => 1,
                Mnemonic::Adc => 2,
                Mnemonic::Sbb => 3,
                Mnemonic::And => 4,
                Mnemonic::Sub => 5,
                Mnemonic::Xor => 6,
                Mnemonic::Cmp => 7,
                _ => unreachable!(),
            };
            if i.op_count() != 2 {
                return None;
            }
            match (i.op_kind(0), i.op_kind(1)) {
                (OpKind::Memory, OpKind::Register) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(1), &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::READ_MEM | flags::MEM_DST;
                    if out.aux != 7 {
                        out.flags |= flags::WRITE_MEM;
                    }
                }
                (OpKind::Register, OpKind::Memory) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(0), &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::READ_MEM;
                }
                (OpKind::Memory, _) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                        return None;
                    }
                    out.reg_width = out.mem_width;
                    out.imm = decode_imm(i, 1)?;
                    out.flags |= flags::READ_MEM | flags::IMM_SRC | flags::MEM_DST;
                    if out.aux != 7 {
                        out.flags |= flags::WRITE_MEM;
                    }
                }
                _ => return None,
            }
        }

        Mnemonic::Test => {
            out.op = op::TEST;
            if i.op_count() != 2 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                return None;
            }
            match i.op_kind(1) {
                OpKind::Register => {
                    set_gpr(i.op_register(1), &mut out)?;
                    if out.mem_width != out.reg_width {
                        return None;
                    }
                    out.flags |= flags::READ_MEM;
                }
                _ => {
                    out.reg_width = out.mem_width;
                    out.imm = decode_imm(i, 1)?;
                    out.flags |= flags::READ_MEM | flags::IMM_SRC;
                }
            }
        }

        Mnemonic::Not | Mnemonic::Neg => {
            out.op = if i.mnemonic() == Mnemonic::Not {
                op::NOT
            } else {
                op::NEG
            };
            if i.op_count() != 1 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                return None;
            }
            out.reg_width = out.mem_width;
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Inc | Mnemonic::Dec => {
            out.op = op::INC_DEC;
            out.aux = u8::from(i.mnemonic() == Mnemonic::Dec);
            if i.op_count() != 1 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                return None;
            }
            out.reg_width = out.mem_width;
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Rol
        | Mnemonic::Ror
        | Mnemonic::Rcl
        | Mnemonic::Rcr
        | Mnemonic::Shl
        | Mnemonic::Sal
        | Mnemonic::Shr
        | Mnemonic::Sar => {
            out.op = op::SHIFT;
            out.aux = match i.mnemonic() {
                Mnemonic::Rol => 0,
                Mnemonic::Ror => 1,
                Mnemonic::Rcl => 2,
                Mnemonic::Rcr => 3,
                Mnemonic::Shl | Mnemonic::Sal => 4,
                Mnemonic::Shr => 5,
                Mnemonic::Sar => 7,
                _ => unreachable!(),
            };
            if i.op_count() != 2 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                return None;
            }
            out.reg_width = out.mem_width;
            match i.op_kind(1) {
                OpKind::Immediate8 => {
                    out.imm = u64::from(i.immediate8());
                    out.flags |= flags::IMM_SRC;
                }
                OpKind::Register if i.op_register(1) == Register::CL => {}
                _ => return None,
            }
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Shld | Mnemonic::Shrd => {
            out.op = op::SHLD_SHRD;
            out.aux = u8::from(i.mnemonic() == Mnemonic::Shrd);
            if i.op_count() != 3
                || i.op_kind(0) != OpKind::Memory
                || i.op_kind(1) != OpKind::Register
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(1), &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            match i.op_kind(2) {
                OpKind::Immediate8 => {
                    out.imm = u64::from(i.immediate8());
                    out.flags |= flags::IMM_SRC;
                }
                OpKind::Register if i.op_register(2) == Register::CL => {}
                _ => return None,
            }
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
            out.op = op::BIT;
            out.aux = match i.mnemonic() {
                Mnemonic::Bt => 0,
                Mnemonic::Bts => 1,
                Mnemonic::Btr => 2,
                Mnemonic::Btc => 3,
                _ => unreachable!(),
            };
            if i.op_count() != 2 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) {
                return None;
            }
            match i.op_kind(1) {
                OpKind::Immediate8 => {
                    out.reg_width = out.mem_width;
                    out.imm = u64::from(i.immediate8());
                    out.flags |= flags::IMM_SRC;
                }
                OpKind::Register => {
                    set_gpr(i.op_register(1), &mut out)?;
                    if out.mem_width != out.reg_width {
                        return None;
                    }
                }
                _ => return None,
            }
            out.flags |= flags::READ_MEM;
            if out.aux != 0 {
                out.flags |= flags::MEM_DST | flags::WRITE_MEM;
            }
        }

        Mnemonic::Xchg => {
            out.op = op::XCHG;
            if i.op_count() != 2 {
                return None;
            }
            match (i.op_kind(0), i.op_kind(1)) {
                (OpKind::Memory, OpKind::Register) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(1), &mut out)?;
                }
                (OpKind::Register, OpKind::Memory) => {
                    decode_mem(i, bytes, bits, &mut out)?;
                    set_gpr(i.op_register(0), &mut out)?;
                }
                _ => return None,
            }
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Xadd => {
            out.op = op::XADD;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Memory
                || i.op_kind(1) != OpKind::Register
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(1), &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Cmpxchg => {
            out.op = op::CMPXCHG;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Memory
                || i.op_kind(1) != OpKind::Register
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(1), &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM;
        }

        Mnemonic::Cmovo
        | Mnemonic::Cmovno
        | Mnemonic::Cmovb
        | Mnemonic::Cmovae
        | Mnemonic::Cmove
        | Mnemonic::Cmovne
        | Mnemonic::Cmovbe
        | Mnemonic::Cmova
        | Mnemonic::Cmovs
        | Mnemonic::Cmovns
        | Mnemonic::Cmovp
        | Mnemonic::Cmovnp
        | Mnemonic::Cmovl
        | Mnemonic::Cmovge
        | Mnemonic::Cmovle
        | Mnemonic::Cmovg => {
            out.op = op::CMOV;
            out.aux = cmov_cc(i.mnemonic())?;
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Register
                || i.op_kind(1) != OpKind::Memory
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(0), &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::READ_MEM;
        }

        Mnemonic::Seto
        | Mnemonic::Setno
        | Mnemonic::Setb
        | Mnemonic::Setae
        | Mnemonic::Sete
        | Mnemonic::Setne
        | Mnemonic::Setbe
        | Mnemonic::Seta
        | Mnemonic::Sets
        | Mnemonic::Setns
        | Mnemonic::Setp
        | Mnemonic::Setnp
        | Mnemonic::Setl
        | Mnemonic::Setge
        | Mnemonic::Setle
        | Mnemonic::Setg => {
            out.op = op::SETCC;
            out.aux = setcc_cc(i.mnemonic())?;
            if i.op_count() != 1 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if out.mem_width != 1 {
                return None;
            }
            out.reg_width = 1;
            out.flags |= flags::MEM_DST | flags::WRITE_MEM;
        }

        Mnemonic::Bsf | Mnemonic::Bsr | Mnemonic::Tzcnt | Mnemonic::Lzcnt => {
            out.op = op::BITSCAN;
            out.aux = match i.mnemonic() {
                Mnemonic::Bsf => 0,
                Mnemonic::Bsr => 1,
                Mnemonic::Tzcnt => 2,
                Mnemonic::Lzcnt => 3,
                _ => unreachable!(),
            };
            if i.op_count() != 2
                || i.op_kind(0) != OpKind::Register
                || i.op_kind(1) != OpKind::Memory
            {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(0), &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::READ_MEM;
        }

        Mnemonic::Imul if i.op_count() == 2 || i.op_count() == 3 => {
            out.op = op::IMUL;
            if i.op_kind(0) != OpKind::Register || i.op_kind(1) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            set_gpr(i.op_register(0), &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) || out.mem_width != out.reg_width {
                return None;
            }
            out.flags |= flags::READ_MEM;
            if i.op_count() == 3 {
                out.imm = decode_imm(i, 2)?;
                out.flags |= flags::IMM_SRC;
            }
        }

        Mnemonic::Mul | Mnemonic::Imul | Mnemonic::Div | Mnemonic::Idiv => {
            out.op = op::MUL_DIV;
            out.aux = match i.mnemonic() {
                Mnemonic::Mul => 0,
                Mnemonic::Imul => 1,
                Mnemonic::Div => 2,
                Mnemonic::Idiv => 3,
                _ => unreachable!(),
            };
            if i.op_count() != 1 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 1 | 2 | 4 | 8) {
                return None;
            }
            out.reg_width = out.mem_width;
            out.flags |= flags::READ_MEM;
        }

        Mnemonic::Push => {
            out.op = op::PUSH;
            if i.op_count() != 1 {
                return None;
            }
            match i.code() {
                Code::Push_rm16 | Code::Push_rm32 | Code::Push_rm64
                    if i.op_kind(0) == OpKind::Memory =>
                {
                    decode_mem(i, bytes, bits, &mut out)?;
                    if !matches!(out.mem_width, 2 | 4 | 8) {
                        return None;
                    }
                    out.reg_width = out.mem_width;
                    out.flags |= flags::READ_MEM;
                }
                Code::Push_r16
                | Code::Push_r32
                | Code::Push_r64
                | Code::Push_rm16
                | Code::Push_rm32
                | Code::Push_rm64
                    if i.op_kind(0) == OpKind::Register =>
                {
                    set_gpr(i.op_register(0), &mut out)?;
                    if !matches!(out.reg_width, 2 | 4 | 8) {
                        return None;
                    }
                    out.seg = SREG_SS as u8;
                }
                Code::Pushw_imm8 | Code::Push_imm16 => {
                    out.reg_width = 2;
                    out.seg = SREG_SS as u8;
                    out.imm = decode_imm(i, 0)?;
                    out.flags |= flags::IMM_SRC;
                }
                Code::Pushd_imm8 | Code::Pushd_imm32 => {
                    out.reg_width = 4;
                    out.seg = SREG_SS as u8;
                    out.imm = decode_imm(i, 0)?;
                    out.flags |= flags::IMM_SRC;
                }
                Code::Pushq_imm8 | Code::Pushq_imm32 => {
                    out.reg_width = 8;
                    out.seg = SREG_SS as u8;
                    out.imm = decode_imm(i, 0)?;
                    out.flags |= flags::IMM_SRC;
                }
                _ => return None,
            }
        }

        Mnemonic::Pop => {
            out.op = op::POP;
            if i.op_count() != 1 {
                return None;
            }
            match i.code() {
                Code::Pop_rm16 | Code::Pop_rm32 | Code::Pop_rm64
                    if i.op_kind(0) == OpKind::Memory =>
                {
                    decode_mem(i, bytes, bits, &mut out)?;
                    if !matches!(out.mem_width, 2 | 4 | 8) {
                        return None;
                    }
                    out.reg_width = out.mem_width;
                    out.flags |= flags::WRITE_MEM | flags::MEM_DST;
                }
                Code::Pop_r16
                | Code::Pop_r32
                | Code::Pop_r64
                | Code::Pop_rm16
                | Code::Pop_rm32
                | Code::Pop_rm64
                    if i.op_kind(0) == OpKind::Register =>
                {
                    set_gpr(i.op_register(0), &mut out)?;
                    if !matches!(out.reg_width, 2 | 4 | 8) {
                        return None;
                    }
                    out.seg = SREG_SS as u8;
                }
                _ => return None,
            }
        }

        Mnemonic::Jmp | Mnemonic::Call => {
            out.op = op::CALL_JMP;
            out.aux = match i.code() {
                Code::Jmp_rm16 | Code::Jmp_rm32 | Code::Jmp_rm64 => 0,
                Code::Call_rm16 | Code::Call_rm32 | Code::Call_rm64 => 1,
                _ => return None,
            };
            if i.op_count() != 1 || i.op_kind(0) != OpKind::Memory {
                return None;
            }
            decode_mem(i, bytes, bits, &mut out)?;
            if !matches!(out.mem_width, 2 | 4 | 8) {
                return None;
            }
            out.reg_width = out.mem_width;
            out.flags |= flags::READ_MEM;
        }

        _ => return None,
    }

    if i.has_lock_prefix() {
        let lockable = out.has(flags::MEM_DST)
            && out.has(flags::WRITE_MEM)
            && matches!(
                (out.op, out.aux),
                (op::ALU, 0..=6)
                    | (op::NOT, _)
                    | (op::NEG, _)
                    | (op::INC_DEC, _)
                    | (op::BIT, 1..=3)
                    | (op::XCHG, _)
                    | (op::XADD, _)
                    | (op::CMPXCHG, _)
            );
        if !lockable {
            return None;
        }
        out.flags |= flags::LOCK;
    }

    Some(out)
}

fn decode_sse_mov(i: &Instruction, bytes: &[u8], bits: u32, mut out: MmioInsn) -> Option<MmioInsn> {
    if i.has_lock_prefix() || i.op_count() != 2 || i.op_mask() != Register::None || i.is_broadcast()
    {
        return None;
    }
    let (aux, vex, aligned) = match i.mnemonic() {
        Mnemonic::Movd
        | Mnemonic::Movq
        | Mnemonic::Movss
        | Mnemonic::Movsd
        | Mnemonic::Movups
        | Mnemonic::Movupd
        | Mnemonic::Movdqu => (0, false, false),
        Mnemonic::Movaps
        | Mnemonic::Movapd
        | Mnemonic::Movdqa
        | Mnemonic::Movntps
        | Mnemonic::Movntpd
        | Mnemonic::Movntdq
        | Mnemonic::Movntdqa => (0, false, true),
        Mnemonic::Vmovd
        | Mnemonic::Vmovq
        | Mnemonic::Vmovss
        | Mnemonic::Vmovsd
        | Mnemonic::Vmovups
        | Mnemonic::Vmovupd
        | Mnemonic::Vmovdqu => (0, true, false),
        Mnemonic::Vmovaps
        | Mnemonic::Vmovapd
        | Mnemonic::Vmovdqa
        | Mnemonic::Vmovntps
        | Mnemonic::Vmovntpd
        | Mnemonic::Vmovntdq
        | Mnemonic::Vmovntdqa => (0, true, true),
        Mnemonic::Movlps | Mnemonic::Movlpd => (1, false, false),
        Mnemonic::Movhps | Mnemonic::Movhpd => (2, false, false),
        _ => return None,
    };

    let expected_enc = if vex {
        EncodingKind::VEX
    } else {
        EncodingKind::Legacy
    };
    if i.encoding() != expected_enc {
        return None;
    }

    out.op = op::SSE_MOV;
    out.aux = aux;
    if vex {
        out.flags |= flags::VEX;
    }
    if aligned {
        out.flags |= flags::ALIGNED;
    }

    let vec_reg = match (i.op_kind(0), i.op_kind(1)) {
        (OpKind::Register, OpKind::Memory) => {
            decode_mem(i, bytes, bits, &mut out)?;
            out.flags |= flags::READ_MEM;
            i.op_register(0)
        }
        (OpKind::Memory, OpKind::Register) => {
            decode_mem(i, bytes, bits, &mut out)?;
            out.flags |= flags::MEM_DST | flags::WRITE_MEM;
            i.op_register(1)
        }
        _ => return None,
    };

    let (reg_idx, reg_width) = decode_vec(vec_reg)?;
    if !matches!(out.mem_width, 4 | 8 | 16 | 32) {
        return None;
    }
    if out.mem_width > reg_width {
        return None;
    }
    out.reg = reg_idx;
    out.reg_width = reg_width;
    Some(out)
}

fn decode_mem(i: &Instruction, bytes: &[u8], bits: u32, out: &mut MmioInsn) -> Option<()> {
    if i.is_vsib() {
        return None;
    }
    let mem_bytes = i.memory_size().size();
    if !matches!(mem_bytes, 1 | 2 | 4 | 8 | 16 | 32) {
        return None;
    }
    out.mem_width = mem_bytes as u8;
    out.flags |= flags::HAS_MEM;
    out.seg = decode_seg(i.memory_segment());

    let has_67 = has_addr_size_override(bytes, bits);
    if bits == 64 {
        if has_67 {
            out.flags |= flags::ADDR32;
        }
    } else if has_67 {
        out.flags |= flags::ADDR16;
    } else {
        out.flags |= flags::ADDR32;
    }

    out.base = match i.memory_base() {
        Register::None => NO_REG,
        Register::RIP | Register::EIP => RIP_REG,
        r if r.is_gpr() => r.number() as u8,
        _ => return None,
    };
    let index = i.memory_index();
    out.index = match index {
        Register::None => NO_REG,
        r if r.is_gpr() => r.number() as u8,
        _ => return None,
    };
    out.scale = if index == Register::None {
        0
    } else {
        i.memory_index_scale().trailing_zeros() as u8
    };

    let raw_disp = i.memory_displacement64();
    out.disp = if out.base == RIP_REG {
        // Decoded at IP 0: memory_displacement64() is (next_ip + rel32), wrapped to 32 bits for EIP.
        raw_disp.wrapping_sub(i.next_ip()) as i32 as i64 as u64
    } else if out.has(flags::ADDR32) {
        raw_disp as i32 as i64 as u64
    } else if out.has(flags::ADDR16) {
        raw_disp as i16 as i64 as u64
    } else {
        raw_disp
    };
    Some(())
}

fn has_addr_size_override(insn: &[u8], bits: u32) -> bool {
    let mut has_67 = false;
    for &b in insn {
        match b {
            0x67 => has_67 = true,
            0xf0 | 0xf2 | 0xf3 | 0x66 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => {}
            0x40..=0x4f if bits == 64 => {}
            _ => break,
        }
    }
    has_67
}

fn decode_seg(seg: Register) -> u8 {
    match seg {
        Register::ES => SREG_ES as u8,
        Register::CS => SREG_CS as u8,
        Register::SS => SREG_SS as u8,
        Register::DS | Register::None => SREG_DS as u8,
        Register::FS => SREG_FS as u8,
        Register::GS => SREG_GS as u8,
        _ => SREG_DS as u8,
    }
}

fn set_gpr(r: Register, out: &mut MmioInsn) -> Option<()> {
    let (idx, width, high) = match r {
        Register::AH => (0, 1, true),
        Register::CH => (1, 1, true),
        Register::DH => (2, 1, true),
        Register::BH => (3, 1, true),
        r if r.is_gpr8() => (r.full_register().number() as u8, 1, false),
        r if r.is_gpr16() => (r.full_register().number() as u8, 2, false),
        r if r.is_gpr32() => (r.full_register().number() as u8, 4, false),
        r if r.is_gpr64() => (r.full_register().number() as u8, 8, false),
        _ => return None,
    };
    out.reg = idx;
    out.reg_width = width;
    if high {
        out.flags |= flags::HIGH_REG;
    }
    Some(())
}

fn decode_vec(r: Register) -> Option<(u8, u8)> {
    if r.is_xmm() && r.number() < 16 {
        Some((r.number() as u8, 16))
    } else if r.is_ymm() && r.number() < 16 {
        Some((r.number() as u8, 32))
    } else {
        None
    }
}

fn decode_imm(i: &Instruction, op_idx: u32) -> Option<u64> {
    match i.op_kind(op_idx) {
        OpKind::Immediate8 => Some(u64::from(i.immediate8())),
        OpKind::Immediate8_2nd => Some(u64::from(i.immediate8_2nd())),
        OpKind::Immediate16 => Some(u64::from(i.immediate16())),
        OpKind::Immediate32 => Some(u64::from(i.immediate32())),
        OpKind::Immediate64 => Some(i.immediate64()),
        OpKind::Immediate8to16 => Some(i64::from(i.immediate8to16()) as u64),
        OpKind::Immediate8to32 => Some(i64::from(i.immediate8to32()) as u64),
        OpKind::Immediate8to64 => Some(i.immediate8to64() as u64),
        OpKind::Immediate32to64 => Some(i.immediate32to64() as u64),
        _ => None,
    }
}

fn cmov_cc(m: Mnemonic) -> Option<u8> {
    Some(match m {
        Mnemonic::Cmovo => 0,
        Mnemonic::Cmovno => 1,
        Mnemonic::Cmovb => 2,
        Mnemonic::Cmovae => 3,
        Mnemonic::Cmove => 4,
        Mnemonic::Cmovne => 5,
        Mnemonic::Cmovbe => 6,
        Mnemonic::Cmova => 7,
        Mnemonic::Cmovs => 8,
        Mnemonic::Cmovns => 9,
        Mnemonic::Cmovp => 10,
        Mnemonic::Cmovnp => 11,
        Mnemonic::Cmovl => 12,
        Mnemonic::Cmovge => 13,
        Mnemonic::Cmovle => 14,
        Mnemonic::Cmovg => 15,
        _ => return None,
    })
}

fn setcc_cc(m: Mnemonic) -> Option<u8> {
    Some(match m {
        Mnemonic::Seto => 0,
        Mnemonic::Setno => 1,
        Mnemonic::Setb => 2,
        Mnemonic::Setae => 3,
        Mnemonic::Sete => 4,
        Mnemonic::Setne => 5,
        Mnemonic::Setbe => 6,
        Mnemonic::Seta => 7,
        Mnemonic::Sets => 8,
        Mnemonic::Setns => 9,
        Mnemonic::Setp => 10,
        Mnemonic::Setnp => 11,
        Mnemonic::Setl => 12,
        Mnemonic::Setge => 13,
        Mnemonic::Setle => 14,
        Mnemonic::Setg => 15,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;
    use natemu_abi::execution::BACKING_BYTES;

    #[test]
    fn alu_or_imm32_and_rmw_forms() {
        // or dword ptr [rbx+0x10], 0x100ff
        let i = decode(&[0x81, 0x4b, 0x10, 0xff, 0x00, 0x01, 0x00], 64);
        assert_eq!(i.op, op::ALU);
        assert_eq!(i.aux, 1);
        assert_eq!(i.len, 7);
        assert_eq!((i.mem_width, i.reg_width), (4, 4));
        assert_eq!(
            i.flags,
            flags::HAS_MEM | flags::READ_MEM | flags::WRITE_MEM | flags::MEM_DST | flags::IMM_SRC
        );
        assert_eq!((i.seg, i.reg, i.base, i.index, i.scale), (3, NO_REG, 3, NO_REG, 0));
        assert_eq!((i.disp, i.imm), (0x10, 0x100ff));

        // 32-bit mode: or dword ptr [ebx+0x10], 0x100ff
        let i32 = decode(&[0x81, 0x4b, 0x10, 0xff, 0x00, 0x01, 0x00], 32);
        assert_eq!(i32.op, op::ALU);
        assert_eq!(i32.aux, 1);
        assert!(i32.has(flags::ADDR32));
        assert_eq!((i32.disp, i32.imm), (0x10, 0x100ff));

        // add qword ptr [rax], -1 (imm8to64 sign extension)
        let i64_imm = decode(&[0x48, 0x83, 0x00, 0xff], 64);
        assert_eq!(i64_imm.op, op::ALU);
        assert_eq!(i64_imm.aux, 0);
        assert_eq!((i64_imm.mem_width, i64_imm.reg_width), (8, 8));
        assert_eq!(i64_imm.imm, u64::MAX);

        // cmp [rbx], eax vs cmp eax, [rbx] vs cmp dword ptr [rbx], 5
        let cmp_mr = decode(&[0x39, 0x03], 64);
        assert_eq!(cmp_mr.op, op::ALU);
        assert_eq!(cmp_mr.aux, 7);
        assert_eq!(cmp_mr.flags, flags::HAS_MEM | flags::READ_MEM | flags::MEM_DST);
        assert!(!cmp_mr.has(flags::WRITE_MEM));

        let cmp_rm = decode(&[0x3b, 0x03], 64);
        assert_eq!(cmp_rm.op, op::ALU);
        assert_eq!(cmp_rm.aux, 7);
        assert_eq!(cmp_rm.flags, flags::HAS_MEM | flags::READ_MEM);
        assert!(!cmp_rm.has(flags::MEM_DST));

        let cmp_mi = decode(&[0x83, 0x3b, 0x05], 64);
        assert_eq!(cmp_mi.op, op::ALU);
        assert_eq!(cmp_mi.aux, 7);
        assert_eq!(
            cmp_mi.flags,
            flags::HAS_MEM | flags::READ_MEM | flags::MEM_DST | flags::IMM_SRC
        );
        assert_eq!(cmp_mi.imm, 5);

        // All 8 ALU ops (r, m form)
        let alu_opcodes = [
            (0x03, 0), // add
            (0x0b, 1), // or
            (0x13, 2), // adc
            (0x1b, 3), // sbb
            (0x23, 4), // and
            (0x2b, 5), // sub
            (0x33, 6), // xor
            (0x3b, 7), // cmp
        ];
        for (opc, aux) in alu_opcodes {
            let r = decode(&[opc, 0x03], 64);
            assert_eq!((r.op, r.aux, r.reg, r.base), (op::ALU, aux, 0, 3));
            assert_eq!(r.flags, flags::HAS_MEM | flags::READ_MEM);
        }
    }

    #[test]
    fn mov_variants_and_high_byte_regs() {
        // mov ah, byte ptr [rbx]
        let load_ah = decode(&[0x8a, 0x23], 64);
        assert_eq!((load_ah.op, load_ah.mem_width, load_ah.reg_width, load_ah.reg), (op::MOV, 1, 1, 0));
        assert_eq!(load_ah.flags, flags::HAS_MEM | flags::READ_MEM | flags::HIGH_REG);

        // mov byte ptr [rbx], bh
        let store_bh = decode(&[0x88, 0x3b], 64);
        assert_eq!((store_bh.op, store_bh.mem_width, store_bh.reg_width, store_bh.reg), (op::MOV, 1, 1, 3));
        assert_eq!(
            store_bh.flags,
            flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM | flags::HIGH_REG
        );

        // REX prefix: mov spl/bpl/sil/dil/r8l..r15l, byte ptr [rbx] (NOT HIGH_REG)
        for (rex, modrm_reg, expected_idx) in [
            (0x40u8, 0u8, 0u8), // al
            (0x40, 3, 3),       // bl
            (0x40, 4, 4),       // spl
            (0x40, 5, 5),       // bpl
            (0x40, 6, 6),       // sil
            (0x40, 7, 7),       // dil
            (0x44, 0, 8),       // r8l
            (0x44, 4, 12),      // r12l
            (0x44, 7, 15),      // r15l
        ] {
            let load = decode(&[rex, 0x8a, (modrm_reg << 3) | 3], 64);
            assert_eq!(
                (load.op, load.reg, load.reg_width, load.has(flags::HIGH_REG)),
                (op::MOV, expected_idx, 1, false),
                "rex={rex:#x} modrm_reg={modrm_reg}"
            );
        }
        // All 4 high-byte registers AH/CH/DH/BH without REX
        for (modrm_reg, expected_idx) in [(4u8, 0u8), (5, 1), (6, 2), (7, 3)] {
            let load = decode(&[0x8a, (modrm_reg << 3) | 3], 64);
            assert_eq!(
                (load.op, load.reg, load.reg_width, load.has(flags::HIGH_REG)),
                (op::MOV, expected_idx, 1, true),
                "high modrm_reg={modrm_reg}"
            );
        }

        // mov qword ptr [rbx], -1 (imm32to64)
        let mov_imm = decode(&[0x48, 0xc7, 0x03, 0xff, 0xff, 0xff, 0xff], 64);
        assert_eq!((mov_imm.op, mov_imm.mem_width, mov_imm.imm), (op::MOV, 8, u64::MAX));
        assert!(mov_imm.has(flags::MEM_DST | flags::WRITE_MEM | flags::IMM_SRC));

        // movzx rax, byte ptr [rsi]
        let movzx = decode(&[0x48, 0x0f, 0xb6, 0x06], 64);
        assert_eq!((movzx.op, movzx.mem_width, movzx.reg_width), (op::MOV, 1, 8));
        assert_eq!(movzx.flags, flags::HAS_MEM | flags::READ_MEM);

        // movsx rdx, word ptr [rcx]
        let movsx = decode(&[0x48, 0x0f, 0xbf, 0x11], 64);
        assert_eq!((movsx.op, movsx.mem_width, movsx.reg_width, movsx.reg), (op::MOV, 2, 8, 2));
        assert_eq!(movsx.flags, flags::HAS_MEM | flags::READ_MEM | flags::SIGNED);

        // movsxd rax, dword ptr [rbx]
        let movsxd = decode(&[0x48, 0x63, 0x03], 64);
        assert_eq!((movsxd.op, movsxd.mem_width, movsxd.reg_width), (op::MOV, 4, 8));
        assert!(movsxd.has(flags::SIGNED));

        // movnti qword ptr [rdi], r8
        let movnti = decode(&[0x4c, 0x0f, 0xc3, 0x07], 64);
        assert_eq!((movnti.op, movnti.mem_width, movnti.reg), (op::MOV, 8, 8));
        assert_eq!(movnti.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);

        // movbe r9, qword ptr [r10] and store form
        let movbe_ld = decode(&[0x4d, 0x0f, 0x38, 0xf0, 0x0a], 64);
        assert_eq!((movbe_ld.op, movbe_ld.aux, movbe_ld.reg, movbe_ld.base), (op::MOV, 1, 9, 10));
        assert_eq!(movbe_ld.flags, flags::HAS_MEM | flags::READ_MEM);
        let movbe_st = decode(&[0x4d, 0x0f, 0x38, 0xf1, 0x0a], 64);
        assert_eq!((movbe_st.op, movbe_st.aux, movbe_st.reg, movbe_st.base), (op::MOV, 1, 9, 10));
        assert_eq!(movbe_st.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);

        // moffs64: mov rax, [0x0123456789abcdef]
        let moffs = decode(&[0x48, 0xa1, 0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01], 64);
        assert_eq!((moffs.op, moffs.len, moffs.base, moffs.index), (op::MOV, 10, NO_REG, NO_REG));
        assert_eq!(moffs.disp, 0x0123_4567_89ab_cdef);

        // Reject CR / DR / SREG moves
        assert_eq!(decode(&[0x0f, 0x20, 0xc0], 64), MmioInsn::UNSUPPORTED); // mov rax, cr0
        assert_eq!(decode(&[0x0f, 0x21, 0xc0], 64), MmioInsn::UNSUPPORTED); // mov rax, dr0
        assert_eq!(decode(&[0x8c, 0x03], 64), MmioInsn::UNSUPPORTED); // mov [rbx], es
        assert_eq!(decode(&[0x8e, 0x03], 64), MmioInsn::UNSUPPORTED); // mov es, [rbx]
    }

    #[test]
    fn addressing_modes_segments_rip_sib_and_0x67() {
        // RIP-relative negative disp: mov eax, [rip - 0x20]
        let rip_rel = decode(&[0x8b, 0x05, 0xe0, 0xff, 0xff, 0xff], 64);
        assert_eq!((rip_rel.op, rip_rel.len, rip_rel.base), (op::MOV, 6, RIP_REG));
        assert_eq!(rip_rel.disp as i64, -0x20);
        assert!(!rip_rel.has(flags::ADDR32));

        // 0x67 EIP-relative in 64-bit mode: mov eax, [eip + 0x10]
        let eip_rel = decode(&[0x67, 0x8b, 0x05, 0x10, 0x00, 0x00, 0x00], 64);
        assert_eq!((eip_rel.op, eip_rel.len, eip_rel.base), (op::MOV, 7, RIP_REG));
        assert_eq!(eip_rel.disp, 0x10);
        assert!(eip_rel.has(flags::ADDR32));

        // 64-bit SIB with REX.X + REX.B + scale=8 + disp8: mov r11, [r12 + r13*8 - 8]
        let sib = decode(&[0x4f, 0x8b, 0x5c, 0xec, 0xf8], 64);
        assert_eq!((sib.reg, sib.base, sib.index, sib.scale), (11, 12, 13, 3));
        assert_eq!(sib.disp as i64, -8);

        // 64-bit SIB disp32-only (NO 0x67): mov eax, [0xffffffff_fffff000]
        let abs64 = decode(&[0x8b, 0x04, 0x25, 0x00, 0xf0, 0xff, 0xff], 64);
        assert_eq!((abs64.base, abs64.index, abs64.scale), (NO_REG, NO_REG, 0));
        assert!(!abs64.has(flags::ADDR32));
        assert_eq!(abs64.disp, 0xffff_ffff_ffff_f000);

        // 32-bit mode with 0x67 (ADDR16): mov eax, [bx + si - 4]
        let a16 = decode(&[0x67, 0x8b, 0x40, 0xfc], 32);
        assert!(a16.has(flags::ADDR16));
        assert!(!a16.has(flags::ADDR32));
        assert_eq!((a16.base, a16.index, a16.scale, a16.disp as i64), (3, 6, 0, -4));

        // Segment overrides: ES, CS, SS, DS, FS, GS + default SS for RSP/RBP
        let segs = [
            (0x26, SREG_ES as u8),
            (0x2e, SREG_CS as u8),
            (0x36, SREG_SS as u8),
            (0x3e, SREG_DS as u8),
            (0x64, SREG_FS as u8),
            (0x65, SREG_GS as u8),
        ];
        for (pfx, expected_seg) in segs {
            let s64 = decode(&[pfx, 0x8b, 0x00], 64);
            assert_eq!(s64.seg, expected_seg, "64-bit prefix {pfx:#x}");
            let s32 = decode(&[pfx, 0x8b, 0x00], 32);
            assert_eq!(s32.seg, expected_seg, "32-bit prefix {pfx:#x}");
        }
        // Default SS for [rbp+8] and [rsp+8]
        assert_eq!(decode(&[0x8b, 0x45, 0x08], 64).seg, SREG_SS as u8);
        assert_eq!(decode(&[0x8b, 0x44, 0x24, 0x08], 64).seg, SREG_SS as u8);
        assert_eq!(decode(&[0x8b, 0x45, 0x08], 32).seg, SREG_SS as u8);
    }

    #[test]
    fn test_unary_shift_shld_bit_and_lock() {
        // test byte ptr [rax], 0x80 and test dword ptr [rax], ecx
        let t_imm = decode(&[0xf6, 0x00, 0x80], 64);
        assert_eq!((t_imm.op, t_imm.mem_width, t_imm.imm), (op::TEST, 1, 0x80));
        assert_eq!(t_imm.flags, flags::HAS_MEM | flags::READ_MEM | flags::IMM_SRC);
        let t_reg = decode(&[0x85, 0x08], 64);
        assert_eq!((t_reg.op, t_reg.mem_width, t_reg.reg), (op::TEST, 4, 1));
        assert_eq!(t_reg.flags, flags::HAS_MEM | flags::READ_MEM);

        // lock not / neg / inc / dec
        let l_not = decode(&[0xf0, 0xf7, 0x10], 64);
        assert_eq!(l_not.op, op::NOT);
        assert!(l_not.has(flags::LOCK | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));
        let l_neg = decode(&[0xf0, 0xf7, 0x18], 64);
        assert_eq!(l_neg.op, op::NEG);
        assert!(l_neg.has(flags::LOCK));
        let l_inc = decode(&[0xf0, 0xff, 0x00], 64);
        assert_eq!((l_inc.op, l_inc.aux), (op::INC_DEC, 0));
        assert!(l_inc.has(flags::LOCK));
        let l_dec = decode(&[0xf0, 0xff, 0x08], 64);
        assert_eq!((l_dec.op, l_dec.aux), (op::INC_DEC, 1));
        assert!(l_dec.has(flags::LOCK));

        // shifts: m, 1 / m, imm8 / m, cl
        let shl1 = decode(&[0xd1, 0x20], 64);
        assert_eq!((shl1.op, shl1.aux, shl1.imm), (op::SHIFT, 4, 1));
        assert!(shl1.has(flags::IMM_SRC));
        let sar5 = decode(&[0xc1, 0x38, 0x05], 64);
        assert_eq!((sar5.op, sar5.aux, sar5.imm), (op::SHIFT, 7, 5));
        assert!(sar5.has(flags::IMM_SRC));
        let ror_cl = decode(&[0xd3, 0x08], 64);
        assert_eq!((ror_cl.op, ror_cl.aux), (op::SHIFT, 1));
        assert!(!ror_cl.has(flags::IMM_SRC));

        // shld/shrd m, reg, imm8 / cl
        let shld_i = decode(&[0x0f, 0xa4, 0x18, 0x04], 64);
        assert_eq!((shld_i.op, shld_i.aux, shld_i.reg, shld_i.imm), (op::SHLD_SHRD, 0, 3, 4));
        assert!(shld_i.has(flags::IMM_SRC | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));
        let shrd_cl = decode(&[0x0f, 0xad, 0x18], 64);
        assert_eq!((shrd_cl.op, shrd_cl.aux, shrd_cl.reg), (op::SHLD_SHRD, 1, 3));
        assert!(!shrd_cl.has(flags::IMM_SRC));

        // bt / lock bts / btr / btc (imm8 and reg)
        let bt_i = decode(&[0x0f, 0xba, 0x20, 0x07], 64);
        assert_eq!((bt_i.op, bt_i.aux, bt_i.imm), (op::BIT, 0, 7));
        assert_eq!(bt_i.flags, flags::HAS_MEM | flags::READ_MEM | flags::IMM_SRC);
        let bts_r = decode(&[0xf0, 0x0f, 0xab, 0x0b], 64);
        assert_eq!((bts_r.op, bts_r.aux, bts_r.reg, bts_r.base), (op::BIT, 1, 1, 3));
        assert!(bts_r.has(flags::LOCK | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));
        let btr_i = decode(&[0x0f, 0xba, 0x30, 0x03], 64);
        assert_eq!((btr_i.op, btr_i.aux, btr_i.imm), (op::BIT, 2, 3));
        let btc_r = decode(&[0x0f, 0xbb, 0x10], 64);
        assert_eq!((btc_r.op, btc_r.aux, btc_r.reg), (op::BIT, 3, 2));
        // Invalid LOCK on BT / MOV / CMP
        assert_eq!(decode(&[0xf0, 0x0f, 0xa3, 0x0b], 64), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0xf0, 0x89, 0x03], 64), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0xf0, 0x39, 0x03], 64), MmioInsn::UNSUPPORTED);
    }

    #[test]
    fn atomics_cmov_setcc_bitscan_mul_div() {
        // xchg [rbx], eax (and lock xchg)
        let xchg = decode(&[0x87, 0x03], 64);
        assert_eq!((xchg.op, xchg.reg, xchg.base, xchg.mem_width), (op::XCHG, 0, 3, 4));
        assert_eq!(xchg.flags, flags::HAS_MEM | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM);
        let lxchg = decode(&[0xf0, 0x86, 0x23], 64); // lock xchg [rbx], ah
        assert_eq!((lxchg.op, lxchg.reg), (op::XCHG, 0));
        assert!(lxchg.has(flags::LOCK | flags::HIGH_REG));

        // lock xadd qword ptr [rdi], rsi
        let xadd = decode(&[0xf0, 0x48, 0x0f, 0xc1, 0x37], 64);
        assert_eq!((xadd.op, xadd.reg, xadd.base, xadd.mem_width), (op::XADD, 6, 7, 8));
        assert!(xadd.has(flags::LOCK | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));

        // lock cmpxchg dword ptr [rbx], ecx
        let cmpx = decode(&[0xf0, 0x0f, 0xb1, 0x0b], 64);
        assert_eq!((cmpx.op, cmpx.reg, cmpx.base, cmpx.mem_width), (op::CMPXCHG, 1, 3, 4));
        assert!(cmpx.has(flags::LOCK | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));

        // All 16 CMOVcc and SETcc codes
        for cc in 0u8..16 {
            let cmov = decode(&[0x0f, 0x40 + cc, 0x03], 64);
            assert_eq!((cmov.op, cmov.aux, cmov.reg, cmov.base), (op::CMOV, cc, 0, 3));
            assert_eq!(cmov.flags, flags::HAS_MEM | flags::READ_MEM);

            let setcc = decode(&[0x0f, 0x90 + cc, 0x03], 64);
            assert_eq!((setcc.op, setcc.aux, setcc.mem_width, setcc.base), (op::SETCC, cc, 1, 3));
            assert_eq!(setcc.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);
        }

        // bsf / bsr / tzcnt / lzcnt
        let bsf = decode(&[0x0f, 0xbc, 0x03], 64);
        assert_eq!((bsf.op, bsf.aux, bsf.reg, bsf.base), (op::BITSCAN, 0, 0, 3));
        let bsr = decode(&[0x0f, 0xbd, 0x03], 64);
        assert_eq!((bsr.op, bsr.aux), (op::BITSCAN, 1));
        let tzcnt = decode(&[0xf3, 0x0f, 0xbc, 0x03], 64);
        assert_eq!((tzcnt.op, tzcnt.aux, tzcnt.len), (op::BITSCAN, 2, 4));
        let lzcnt = decode(&[0xf3, 0x0f, 0xbd, 0x03], 64);
        assert_eq!((lzcnt.op, lzcnt.aux, lzcnt.len), (op::BITSCAN, 3, 4));

        // imul 2-op and 3-op
        let imul2 = decode(&[0x0f, 0xaf, 0x03], 64);
        assert_eq!((imul2.op, imul2.reg, imul2.base), (op::IMUL, 0, 3));
        assert_eq!(imul2.flags, flags::HAS_MEM | flags::READ_MEM);
        let imul3 = decode(&[0x48, 0x6b, 0x03, 0xfe], 64); // imul rax, [rbx], -2
        assert_eq!((imul3.op, imul3.reg, imul3.mem_width, imul3.imm as i64), (op::IMUL, 0, 8, -2));
        assert!(imul3.has(flags::IMM_SRC));

        // 1-op mul / imul / div / idiv
        for (modrm, aux) in [(0x23, 0), (0x2b, 1), (0x33, 2), (0x3b, 3)] {
            let md = decode(&[0xf7, modrm], 64);
            assert_eq!((md.op, md.aux, md.mem_width, md.base), (op::MUL_DIV, aux, 4, 3));
            assert_eq!(md.flags, flags::HAS_MEM | flags::READ_MEM);
        }
    }

    #[test]
    fn push_pop_and_call_jmp() {
        // push qword ptr [rbx] (64-bit) and push dword ptr [ebx] (32-bit)
        let push_m64 = decode(&[0xff, 0x33], 64);
        assert_eq!((push_m64.op, push_m64.mem_width, push_m64.reg_width), (op::PUSH, 8, 8));
        assert_eq!(push_m64.flags, flags::HAS_MEM | flags::READ_MEM);
        let push_m32 = decode(&[0xff, 0x33], 32);
        assert_eq!((push_m32.op, push_m32.mem_width, push_m32.reg_width), (op::PUSH, 4, 4));
        assert!(push_m32.has(flags::ADDR32 | flags::HAS_MEM | flags::READ_MEM));

        // push r64 / push imm8 / push imm32 onto MMIO stack (!HAS_MEM)
        let push_r = decode(&[0x50], 64); // push rax
        assert_eq!((push_r.op, push_r.reg, push_r.reg_width, push_r.mem_width), (op::PUSH, 0, 8, 0));
        assert!(!push_r.has(flags::HAS_MEM));
        let push_i8 = decode(&[0x6a, 0xff], 64);
        assert_eq!((push_i8.op, push_i8.reg_width, push_i8.imm), (op::PUSH, 8, u64::MAX));
        assert_eq!(push_i8.flags, flags::IMM_SRC);
        let push_i32 = decode(&[0x68, 0x78, 0x56, 0x34, 0x12], 32);
        assert_eq!((push_i32.op, push_i32.reg_width, push_i32.imm), (op::PUSH, 4, 0x1234_5678));

        // pop qword ptr [rbx] and pop r64
        let pop_m = decode(&[0x8f, 0x03], 64);
        assert_eq!((pop_m.op, pop_m.mem_width, pop_m.reg_width), (op::POP, 8, 8));
        assert_eq!(pop_m.flags, flags::HAS_MEM | flags::WRITE_MEM | flags::MEM_DST);
        let pop_r = decode(&[0x58], 64);
        assert_eq!((pop_r.op, pop_r.reg, pop_r.reg_width), (op::POP, 0, 8));
        assert!(!pop_r.has(flags::HAS_MEM));

        // Reject push/pop segment registers
        assert_eq!(decode(&[0x0f, 0xa0], 64), MmioInsn::UNSUPPORTED); // push fs
        assert_eq!(decode(&[0x0f, 0xa1], 64), MmioInsn::UNSUPPORTED); // pop fs
        assert_eq!(decode(&[0x06], 32), MmioInsn::UNSUPPORTED); // push es

        // Near indirect jmp m / call m
        let jmp_m = decode(&[0xff, 0x23], 64);
        assert_eq!((jmp_m.op, jmp_m.aux, jmp_m.mem_width), (op::CALL_JMP, 0, 8));
        assert_eq!(jmp_m.flags, flags::HAS_MEM | flags::READ_MEM);
        let call_m = decode(&[0xff, 0x13], 32);
        assert_eq!((call_m.op, call_m.aux, call_m.mem_width), (op::CALL_JMP, 1, 4));
        assert_eq!(call_m.flags, flags::HAS_MEM | flags::READ_MEM | flags::ADDR32);

        // Reject far jmp/call and register indirect jmp/call
        assert_eq!(decode(&[0xff, 0x2b], 64), MmioInsn::UNSUPPORTED); // jmp far [rbx]
        assert_eq!(decode(&[0xff, 0x1b], 64), MmioInsn::UNSUPPORTED); // call far [rbx]
        assert_eq!(decode(&[0xff, 0xd0], 64), MmioInsn::UNSUPPORTED); // call rax
    }

    #[test]
    fn sse_and_avx_moves() {
        // movd xmm1, dword ptr [rax]
        let movd = decode(&[0x66, 0x0f, 0x6e, 0x08], 64);
        assert_eq!((movd.op, movd.aux, movd.reg, movd.mem_width, movd.reg_width), (op::SSE_MOV, 0, 1, 4, 16));
        assert_eq!(movd.flags, flags::HAS_MEM | flags::READ_MEM);

        // movq qword ptr [rax], xmm2
        let movq_st = decode(&[0x66, 0x0f, 0xd6, 0x10], 64);
        assert_eq!((movq_st.op, movq_st.aux, movq_st.reg, movq_st.mem_width), (op::SSE_MOV, 0, 2, 8));
        assert_eq!(movq_st.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);

        // movss xmm0, [rbx] and movsd xmm3, [rbx]
        let movss = decode(&[0xf3, 0x0f, 0x10, 0x03], 64);
        assert_eq!((movss.op, movss.aux, movss.mem_width, movss.reg), (op::SSE_MOV, 0, 4, 0));
        let movsd = decode(&[0xf2, 0x0f, 0x10, 0x1b], 64);
        assert_eq!((movsd.op, movsd.aux, movsd.mem_width, movsd.reg), (op::SSE_MOV, 0, 8, 3));

        // movaps xmm0, [rbx] (ALIGNED) and movdqu [rbx], xmm1 (!ALIGNED)
        let movaps = decode(&[0x0f, 0x28, 0x03], 64);
        assert_eq!((movaps.op, movaps.mem_width, movaps.reg_width), (op::SSE_MOV, 16, 16));
        assert_eq!(movaps.flags, flags::HAS_MEM | flags::READ_MEM | flags::ALIGNED);
        let movdqu = decode(&[0xf3, 0x0f, 0x7f, 0x0b], 64);
        assert_eq!((movdqu.op, movdqu.mem_width, movdqu.reg), (op::SSE_MOV, 16, 1));
        assert_eq!(movdqu.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);

        // vmovdqu ymm2, [rax] (VEX, 32B) and vmovaps xmm8, [rax] (VEX + ALIGNED, 16B)
        let vmovdqu256 = decode(&[0xc5, 0xfe, 0x6f, 0x10], 64);
        assert_eq!((vmovdqu256.op, vmovdqu256.reg, vmovdqu256.mem_width, vmovdqu256.reg_width), (op::SSE_MOV, 2, 32, 32));
        assert_eq!(vmovdqu256.flags, flags::HAS_MEM | flags::READ_MEM | flags::VEX);
        let vmovaps128 = decode(&[0xc5, 0x78, 0x28, 0x00], 64);
        assert_eq!((vmovaps128.op, vmovaps128.reg, vmovaps128.mem_width, vmovaps128.reg_width), (op::SSE_MOV, 8, 16, 16));
        assert_eq!(vmovaps128.flags, flags::HAS_MEM | flags::READ_MEM | flags::VEX | flags::ALIGNED);

        // movlps / movlpd (aux=1) and movhps / movhpd (aux=2)
        let movlps = decode(&[0x0f, 0x12, 0x03], 64);
        assert_eq!((movlps.op, movlps.aux, movlps.mem_width), (op::SSE_MOV, 1, 8));
        assert_eq!(movlps.flags, flags::HAS_MEM | flags::READ_MEM);
        let movhps_st = decode(&[0x0f, 0x17, 0x0b], 64);
        assert_eq!((movhps_st.op, movhps_st.aux, movhps_st.reg, movhps_st.mem_width), (op::SSE_MOV, 2, 1, 8));
        assert_eq!(movhps_st.flags, flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM);

        // Reject string movsd (A5), MMX movq, reg-reg vmovss, EVEX vmovaps zmm0
        assert_eq!(decode(&[0xa5], 64), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0xf3, 0xa5], 64), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0x0f, 0x6f, 0x00], 64), MmioInsn::UNSUPPORTED); // MMX movq mm0, [rax]
        assert_eq!(decode(&[0xc5, 0xf2, 0x10, 0xc2], 64), MmioInsn::UNSUPPORTED); // vmovss xmm0, xmm1, xmm2
        assert_eq!(decode(&[0x62, 0xf1, 0x7c, 0x48, 0x28, 0x00], 64), MmioInsn::UNSUPPORTED); // EVEX vmovaps zmm0, [rax]

        // Non-temporal SSE/AVX stores require alignment
        let movntps = decode(&[0x0f, 0x2b, 0x03], 64);
        assert_eq!((movntps.op, movntps.mem_width, movntps.reg), (op::SSE_MOV, 16, 0));
        assert_eq!(
            movntps.flags,
            flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM | flags::ALIGNED
        );
        let vmovntdq = decode(&[0xc5, 0xfd, 0xe7, 0x0b], 64);
        assert_eq!((vmovntdq.op, vmovntdq.mem_width, vmovntdq.reg), (op::SSE_MOV, 32, 1));
        assert_eq!(
            vmovntdq.flags,
            flags::HAS_MEM | flags::MEM_DST | flags::WRITE_MEM | flags::VEX | flags::ALIGNED
        );
    }

    #[test]
    fn mode32_coverage_across_op_classes() {
        // 32-bit movzx, movbe, lock xadd, cmpxchg, cmov, setcc, bitscan, imul, shift, shld, bt, sse/vex
        let movzx = decode(&[0x0f, 0xb6, 0x43, 0x04], 32);
        assert_eq!((movzx.op, movzx.mem_width, movzx.reg_width, movzx.reg, movzx.base, movzx.disp), (op::MOV, 1, 4, 0, 3, 4));
        assert!(movzx.has(flags::ADDR32 | flags::HAS_MEM | flags::READ_MEM));

        let xadd = decode(&[0xf0, 0x0f, 0xc1, 0x0b], 32);
        assert_eq!((xadd.op, xadd.mem_width, xadd.reg, xadd.base), (op::XADD, 4, 1, 3));
        assert!(xadd.has(flags::LOCK | flags::ADDR32 | flags::MEM_DST | flags::READ_MEM | flags::WRITE_MEM));

        let cmpx = decode(&[0xf0, 0x0f, 0xb1, 0x13], 32);
        assert_eq!((cmpx.op, cmpx.mem_width, cmpx.reg, cmpx.base), (op::CMPXCHG, 4, 2, 3));
        assert!(cmpx.has(flags::LOCK | flags::ADDR32));

        let cmov = decode(&[0x0f, 0x45, 0x03], 32);
        assert_eq!((cmov.op, cmov.aux, cmov.reg, cmov.base), (op::CMOV, 5, 0, 3));
        assert!(cmov.has(flags::ADDR32));

        let setcc = decode(&[0x0f, 0x94, 0x03], 32);
        assert_eq!((setcc.op, setcc.aux, setcc.mem_width), (op::SETCC, 4, 1));
        assert!(setcc.has(flags::ADDR32 | flags::MEM_DST | flags::WRITE_MEM));

        let tzcnt = decode(&[0xf3, 0x0f, 0xbc, 0x03], 32);
        assert_eq!((tzcnt.op, tzcnt.aux, tzcnt.mem_width), (op::BITSCAN, 2, 4));
        assert!(tzcnt.has(flags::ADDR32 | flags::READ_MEM));

        let imul3 = decode(&[0x69, 0x03, 0x10, 0x00, 0x00, 0x00], 32);
        assert_eq!((imul3.op, imul3.reg, imul3.imm), (op::IMUL, 0, 0x10));
        assert!(imul3.has(flags::ADDR32 | flags::IMM_SRC));

        let shld = decode(&[0x0f, 0xa4, 0x0b, 0x03], 32);
        assert_eq!((shld.op, shld.aux, shld.reg, shld.imm), (op::SHLD_SHRD, 0, 1, 3));
        assert!(shld.has(flags::ADDR32 | flags::IMM_SRC));

        let vmovdqu = decode(&[0xc5, 0xfa, 0x6f, 0x03], 32); // vmovdqu xmm0, [ebx]
        assert_eq!((vmovdqu.op, vmovdqu.reg, vmovdqu.mem_width, vmovdqu.reg_width), (op::SSE_MOV, 0, 16, 16));
        assert!(vmovdqu.has(flags::VEX | flags::ADDR32 | flags::READ_MEM));
    }

    #[test]
    fn rejects_invalid_truncated_and_unsupported() {
        // Empty, bad bitness, invalid opcode, truncated instruction, string insn, reg-reg ALU, cmpxchg8b/16b
        assert_eq!(decode(&[], 64), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0x8b, 0x03], 16), MmioInsn::UNSUPPORTED);
        assert_eq!(decode(&[0x0f, 0x0b], 64), MmioInsn::UNSUPPORTED); // ud2
        assert_eq!(decode(&[0x81, 0x4b, 0x10, 0xff], 64), MmioInsn::UNSUPPORTED); // truncated imm32
        assert_eq!(decode(&[0xf3, 0xa4], 64), MmioInsn::UNSUPPORTED); // rep movsb
        assert_eq!(decode(&[0x01, 0xc3], 64), MmioInsn::UNSUPPORTED); // add ebx, eax (reg-reg)
        assert_eq!(decode(&[0x8d, 0x43, 0x10], 64), MmioInsn::UNSUPPORTED); // lea eax, [rbx+0x10]
        assert_eq!(decode(&[0x0f, 0xc7, 0x0b], 64), MmioInsn::UNSUPPORTED); // cmpxchg8b [rbx]
        assert_eq!(decode(&[0x48, 0x0f, 0xc7, 0x0b], 64), MmioInsn::UNSUPPORTED); // cmpxchg16b [rbx]
    }

    #[test]
    fn serve_roundtrip_and_validation() {
        let memory = Memory::with_size(BACKING_BYTES).unwrap();
        let area = Area::over(&memory);
        let mut state: State = unsafe { std::mem::zeroed() };

        let mut req = MmioDecodeReq {
            bits: 64,
            len: 7,
            bytes: [0; 16],
        };
        req.bytes[..7].copy_from_slice(&[0x81, 0x4b, 0x10, 0xff, 0x00, 0x01, 0x00]);
        area.write_record(STAGING_OFFSET + REQ_OFFSET, req);
        serve(area, &mut state).unwrap();
        assert_eq!(state.reply, REPLY_DECODE);
        let reply: MmioInsn = area.read_record(STAGING_OFFSET + REPLY_OFFSET);
        assert_eq!((reply.op, reply.aux, reply.imm), (op::ALU, 1, 0x100ff));

        // Bad bits / len rejected with Err
        req.bits = 16;
        area.write_record(STAGING_OFFSET + REQ_OFFSET, req);
        assert!(serve(area, &mut state).is_err());

        req.bits = 64;
        req.len = 16;
        area.write_record(STAGING_OFFSET + REQ_OFFSET, req);
        assert!(serve(area, &mut state).is_err());
    }
}
