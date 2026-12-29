// natemu fexc: guest-memory access-site recording. Included by patches/0004 into FEXCore's JIT/MemoryOps.cpp,
// i.e. inside namespace FEXCore::CPU, so it can use the Arm64JITCore members that emit the ops.
//
// Why here: after RA every IR op has its final physical registers and its emitted native range
// [Begin, End), and the GuestOpcode op (emitted per guest instruction when the PC table is dense, and
// always for an instruction with a memory operand) says which guest instruction is being translated.
// FEX emits IR ops in order and no later pass moves an access across a GuestOpcode, so the "current
// GuestOpcode" is the owning guest instruction. The one exception is a fused push/pop pair (TryPostRAMerge
// skips GuestOpcode), which is recorded as such and carries both guest offsets.
// (fexc_hook.h and <cstring> are included at the top of MemoryOps.cpp by patches/0004.)
#include <fexc_precision.h>

namespace {
// Load/store class of the A64 encoding, excluding PC-relative literal loads (patch-free: one fixed rule).
bool FexcIsMemWord(uint32_t w) {
  return ((w >> 25) & 5) == 4 && (w & 0x3B000000u) != 0x18000000u;
}
// Address form of an A64 load/store word: constant offset and base update, read from the emitted instruction because
// the IR does not know which handler path produced it (Push's NeedsMoveAfterwards path is `stur [base, #-n]` with no
// writeback; the base is updated by a later `sub`). `imm_form` is false for register-offset forms (index from the IR).
struct FexcAddr { bool imm_form; int32_t imm; uint8_t wb; int8_t delta; };
FexcAddr FexcDecodeAddr(uint32_t w) {
  auto sext = [](uint32_t v, int bits) { return int32_t(v << (32 - bits)) >> (32 - bits); };
  const uint32_t kind = (w >> 27) & 7, v = (w >> 26) & 1;
  FexcAddr a {false, 0, 0, 0};
  if (kind == 5) {                                              // ldp/stp/ldpsw/ldnp/stnp
    const uint32_t opc = w >> 30, scale = v ? 2 + opc : (opc == 2 ? 3 : 2), type = (w >> 23) & 3;
    const int32_t imm = sext((w >> 15) & 0x7F, 7) * (1 << scale);
    a.imm_form = true;
    if (type == 3) { a.imm = imm; a.wb = 1; a.delta = int8_t(imm); }
    else if (type == 1) { a.wb = 2; a.delta = int8_t(imm); }
    else a.imm = imm;
  } else if (kind == 7) {                                       // ldr/str/ldur/stur and sized/signed variants
    const uint32_t size = w >> 30, scale = (v && ((w >> 23) & 1) && size == 0) ? 4 : size;
    if ((w >> 24) & 1) { a.imm_form = true; a.imm = int32_t(((w >> 10) & 0xFFF) << scale); }
    else if (!((w >> 21) & 1)) {
      const int32_t imm = sext((w >> 12) & 0x1FF, 9), type = (w >> 10) & 3;
      a.imm_form = true;
      if (type == 3) { a.imm = imm; a.wb = 1; a.delta = int8_t(imm); }
      else if (type == 1) { a.wb = 2; a.delta = int8_t(imm); }
      else a.imm = imm;                                         // ldur/stur (00) and ldtr/sttr (10)
    }
  }
  return a;
}
// FEXC_PUSH_RUN: the registers known 8-byte aligned after word `w` (a bit per register; x0/x1 and sp never), given `m` before it.
// Kept: a load/store writeback of a multiple of 8 on an aligned base. Set: `add|sub{s} xD, xN, #imm{, lsl #12}` (64-bit) of a
// multiple of 8 on an aligned xN, `mov xD, xN` of an aligned xN. In 32-bit code (M2 task 4) the stack slot is 4 bytes: "aligned"
// means 4-byte aligned, the multiples are of 4, and the 32-bit forms `add|sub{s} wD, wN, #imm` and `mov wD, wN` set D too (FEX
// computes `sub esp, 4n` in 32 bits: the low two bits are the same, the upper half zero). Every other write clears its register, conservatively: a
// non-memory word naming it as Rd (bits 0-4: every A64 general-register write but loads, branch with link and the exclusive and
// atomic status registers names Rd there), a load/store naming it as Rt, Rt2 or Rs/Rm, a branch with link x30; `svc` clears all.
// (Branches are the caller's: FexcAfterOp.)
inline int FexcSlot() { return fexc_bits32 ? 4 : 8; }   // the stack slot: what "aligned" means
uint32_t FexcAlignedAfter(uint32_t w, uint32_t m, int slot) {
  const auto bit = [](uint32_t r) { return r < 31 ? 1u << r : 0u; };
  if ((w & 0xffe0001fu) == 0xd4000001u) return 0;
  if ((w & 0xfc000000u) == 0x94000000u || (w & 0xfffffc1fu) == 0xd63f0000u) return m & ~bit(30);
  const uint32_t rd = w & 31, rn = (w >> 5) & 31;
  if (FexcIsMemWord(w)) {
    const FexcAddr A = FexcDecodeAddr(w);
    if (A.wb && !((m >> rn & 1) && A.delta % slot == 0)) m &= ~bit(rn);   // (delta: the amount's low 8 bits, the same residue mod 8/16)
    m &= ~bit(rd);
    if (((w >> 27) & 7) == 5) m &= ~bit((w >> 10) & 31);
    if (!A.imm_form) {
      const uint32_t rs = (w >> 16) & 31;
      m &= ~bit(rs);
      if ((w & 0xbfa07c00u) == 0x08207c00u) m &= ~bit(rs + 1);   // defensive: casp{,a,l,al} overwrites the register pair (Rs, Rs+1)
    }
    return m & ~3u;
  }
  bool set = false;
  const uint32_t sf = fexc_bits32 ? 0x7fffffffu : 0xffffffffu;   // (32-bit code: the wD forms too)
  if ((w & 0x9f800000u & sf) == (0x91000000u & sf)) {   // add/adds/sub/subs xD, xN, #imm{, lsl #12}
    const uint32_t imm = ((w >> 10) & 0xfff) << (12 * ((w >> 22) & 1));
    set = (m >> rn & 1) && imm % slot == 0;
  } else if ((w & 0xffe0ffe0u & sf) == (0xaa0003e0u & sf)) {   // mov xD, xM (orr xD, xzr, xM)
    set = m >> ((w >> 16) & 31) & 1;
  }
  m &= ~bit(rd);
  if (set) m |= bit(rd);
  return m & ~3u;
}
// The target of a direct branch word at `at` (b, bl, b.cond, cbz/cbnz, tbz/tbnz), or -1.
int64_t FexcBranchTarget(uint32_t w, uint32_t at) {
  const auto sext = [](uint32_t v, int bits) { return int64_t(int32_t(v << (32 - bits)) >> (32 - bits)); };
  if ((w & 0x7c000000u) == 0x14000000u) return at + 4 * sext(w & 0x3ffffff, 26);
  if ((w & 0xff000010u) == 0x54000000u) return at + 4 * sext((w >> 5) & 0x7ffff, 19);
  if ((w & 0x7e000000u) == 0x34000000u) return at + 4 * sext((w >> 5) & 0x7ffff, 19);
  if ((w & 0x7e000000u) == 0x36000000u) return at + 4 * sext((w >> 5) & 0x3fff, 14);
  return -1;
}
bool FexcIsNzcvWriter(std::string_view n) {
  // IR ops that write PSTATE NZCV by contract (IR.json). Ops that clobber it only inside their expansion
  // (e.g. a Select with an inline compare) are not listed; the precision verifier (S1b) must cover those.
  static constexpr std::string_view names[] = {"AddWithFlags", "AddNZCV", "CarryInvert", "AXFlag", "RmifNZCV", "CondAddNZCV",
    "CondSubNZCV", "AdcWithFlags", "AdcZeroWithFlags", "SbbWithFlags", "AdcNZCV", "SbbNZCV", "SubWithFlags", "SubNZCV", "TestNZ",
    "TestZ", "AndWithFlags", "ShiftFlags", "RotateFlags", "FCmp", "StoreNZCV"};
  for (auto s : names) if (s == n) return true;
  return false;
}
bool FexcIsOtherMemoryOp(std::string_view n) {
  // Guest-memory IR ops with no site description; the producer must refuse them (contract: unsupported_form).
  static constexpr std::string_view names[] = {"VLoadVectorMasked", "VStoreVectorMasked", "VLoadVectorGatherMasked",
    "VLoadVectorGatherMaskedQPS", "VLoadVectorElement", "VStoreVectorElement", "VBroadcastFromMem", "StoreMemX87SVEOptPredicate",
    "LoadMemX87SVEOptPredicate", "MemSet", "MemCpy", "VStoreNonTemporal", "VStoreNonTemporalPair", "VLoadNonTemporal",
    "AtomicFetchNeg", "CacheLineClear", "CacheLineClean", "CacheLineZero"};   // AtomicFetchNeg: a CAS loop (slice1: patch 0016)
  for (auto s : names) if (s == n) return true;
  return false;
}
// The ops of FexcX87Op's, FexcQuietOp's and FexcTinyCheck's case lists (below), and FexcRunSensitive's test, by op number.
constexpr bool FexcX87OpCase(IR::IROps Op) {
  using IR::IROps;
  switch (Op) {
  case IROps::OP_VFADD: case IROps::OP_VFSUB: case IROps::OP_VFMUL: case IROps::OP_VFDIV: case IROps::OP_VFSQRT:
  case IROps::OP_FLOAT_FTOF: case IROps::OP_FLOAT_FROMGPR_S: case IROps::OP_FLOAT_TOGPR_S: case IROps::OP_FLOAT_TOGPR_ZS:
  case IROps::OP_VECTOR_FTOZS: case IROps::OP_VECTOR_FTOS: case IROps::OP_VECTOR_FTOI: case IROps::OP_FCMP: return true;
  default: return false;
  }
}
constexpr bool FexcQuietOpCase(IR::IROps Op) {
  using IR::IROps;
  return Op == IROps::OP_VFRECP || Op == IROps::OP_VFRSQRT || Op == IROps::OP_VFRECPSCALARINSERT || Op == IROps::OP_VFRSQRTSCALARINSERT;
}
constexpr bool FexcTinyOpCase(IR::IROps Op) {   // (the cases of FexcTinyCheck's switch, which returns for any other op)
  using IR::IROps;
  switch (Op) {
  case IROps::OP_VFADD: case IROps::OP_VFSUB: case IROps::OP_VFMUL: case IROps::OP_VFDIV: case IROps::OP_VFADDP: case IROps::OP_VFCADD:
  case IROps::OP_VFMLA: case IROps::OP_VFMLS: case IROps::OP_VFNMLA: case IROps::OP_VFNMLS:
  case IROps::OP_VFADDV: case IROps::OP_VFADDSCALARINSERT: case IROps::OP_VFSUBSCALARINSERT: case IROps::OP_VFMULSCALARINSERT:
  case IROps::OP_VFDIVSCALARINSERT: case IROps::OP_VFMLASCALARINSERT: case IROps::OP_VFMLSSCALARINSERT: case IROps::OP_VFNMLASCALARINSERT:
  case IROps::OP_VFNMLSSCALARINSERT: case IROps::OP_VFTOFSCALARINSERT: case IROps::OP_FLOAT_FTOF: case IROps::OP_VECTOR_FTOF:
  case IROps::OP_VFCVTN2: return true;
  default: return false;
  }
}
bool FexcRunSensitiveName(IR::IROps Op) {
  const std::string_view Name = IR::GetName(Op);
  return Op != IR::IROps::OP_FEXCX87SLOT && Op != IR::IROps::OP_FEXCX87MAP &&
         Op != IR::IROps::OP_FEXCAVXHIGHSLOT && Op != IR::IROps::OP_FEXCAVXHIGHMAP &&
         (FexcPrecision::SimdFPOp(Op) || Name.starts_with("Fexc") || Name.find("RoundingMode") != Name.npos);
}
// The tests above by op number, built once (the JIT's per-op hooks ask them of every IR op, most of which none names: the name
// tests were 39 string compares each, the others a keyed set lookup per op before the op test).
struct FexcOpNames {
  bool nzcv_writer[IR::IROps::OP_LAST + 1]; bool other_memory[IR::IROps::OP_LAST + 1];
  bool x87[IR::IROps::OP_LAST + 1], quiet[IR::IROps::OP_LAST + 1], tiny[IR::IROps::OP_LAST + 1], run_sensitive[IR::IROps::OP_LAST + 1];
};
const FexcOpNames& FexcNamesByOp() {
  static const FexcOpNames T = [] {
    FexcOpNames t {};
    for (int i = 0; i <= int(IR::IROps::OP_LAST); ++i) {
      const auto Op = IR::IROps(i);
      const std::string_view n = IR::GetName(Op);
      t.nzcv_writer[i] = FexcIsNzcvWriter(n);
      t.other_memory[i] = FexcIsOtherMemoryOp(n);
      t.x87[i] = FexcX87OpCase(Op);
      t.quiet[i] = FexcQuietOpCase(Op);
      t.tiny[i] = FexcTinyOpCase(Op);
      t.run_sensitive[i] = FexcRunSensitiveName(Op);
    }
    return t;
  }();
  return T;
}
} // namespace

// I5a: RCPPS/RCPSS/RSQRTPS/RSQRTSS raise no SIMD exception on x86; FEX's exact division would (ZE, PE, IE): FPSR around it.
bool Arm64JITCore::FexcQuietOp(const IR::IROp_Header* IROp) {
  using IR::IROps;
  return fexc_slice1 && FexcNamesByOp().quiet[IROp->Op] && fexc_fp_quiet.count(FexcGuestBase(Entry) + FexcGuest);   // (FexcQuietOpCase)
}
// The same instructions' fixed results (Intel SDM, RCPPS/RSQRTPS; tools/run_approx_special.py): FEX computes 1/x and 1/sqrt(x)
// exactly, but x86 treats a denormal source as 0.0 of its sign (RCP and RSQRT give the infinity of that sign) and RCP flushes a tiny
// result to 0.0 of its sign, whatever MXCSR's DAZ, FTZ and rounding control say. The results in between stay correctly rounded.
// Integer words only (no FP flag, no FPCR use), computed from the source so that they overlap the divide: one or two words wait
// for its result (the FPSR restore follows them). Each op is a 128-bit vector of singles or a scalar insert (lane 0 only; AVX128
// splits a ymm form in two halves). S is the source register, D the destination, v0/v1 FEX's VTMP1/VTMP2.
//   RCP, before the op: H = the lanes whose source exponent field is 253 or 254 (2^126 <= |x| < 2^128), as 0x7fffffff, in v1,
//       which FEX's RCP lowering leaves alone (a hard check after it). From 1.00000000000110000000001b * 2^126 up the SDM fixes 0.0;
//       below it, from 2^126, the SDM's band allows 0.0 or the approximation; the exact result there is a denormal or 2^-126.
//         shl v1, S, #1; movi v0, #3, lsl #24; add v1, v1, v0; ushr v1, v1, #25; cmeq v1, v1, #0;
//         [scalar: movi v0, #0; ins v0.s[0], v1.s[0]; ushr v1, v0, #1 | vector: ushr v1, v1, #1]
//     after the op: bic D, D, v1                                                                       (0.0 of the result's sign)
//   S is D (the source dies here), before the op (and before RCP's H, which it leaves unchanged; RCP's scalar form after H, with
//       v1 taken: FexcFlushWords, five words): S's denormal lanes become zeros of their sign, and the op gives the infinity of that
//       sign (three words wait for S):
//         movi v0, #0xff, lsl #24; ushr v0, v0, #1; cmtst v0, S, v0; orr v0, #0x80, lsl #24;
//         [scalar: movi v1, #-1; ins v1.s[0], v0.s[0]; and S, S, v1 | vector: and S, S, v0]
//   else, after the op: M = S's denormal lanes (exponent field zero, not a zero), V = S's sign | (M ? 0x7f800000 : 0):
//     shl v0, S, #1; ushr v1, v0, #24; cmeq v1, v1, #0; cmeq v0, v0, #0; bic A, v1, v0;   (scalar: A = v0, then movi v1, #0;
//     ins v1.s[0], v0.s[0], so M is in B = v1, A = v0; vector: M in A = v0, B = v1)
//     shl B, M, #24; mov A, S; sri A, B, #1; sshr B, B, #31; bit D, A, B
static bool FexcApproxScalar(const IR::IROp_Header* IROp) {
  using IR::IROps;
  const bool Scalar = IROp->Op == IROps::OP_VFRECPSCALARINSERT || IROp->Op == IROps::OP_VFRSQRTSCALARINSERT;
  if (IROp->ElementSize != IR::OpSize::i32Bit || IROp->Size != IR::OpSize::i128Bit) std::abort();   // a hard check
  return Scalar;
}
static bool FexcApproxRecp(const IR::IROp_Header* IROp) {
  return IROp->Op == IR::IROps::OP_VFRECP || IROp->Op == IR::IROps::OP_VFRECPSCALARINSERT;
}
static ARMEmitter::ForwardLabel FexcQuietSlow;
static bool FexcQuietFast = false;
static uint32_t FexcQuietBegin = 0;

static void FexcQuietPreOp(Arm64JITCore& J, bool Scalar, bool Recp, ARMEmitter::VRegister Dst, ARMEmitter::VRegister Src) {
  constexpr auto S = ARMEmitter::SubRegSize::i32Bit;
  const bool Dies = Dst == Src;
  if (Dies && !(Recp && Scalar)) {   // the dying source's flush (first: the op waits for it; H does not change)
    J.movi(S, VTMP1.Q(), 0xff, 24);
    J.ushr(S, VTMP1.Q(), VTMP1.Q(), 1);
    J.cmtst(S, VTMP1.Q(), Src.Q(), VTMP1.Q());
    J.dc32(0x4f04'7400 | VTMP1.Idx());   // orr v0.4s, #0x80, lsl #24 (the emitter has no vector ORR immediate)
    if (Scalar) {
      J.movi(ARMEmitter::SubRegSize::i64Bit, VTMP2.Q(), ~0ULL);
      J.ins(S, VTMP2, 0, VTMP1, 0);
      J.and_(Src.Q(), Src.Q(), VTMP2.Q());
    } else {
      J.and_(Src.Q(), Src.Q(), VTMP1.Q());
    }
  }
  if (Recp) {   // H, into VTMP2
    J.shl(S, VTMP2.Q(), Src.Q(), 1);
    J.movi(S, VTMP1.Q(), 3, 24);
    J.add(S, VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
    J.ushr(S, VTMP2.Q(), VTMP2.Q(), 25);
    J.cmeq(S, VTMP2.Q(), VTMP2.Q());
    if (Scalar) {
      J.movi(ARMEmitter::SubRegSize::i64Bit, VTMP1.Q(), 0);
      J.ins(S, VTMP1, 0, VTMP2, 0);
      J.ushr(S, VTMP2.Q(), VTMP1.Q(), 1);
    } else {
      J.ushr(S, VTMP2.Q(), VTMP2.Q(), 1);
    }
  }
}
static void FexcQuietPostOp(Arm64JITCore& J, bool Scalar, bool Recp, ARMEmitter::VRegister Dst, ARMEmitter::VRegister Src,
                            uint32_t OpBegin, const uint8_t* BlockBegin) {
  constexpr auto S = ARMEmitter::SubRegSize::i32Bit;
  if (Recp) {
    // H lives in VTMP2 across the op: no word FEX emitted for it may write v1 (an SIMD/FP data-processing word with Rd = 1;
    // RCP's lowering writes VTMP1, the destination and nothing else).
    for (auto* w = reinterpret_cast<const uint32_t*>(BlockBegin + OpBegin); w < J.GetCursorAddress<const uint32_t*>(); ++w)
      if ((*w & 0x0e00'0000) == 0x0e00'0000 && (*w & 31) == VTMP2.Idx()) std::abort();   // a hard check
    J.bic(Dst.Q(), Dst.Q(), VTMP2.Q());
  }
  if (Dst != Src) {
    J.shl(S, VTMP1.Q(), Src.Q(), 1);
    J.ushr(S, VTMP2.Q(), VTMP1.Q(), 24);
    J.cmeq(S, VTMP2.Q(), VTMP2.Q());
    J.cmeq(S, VTMP1.Q(), VTMP1.Q());
    auto A = VTMP1, B = VTMP2;
    if (Scalar) {
      J.bic(VTMP1.Q(), VTMP2.Q(), VTMP1.Q());
      J.movi(ARMEmitter::SubRegSize::i64Bit, VTMP2.Q(), 0);
      J.ins(S, VTMP2, 0, VTMP1, 0);
      J.shl(S, VTMP2.Q(), VTMP2.Q(), 24);
    } else {
      J.bic(VTMP1.Q(), VTMP2.Q(), VTMP1.Q());
      J.shl(S, VTMP2.Q(), VTMP1.Q(), 24);
    }
    J.mov(A.Q(), Src.Q());
    J.sri(S, A.Q(), B.Q(), 1);
    J.sshr(S, B.Q(), B.Q(), 31);
    J.bit(Dst.Q(), A.Q(), B.Q());
  }
}
// I5a: ROUND* with imm8 bit 3 clear, FISTP m64 and FRNDINT (PE when inexact): whether the op raises it, with a `frintx`.
// With MXCSR.PM == 1 and MXCSR.PE == 1 already committed (`fexc_sse_pe_set`), skip the redundant `frintx` for SSE/AVX ROUND*.
bool Arm64JITCore::FexcRoundInexact() {
  const uint64_t Rip = FexcGuestBase(Entry) + FexcGuest;
  if (!fexc_slice1 || !fexc_round_inexact.count(Rip)) return false;
  if (!fexc_x87.count(Rip) && !FexcX87TrapFlags() && fexc_sse_pe_set) return false;
  return true;
}

// I6: the floating-point ops of an admitted x87 instruction (reduced precision: scalar doubles). Each runs with FPSR cleared
// (x3 keeps MXCSR's flags) and, when the host gave one, under the x87 FPCR (x2 keeps MXCSR's); after it, its FPSR flags go into
// pending flags committed at instruction completion (x0, x1 are free between ops). None uses x0..x3 itself (FEX's TMP1..TMP4).
bool Arm64JITCore::FexcX87Op(const IR::IROp_Header* IROp) {   // (the ops: FexcX87OpCase)
  return fexc_slice1 && FexcNamesByOp().x87[IROp->Op] && fexc_x87.count(FexcGuestBase(Entry) + FexcGuest);
}
// M2 task 4 (fexc_hook.h, "x87 runs"): whether x87 ops run in runs here; the start and the end of a run (x0 and x1 are free
// before an op). `fexc_x87_run`: what is known at the emit cursor, FEXC_RUN_CLOSED, _OPEN, or (32-bit code, at an IR block's
// start) _UNKNOWN: the run byte says, and the start or end is skipped by a branch when it is already so.
static bool FexcX87Runs() { return fexc_slice1 && !FexcX87Exact() && uint64_t(fexc_x87_unmasked) == 0; }
// M2 task 4, lazy x87 flags (fexc_hook.h): FPSR's flags of the run or-ed into the x87 exception word (x0 = FPSR's flag byte after).
static void FexcX87FoldWords(Arm64JITCore& J) {
  J.mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  J.and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0xff);   // IOC DZC OFC UFC IXC, IDC (bits 6:5 are RES0)
  J.ldr(TMP2.W(), STATE, FEXC_X87_EXCEPTIONS);
  J.orr(ARMEmitter::Size::i32Bit, TMP2, TMP2, TMP1);
  J.str(TMP2.W(), STATE, FEXC_X87_EXCEPTIONS);
}
// The end of a hold: the instruction is complete, its flags stay.
static void FexcX87HoldEnd(Arm64JITCore& J) {
  if (fexc_x87_held) J.strb(ARMEmitter::WReg::zr, STATE, FEXC_X87_PENDING);
  fexc_x87_held = false;
}
// M2 task 4, lazy x87 flags: a fault point after a floating-point op of its own x87 instruction needs the hold (the resident
// would take the instruction's flags from FPSR): the check of fexc_x87_hold's list. A form the list lacks has the unit compiled
// again with every x87 instruction held (fexc_x87_hold_all).
static void FexcX87SiteCheck() {
  if (!fexc_x87_fp_seen || fexc_x87_held) return;
  if (!FexcX87TrapFlags() && FexcX87Lazy()) fexc_x87_hold_missing = true;
}
static void FexcX87RunEnd(Arm64JITCore& J) {
  if (fexc_x87_run == FEXC_RUN_CLOSED) return;
  ARMEmitter::ForwardLabel Closed;
  if (fexc_x87_run == FEXC_RUN_UNKNOWN) {
    J.ldrb(TMP1.W(), STATE, FEXC_X87_RUN);
    (void)J.cbz(ARMEmitter::Size::i32Bit, TMP1, &Closed);
  }
  if (FexcX87TrapFlags()) {
    J.strb(ARMEmitter::WReg::zr, STATE, FEXC_X87_RUN);
    J.ldp<ARMEmitter::IndexType::OFFSET>(TMP1.W(), TMP2.W(), STATE, FEXC_CUR_FPCR);
    J.eor(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
    (void)J.cbz(ARMEmitter::Size::i32Bit, TMP1, &Closed);
    J.msr(ARMEmitter::SystemRegister::FPCR, TMP2);
    J.str(TMP2.W(), STATE, FEXC_CUR_FPCR);
    (void)J.Bind(&Closed);
    fexc_x87_run = FEXC_RUN_CLOSED;
    return;
  }
  FexcX87FoldWords(J);   // the run's flags, still in FPSR
  J.ldr(TMP1.W(), STATE, FEXC_X87_FPCR);
  J.msr(ARMEmitter::SystemRegister::FPCR, TMP1);
  J.msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
  J.strb(ARMEmitter::WReg::zr, STATE, FEXC_X87_RUN);
  (void)J.Bind(&Closed);
  fexc_x87_run = FEXC_RUN_CLOSED;
}
static void FexcX87RunStart(Arm64JITCore& J) {
  if (fexc_x87_run == FEXC_RUN_OPEN) return;
  ARMEmitter::ForwardLabel Open, Clean;
  if (fexc_x87_run == FEXC_RUN_UNKNOWN) {
    J.ldrb(TMP1.W(), STATE, FEXC_X87_RUN);
    (void)J.cbnz(ARMEmitter::Size::i32Bit, TMP1, &Open);
  }
  if (FexcX87TrapFlags()) {
    J.movz(ARMEmitter::Size::i32Bit, TMP1, 1);
    J.strb(TMP1.W(), STATE, FEXC_X87_RUN);
    J.ldp<ARMEmitter::IndexType::OFFSET>(TMP2.W(), TMP1.W(), STATE, FEXC_X87_FPCR_TARGET);
    J.eor(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
    (void)J.cbz(ARMEmitter::Size::i32Bit, TMP1, &Open);
    J.msr(ARMEmitter::SystemRegister::FPCR, TMP2);
    J.str(TMP2.W(), STATE, FEXC_CUR_FPCR);
    (void)J.Bind(&Open);
    fexc_x87_run = FEXC_RUN_OPEN;
    return;
  }
  // MXCSR's flags so far go to the SIMD flag byte (none, usually: then FPSR is not written).
  J.mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  (void)J.cbz(ARMEmitter::Size::i32Bit, TMP1, &Clean);
  J.ldrb(TMP2.W(), STATE, FEXC_SIMD_FLAGS);
  J.orr(ARMEmitter::Size::i32Bit, TMP2, TMP2, TMP1);
  J.strb(TMP2.W(), STATE, FEXC_SIMD_FLAGS);
  J.msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
  (void)J.Bind(&Clean);
  J.movz(ARMEmitter::Size::i32Bit, TMP1, 1);
  J.strb(TMP1.W(), STATE, FEXC_X87_RUN);
  // The x87 FPCR: AH and NEP as SSE's, RMode from FCW.RC as it is now (x86 01 down, 10 up are Arm's RM 10, RP 01: the two
  // bits swapped, which `rbit` does), FZ and FIZ clear. Written always: a write of the value FPCR holds costs about 2 ns.
  J.mrs(TMP1, ARMEmitter::SystemRegister::FPCR);
  J.str(TMP1.W(), STATE, FEXC_X87_FPCR);
  J.ldrh(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, FCW));
  J.rbit(ARMEmitter::Size::i32Bit, TMP1, TMP1);
  J.ubfx(ARMEmitter::Size::i32Bit, TMP1, TMP1, 20, 2);
  J.movz(ARMEmitter::Size::i32Bit, TMP2, fexc_no_afp ? 0 : 6);   // (AH and NEP are RES0 without AFP, and must stay clear on an M4 emulating that)
  J.orr(ARMEmitter::Size::i32Bit, TMP1, TMP2, TMP1, ARMEmitter::ShiftType::LSL, 22);
  J.msr(ARMEmitter::SystemRegister::FPCR, TMP1);
  (void)J.Bind(&Open);
  fexc_x87_run = FEXC_RUN_OPEN;
}
void Arm64JITCore::FexcX87Begin() {
  if (FexcX87Runs()) {
    FexcX87RunStart(*this);
    // An m32 operand's convert, the first floating-point op of its instruction: the DE fix-up after the instruction's next op
    // (FexcAfterOp) reads that op's DZC and the instruction's IDC, so neither may be left from earlier in the run. Every flag
    // in FPSR here is of a completed instruction, committed already: when one of the two is set FPSR is cleared (rare).
    // (Lazy flags: those flags are not in the exception word yet; they are or-ed into it first.)
    if (fexc_x87_m32_convert && !fexc_no_afp) {   // (the fix-up is a host with AFP's)
      ARMEmitter::ForwardLabel Set, Clear;
      mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
      (void)tbnz(TMP1, 1, &Set);     // DZC
      (void)tbz(TMP1, 7, &Clear);    // IDC
      (void)Bind(&Set);
      FexcX87FoldWords(*this);
      msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
      (void)Bind(&Clear);
    }
    if (fexc_x87_hold_wanted && !fexc_x87_held) {   // the hold: FPSR's flags before the instruction's own, bit 5 set
      mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
      orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0x20);
      strb(TMP1.W(), STATE, FEXC_X87_PENDING);
      fexc_x87_held = true;
    }
    fexc_x87_fp_seen = true;
    return;
  }
  mrs(TMP4, ARMEmitter::SystemRegister::FPSR);
  msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
  if (fexc_x87_fpcr) {
    mrs(TMP3, ARMEmitter::SystemRegister::FPCR);
    LoadConstant(ARMEmitter::Size::i64Bit, TMP1, uint64_t(fexc_x87_fpcr) & 0xffffffffull); // bit 32: "explicit" (host `X87_FPCR_EXPLICIT`)
    msr(ARMEmitter::SystemRegister::FPCR, TMP1);
  }
}
// I6b: an x87 transcendental, remainder, scale or extract instruction (patch 0023's FexcX87Svc), run whole by the resident on the
// x87 state in the guest-state page: `movz w0, #fn; svc #X87`, fn the D9 opcode's second byte. No register changes (x0 is FEX's
// TMP1); the resident leaves NZCV and every register as they were, and admission accepts the svc only right after that movz in
// that very instruction.
// M2 checkpoint C: the check of an instruction's operand through a limited FS or GS, and the segment's base. The record is
// (limit + 1) << 32 | base for a writable expand-up data segment, else 0 (the resident decides): out of range, or record 0,
// when (limit + 1) - W - offset is negative. W (the operand's width) is fexc's to fill in (JoinSites, from the instruction's
// access sites): the `sub x2, x2, #W` is at the site's access_native_offset. No flag is written; x0..x2 are dead between IR ops.
// The stub's `brk` leaves every register as it was: the resident reads the offset from its register (the site's base_reg) and
// resumes at the continuation with the base in x1.
DEF_OP(FexcSegmentBase) {
  const auto Op = IROp->C<IR::IROp_FexcSegmentBase>();
  using Sz = ARMEmitter::Size;
  const auto Offset = GetReg(Op->Offset);
  auto* Label = FexcStub(FEXC_SITE_SEGMENT, false);
  const size_t Index = fexc_sites.size() - 1;
  fexc_sites[Index].segment = Op->Segment;
  fexc_sites[Index].base_reg = Offset.Idx();
  // The read-only user dispatcher block is next to x28's 2 MiB, before it only at L2 index 511.
  and_(Sz::i64Bit, TMP2, STATE, ~uint64_t(0x1fffff));
  ubfx(Sz::i64Bit, TMP3, STATE, 21, 9);
  add(Sz::i64Bit, TMP3, TMP3, 1);
  lsr(Sz::i64Bit, TMP3, TMP3, 9);
  add(Sz::i64Bit, TMP2, TMP2, 512, true);
  sub(Sz::i64Bit, TMP2, TMP2, TMP3, ARMEmitter::ShiftType::LSL, 22);
  ldr(TMP2, TMP2, Op->Segment == 4 ? 48 : 80);
  lsr(Sz::i64Bit, TMP3, TMP2, 32);
  fexc_sites[Index].access_native_offset = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);   // the word JoinSites fills in
  sub(Sz::i64Bit, TMP3, TMP3, 0);
  sub(Sz::i64Bit, TMP3, TMP3, Offset, ARMEmitter::ExtendedType::UXTW, 0);
  tbnz_OrRestart(TMP3, 63, Label);
  fexc_sites[Index].imm = int32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
  mov(Sz::i32Bit, GetReg(Node), TMP2);
}

// M2 task 4: FLDCW. `ldrh w0, [x28, #fcw]; eor w0, w0, wN; and w0, w0, #0x3f; cbnz w0, K; strh wN, [x28, #fcw]`: a word with
// other exception masks is the resident's (K, a FLDCW stub: the state before the instruction; the masks are in the code
// identity and unmasking a set flag makes an exception pending); else only the rounding and precision controls change.
DEF_OP(FexcFldcw) {
  const auto New = GetReg(IROp->C<IR::IROp_FexcFldcw>()->FCW);
  ldrh(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, FCW));
  eor(ARMEmitter::Size::i32Bit, TMP1, TMP1, New);
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0x3f);
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, FexcStub(FEXC_SITE_FLDCW, false));
  strh(New.W(), STATE, offsetof(FEXCore::Core::CPUState, FCW));
  if (FexcX87TrapFlags()) {
    rbit(ARMEmitter::Size::i32Bit, TMP1, New);
    ubfx(ARMEmitter::Size::i32Bit, TMP1, TMP1, 20, 2);
    ldr(TMP2.W(), STATE, FEXC_X87_FPCR_TARGET);
    bfi(ARMEmitter::Size::i32Bit, TMP2, TMP1, 22, 2);
    str(TMP2.W(), STATE, FEXC_X87_FPCR_TARGET);
  }
}
DEF_OP(FexcLdmxcsr) {
  const auto New = GetReg(IROp->C<IR::IROp_FexcLdmxcsr>()->MXCSR);
  const auto it = fexc_ldmxcsr_length.find(FexcGuestBase(Entry) + FexcGuest);
  if (it == fexc_ldmxcsr_length.end()) ERROR_AND_DIE_FMT("fexc slice1: ldmxcsr outside an ldmxcsr instruction");
  auto* Label = FexcStub(FEXC_SITE_LDMXCSR, false);
  const size_t Index = fexc_sites.size() - 1;
  fexc_sites[Index].base_reg = uint8_t(New.Idx());
  fexc_sites[Index].width = it->second;
  if (FexcX87TrapFlags()) {
    ldr(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, mxcsr));
    eor(ARMEmitter::Size::i32Bit, TMP1, TMP1, New);
    cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, Label);
    fexc_sites[Index].imm = int32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
    return;
  }
  ldr(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, mxcsr));
  eor(ARMEmitter::Size::i32Bit, TMP1, TMP1, New);
  // Under --pe-set (MXCSR.PE == 1 in code_context), clearing bit 5 (PE) must trap to the stub to re-dispatch.
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, fexc_sse_pe_set ? ~uint32_t(0x1f) : ~uint32_t(0x3f));
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, Label);
  msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
  strb(ARMEmitter::WReg::zr, STATE, FEXC_SIMD_FLAGS);
  str(New.W(), STATE, offsetof(FEXCore::Core::CPUState, mxcsr));
  fexc_sites[Index].imm = int32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
}
DEF_OP(FexcCr8Write) {
  const auto Val = GetReg(IROp->C<IR::IROp_FexcCr8Write>()->Val);
  ldrb(TMP1.W(), STATE, FEXC_CR8);
  lsl(ARMEmitter::Size::i32Bit, TMP2, Val, 4);
  sub(ARMEmitter::Size::i32Bit, TMP1, TMP2, TMP1);
  ldrb(TMP3.W(), STATE, FEXC_IRR_ANY);
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP3, TMP1, ARMEmitter::ShiftType::LSR, 31);
  orr(ARMEmitter::Size::i64Bit, TMP1, TMP1, Val, ARMEmitter::ShiftType::LSR, 4);
  cbnz_OrRestart(ARMEmitter::Size::i64Bit, TMP1, FexcStub(FEXC_SITE_CR8, false));
  strb(TMP2.W(), STATE, FEXC_CR8);
}
// M2 task 4: an x87 instruction's stack check as a stub, at the instruction's start (the x87 stack pass's TagStub):
// `lsr w0, wFTW, wI; tbnz w0, #0, K` for a push (the register must be empty), `tbz` for a read (it must not be).
DEF_OP(FexcX87Tag) {
  const auto Op = IROp->C<IR::IROp_FexcX87Tag>();
  lsrv(ARMEmitter::Size::i32Bit, TMP1, GetReg(Op->FTW), GetReg(Op->Index));
  if (Op->Push) tbnz_OrRestart(TMP1, 0, FexcStub(FEXC_SITE_X87TAG, false));
  else tbz_OrRestart(TMP1, 0, FexcStub(FEXC_SITE_X87TAG, false));
}
// M2 task 4: the guess's test. `ldrb w0, [x28, #top]; ldrb w1, [x28, #ftw]; orr w0, w1, w0, lsl #8; sub w0, w0, #V; cbnz w0, K`
// (V = TOP << 8 | tags, under 0x800; no flag is written).
DEF_OP(FexcX87Guess) {
  const uint32_t V = IROp->C<IR::IROp_FexcX87Guess>()->Value;
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags) + FEXCore::X86State::X87FLAG_TOP_LOC);
  ldrb(TMP2.W(), STATE, offsetof(FEXCore::Core::CPUState, AbridgedFTW));
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP2, TMP1, ARMEmitter::ShiftType::LSL, 8);
  sub(ARMEmitter::Size::i32Bit, TMP1, TMP1, V);
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, FexcStub(FEXC_SITE_X87GUESS, false));
}
// M2 task 4, the x87 map (fexc_hook.h): no code. (A unit with a spill slot is not run: the host compiles a shorter one.)
DEF_OP(FexcX87Slot) {
  const auto Op = IROp->C<IR::IROp_FexcX87Slot>();
  if (fexc_x87_slots_guest != ~0u && fexc_x87_slots_guest != FexcGuest) std::abort();   // a hard check: slots left by another instruction
  fexc_x87_slots_guest = FexcGuest;
  fexc_x87_slots[Op->Register & 7] = uint8_t(GetVReg(Op->Value).Idx());
}
DEF_OP(FexcX87Map) {
  const auto Op = IROp->C<IR::IROp_FexcX87Map>();
  FexcX87MapInfo M {FexcInsnNative, FexcGuest, Op->Top, Op->Tags, {}};
  if (fexc_x87_slots_guest != ~0u && fexc_x87_slots_guest != FexcGuest) std::abort();   // a hard check: the map's slots are its instruction's
  std::memcpy(M.reg, fexc_x87_slots, 8);
  std::memset(fexc_x87_slots, 0xff, 8);
  fexc_x87_slots_guest = ~0u;
  // (An instruction that emits no word shares its native offset with the next one, and the x87 state too: one record.)
  if (!fexc_x87_maps.empty() && fexc_x87_maps.back().insn_native_offset == M.insn_native_offset) fexc_x87_maps.pop_back();
  fexc_x87_maps.push_back(M);
}
DEF_OP(FexcAvxHighSlot) {
  const auto Op = IROp->C<IR::IROp_FexcAvxHighSlot>();
  if (fexc_avx_high_slots_guest != ~0u && fexc_avx_high_slots_guest != FexcGuest) std::abort();
  fexc_avx_high_slots_guest = FexcGuest;
  fexc_avx_high_slots[Op->Register & 15] = uint8_t(GetVReg(Op->Value).Idx());
}
DEF_OP(FexcAvxHighMap) {
  const auto Op = IROp->C<IR::IROp_FexcAvxHighMap>();
  FexcAvxHighMapInfo M {FexcInsnNative, FexcGuest, {}};
  if (fexc_avx_high_slots_guest != ~0u && fexc_avx_high_slots_guest != FexcGuest) std::abort();
  std::memcpy(M.reg, fexc_avx_high_slots, 16);
  std::memset(fexc_avx_high_slots, 0xff, 16);
  fexc_avx_high_slots_guest = ~0u;
  for (uint32_t r = 0; r < 16; ++r) {
    if (Op->ZeroMask & (1u << r)) {
      M.reg[r] = FEXC_AVX_HIGH_ZERO;
    }
  }
  if (!fexc_avx_high_maps.empty() && fexc_avx_high_maps.back().insn_native_offset == M.insn_native_offset) fexc_avx_high_maps.pop_back();
  fexc_avx_high_maps.push_back(M);
}
DEF_OP(FexcX87Fold) {
  if (FexcX87TrapFlags()) return;
  if (fexc_x87_run == FEXC_RUN_CLOSED) return;   // FPSR is MXCSR's: every x87 flag is in the word
  ARMEmitter::ForwardLabel Closed;
  if (fexc_x87_run == FEXC_RUN_UNKNOWN) {
    ldrb(TMP1.W(), STATE, FEXC_X87_RUN);
    (void)cbz(ARMEmitter::Size::i32Bit, TMP1, &Closed);
  }
  FexcX87FoldWords(*this);
  (void)Bind(&Closed);
}
DEF_OP(FexcX87Hold) {
  if (FexcX87TrapFlags()) return;
  fexc_x87_hold_wanted = true;   // the first floating-point op of the instruction emits it (FexcX87Begin): none, no flag to drop
}
// `cbz wF, done; ldrb w0, [x28, #pending]; and w0, w0, #0xffffffdf; msr fpsr, x0; done: strb wzr, [x28, #pending]`
DEF_OP(FexcX87Release) {
  if (!fexc_x87_held || FexcX87TrapFlags()) return;
  ARMEmitter::ForwardLabel Done;
  (void)cbz(ARMEmitter::Size::i32Bit, GetReg(IROp->C<IR::IROp_FexcX87Release>()->Fault), &Done);
  ldrb(TMP1.W(), STATE, FEXC_X87_PENDING);
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0xffffffdfu);   // (the hold's bit 5)
  msr(ARMEmitter::SystemRegister::FPSR, TMP1);
  (void)Bind(&Done);
  FexcX87HoldEnd(*this);
}
DEF_OP(FexcX87Svc) {
  const auto Op = IROp->C<IR::IROp_FexcX87Svc>();
  movz(ARMEmitter::Size::i32Bit, TMP1, Op->Function);
  svc(FEXC_SVC_X87);
}
// I6b (I5c): PCMPxSTRx's intermediate result (FEX's VPCMPISTRX/VPCMPESTRX, a host helper otherwise): w = IntRes2 (bits 15:0)
// with SF ZF CF OF in bits 31:28, as FEX's helper and the resident's `natemu_abi::strings::pcmpstr` (the oracle).
// Inline (the default): specialized on the control word (imm8 | REX.W << 8, FEX's own bit 8; imm8 bits 7:6 only select the
// output form, which FEX's IR derives from w). Temporaries only: x0-x3 (TMP1-4), v0/v1 (VTMP1/2), the destination once the
// lengths are read; LHS/RHS/RAX/RDX are read. Forward branches only. NZCV is clobbered (cmp/csel), unlike the trip, and the op
// is not ImplicitFlagClobber: the instruction starts with the guest flags flushed (FEX's flush at every instruction), reads
// none of them, and replaces all four after this op (SetNZCV); its one access, the m128 load, and its site come before it,
// so no site sees NZCV written. Lane masks: a compare's lanes narrowed by `shrn #4` to 4 bits per byte lane or 8 per word lane of
// a 64-bit GPR, compacted to one bit per lane last.
// --string-svc (tests: the resident as the oracle, NATEMU_INLINE_STRING=off): v0 = xmm1, v1 = xmm2/m128, x1 = RAX, x2 = RDX
// for the explicit forms, then `movz w0, #control | explicit << 9; svc #STRING`; w0 out. The resident changes only x0.
void Arm64JITCore::FexcStringSvc(const IR::IROp_Header* IROp, IR::Ref Node) {
  using Sz = ARMEmitter::Size;
  using Sub = ARMEmitter::SubRegSize;
  using Cond = ARMEmitter::Condition;
  using Shift = ARMEmitter::ShiftType;
  const bool Explicit = IROp->Op == IR::OP_VPCMPESTRX;
  uint32_t Control;
  ARMEmitter::VRegister LHS = VTMP1, RHS = VTMP1;
  ARMEmitter::Register RAX = TMP1, RDX = TMP1;
  if (Explicit) {
    const auto Op = IROp->C<IR::IROp_VPCMPESTRX>();
    LHS = GetVReg(Op->LHS); RHS = GetVReg(Op->RHS); RAX = GetReg(Op->RAX); RDX = GetReg(Op->RDX);
    Control = Op->Control;
  } else {
    const auto Op = IROp->C<IR::IROp_VPCMPISTRX>();
    LHS = GetVReg(Op->LHS); RHS = GetVReg(Op->RHS);
    Control = Op->Control;
  }
  const auto Dst = GetReg(Node);
  if (fexc_string_svc) {
    mov(VTMP1.Q(), LHS.Q());
    mov(VTMP2.Q(), RHS.Q());
    if (Explicit) { mov(TMP2, RAX.X()); mov(TMP3, RDX.X()); }
    movz(Sz::i32Bit, TMP1, Control | uint32_t(Explicit) << 9);
    svc(FEXC_SVC_STRING);
    mov(Dst.W(), TMP1.W());
    return;
  }
  const bool Words = Control & 1, Signed = Control & 2, Wide = Control & 1u << 8;
  const uint32_t Agg = Control >> 2 & 3, Pol = Control >> 4 & 3;
  const Sub E = Words ? Sub::i16Bit : Sub::i8Bit;
  const uint32_t N = Words ? 8 : 16, W = Words ? 8 : 4;   // lanes; bits per lane in a lane mask
  const uint32_t All = (1u << N) - 1;
  const auto L1 = TMP2, L2 = TMP3, R = TMP1, T = TMP4;   // the lengths, the result, a temporary
  // A compare's lanes (all ones or zero) to a lane mask in Out (clobbers V).
  const auto LaneMask = [&](ARMEmitter::VRegister V, ARMEmitter::Register Out) {
    shrn(Sub::i8Bit, V.D(), V.D(), 4);
    fmov(Sz::i64Bit, Out, V.D());
  };
  // A lane mask to one bit per lane (bits N-1:0), in place.
  const auto Compact = [&](ARMEmitter::Register X) {
    if (Words) {
      and_(Sz::i64Bit, X, X, 0x0101010101010101ULL);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 7);
      and_(Sz::i64Bit, X, X, 0x0003000300030003ULL);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 14);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 28);
      and_(Sz::i32Bit, X, X, 0xffULL);
    } else {
      and_(Sz::i64Bit, X, X, 0x1111111111111111ULL);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 3);
      and_(Sz::i64Bit, X, X, 0x0303030303030303ULL);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 6);
      and_(Sz::i64Bit, X, X, 0x000f000f000f000fULL);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 12);
      orr(Sz::i64Bit, X, X, X, Shift::LSR, 24);
      and_(Sz::i32Bit, X, X, 0xffffULL);
    }
  };
  // (1 << Len) - 1: the valid elements of a length (at most 16).
  const auto Valid = [&](ARMEmitter::Register Out, ARMEmitter::Register Len) {
    movz(Sz::i32Bit, Out, 1);
    lslv(Sz::i32Bit, Out, Out, Len);
    sub(Sz::i32Bit, Out, Out, 1);
  };
  // The lengths, 0..N: explicit |EAX| / |RAX| (REX.W) saturated to N, implicit the index of the first zero element (N if none).
  if (Explicit) {
    const Sz LenSz = Wide ? Sz::i64Bit : Sz::i32Bit;
    movz(Sz::i32Bit, TMP1, N);
    for (auto [Len, Reg] : {std::pair {L1, RAX}, std::pair {L2, RDX}}) {
      cmp(LenSz, Reg, 0);
      cneg(LenSz, Len, Reg, Cond::CC_MI);
      cmp(LenSz, Len, TMP1);
      csel(LenSz, Len, Len, TMP1, Cond::CC_LS);
    }
  } else {
    for (auto [Len, V] : {std::pair {L1, LHS}, std::pair {L2, RHS}}) {
      cmeq(E, VTMP1.Q(), V.Q());
      LaneMask(VTMP1, TMP1);
      rbit(Sz::i64Bit, TMP1, TMP1);
      clz(Sz::i64Bit, Len, TMP1);
      lsr(Sz::i64Bit, Len, Len, Words ? 3 : 2);
    }
  }
  // IntRes1 in R (bits N-1:0); Dst and T are free.
  ARMEmitter::ForwardLabel Done;
  if (Agg == 0) {   // equal any: RHS[j] (j < len2) equals some LHS[i], i < len1
    ARMEmitter::ForwardLabel Gathered;
    movz(Sz::i32Bit, R, 0);
    (void)cbz(Sz::i32Bit, L1, &Done);
    dup(E, VTMP1.Q(), LHS.Q(), 0);
    cmeq(E, VTMP2.Q(), RHS.Q(), VTMP1.Q());
    for (uint32_t i = 1; i < N; ++i) {
      cmp(Sz::i32Bit, L1, i);
      (void)b(Cond::CC_LS, &Gathered);
      dup(E, VTMP1.Q(), LHS.Q(), i);
      cmeq(E, VTMP1.Q(), RHS.Q(), VTMP1.Q());
      orr(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
    }
    (void)Bind(&Gathered);
    LaneMask(VTMP2, R);
    Compact(R);
    Valid(T, L2);
    and_(Sz::i32Bit, R, R, T);
  } else if (Agg == 1) {   // ranges: LHS[2k] <= RHS[j] <= LHS[2k + 1] for a complete pair (2k + 1 < len1), j < len2
    ARMEmitter::ForwardLabel Gathered;
    lsr(Sz::i32Bit, Dst, L1, 1);
    movz(Sz::i64Bit, T, 0);
    (void)cbz(Sz::i32Bit, Dst, &Gathered);
    for (uint32_t k = 0; k < N / 2; ++k) {
      if (k) {
        cmp(Sz::i32Bit, Dst, k);
        (void)b(Cond::CC_LS, &Gathered);
      }
      dup(E, VTMP1.Q(), LHS.Q(), 2 * k);
      if (Signed) cmge(E, VTMP1.Q(), RHS.Q(), VTMP1.Q()); else cmhs(E, VTMP1.Q(), RHS.Q(), VTMP1.Q());
      dup(E, VTMP2.Q(), LHS.Q(), 2 * k + 1);
      if (Signed) cmge(E, VTMP2.Q(), VTMP2.Q(), RHS.Q()); else cmhs(E, VTMP2.Q(), VTMP2.Q(), RHS.Q());
      and_(VTMP1.Q(), VTMP1.Q(), VTMP2.Q());
      LaneMask(VTMP1, R);
      orr(Sz::i64Bit, T, T, R);
    }
    (void)Bind(&Gathered);
    mov(Sz::i64Bit, R, T);
    Compact(R);
    Valid(T, L2);
    and_(Sz::i32Bit, R, R, T);
  } else if (Agg == 2) {   // equal each: both valid and equal, or both invalid
    cmeq(E, VTMP1.Q(), LHS.Q(), RHS.Q());
    LaneMask(VTMP1, R);
    Compact(R);
    Valid(T, L1);
    Valid(Dst, L2);
    orn(Sz::i32Bit, R, R, T);    // E | !valid1
    eor(Sz::i32Bit, T, T, Dst);  // exactly one valid
    bic(Sz::i32Bit, R, R, T);
    and_(Sz::i32Bit, R, R, uint64_t(All));
  } else {   // equal ordered: for every i < min(len1, N - j): j + i < len2 and LHS[i] == RHS[j + i]
    // The equalities as lane masks: lane j of row i is RHS[j + i] (a rotate by i lanes, the lanes past the vector's end
    // set: not compared). Validity afterwards: the rows are a prefix of len1 and len2 a prefix, so the j + i < len2 of every
    // row holds when it holds for the last one: j + min(len1, N - j) <= len2, i.e. j <= len2 - len1 or len2 = N.
    ARMEmitter::ForwardLabel Gathered;
    movz(Sz::i32Bit, R, All);
    (void)cbz(Sz::i32Bit, L1, &Done);   // no LHS element: every j matches
    for (uint32_t i = 0; i < N; ++i) {
      if (i) {
        cmp(Sz::i32Bit, L1, i);
        (void)b(Cond::CC_LS, &Gathered);
      }
      dup(E, VTMP1.Q(), LHS.Q(), i);
      cmeq(E, VTMP1.Q(), RHS.Q(), VTMP1.Q());
      if (!i) {
        LaneMask(VTMP1, R);
      } else {
        LaneMask(VTMP1, T);
        orr(Sz::i64Bit, T, T, (1ULL << W * i) - 1);
        and_(Sz::i64Bit, R, R, T, Shift::ROR, W * i);
      }
      (void)cbz(Sz::i64Bit, R, &Gathered);
    }
    (void)Bind(&Gathered);
    Compact(R);
    subs(Sz::i32Bit, Dst, L2, L1);
    movz(Sz::i32Bit, T, 2);
    lslv(Sz::i32Bit, T, T, Dst);
    sub(Sz::i32Bit, T, T, 1);
    csel(Sz::i32Bit, T, T, ARMEmitter::Reg::zr, Cond::CC_GE);   // j <= len2 - len1
    cmp(Sz::i32Bit, L2, N);
    csinv(Sz::i32Bit, T, T, ARMEmitter::Reg::zr, Cond::CC_NE);  // len2 = N: every j
    and_(Sz::i32Bit, R, R, T);
  }
  (void)Bind(&Done);
  // IntRes2 by the polarity, then the flags: SF = len1 < N, ZF = len2 < N, CF = IntRes2 != 0, OF = IntRes2[0].
  if (Pol == 1) {
    eor(Sz::i32Bit, R, R, uint64_t(All));
  } else if (Pol == 3) {
    Valid(T, L2);
    eor(Sz::i32Bit, R, R, T);
  }
  sub(Sz::i32Bit, Dst, L1, N);
  and_(Sz::i32Bit, Dst, Dst, 0x80000000ULL);
  sub(Sz::i32Bit, T, L2, N);
  lsr(Sz::i32Bit, T, T, 31);
  orr(Sz::i32Bit, Dst, Dst, T, Shift::LSL, 30);
  cmp(Sz::i32Bit, R, 0);
  cset(Sz::i32Bit, T, Cond::CC_NE);
  orr(Sz::i32Bit, Dst, Dst, T, Shift::LSL, 29);
  and_(Sz::i32Bit, T, R, 1ULL);
  orr(Sz::i32Bit, Dst, Dst, T, Shift::LSL, 28);
  orr(Sz::i32Bit, Dst, Dst, R);
}

void Arm64JITCore::FexcX87End() {
  if (FexcX87Lazy()) return;   // M2 task 4: the flags stay in FPSR (fexc_hook.h)
  const bool Run = fexc_x87_run == FEXC_RUN_OPEN;   // (the run's flags so far: sticky, so committed already but for this op's)
  if (fexc_x87_fpcr && !Run) msr(ARMEmitter::SystemRegister::FPCR, TMP3);
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  if (!Run) msr(ARMEmitter::SystemRegister::FPSR, TMP4);
  // Flags commit at the x87 instruction's end, after any store and stack-fault precedence, even when every exception is masked.
  ldrb(TMP2.W(), STATE, FEXC_X87_PENDING);
  orr(ARMEmitter::Size::i32Bit, TMP2, TMP2, TMP1);
  strb(TMP2.W(), STATE, FEXC_X87_PENDING);
}

// ---------------------------------------------------------------------------------------------
// I5c: unmasked floating-point exceptions (FexcPrecision::PlaceFPChecks places the check ops). Each check is a fault point:
// at its stub the guest state is the state before the instruction (no static register written, the incoming NZCV in PSTATE
// or x25), so the resident delivers or completes from the bank exactly as at an access site. Only x0/x1 are written.
//   SIMD   mrs x0, fpsr; movz w1, #M; and w1, w0, w1; cbnz w1, S      (M: the FPSR bits of the unmasked MXCSR exceptions)
//          ldrb w1, [x28, #simd_flags]; orr w1, w1, w0; strb w1, [x28, #simd_flags]; msr fpsr, xzr
//   x87    ldrb w0, [x28, #x87_pending]; sub w1, wF, #1; and w0, w0, w1 (a stack fault drops the operation's flags: it has
//          precedence, SDM Vol.1 4.9.2); orr w0, w0, wF, lsl #8; orr w0, w0, wO, lsl #9; orr w0, w0, wI, lsl #10;
//          orr w0, w0, wT, lsl #11; movz w1, #M; and w1, w0, w1; cbnz w1, X
//   #MF    (at a waiting instruction's start) ldrb w0, [x28, #ie]; ldrb w1, [x28, #pe]; orr w0, w0, w1, lsl #4;
//          ldr w1, [x28, #exceptions]; orr w0, w0, w1; movz w1, #M; and w0, w0, w1; cbnz w0, P
// ---------------------------------------------------------------------------------------------
void Arm64JITCore::FexcSimdCheckWords(uint32_t Mask, const ARMEmitter::Register* De) {
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  if (De) {   // AFP fallback chunk 3b, row 7: the software denormal flag (nonzero low word) is FPSR bit 7 (IDC) of the check word, which the stub reads (x0)
    and_(ARMEmitter::Size::i32Bit, TMP2, *De, 0x80);
    orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  }
  movz(ARMEmitter::Size::i32Bit, TMP2, Mask);
  and_(ARMEmitter::Size::i32Bit, TMP2, TMP1, TMP2);
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP2, FexcStub(FEXC_SITE_SIMD, false));
  if (!FexcKeepList.empty()) {   // AFP fallback, decision C: the operands the FexcKeep ops named, in the stub's site (see fexc_hook.h)
    uint32_t Imm = 0, Meta = 0;
    bool Half2 = false;
    for (auto [Tag, Reg] : FexcKeepList) {
      const uint32_t M = Tag & 0xff, Pos = Tag >> 8 & 3, Half = Tag >> 10 & 1;
      if (Meta && (Meta & ~0x20u) != (M & ~0x20u)) ERROR_AND_DIE_FMT("fexc slice1 (AFP fallback): the FexcKeep operands of one check disagree");
      Meta = M;
      Half2 |= Half != 0;
      Imm |= uint32_t(Reg) << (5 * (3 * Half + Pos));
    }
    auto& S = fexc_sites.back();
    S.width = uint8_t(Meta | (Half2 ? 0x20u : 0u));
    S.imm = int32_t(Imm);
    S.guest_offset2 = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);   // the word after the branch (a far check's `b` included)
    FexcKeepList.clear();
  }
  ldrb(TMP2.W(), STATE, FEXC_SIMD_FLAGS);
  orr(ARMEmitter::Size::i32Bit, TMP2, TMP2, TMP1);
  strb(TMP2.W(), STATE, FEXC_SIMD_FLAGS);
  msr(ARMEmitter::SystemRegister::FPSR, ARMEmitter::XReg::zr);
}
DEF_OP(FexcSimdCheck) {
  FexcSimdCheckWords(IROp->C<IR::IROp_FexcSimdCheck>()->Mask);
}
// AFP accurate plan, chunk 4 (A): the NaN check of an FMA (FexcPrecision::PlaceFmaChecks): `fcmge vTMP2, vResult, #0` (scalar: lane 0), a
// signalling compare that raises IOC for a NaN lane, so the FPCR.IOE trap is taken at this word; the resident recomputes the NaN lanes from the
// operands the site names and resumes after it. The site (kind FMA) is at the word: width = the mode (bit 3 8-byte elements, bit 4 scalar),
// imm = the operand registers, five bits each (Vector1, Vector2, Addend: crates/abi `tiny::Desc` slots 0..2). The destination VTMP2 is never read.
DEF_OP(FexcFmaCheck) {
  const auto Op = IROp->C<IR::IROp_FexcFmaCheck>();
  const bool Dbl = Op->Mode >> 3 & 1, Scalar = Op->Mode >> 4 & 1;
  const auto R = GetVReg(Op->Result);
  const uint32_t At = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
  if (Scalar) fcmge(Dbl ? ARMEmitter::ScalarRegSize::i64Bit : ARMEmitter::ScalarRegSize::i32Bit, VTMP2, R);
  else fcmge(Dbl ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit, VTMP2.Q(), R.Q());
  FexcSiteInfo S {};
  S.kind = FEXC_SITE_FMA;
  S.guest_offset = FexcGuest;
  S.guest_offset2 = FEXC_NONE32;
  S.insn_native_offset = FexcInsnNative;
  S.native_offset = At;
  S.base_reg = S.index_reg = 0xff;
  S.cf_inverted = FexcCf;
  S.flags_written_before = FexcNzcvWritten;
  S.nzcv = FexcNzcvSaved;
  S.completed_effects = 0;
  S.located = 1;
  S.access_native_offset = FEXC_NONE32;
  S.width = uint8_t(3 | (Op->Mode & 0x18));   // tiny::FMA | ELEM8 | SCALAR
  S.imm = int32_t(uint32_t(GetVReg(Op->Vector1).Idx()) | uint32_t(GetVReg(Op->Vector2).Idx()) << 5 | uint32_t(GetVReg(Op->Addend).Idx()) << 10);
  S.ir_op = "fma_check";
  fexc_sites.push_back(S);
}
DEF_OP(FexcKeep) {   // emits no code: the operand stays live up to the check that follows (the resident reads its register at the stub)
  if (SpillSlots) return;   // a fill could reuse a register an earlier FexcKeep named: no description, the check behaves as before
  const auto Op = IROp->C<IR::IROp_FexcKeep>();
  FexcKeepList.push_back({Op->Tag, uint8_t(GetVReg(Op->Value).Idx())});
}
// AFP accurate plan, chunk 2 (B): the software denormal flag of an op with DE masked goes to FPSR.IDC, where the M4 raises it: the
// resident's bank and `FexcMxcsr` already read it as MXCSR.DE (unless DAZ). A hit skips forward into `mrs; orr; msr`.
//   cbz wD, S; mrs x?, fpsr; orr x?, x?, #0x80; msr fpsr, x?; S:
DEF_OP(FexcSimdDe) {
  const auto Op = IROp->C<IR::IROp_FexcSimdDe>();
  ARMEmitter::ForwardLabel Skip;
  (void)cbz(ARMEmitter::Size::i32Bit, GetReg(Op->De), &Skip);
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  orr(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x80);
  msr(ARMEmitter::SystemRegister::FPSR, TMP1);
  (void)Bind(&Skip);
}
// AFP accurate plan, chunk 2 (B), the screen: a lane whose exponent field is nonzero can never raise DE, so when every examined lane of
// every source is such, the exact test (the span up to FexcSimdSkipEnd) is skipped. `cmtst` of each source with the exponent mask,
// the sources and'ed, the lanes reduced (`uminv`; a scalar op looks at lane 0 only, its low 32 bits), and all ones is `add #1` = 0:
//   mov/dup mask; cmtst D, A, mask; [cmtst T, B, mask; and D, D, T]...; [uminv s, D;] fmov w, s|D; add w, w, #1; cbz w, END
// A zero (or denormal) lane falls into the exact test, so the flag stays exact. Writes VTMP1, VTMP2 and TMP1; no NZCV.
static ARMEmitter::ForwardLabel FexcSpanEnd;
static bool FexcSpanOpen = false;
// The screen's constants, once per compiled unit instead of once per screen (`mov; dup` each). A dynamic vector register that no node of
// the unit holds is free for the whole unit (v2..v15; the guest's xmm registers are static v16..v31), so the constants stay in free
// registers, written after each entry prologue (FexcHoistEmit). Only when nothing in the unit can clobber them: no call (syscall, thunk,
// cpuid, an interpreter fallback, the resident's x87 service) and no spill slot. Per element size (0: 32-bit, 1: 64-bit) E = the
// exponent mask; M = the mantissa mask, and S one scratch register, for the zero tier: a lane with a zero exponent field is a denormal
// only when its mantissa is nonzero, so the exact test is skipped too when no lane of any source is one (zero lanes are exact).
// Without the registers (or in a unit with no FexcSimdSkip: fast mode, AFP, DAZ) the code is the unhoisted one, word for word.
static struct {
  bool HasE[2] {}, HasM[2] {}, HasS {};
  uint8_t E[2] {}, M[2] {}, S {};   // indices into GeneralFPRegisters
} FexcHoist;
// The test at the top of a unit of fexc_x87_run_top (fexc_hook.h) and the run's end it branches to, behind the body
// (FexcEmitStubs): the usual way through the test falls through. (Measured: with the end in line and the test's branch over
// it taken every time, at the block's first words, SciMark's LU lost 16% and the sparse multiply 30%.)
static ARMEmitter::ForwardLabel FexcRunEndStub;
static ARMEmitter::BackwardLabel FexcRunEndBack;
static bool FexcRunEndUsed = false;
// Per-unit straight-line same-page range-check coalescing for non-RSP multi-store runs:
// FexcRangeSeed maps the first store's IR node ID -> span (2..=2048 bytes starting at [R+0]);
// FexcPageSpan[R] tracks the proven same-page byte span from [R+0] within the current straight-line segment.
static std::unordered_map<uint32_t, uint16_t> FexcRangeSeed;
static std::unordered_map<size_t, ARMEmitter::BackwardLabel> FexcRangeBacks;
static std::vector<uint32_t> FexcBlockStartIds;
static uint16_t FexcPageSpan[31] = {};
static bool FexcPageSpanActive = false;
// Whether `Op`, of an instruction that is no x87 instruction, needs the x87 run closed before it (FexcBeforeOp).
static bool FexcRunSensitive(IR::IROps Op) { return FexcNamesByOp().run_sensitive[Op]; }   // (FexcRunSensitiveName)
void Arm64JITCore::FexcHoistPlan() {
  // (Per JIT attempt: the run state of the unit's entry again, and whether its test stands at the top, fexc_hook.h.)
  fexc_x87_run = fexc_x87_run_entry;
  fexc_x87_run_top = false;
  FexcQuietFast = false;
  FexcRunEndStub = {}; FexcRunEndBack = {}; FexcRunEndUsed = false;
  FexcRangeSeed.clear();
  FexcRangeBacks.clear();
  FexcBlockStartIds.clear();
  std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
  FexcPageSpanActive = false;
  if (fexc_push_run && !fexc_step_unit && !RequiresFarARM64Jumps) {
    const uint32_t RspIdx = StaticRegisters.size() > 4 ? StaticRegisters[4].Idx() : 0xffu;
    const uint32_t Slot = uint32_t(FexcSlot());
    struct RangeRun {
      uint32_t FirstNodeID = 0;
      uint32_t Count = 0;
      uint16_t MaxEnd = 0;
      bool HasZero = false;
    };
    for (auto [BlockNode, BlockHeader] : IR->GetBlocks()) {
      RangeRun Cur[31] {};
      auto Flush = [&](uint32_t R) {
        if (R < 31 && Cur[R].Count >= 2 && Cur[R].HasZero && Cur[R].MaxEnd >= 2 && Cur[R].MaxEnd <= 128) {
          FexcRangeSeed[Cur[R].FirstNodeID] = Cur[R].MaxEnd;
        }
        if (R < 31) Cur[R] = {};
      };
      auto FlushAll = [&]() {
        for (uint32_t R = 2; R < 31; ++R) Flush(R);
      };
      bool FirstInBlock = true;
      for (auto [Node, IROp] : IR->GetCode(BlockNode)) {
        const uint32_t NodeId = IR->GetID(Node).Value;
        if (FirstInBlock) {
          FexcBlockStartIds.push_back(NodeId);
          FirstInBlock = false;
        }
        if (IROp->Op == IR::OP_STOREMEM || IROp->Op == IR::OP_STOREMEMTSO) {
          const IR::OrderedNodeWrapper* Addr = IROp->Op == IR::OP_STOREMEM ? &IROp->C<IR::IROp_StoreMem>()->Addr : &IROp->C<IR::IROp_StoreMemTSO>()->Addr;
          const IR::OrderedNodeWrapper* Offset = IROp->Op == IR::OP_STOREMEM ? &IROp->C<IR::IROp_StoreMem>()->Offset : &IROp->C<IR::IROp_StoreMemTSO>()->Offset;
          const uint32_t W = IR::OpSizeToSize(IROp->Size);
          if (W >= 2 && W <= Slot && !fexc_rip_relative.count(NodeId)) {
            int64_t Imm = 0;
            bool Ok = true;
            if (!Offset->IsInvalid()) {
              uint64_t C = 0;
              if (!IsInlineConstant(*Offset, &C)) Ok = false;
              else Imm = int64_t(C);
            }
            if (Ok && Imm >= 0 && Imm <= 128 - int64_t(W) && Imm % int64_t(W) == 0) {
              const uint32_t R = GetReg(*Addr).Idx();
              if (R > 1 && R < 31 && R != RspIdx) {
                auto& Run = Cur[R];
                if (Run.Count == 0) Run.FirstNodeID = NodeId;
                ++Run.Count;
                if (Imm == 0) Run.HasZero = true;
                const uint16_t End = uint16_t(Imm + int64_t(W));
                if (End > Run.MaxEnd) Run.MaxEnd = End;
              }
            }
          }
          continue;
        }
        switch (IROp->Op) {
        case IR::OP_JUMP: case IR::OP_CONDJUMP: case IR::OP_EXITFUNCTION: case IR::OP_BREAK:
        case IR::OP_SYSCALL: case IR::OP_THUNK: case IR::OP_CPUID: case IR::OP_XGETBV:
        case IR::OP_PROCESSORID: case IR::OP_RDRAND: case IR::OP_CALLBACKRETURN:
        case IR::OP_PRINT: case IR::OP_PRINTMSG: case IR::OP_MONOBACKPATCHERWRITE:
        case IR::OP_THREADREMOVECODEENTRY: case IR::OP_FEXCX87SVC:
        case IR::OP_UDIV: case IR::OP_DIV: case IR::OP_MEMSET: case IR::OP_MEMCPY:
        case IR::OP_CASPAIR: case IR::OP_FEXCSIMDSKIP:
        case IR::OP_SELECT:
          FlushAll();
          continue;
        case IR::OP_LOADMEMPAIR: {
          const auto Op = IROp->C<IR::IROp_LoadMemPair>();
          if (Op->Class == IR::RegClass::GPR) {
            Flush(GetReg(Op->OutValue1).Idx());
            Flush(GetReg(Op->OutValue2).Idx());
          }
          continue;
        }
        case IR::OP_LOADCONTEXTPAIR: {
          const auto Op = IROp->C<IR::IROp_LoadContextPair>();
          if (Op->Class == IR::RegClass::GPR) {
            Flush(GetReg(Op->OutValue1).Idx());
            Flush(GetReg(Op->OutValue2).Idx());
          }
          continue;
        }
        case IR::OP_PUSH: Flush(GetReg(IROp->C<IR::IROp_Push>()->Addr).Idx()); continue;
        case IR::OP_POP: Flush(GetReg(IROp->C<IR::IROp_Pop>()->InoutAddr).Idx()); break;
        default: break;
        }
        FallbackInfo Info;
        if (InterpreterOps::GetFallbackHandler(IROp, &Info)) { FlushAll(); continue; }
        if (GetHasDest(IROp->Op) && GetRegClass(Node) == IR::RegClass::GPR) Flush(GetReg(Node).Idx());
      }
      FlushAll();
    }
    std::sort(FexcBlockStartIds.begin(), FexcBlockStartIds.end());
  }
  if (fexc_bits32 && FexcX87Runs() && !fexc_step_unit && fexc_x87.empty() && fexc_x87_run == FEXC_RUN_UNKNOWN) {
    for (auto [BlockNode, BlockHeader] : IR->GetBlocks())
      for (auto [Node, IROp] : IR->GetCode(BlockNode)) fexc_x87_run_top |= FexcRunSensitive(IROp->Op);
  }
  FexcHoist = {};
  if (SpillSlots || !FexcPrecision::SimdSkips) return;   // (no FexcSimdSkip op in the unit: no screen reads the plan)
  uint32_t Used = 0, Count[2] = {};
  for (auto [BlockNode, BlockHeader] : IR->GetBlocks()) {
    for (auto [Node, IROp] : IR->GetCode(BlockNode)) {
      switch (IROp->Op) {
      case IR::OP_FEXCSIMDSKIP: if (!(IROp->C<IR::IROp_FexcSimdSkip>()->Mode >> 10 & 1)) ++Count[IROp->C<IR::IROp_FexcSimdSkip>()->Mode >> 9 & 1]; continue;
      case IR::OP_SYSCALL: case IR::OP_THUNK: case IR::OP_CPUID: case IR::OP_XGETBV: case IR::OP_PROCESSORID: case IR::OP_RDRAND:
      case IR::OP_CALLBACKRETURN: case IR::OP_PRINT: case IR::OP_PRINTMSG: case IR::OP_MONOBACKPATCHERWRITE:
      case IR::OP_THREADREMOVECODEENTRY: case IR::OP_FEXCX87SVC: return;
      default: break;
      }
      FallbackInfo Info;
      if (InterpreterOps::GetFallbackHandler(IROp, &Info)) return;   // a call (conservative: also ops the JIT has its own code for)
      if (GetHasDest(IROp->Op) && GetRegClass(Node) == IR::RegClass::FPR) Used |= 1u << IR::PhysicalRegister(Node).Reg;
      // a pair load has no dest of its own: its two outputs are AllocateFPR nodes outside the block's code list
      if (IROp->Op == IR::OP_LOADMEMPAIR || IROp->Op == IR::OP_LOADCONTEXTPAIR) {
        const auto P = IROp->Op == IR::OP_LOADMEMPAIR ? IR::PhysicalRegister(IROp->C<IR::IROp_LoadMemPair>()->OutValue1) : IR::PhysicalRegister(IROp->C<IR::IROp_LoadContextPair>()->OutValue1);
        const auto Q = IROp->Op == IR::OP_LOADMEMPAIR ? IR::PhysicalRegister(IROp->C<IR::IROp_LoadMemPair>()->OutValue2) : IR::PhysicalRegister(IROp->C<IR::IROp_LoadContextPair>()->OutValue2);
        if (P.AsRegClass() == IR::RegClass::FPR) Used |= 1u << P.Reg | 1u << Q.Reg;
      }
    }
  }
  if (fexc_region && fexc_region_pin_count > 0 && fexc_region_pin_count <= GeneralFPRegisters.size()) {
    Used |= ((1u << fexc_region_pin_count) - 1u) << (GeneralFPRegisters.size() - fexc_region_pin_count);
  }
  uint32_t Free = 0;
  for (size_t i = 0; i < GeneralFPRegisters.size(); ++i) Free |= uint32_t(!(Used >> i & 1)) << i;
  const auto Take = [&](uint8_t& R) { if (!Free) return false; R = uint8_t(__builtin_ctz(Free)); Free &= Free - 1; return true; };
  for (int s = 0; s < 2; ++s) FexcHoist.HasE[s] = Count[s] && Take(FexcHoist.E[s]);
  FexcHoist.HasS = Take(FexcHoist.S);
  for (int s = 0; s < 2; ++s) FexcHoist.HasM[s] = FexcHoist.HasS && FexcHoist.HasE[s] && Take(FexcHoist.M[s]);
}
void Arm64JITCore::FexcHoistEmit() {
  // The unit's first two words (the second entry is the word after them): the test for an open x87 run.
  if (fexc_x87_run_top && fexc_x87_run == FEXC_RUN_UNKNOWN) {
    ldrb(TMP1.W(), STATE, FEXC_X87_RUN);
    (void)cbnz(ARMEmitter::Size::i32Bit, TMP1, &FexcRunEndStub);
    (void)Bind(&FexcRunEndBack);
    fexc_x87_run = FEXC_RUN_CLOSED;
    FexcRunEndUsed = true;
  }
  for (int s = 0; s < 2; ++s) {
    if (!FexcHoist.HasE[s]) continue;
    const auto Sz = s ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit;
    LoadConstant(ARMEmitter::Size::i64Bit, TMP1, s ? 0x7ff0'0000'0000'0000ULL : 0x7f80'0000ULL);
    dup(Sz, GeneralFPRegisters[FexcHoist.E[s]].Q(), TMP1);
    if (!FexcHoist.HasM[s]) continue;
    LoadConstant(ARMEmitter::Size::i64Bit, TMP1, s ? 0x000f'ffff'ffff'ffffULL : 0x007f'ffffULL);
    dup(Sz, GeneralFPRegisters[FexcHoist.M[s]].Q(), TMP1);
  }
}
void Arm64JITCore::FexcRegionPinEmitPrologue() {
  if (fexc_region_pin_count == 0) return;
  for (uint8_t k = 0; k < fexc_region_pin_count; ++k) {
    const uint8_t r = fexc_region_pin_xmm[k];
    const auto V = FexcFPRFixed(uint8_t(StaticFPRegisters.size() + k));
    ldr(V.Q(), STATE, offsetof(FEXCore::Core::CpuStateFrame, State.avx_high[0]) + 16 * r);
  }
}
void Arm64JITCore::FexcRegionPinEmitEpilogue() {
  if (fexc_region_pin_count == 0) return;
  for (uint8_t k = 0; k < fexc_region_pin_count; ++k) {
    if (fexc_region_pin_ro[k]) continue;
    const uint8_t r = fexc_region_pin_xmm[k];
    const auto V = FexcFPRFixed(uint8_t(StaticFPRegisters.size() + k));
    str(V.Q(), STATE, offsetof(FEXCore::Core::CpuStateFrame, State.avx_high[0]) + 16 * r);
  }
}
DEF_OP(FexcSimdSkip) {
  FexcSpanOpen = false;
  const auto Op = IROp->C<IR::IROp_FexcSimdSkip>();
  if (Op->Mode >> 10 & 1) {   // the in-block skip's check (before an instruction whose screens the skip dropped): no span; exits to the dispatcher
    ldrb(TMP1.W(), STATE, FEXC_DE_PENDING);   // when the resident's FP trap handler wrote a result that may be a denormal since the last check
    cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, FexcStub(FEXC_SITE_DENORM, false));
    return;
  }
  if (SpillSlots) return;   // a fill inside the span would be skipped with it: the exact test always runs
  const uint32_t N = Op->Mode & 255;
  const bool Scalar = Op->Mode >> 8 & 1, Dbl = Op->Mode >> 9 & 1;
  const auto Sz = Dbl ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit;
  const IR::OrderedNodeWrapper Src[3] = {Op->A, Op->B, Op->C};
  const bool Hoisted = FexcHoist.HasE[Dbl], Tier2 = FexcHoist.HasM[Dbl];
  // Two vector temporaries only (an extra register spilled FMADDSUB ymm): VTMP1 holds the mask, VTMP2 the lanes. The last source's
  // cmtst overwrites the mask; a third source needs it again (TMP1 still holds it, one `dup`). Hoisted: the mask is E, never written.
  const auto E = Hoisted ? GeneralFPRegisters[FexcHoist.E[Dbl]] : VTMP1;
  if (!Hoisted) {
    LoadConstant(ARMEmitter::Size::i64Bit, TMP1, Dbl ? 0x7ff0'0000'0000'0000ULL : 0x7f80'0000ULL);
    dup(Sz, VTMP1.Q(), TMP1);
  }
  const auto Reduce = [&] {   // all lanes (lane 0 of a scalar op) set: `add #1` = 0, then skip the exact test
    auto Lanes = VTMP2;
    if (!Scalar) {
      uminv(ARMEmitter::SubRegSize::i32Bit, VTMP1.Q(), VTMP2.Q());
      Lanes = VTMP1;
    }
    fmov(ARMEmitter::Size::i32Bit, TMP1, Lanes.S());
    add(ARMEmitter::Size::i32Bit, TMP1, TMP1, 1);
    (void)cbz(ARMEmitter::Size::i32Bit, TMP1, &FexcSpanEnd);
  };
  FexcSpanEnd = {};
  cmtst(Sz, VTMP2.Q(), GetVReg(Src[0]).Q(), E.Q());
  for (uint32_t i = 1; i < N; ++i) {
    cmtst(Sz, VTMP1.Q(), GetVReg(Src[i]).Q(), E.Q());
    and_(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
    if (!Hoisted && i + 1 < N) dup(Sz, VTMP1.Q(), TMP1);
  }
  Reduce();
  if (Tier2) {   // zero tier: a lane is good when its exponent field is nonzero (E) or its mantissa is zero (not M): orn
    const auto M = GeneralFPRegisters[FexcHoist.M[Dbl]], S = GeneralFPRegisters[FexcHoist.S];
    cmtst(Sz, VTMP2.Q(), GetVReg(Src[0]).Q(), E.Q());
    cmtst(Sz, VTMP1.Q(), GetVReg(Src[0]).Q(), M.Q());
    orn(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
    for (uint32_t i = 1; i < N; ++i) {
      cmtst(Sz, VTMP1.Q(), GetVReg(Src[i]).Q(), E.Q());
      cmtst(Sz, S.Q(), GetVReg(Src[i]).Q(), M.Q());
      orn(VTMP1.Q(), VTMP1.Q(), S.Q());
      and_(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
    }
    Reduce();
  }
  FexcSpanOpen = true;
}
DEF_OP(FexcSimdSkipEnd) {
  if (!FexcSpanOpen) return;
  (void)Bind(&FexcSpanEnd);
  FexcSpanOpen = false;
}
DEF_OP(FexcSimdCheckDe) {
  const auto Op = IROp->C<IR::IROp_FexcSimdCheckDe>();
  const auto De = GetReg(Op->De);
  FexcSimdCheckWords(Op->Mask, &De);
}
// Perf chunk 25: STMXCSR/VSTMXCSR's value (FEX's `FexcMxcsr`, fexc_slice1.inc `Classify`): MXCSR as the resident wrote it at the
// block's entry (FEX's CPUState::mxcsr, frame::MXCSR on the host: the controls and the flags banked so far) with the flags
// generated code raised since, exactly as the resident's bank computes them (`sse::bank`, `mxcsr_flags`): FPSR's IOC, DZC,
// OFC, UFC, IXC as IE, ZE, OE, UE, PE and IDC as DE unless DAZ, FPSR or-ed with the SIMD flag byte (the flags checked
// instructions moved there under unmasked exceptions). Only x0/x1 and the destination are written. Without AFP (`afp=0`, AFP
// fallback row 3; none of it on the M4) an FZ flush sets UFC without IXC, so under effective FTZ (FZ, UM masked: MXCSR bits 15
// and 11) the UFC bit also sets PE: `and w1, wD, wD, lsr #4; and w1, w1, w0, lsl #8; ubfx w1, w1, #11, #1; orr w0, w0, w1, lsl #4`
// after the `orr w0, w0, w1` (the same rule as `mxcsr_flags`'s `no_afp`).
//   ldr wD, [x28, #mxcsr]; mrs x0, fpsr; ldrb w1, [x28, #simd_flags]; orr w0, w0, w1; [afp=0: the four above;] and w1, w0, #1; orr wD, wD, w1;
//   ubfx w1, w0, #1, #4; orr wD, wD, w1, lsl #2; ubfx w0, w0, #7, #1; bic w0, w0, wD, lsr #6; orr wD, wD, w0, lsl #1
DEF_OP(FexcMxcsr) {
  const auto Dst = GetReg(Node);
  ldr(Dst.W(), STATE, offsetof(FEXCore::Core::CPUState, mxcsr));
  if (FexcX87TrapFlags()) return;
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  ldrb(TMP2.W(), STATE, FEXC_SIMD_FLAGS);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  if (!HostSupportsAFP) {
    and_(ARMEmitter::Size::i32Bit, TMP2, Dst, Dst, ARMEmitter::ShiftType::LSR, 4);
    and_(ARMEmitter::Size::i32Bit, TMP2, TMP2, TMP1, ARMEmitter::ShiftType::LSL, 8);
    ubfx(ARMEmitter::Size::i32Bit, TMP2, TMP2, 11, 1);
    orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2, ARMEmitter::ShiftType::LSL, 4);
  }
  and_(ARMEmitter::Size::i32Bit, TMP2, TMP1, 1);
  orr(ARMEmitter::Size::i32Bit, Dst, Dst, TMP2);
  ubfx(ARMEmitter::Size::i32Bit, TMP2, TMP1, 1, 4);
  orr(ARMEmitter::Size::i32Bit, Dst, Dst, TMP2, ARMEmitter::ShiftType::LSL, 2);
  ubfx(ARMEmitter::Size::i32Bit, TMP1, TMP1, 7, 1);
  bic(ARMEmitter::Size::i32Bit, TMP1, TMP1, Dst, ARMEmitter::ShiftType::LSR, 6);
  orr(ARMEmitter::Size::i32Bit, Dst, Dst, TMP1, ARMEmitter::ShiftType::LSL, 1);
}
// Perf chunk 26: REP STOS in bulk inside RDI's page (FEX's `FexcRepStos`, before the one-element pass of FexcStringOp; only with
// `--bulk`, in 64-bit addressing). With IA32_MISC_ENABLE's fast-string bit set (its flag byte, which the resident writes at
// every entry: fast strings group iterations only then, SDM Vol.1 7.3.9.3), DF = 0, RDI 8-aligned (any for bytes: every 8-byte half of a store then holds whole,
// naturally aligned elements, each written single-copy atomically) and RCX holding n >= 1 whole 16-byte chunks: min(n, the
// chunks that fit before RDI's page end, <= 256) chunks stored in 64-byte rounds (two 32-byte `stp q0, q0, [x11]` stores,
// each followed by RDI + 32 and RCX - 32 / w) then up to three 16-byte `stp xD, xD, [x11]` rounds (RDI + 16, RCX - 16 / w
// after each), so at every store (each a site) RCX/RDI are those of an iteration boundary and no element after it is written.
// No flags change (no flag-setting word); only x0-x2, v0, RCX and RDI are written. Admission pins these words (structure.rs, `bulk_loop`).
DEF_OP(FexcRepStos) {
  const auto Op = IROp->C<IR::IROp_FexcRepStos>();
  const uint32_t W = Op->Width;
  const auto RCX = StaticRegisters[X86State::REG_RCX].X(), RDI = StaticRegisters[X86State::REG_RDI].X(), RAX = StaticRegisters[X86State::REG_RAX].X();
  constexpr auto X = ARMEmitter::Size::i64Bit;
  ARMEmitter::ForwardLabel Skip, Tail;
  ARMEmitter::BackwardLabel Loop64, Loop16;
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags[FEXC_FAST_STRINGS_LOC]));
  (void)cbz(ARMEmitter::Size::i32Bit, TMP1, &Skip);
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags[X86State::RFLAG_DF_RAW_LOC]));
  (void)tbnz(TMP1, 7, &Skip);
  if (W > 1) {
    and_(X, TMP1, RDI, 7);
    (void)cbnz(X, TMP1, &Skip);
  }
  lsr(X, TMP2, RCX, 4 - FEXCore::ilog2(W));
  and_(X, TMP1, RDI, 0xfff);
  movz(ARMEmitter::Size::i32Bit, TMP3, 0x1000);
  sub(X, TMP1, TMP3, TMP1);
  lsr(X, TMP1, TMP1, 4);
  sub(X, TMP3, TMP2, TMP1);
  and_(X, TMP3, TMP3, TMP3, ARMEmitter::ShiftType::ASR, 63);
  add(X, TMP2, TMP1, TMP3);
  (void)cbz(X, TMP2, &Skip);
  auto D = RAX;
  if (W < 8) {
    if (W == 4) mov(ARMEmitter::Size::i32Bit, TMP3, RAX);
    else and_(X, TMP3, RAX, W == 2 ? 0xffff : 0xff);
    for (uint32_t b = 8 * W; b < 64; b *= 2) orr(X, TMP3, TMP3, TMP3, ARMEmitter::ShiftType::LSL, b);
    D = TMP3;
  }
  lsr(X, TMP1, TMP2, 2);
  (void)cbz(X, TMP1, &Tail);
  dup(ARMEmitter::SubRegSize::i64Bit, VTMP1.Q(), D);
  (void)Bind(&Loop64);
  stp<ARMEmitter::IndexType::OFFSET>(VTMP1.Q(), VTMP1.Q(), RDI);
  add(X, RDI, RDI, 32);
  sub(X, RCX, RCX, 32 / W);
  stp<ARMEmitter::IndexType::OFFSET>(VTMP1.Q(), VTMP1.Q(), RDI);
  add(X, RDI, RDI, 32);
  sub(X, RCX, RCX, 32 / W);
  sub(X, TMP1, TMP1, 1);
  (void)cbnz(X, TMP1, &Loop64);
  and_(X, TMP2, TMP2, 3);
  (void)cbz(X, TMP2, &Skip);
  (void)Bind(&Tail);
  (void)Bind(&Loop16);
  stp<ARMEmitter::IndexType::OFFSET>(D, D, RDI);
  add(X, RDI, RDI, 16);
  sub(X, RCX, RCX, 16 / W);
  sub(X, TMP2, TMP2, 1);
  (void)cbnz(X, TMP2, &Loop16);
  (void)Bind(&Skip);
}
// Bulk REP plan (docs/restructure/bulk-rep-plan.md, section 14): REP MOVSB and MOVSQ moved inside the block, decided once per
// pass (FEX's `FexcRepMovs`, before the one-element pass; only with `--bulk`, in 64-bit addressing, F3 alone, no FS/GS).
// With 2 <= RCX < 2^63 (the branch-free min below is signed), IA32_MISC_ENABLE's fast-string bit set (the resident's flag byte: grouping iterations, here for interrupts,
// only then, SDM Vol.1 7.3.9.3) and DF = 0: x1 = min(RCX, the whole elements before RDI's page end, those before RSI's), so
// every access below lies inside both pages. Of those x1 elements, whole 16-byte rounds go first when there is one, MOVSQ's
// pointers are both 8-aligned and RDI - RSI is outside [1, 15] modulo 4096 (a round's load would precede an earlier element's
// store into its bytes; the page offset is the same in every mapping of a frame, so this covers aliases): `ldp` from RSI,
// `stp` to RDI. The rest, element by element as the x86 element is: `ldr` from RSI, `str` to RDI. RSI, RDI and RCX are stepped
// after each store, so at every access they are an iteration boundary's and no later element is written. An element that
// would cross a page is left to the pass after the op. The cheapest test that most often fails is first. No flags change;
// only x0-x3, RCX, RSI and RDI are written. Admission pins these words (structure.rs, `bulk_movs_loop`).
//   lsr x0, x7, #1; cbz x0, S; tbnz x7, #63, S; ldrb w0, [x28, #fast_strings]; cbz w0, S; ldrb w0, [x28, #df]; tbnz w0, #7, S;
//   and x0, x11, #0xfff; movz w2, #0x1000; sub x0, x2, x0; lsr x0, x0, #log2 w; sub x2, x7, x0; and x2, x2, x2, asr #63; add x1, x0, x2;
//   and x0, x10, #0xfff; movz w2, #0x1000; sub x0, x2, x0; lsr x0, x0, #log2 w; sub x2, x1, x0; and x2, x2, x2, asr #63; add x1, x0, x2;
//   cbz x1, S; lsr x0, x1, #(4 - log2 w); cbz x0, E; [w = 8: orr x2, x10, x11; and x2, x2, #7; cbnz x2, E;]
//   sub x2, x11, x10; sub x2, x2, #1; and x2, x2, #0xfff; sub x2, x2, #15; tbnz x2, #63, E; sub x1, x1, x0, lsl #(4 - log2 w);
//   B: ldp x2, x3, [x10]; stp x2, x3, [x11]; add x10, x10, #16; add x11, x11, #16; sub x7, x7, #16/w; sub x0, x0, #1; cbnz x0, B;
//   E: cbz x1, S; L: ldr(b) x2, [x10]; str(b) x2, [x11]; add x10, x10, #w; add x11, x11, #w; sub x7, x7, #1; sub x1, x1, #1;
//   cbnz x1, L; S:
DEF_OP(FexcRepMovs) {
  const auto Op = IROp->C<IR::IROp_FexcRepMovs>();
  const uint32_t W = Op->Width, Lw = FEXCore::ilog2(W), Sr = 4 - Lw;
  const auto RCX = StaticRegisters[X86State::REG_RCX].X(), RSI = StaticRegisters[X86State::REG_RSI].X(),
             RDI = StaticRegisters[X86State::REG_RDI].X();
  constexpr auto X = ARMEmitter::Size::i64Bit;
  ARMEmitter::ForwardLabel Skip, Elements;
  ARMEmitter::BackwardLabel Rounds, Element;
  lsr(X, TMP1, RCX, 1);
  (void)cbz(X, TMP1, &Skip);
  (void)tbnz(RCX, 63, &Skip);   // (review B1) RCX >= 2^63: the branch-free min below holds only under 2^63
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags[FEXC_FAST_STRINGS_LOC]));
  (void)cbz(ARMEmitter::Size::i32Bit, TMP1, &Skip);
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags[X86State::RFLAG_DF_RAW_LOC]));
  (void)tbnz(TMP1, 7, &Skip);
  bool First = true;
  for (const auto P : {RDI, RSI}) {   // x1 = min(RCX | x1, the whole elements before P's page end)
    and_(X, TMP1, P, 0xfff);
    movz(ARMEmitter::Size::i32Bit, TMP3, 0x1000);
    sub(X, TMP1, TMP3, TMP1);
    lsr(X, TMP1, TMP1, Lw);
    sub(X, TMP3, First ? RCX : TMP2, TMP1);
    and_(X, TMP3, TMP3, TMP3, ARMEmitter::ShiftType::ASR, 63);
    add(X, TMP2, TMP1, TMP3);
    First = false;
  }
  (void)cbz(X, TMP2, &Skip);
  lsr(X, TMP1, TMP2, Sr);
  (void)cbz(X, TMP1, &Elements);
  if (W > 1) {
    orr(X, TMP3, RSI, RDI);
    and_(X, TMP3, TMP3, 7);
    (void)cbnz(X, TMP3, &Elements);
  }
  sub(X, TMP3, RDI, RSI);
  sub(X, TMP3, TMP3, 1);
  and_(X, TMP3, TMP3, 0xfff);
  sub(X, TMP3, TMP3, 15);
  (void)tbnz(TMP3, 63, &Elements);
  sub(X, TMP2, TMP2, TMP1, ARMEmitter::ShiftType::LSL, Sr);
  (void)Bind(&Rounds);
  ldp<ARMEmitter::IndexType::OFFSET>(TMP3, TMP4, RSI);
  stp<ARMEmitter::IndexType::OFFSET>(TMP3, TMP4, RDI);
  add(X, RSI, RSI, 16);
  add(X, RDI, RDI, 16);
  sub(X, RCX, RCX, 16 / W);
  sub(X, TMP1, TMP1, 1);
  (void)cbnz(X, TMP1, &Rounds);
  (void)Bind(&Elements);
  (void)cbz(X, TMP2, &Skip);
  (void)Bind(&Element);
  if (W == 1) {
    ldrb(TMP3.W(), RSI, int32_t(0));
    strb(TMP3.W(), RDI, int32_t(0));
  } else {
    ldr(TMP3, RSI, uint32_t(0));
    str(TMP3, RDI, uint32_t(0));
  }
  add(X, RSI, RSI, W);
  add(X, RDI, RDI, W);
  sub(X, RCX, RCX, 1);
  sub(X, TMP2, TMP2, 1);
  (void)cbnz(X, TMP2, &Element);
  (void)Bind(&Skip);
}
DEF_OP(FexcAddSxtw) {
  const auto Op = IROp->C<IR::IROp_FexcAddSxtw>();
  add(ARMEmitter::Size::i64Bit, GetReg(Node), GetReg(Op->Base), GetReg(Op->Idx), ARMEmitter::ExtendedType::SXTW, Op->Shift);
}
// Gather plan (docs/restructure/gather-fast-path-plan.md 2.2): one element of an AVX2 gather inside the block (FEX's
// `FexcGatherLoad`, AVX128_VPGATHER under `--bulk`): `umov w0|x0, vM.s|d[lane]; tbz w0|x0, #31|#63, +8; ldr s|d<out>, [xA]`
// (or unconditional 1-word `ldr s|d<out>, [xA]` when `MaskAllOnes`).
DEF_OP(FexcGatherLoad) {
  const auto Op = IROp->C<IR::IROp_FexcGatherLoad>();
  const auto Dst = GetVReg(Node);
  const auto Addr = GetReg(Op->Addr);
  const bool Dbl = IROp->Size == IR::OpSize::i64Bit;
  if (Op->MaskAllOnes) {
    if (Dbl) ldr(Dst.D(), Addr, 0);
    else ldr(Dst.S(), Addr, 0);
    return;
  }
  const auto Mask = GetVReg(Op->Mask);
  ARMEmitter::ForwardLabel Skip;
  if (Dbl) umov<ARMEmitter::SubRegSize::i64Bit>(TMP1, Mask, Op->Lane);
  else umov<ARMEmitter::SubRegSize::i32Bit>(TMP1, Mask, Op->Lane);
  (void)tbz(TMP1, Dbl ? 63 : 31, &Skip);
  if (Dbl) ldr(Dst.D(), Addr, 0);
  else ldr(Dst.S(), Addr, 0);
  (void)Bind(&Skip);
}
// Inline VMASKMOVPS/PD and VPMASKMOVD/Q load element (`FexcMaskLoad`, AVX128_VMASKMOVImpl under `--bulk`):
//   umov w0|x0, vM.s|d[lane]; tbz w0|x0, #31|#63, +8; ldr s|d<out>, [xBase, #Offset]
DEF_OP(FexcMaskLoad) {
  const auto Op = IROp->C<IR::IROp_FexcMaskLoad>();
  const auto Dst = GetVReg(Node), Mask = GetVReg(Op->Mask);
  const auto Addr = GetReg(Op->Addr);
  const bool Dbl = IROp->ElementSize == IR::OpSize::i64Bit;
  ARMEmitter::ForwardLabel Skip;
  if (Dbl) umov<ARMEmitter::SubRegSize::i64Bit>(TMP1, Mask, Op->Lane);
  else umov<ARMEmitter::SubRegSize::i32Bit>(TMP1, Mask, Op->Lane);
  (void)tbz(TMP1, Dbl ? 63 : 31, &Skip);
  if (Dbl) ldr(Dst.D(), Addr, uint32_t(Op->Offset));
  else ldr(Dst.S(), Addr, uint32_t(Op->Offset));
  (void)Bind(&Skip);
}
// Inline VMASKMOVPS/PD and VPMASKMOVD/Q store (`FexcMaskStore`, AVX128_VMASKMOVImpl under `--bulk`):
// 1. All-masked-off early exit with zero memory accesses.
// 2. Single-branch watchpoint + 4 KiB page-cross / 4 GiB / 2^64 wrap preflight to FEXC_SITE_MASKMOV (brk #17).
// 3. Per-lane conditional stores on the same 4 KiB page (all-or-nothing fault/MMIO/SMC precision).
DEF_OP(FexcMaskStore) {
  const auto Op = IROp->C<IR::IROp_FexcMaskStore>();
  const auto Base = GetReg(Op->Addr).X();
  const auto MaskLo = GetVReg(Op->MaskLo), DataLo = GetVReg(Op->DataLo);
  const bool Is256 = IROp->Size == IR::OpSize::i256Bit;
  const bool Dbl = IROp->ElementSize == IR::OpSize::i64Bit;
  const uint32_t VecBytes = Is256 ? 32u : 16u;
  const uint32_t Ew = Dbl ? 8u : 4u;
  const uint32_t PerData = 16u / Ew;
  const uint32_t N = VecBytes / Ew;
  const auto MaskHi = Is256 ? GetVReg(Op->MaskHi) : MaskLo;
  const auto DataHi = Is256 ? GetVReg(Op->DataHi) : DataLo;
  ARMEmitter::ForwardLabel Done;

  auto Mcomb = MaskLo;
  if (Is256) {
    orr(VTMP1.Q(), MaskLo.Q(), MaskHi.Q());
    Mcomb = VTMP1;
  }
  if (Dbl) {
    shrn(ARMEmitter::SubRegSize::i32Bit, VTMP1.D(), Mcomb.D(), 32);
    fmov(ARMEmitter::Size::i64Bit, TMP1, VTMP1.D());
    and_(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x8000'0000'8000'0000ULL);
  } else {
    shrn(ARMEmitter::SubRegSize::i16Bit, VTMP1.D(), Mcomb.D(), 16);
    fmov(ARMEmitter::Size::i64Bit, TMP1, VTMP1.D());
    and_(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x8000'8000'8000'8000ULL);
  }
  (void)cbz(ARMEmitter::Size::i64Bit, TMP1, &Done);

  add(ARMEmitter::Size::i64Bit, TMP1, Base, VecBytes - 1);
  eor(ARMEmitter::Size::i64Bit, TMP1, TMP1, Base);
  and_(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x1000ULL);
  ldrb(TMP2.W(), STATE, int32_t(FEXC_WATCH_ARMED));
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, FexcStub(FEXC_SITE_MASKMOV, false));

  for (uint32_t i = 0; i < N; ++i) {
    const bool Hi = i >= PerData;
    const uint32_t Lane = i % PerData;
    const uint32_t Off = i * Ew;
    const auto M = Hi ? MaskHi : MaskLo;
    const auto D = Hi ? DataHi : DataLo;
    ARMEmitter::ForwardLabel Skip;
    if (Dbl) umov<ARMEmitter::SubRegSize::i64Bit>(TMP1, M, Lane);
    else umov<ARMEmitter::SubRegSize::i32Bit>(TMP1, M, Lane);
    (void)tbz(TMP1, Dbl ? 63 : 31, &Skip);
    if (Lane == 0) {
      if (Dbl) str(D.D(), Base, Off);
      else str(D.S(), Base, Off);
    } else {
      dup(Dbl ? ARMEmitter::ScalarRegSize::i64Bit : ARMEmitter::ScalarRegSize::i32Bit, VTMP1, D, Lane);
      if (Dbl) str(VTMP1.D(), Base, Off);
      else str(VTMP1.S(), Base, Off);
    }
    (void)Bind(&Skip);
  }
  (void)Bind(&Done);
}
// DPPS's first add level, between VFAddV's two `faddp` (SDM DPPS: "Exceptions are determined separately for each add and
// multiply operation, in the order of their execution"; the multiply has its own check op, PlaceFPChecks): the two sums'
// exact-tiny test and their check. Nothing of the instruction is committed yet, so the state before it holds here too.
void Arm64JITCore::FexcSimdStep(ARMEmitter::VRegister R) {
  if (fexc_simd_checked.count(FexcGuestBase(Entry) + FexcGuest)) {
    FexcTinyLanes(R, 4, 2, uint64_t(fexc_simd_unmasked));
    FexcSimdCheckWords(FexcPrecision::SimdCheckMask());
  }
  FexcDenormalStep(R, 4);   // the second add level's inputs are these sums: its DE belongs to the final check
}
// AFP fallback chunk 3b, row 7: the software DE of one add level of DPPS/DPPD (VFAddV: `faddp` of the products, then of the two sums),
// whose inputs only exist inside the JIT's op: before the level, or after the previous level's check. The 32-bit form tests the pairs
// (0,1) and (2,3) of V (the sums are in lanes 0,1 and again in 2,3: the same pair twice), the 64-bit form the one pair. A pair is DE
// when one of its two values is a denormal and neither is a NaN (x86's precedence, as `SoftDe`); then FPSR.IDC is set (only when
// the flag is: a forward branch round `mrs; orr; msr`), for the check that follows the level. Writes VTMP1, VTMP2, TMP1 (the
// check's own), TMP3 and TMP4; no NZCV. Nothing without AFP, or in an instruction with neither a check with DE unmasked nor the masked-DE flag
// of accurate mode (`fexc_simd_de_masked`: there FPSR keeps the flag, no check follows).
void Arm64JITCore::FexcDenormalStep(ARMEmitter::VRegister V, uint32_t Elem) {
  // (unmasked DE: the check that follows takes the flag; masked DE, accurate mode: `fexc_simd_de_masked`, nothing follows, FPSR keeps it)
  if (!fexc_no_afp) return;
  const uint64_t Rip = FexcGuestBase(Entry) + FexcGuest;
  if (!(fexc_simd_checked.count(Rip) && (uint64_t(fexc_simd_unmasked) >> 1 & 1)) && !fexc_simd_de_masked.count(Rip)) return;
  const bool Dbl = Elem == 8;
  const auto Sz = Dbl ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit;
  shl(Sz, VTMP1.Q(), V.Q(), 1);
  cmeq(Sz, VTMP2.Q(), VTMP1.Q());
  ushr(Sz, VTMP1.Q(), VTMP1.Q(), Dbl ? 53 : 24);
  cmeq(Sz, VTMP1.Q(), VTMP1.Q());
  bic(VTMP1.Q(), VTMP1.Q(), VTMP2.Q());          // the denormal lanes
  fcmeq(Sz, VTMP2.Q(), V.Q(), V.Q());
  mvn(ARMEmitter::SubRegSize::i8Bit, VTMP2.Q(), VTMP2.Q());   // the NaN lanes
  if (Dbl) {   // one pair: any denormal and no NaN
    umaxv(ARMEmitter::SubRegSize::i32Bit, VTMP1.Q(), VTMP1.Q());
    umaxv(ARMEmitter::SubRegSize::i32Bit, VTMP2.Q(), VTMP2.Q());
    fmov(ARMEmitter::Size::i32Bit, TMP3, VTMP1.S());
    fmov(ARMEmitter::Size::i32Bit, TMP4, VTMP2.S());
    bic(ARMEmitter::Size::i32Bit, TMP3, TMP3, TMP4);
  } else {     // each 64-bit half is a pair
    cmtst(ARMEmitter::SubRegSize::i64Bit, VTMP1.Q(), VTMP1.Q(), VTMP1.Q());
    cmtst(ARMEmitter::SubRegSize::i64Bit, VTMP2.Q(), VTMP2.Q(), VTMP2.Q());
    bic(VTMP1.Q(), VTMP1.Q(), VTMP2.Q());
    umaxv(ARMEmitter::SubRegSize::i32Bit, VTMP1.Q(), VTMP1.Q());
    fmov(ARMEmitter::Size::i32Bit, TMP3, VTMP1.S());
  }
  ARMEmitter::ForwardLabel Skip;
  (void)cbz(ARMEmitter::Size::i32Bit, TMP3, &Skip);
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  orr(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x80);
  msr(ARMEmitter::SystemRegister::FPSR, TMP1);
  (void)Bind(&Skip);
}
// AFP fallback chunk 3a (rows 4-6, FexcPrecision::PlaceFlushes): the software DAZ / FTZ flush of each element of `Src` whose exponent
// field is zero (a zero or a denormal: a zero keeps its bits) into `Dst`, a zero of the element's sign. With `Flags` (an FTZ
// result) each lane flushed raises UFC and IXC: its denormal times itself is inexact and tiny in every rounding mode, a zero
// lane raises nothing. `Scalar`: element 0 only, the other bits of `Src` kept; `Q`: a 128-bit register, else the low 64 bits.
// Writes only VTMP1 (the mask) and VTMP2 (the denormal bits) beside `Dst`; it never reads `Src` after writing `Dst`.
//   shl m, s, #1 (the sign out); ushr m, m, #(esize - exponent bits); cmeq m, m, #0 (all ones in a zero exponent);
//   ushr m, m, #1 (all but the sign); [and t, s, m; fmul t, t, t;] bic d, s, m
// A scalar element is shifted in a 64-bit scalar register, which zeroes the register above, so the mask keeps the other lanes:
// 32 bits `shl d, d, #33; ushr d, d, #56; cmeq d, d, #0; ushr d, d, #33`, 64 bits `shl #1; ushr #53; cmeq; ushr #1`.
void Arm64JITCore::FexcFlushWords(ARMEmitter::VRegister Dst, ARMEmitter::VRegister Src, uint32_t Elem, bool Q, bool Scalar, bool Flags) {
  const bool Dbl = Elem == 8;
  const auto Sz = Dbl ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit;
  if (Scalar) {
    constexpr auto D = ARMEmitter::ScalarRegSize::i64Bit;
    shl(D, VTMP1, Src, Dbl ? 1 : 33);
    ushr(D, VTMP1, VTMP1, Dbl ? 53 : 56);
    cmeq(D, VTMP1, VTMP1);
    ushr(D, VTMP1, VTMP1, Dbl ? 1 : 33);
  } else if (Q) {
    shl(Sz, VTMP1.Q(), Src.Q(), 1);
    ushr(Sz, VTMP1.Q(), VTMP1.Q(), Dbl ? 53 : 24);
    cmeq(Sz, VTMP1.Q(), VTMP1.Q());
    ushr(Sz, VTMP1.Q(), VTMP1.Q(), 1);
  } else {
    LOGMAN_THROW_A_FMT(!Dbl, "a 64-bit vector of doubles is a scalar");
    shl(Sz, VTMP1.D(), Src.D(), 1);
    ushr(Sz, VTMP1.D(), VTMP1.D(), 24);
    cmeq(Sz, VTMP1.D(), VTMP1.D());
    ushr(Sz, VTMP1.D(), VTMP1.D(), 1);
  }
  if (Flags) {
    and_(VTMP2.Q(), Src.Q(), VTMP1.Q());
    fmul(Sz, VTMP2.Q(), VTMP2.Q(), VTMP2.Q());
  }
  bic(Dst.Q(), Src.Q(), VTMP1.Q());
}
// AFP accurate plan, chunk 6b: the screen of a DAZ input flush (`$Mode` bit 2): a lane whose exponent field is nonzero is no zero or
// denormal, so when every examined lane (all of a 128-bit vector, lane 0 of a scalar) is such, the flush is the identity and its words
// are skipped. The destination first takes the source (`mov`, only when the registers differ), the flush then runs in place over the
// forward `cbz`; a zero lane falls into the flush (its bits are kept, so still exact). Writes TMP1 and VTMP1/VTMP2; no NZCV.
//   scalar: fmov w|x, s|d; and w|x, w|x, #exponent; cbnz END
//   vector: movz mask; dup; cmtst D, src, mask; uminv s, D; fmov w, s; add w, w, #1; cbz END    (all lanes good: all ones)
DEF_OP(FexcFlush) {
  const auto Op = IROp->C<IR::IROp_FexcFlush>();
  const auto Dst = GetVReg(Node), Src = GetVReg(Op->Vector);
  const uint32_t Elem = IR::OpSizeToSize(IROp->ElementSize);
  const bool Q = IROp->Size == IR::OpSize::i128Bit, Scalar = Op->Mode & 1;
  if (!(Op->Mode & 4)) {
    FexcFlushWords(Dst, Src, Elem, Q, Scalar, Op->Mode & 2);
    return;
  }
  LOGMAN_THROW_A_FMT(!(Op->Mode & 2) && (Q || Scalar), "a screened flush is a DAZ input flush of a 128-bit or scalar value");
  const bool Dbl = Elem == 8;
  if (Dst.Idx() != Src.Idx()) mov(Dst.Q(), Src.Q());
  ARMEmitter::ForwardLabel End;
  if (Scalar) {
    if (Dbl) {
      fmov(ARMEmitter::Size::i64Bit, TMP1, Dst.D());
      and_(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x7ff0'0000'0000'0000ULL);
    } else {
      fmov(ARMEmitter::Size::i32Bit, TMP1, Dst.S());
      and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0x7f80'0000);
    }
    (void)cbnz(Dbl ? ARMEmitter::Size::i64Bit : ARMEmitter::Size::i32Bit, TMP1, &End);
  } else {
    const auto Sz = Dbl ? ARMEmitter::SubRegSize::i64Bit : ARMEmitter::SubRegSize::i32Bit;
    LoadConstant(ARMEmitter::Size::i64Bit, TMP1, Dbl ? 0x7ff0'0000'0000'0000ULL : 0x7f80'0000ULL);
    dup(Sz, VTMP1.Q(), TMP1);
    cmtst(Sz, VTMP2.Q(), Dst.Q(), VTMP1.Q());
    uminv(ARMEmitter::SubRegSize::i32Bit, VTMP1.Q(), VTMP2.Q());
    fmov(ARMEmitter::Size::i32Bit, TMP1, VTMP1.S());
    add(ARMEmitter::Size::i32Bit, TMP1, TMP1, 1);
    (void)cbz(ARMEmitter::Size::i32Bit, TMP1, &End);
  }
  FexcFlushWords(Dst, Dst, Elem, Q, Scalar, false);
  (void)Bind(&End);
}
// DPPS's first add level (VFAddV's two `faddp`): its four sums are inputs of the second level and results of the first, so the
// flush the keys ask for runs between them, in place (DAZ alone: no flag; FTZ alone: UFC and IXC), where the IR cannot reach.
void Arm64JITCore::FexcFlushStep(ARMEmitter::VRegister R) {
  if (!fexc_no_afp || fexc_x87.count(FexcGuestBase(Entry) + FexcGuest)) return;
  const bool Daz = fexc_daz, Ftz = fexc_ftz;
  if (Daz != Ftz) FexcFlushWords(R, R, 4, true, false, Ftz);
}
// AFP fallback chunk 3b, row 8: `De` (FexcX87CheckDe), the software denormal-operand flag, is bit 7 (DE) of the pending byte before
// the stack fault drops it: `and w1, wDe, #0x80; orr w0, w0, w1` after the byte's load.
void Arm64JITCore::FexcX87CheckWords(IR::OrderedNodeWrapper Fault, IR::OrderedNodeWrapper Overflow, IR::OrderedNodeWrapper Invalid,
                                     IR::OrderedNodeWrapper Tiny, uint32_t Mask, const IR::OrderedNodeWrapper* De) {
  ldrb(TMP1.W(), STATE, FEXC_X87_PENDING);
  if (De) {
    and_(ARMEmitter::Size::i32Bit, TMP2, GetReg(*De), 0x80);
    orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  }
  sub(ARMEmitter::Size::i32Bit, TMP2, GetReg(Fault), 1);
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, GetReg(Fault), ARMEmitter::ShiftType::LSL, 8);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, GetReg(Overflow), ARMEmitter::ShiftType::LSL, 9);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, GetReg(Invalid), ARMEmitter::ShiftType::LSL, 10);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, GetReg(Tiny), ARMEmitter::ShiftType::LSL, 11);
  movz(ARMEmitter::Size::i32Bit, TMP2, Mask);
  and_(ARMEmitter::Size::i32Bit, TMP2, TMP1, TMP2);
  const auto it = fexc_x87_length.find(FexcGuestBase(Entry) + FexcGuest);
  if (it == fexc_x87_length.end()) ERROR_AND_DIE_FMT("fexc slice1 (I5c): an x87 check outside an x87 instruction");
  auto* L = FexcStub(FEXC_SITE_X87, false);
  fexc_sites.back().width = it->second;
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP2, L);
}
DEF_OP(FexcX87Check) {
  const auto Op = IROp->C<IR::IROp_FexcX87Check>();
  FexcX87CheckWords(Op->Fault, Op->Overflow, Op->Invalid, Op->Tiny, Op->Mask, nullptr);
}
DEF_OP(FexcX87CheckDe) {
  const auto Op = IROp->C<IR::IROp_FexcX87CheckDe>();
  FexcX87CheckWords(Op->Fault, Op->Overflow, Op->Invalid, Op->Tiny, Op->Mask, &Op->De);
}
// The #MF check at the start of a waiting x87, WAIT or MMX instruction (SDM Vol.1 8.7.1): an exception flag whose mask is clear
// is pending (FSW.ES). FSW's flags: FEX's IE byte, its PE byte and the exception word (FPSR order).
void Arm64JITCore::FexcPendingCheck() {
  const uint64_t M = fexc_x87_unmasked;
  if (!M) return;
  constexpr uint32_t Arm[6] = {1, 1u << 7, 2, 4, 8, 16};
  uint32_t Mask = 0;
  for (int b = 0; b < 6; ++b) if (M >> b & 1) Mask |= Arm[b];
  ldrb(TMP1.W(), STATE, offsetof(FEXCore::Core::CPUState, flags) + FEXCore::X86State::X87FLAG_IE_LOC);
  ldrb(TMP2.W(), STATE, offsetof(FEXCore::Core::CPUState, flags) + FEXCore::X86State::X87FLAG_PE_LOC);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2, ARMEmitter::ShiftType::LSL, 4);
  ldr(TMP2.W(), STATE, FEXC_X87_EXCEPTIONS);
  orr(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  movz(ARMEmitter::Size::i32Bit, TMP2, Mask);
  and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, TMP2);
  cbnz_OrRestart(ARMEmitter::Size::i32Bit, TMP1, FexcStub(FEXC_SITE_PENDING, false));
}
// I5c: x86 reports an unmasked underflow for a tiny result whether or not it is exact (SDM Vol.1 4.9.1.5, 11.5.2.5); Arm's FPSR.UFC
// (untrapped) only for a tiny inexact one. Under an unmasked UE (FPCR.FZ is then clear: MXCSR.FTZ is ignored) an exact tiny
// result is a nonzero denormal: after each op of a checked instruction that can underflow, every result lane is tested
// (flag-free: t = lane << (65 - bits) drops the sign; t != 0 and t's exponent field zero) and a hit sets FPSR.UFC. SSE/AVX arithmetic, FMA and narrowing
// conversions; x87: FST m32's narrowing (FST m64's test is the stack pass's, register results have the double's range only).
void Arm64JITCore::FexcTinyCheck(const IR::IROp_Header* IROp, IR::Ref Node) {
  using IR::IROps;
  if (!FexcNamesByOp().tiny[IROp->Op]) return;   // (no case of the switch below: FexcTinyOpCase)
  const uint64_t Rip = FexcGuestBase(Entry) + FexcGuest;
  const bool X87 = fexc_x87.count(Rip) != 0;
  if (X87 ? !fexc_x87_store.count(Rip) : !fexc_simd_checked.count(Rip)) return;
  uint32_t Elem = IR::OpSizeToSize(IROp->ElementSize), Lanes = 0, First = 0;
  switch (IROp->Op) {
  case IROps::OP_VFADD: case IROps::OP_VFSUB: case IROps::OP_VFMUL: case IROps::OP_VFDIV: case IROps::OP_VFADDP: case IROps::OP_VFCADD:
  case IROps::OP_VFMLA: case IROps::OP_VFMLS: case IROps::OP_VFNMLA: case IROps::OP_VFNMLS:
    Lanes = X87 ? 0 : IR::OpSizeToSize(IROp->Size) / Elem; break;
  case IROps::OP_VFADDV: case IROps::OP_VFADDSCALARINSERT: case IROps::OP_VFSUBSCALARINSERT: case IROps::OP_VFMULSCALARINSERT:
  case IROps::OP_VFDIVSCALARINSERT: case IROps::OP_VFMLASCALARINSERT: case IROps::OP_VFMLSSCALARINSERT: case IROps::OP_VFNMLASCALARINSERT:
  case IROps::OP_VFNMLSSCALARINSERT:
    Lanes = X87 ? 0 : 1; break;
  case IROps::OP_VFTOFSCALARINSERT: {
    const auto Op = IROp->C<IR::IROp_VFToFScalarInsert>();
    Lanes = !X87 && Elem < IR::OpSizeToSize(Op->SrcElementSize) ? 1 : 0; break;
  }
  case IROps::OP_FLOAT_FTOF: {
    const auto Op = IROp->C<IR::IROp_Float_FToF>();
    Elem = IR::OpSizeToSize(IROp->Size);
    Lanes = Elem < IR::OpSizeToSize(Op->SrcElementSize) ? 1 : 0; break;
  }
  case IROps::OP_VECTOR_FTOF: {
    const auto Op = IROp->C<IR::IROp_Vector_FToF>();
    const uint32_t Src = IR::OpSizeToSize(Op->SrcElementSize);
    Lanes = !X87 && Elem < Src ? IR::OpSizeToSize(IROp->Size) / Src : 0; break;
  }
  case IROps::OP_VFCVTN2:   // narrowing into the upper half (VCVTPS2PH ymm's upper four; ElementSize the result's)
    First = IR::OpSizeToSize(IROp->Size) / Elem / 2;
    Lanes = X87 ? 0 : First; break;
  default: return;
  }
  if (Lanes) FexcTinyLanes(GetVReg(Node), Elem, Lanes, X87 ? uint64_t(fexc_x87_unmasked) : uint64_t(fexc_simd_unmasked), First);
}
// The exact-tiny test of `Lanes` lanes of `Elem` bytes in R from lane `First` under unmasked set `Unmasked` (x86 flag order): nothing unless UE
// is unmasked; a nonzero lane with a zero exponent field sets FPSR.UFC.
void Arm64JITCore::FexcTinyLanes(ARMEmitter::VRegister R, uint32_t Elem, uint32_t Lanes, uint64_t Unmasked, uint32_t First) {
  if (!(Unmasked & 16)) return;
  const uint32_t Bits = 8 * Elem, Exp = Elem == 2 ? 5 : Elem == 4 ? 8 : 11;
  ARMEmitter::ForwardLabel Tiny, Done;
  for (uint32_t i = First; i < First + Lanes; ++i) {
    ARMEmitter::ForwardLabel Next;
    if (Elem == 8) umov<ARMEmitter::SubRegSize::i64Bit>(TMP1, R, i);
    else if (Elem == 4) umov<ARMEmitter::SubRegSize::i32Bit>(TMP1, R, i);
    else umov<ARMEmitter::SubRegSize::i16Bit>(TMP1, R, i);
    lsl(ARMEmitter::Size::i64Bit, TMP1, TMP1, 65 - Bits);
    (void)cbz(ARMEmitter::Size::i64Bit, TMP1, &Next);   // a zero
    lsr(ARMEmitter::Size::i64Bit, TMP1, TMP1, 64 - Exp);
    (void)cbz(ARMEmitter::Size::i64Bit, TMP1, &Tiny);   // exponent field zero: a denormal
    (void)Bind(&Next);
  }
  (void)b(&Done);
  (void)Bind(&Tiny);
  mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
  orr(ARMEmitter::Size::i64Bit, TMP1, TMP1, 8);
  msr(ARMEmitter::SystemRegister::FPSR, TMP1);
  (void)Bind(&Done);
}

// AFP fallback (default mode, hosts without AFP): the NaN result of an x87 arithmetic op. FPCR.AH = 0 returns the positive default NaN
// where x86 has the negative "real indefinite", and picks an SNaN operand before a QNaN one where AH = 1 (the M4's, and natemu's) takes
// the first NaN operand, quieted. Both differing cases raise IOC, and FexcX87End has just read FPSR into x0 (TMP1), so one `tbz` on
// IOC skips the fix-up: with AH = 1's rule applied to the Arm op's own operands (the first operand if a NaN, else the second, quieted;
// else the negative default NaN), the M2 equals the M4. IOC where the result is right (an SNaN first operand) gets the same answer.
// The op's destination may overwrite a source, so a source it aliases is copied first (VTMP1, VTMP2: the scalar ops use neither).
// Scalar double ops only (what the x87 lowering emits; after register allocation the args are registers, so FLD m64's multiply by 1.0
// is not told apart: its fix-up gives the quieted SNaN it already had).
//   hot path: [mov v0, src1] [mov v1, src2] (VTMP1, VTMP2)  op  ...FexcX87End...  tbz x0, #0, done
//   fix-up:   fmov x1, S1; ubfx x2, x1, #0, #63; movz x3, #0x7ff0, lsl #48; sub x2, x3, x2; tbnz x2, #63, first;
//             [fmov x1, S2; ubfx x2, x1, #0, #63; sub x2, x3, x2; tbnz x2, #63, first;] movz x1, #0xfff8, lsl #48; b put;
//             first: orr x1, x1, #(1 << 51); put: fmov Dd, x1; done:
bool Arm64JITCore::FexcX87NanOp(const IR::IROp_Header* IROp) {
  using IR::IROps;
  // (fast mode: no fix-up, the `x87-nan-results` deviation; FexcX87Op first: FexcX87Lazy reads request arguments, which an op of
  // no x87 instruction must not, so a block without x87 code depends on neither --x87-unmasked nor --accurate)
  if (!fexc_no_afp || !FexcX87Op(IROp) || FexcX87Lazy()) return false;
  if (IROp->Op != IROps::OP_VFADD && IROp->Op != IROps::OP_VFSUB && IROp->Op != IROps::OP_VFMUL && IROp->Op != IROps::OP_VFDIV &&
      IROp->Op != IROps::OP_VFSQRT) return false;
  if (IROp->Size != IR::OpSize::i64Bit || IROp->ElementSize != IR::OpSize::i64Bit) return false;
  return true;
}
// Hosts with AFP: FEX converts an x87 m32 operand to a double in a separate `fcvt`, whose IDC (the single is denormal) goes into the pending
// flags even where x86 raises no DE: a NaN in ST0 (IE has precedence; SDM Vol.1 4.9.2, 8.5.1) and a memory dividend over a zero ST0 (FDIVR:
// ZE only; AMD hardware). With IDC pending (the single is a finite nonzero number), the result of an arithmetic op is a NaN exactly when
// ST0 is one (FCOM: either operand is), and DZC is set exactly for the zero divisor; either drops DE. Hot path: one `tbz` on the pending
// byte FexcX87End has just stored (TMP2), after the m32 convert's instruction only. M64 operands need none (the op itself sees them: a NaN
// operand takes precedence over IDC on the M4, verified by the AfpX87 oracle). Hosts without AFP have the software test instead.
//   tbz w2, #7, done; tbnz w1, #1, clear; [fmov x3, Dd; ubfx; movz; sub; tbnz x3, #63, clear]...; b done; clear: and w2, w2, #~0x80; strb w2
void Arm64JITCore::FexcAfterOp(const IR::IROp_Header* IROp, IR::Ref Node, uint32_t Begin) {
  uint32_t AlignBegin = Begin;
  if (FexcQuietOp(IROp)) {   // the SDM's fixed results (above FexcApproxScalar), then FPSR back
    const bool Scalar = FexcApproxScalar(IROp), Recp = FexcApproxRecp(IROp);
    const auto Dst = GetVReg(Node), Src = GetVReg(IROp->Args[Scalar ? 1 : 0]);
    if (FexcQuietFast) {
      FexcQuietFast = false;
      AlignBegin = FexcQuietBegin;
      ARMEmitter::ForwardLabel Done;
      (void)b(&Done);
      (void)Bind(&FexcQuietSlow);
      mrs(TMP4, ARMEmitter::SystemRegister::FPSR);
      FexcQuietPreOp(*this, Scalar, Recp, Dst, Src);
      if (Dst == Src && Recp && Scalar) FexcFlushWords(Src, Src, 4, true, true, false);
      const uint32_t SlowBegin = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
      switch (IROp->Op) {
      case IR::IROps::OP_VFRECP: Op_VFRecp(IROp, Node); break;
      case IR::IROps::OP_VFRSQRT: Op_VFRSqrt(IROp, Node); break;
      case IR::IROps::OP_VFRECPSCALARINSERT: Op_VFRecpScalarInsert(IROp, Node); break;
      case IR::IROps::OP_VFRSQRTSCALARINSERT: Op_VFRSqrtScalarInsert(IROp, Node); break;
      default: std::abort();
      }
      FexcQuietPostOp(*this, Scalar, Recp, Dst, Src, SlowBegin, CodeData.BlockBegin);
      msr(ARMEmitter::SystemRegister::FPSR, TMP4);
      (void)Bind(&Done);
    } else {
      FexcQuietPostOp(*this, Scalar, Recp, Dst, Src, Begin, CodeData.BlockBegin);
      if (FexcX87TrapFlags()) {
        msr(ARMEmitter::SystemRegister::FPCR, TMP4);
      } else {
        msr(ARMEmitter::SystemRegister::FPSR, TMP4);
      }
    }
  }
  if (fexc_slice1) FexcTinyCheck(IROp, Node);
  if (FexcX87Op(IROp)) FexcX87End();
  if (FexcX87Op(IROp) && !fexc_no_afp) {
    using IR::IROps;
    const uint64_t Rip = FexcGuestBase(Entry) + FexcGuest;
    const bool Cmp = IROp->Op == IROps::OP_FCMP;
    if (IROp->Op == IROps::OP_FLOAT_FTOF) {
      if (IR::OpSizeToSize(IROp->C<IR::IROp_Float_FToF>()->SrcElementSize) == 4) fexc_x87_m32.insert(Rip);
    } else if (fexc_x87_m32.count(Rip) && (Cmp || IROp->Op == IROps::OP_VFADD || IROp->Op == IROps::OP_VFSUB || IROp->Op == IROps::OP_VFMUL ||
                                           IROp->Op == IROps::OP_VFDIV)) {
      ARMEmitter::ForwardLabel Clear, Done;
      const bool Lazy = FexcX87Lazy();   // (M2 task 4: the instruction's IDC and the op's DZC are in FPSR, which the convert found without them)
      if (Lazy) mrs(TMP1, ARMEmitter::SystemRegister::FPSR);
      (void)tbz(Lazy ? TMP1 : TMP2, 7, &Done);
      (void)tbnz(TMP1, 1, &Clear);
      movz(ARMEmitter::Size::i64Bit, TMP4, 0x7ff0, 48);
      for (int i = 0; i < (Cmp ? 2 : 1); ++i) {
        fmov(ARMEmitter::Size::i64Bit, TMP3, (Cmp ? GetVReg(IROp->Args[i]) : GetVReg(Node)).D());
        ubfx(ARMEmitter::Size::i64Bit, TMP3, TMP3, 0, 63);
        sub(ARMEmitter::Size::i64Bit, TMP3, TMP4, TMP3);
        (void)tbnz(TMP3, 63, &Clear);
      }
      (void)b(&Done);
      (void)Bind(&Clear);
      if (Lazy) {
        and_(ARMEmitter::Size::i32Bit, TMP1, TMP1, 0xffffff7fu);
        msr(ARMEmitter::SystemRegister::FPSR, TMP1);
      } else {
        and_(ARMEmitter::Size::i32Bit, TMP2, TMP2, 0xffffff7fu);
        strb(TMP2.W(), STATE, FEXC_X87_PENDING);
      }
      (void)Bind(&Done);
    }
  }
  if (FexcX87NanOp(IROp)) {
    const bool Unary = IROp->Op == IR::OP_VFSQRT;
    const auto Dst = GetVReg(Node);
    const auto A = GetVReg(IROp->Args[0]), B = GetVReg(IROp->Args[Unary ? 0 : 1]);
    const auto S1 = Dst == A ? VTMP1 : A;
    const auto S2 = Dst == B ? (A == B ? VTMP1 : VTMP2) : B;
    ARMEmitter::ForwardLabel First, Put, Done;
    (void)tbz(TMP1, 0, &Done);
    fmov(ARMEmitter::Size::i64Bit, TMP2, S1.D());
    ubfx(ARMEmitter::Size::i64Bit, TMP3, TMP2, 0, 63);
    movz(ARMEmitter::Size::i64Bit, TMP4, 0x7ff0, 48);
    sub(ARMEmitter::Size::i64Bit, TMP3, TMP4, TMP3);
    (void)tbnz(TMP3, 63, &First);
    if (!Unary) {
      fmov(ARMEmitter::Size::i64Bit, TMP2, S2.D());
      ubfx(ARMEmitter::Size::i64Bit, TMP3, TMP2, 0, 63);
      sub(ARMEmitter::Size::i64Bit, TMP3, TMP4, TMP3);
      (void)tbnz(TMP3, 63, &First);
    }
    movz(ARMEmitter::Size::i64Bit, TMP2, 0xfff8, 48);
    (void)b(&Put);
    (void)Bind(&First);
    orr(ARMEmitter::Size::i64Bit, TMP2, TMP2, 1ull << 51);
    (void)Bind(&Put);
    fmov(ARMEmitter::Size::i64Bit, Dst.D(), TMP2);
    (void)Bind(&Done);
  }
  FexcRecordOp(IROp, Node, Begin);
  if (fexc_slice1) FexcCheckTarget(Node);
  // FEXC_PUSH_RUN & 16-byte align tracking: the aligned registers through the op's words (FexcAlignedAfter). A forward
  // branch inside the op meets its target with the intersection (its end included); one beyond leaves for an exit, a
  // stub or a later IR block (FexcCarried); a backward branch (a bulk REP STOS loop) clears every register its loop names.
  if (FexcAlignedMask || FexcAligned16Mask || FexcAligned32Mask) {
    const uint32_t End = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
    auto StepMask = [&](uint32_t init, int slot) -> uint32_t {
      if (!init) return 0;
      std::map<uint32_t, uint32_t> At;
      uint32_t m = init;
      bool Dead = false;
      for (uint32_t off = AlignBegin; off < End; off += 4) {
        if (const auto it = At.find(off); it != At.end()) m = Dead ? it->second : m & it->second;
        else if (Dead) m = 0;
        Dead = false;
        uint32_t w;
        std::memcpy(&w, CodeData.BlockBegin + off, 4);
        const int64_t T = FexcBranchTarget(w, off);
        if (T >= 0 && (w & 0xfc000000u) != 0x94000000u) {
          if (T > off && T <= End) { auto [it, fresh] = At.try_emplace(uint32_t(T), m); if (!fresh) it->second &= m; }
          for (int64_t o = T; o >= AlignBegin && o < off; o += 4) {
            uint32_t x;
            std::memcpy(&x, CodeData.BlockBegin + o, 4);
            m &= ~((1u << (x & 31)) | (1u << ((x >> 5) & 31)) | (1u << ((x >> 10) & 31)) | (1u << ((x >> 16) & 31)));
          }
          if (T < AlignBegin) m = 0;
          Dead = (w & 0xfc000000u) == 0x14000000u;
          continue;
        }
        m = FexcAlignedAfter(w, m, slot);
      }
      // A branch to the op's end (the next op's first word) meets the fall-through there.
      if (const auto it = At.find(End); it != At.end()) m = Dead ? it->second : m & it->second;
      else if (Dead) m = 0;
      return m;
    };
    FexcAlignedMask = StepMask(FexcAlignedMask, FexcSlot());
    FexcAligned16Mask = StepMask(FexcAligned16Mask, 16);
    FexcAligned32Mask = StepMask(FexcAligned32Mask, 32);
  }
  if (FexcPageSpanActive) {
    const uint32_t End = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
    bool Cleared = false;
    for (uint32_t off = AlignBegin; off < End; off += 4) {
      uint32_t w;
      std::memcpy(&w, CodeData.BlockBegin + off, 4);
      if ((w & 0xffe0001fu) == 0xd4000001u || (FexcBranchTarget(w, off) >= 0 && (w & 0xfc000000u) != 0x94000000u)) {
        std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
        FexcPageSpanActive = false;
        Cleared = true;
        break;
      }
      if ((w & 0xfc000000u) == 0x94000000u || (w & 0xfffffc1fu) == 0xd63f0000u) {
        FexcPageSpan[30] = 0;
      } else if (FexcIsMemWord(w)) {
        const FexcAddr A = FexcDecodeAddr(w);
        const uint32_t rd = w & 31, rn = (w >> 5) & 31;
        if (A.wb && rn < 31) FexcPageSpan[rn] = 0;
        if (rd < 31) FexcPageSpan[rd] = 0;
        if (((w >> 27) & 7) == 5) {
          const uint32_t rt2 = (w >> 10) & 31;
          if (rt2 < 31) FexcPageSpan[rt2] = 0;
        }
        if (!A.imm_form) {
          const uint32_t rs = (w >> 16) & 31;
          if (rs < 31) FexcPageSpan[rs] = 0;
          if ((w & 0xbfa07c00u) == 0x08207c00u && rs + 1 < 31) FexcPageSpan[rs + 1] = 0;
        }
      } else {
        const uint32_t rd = w & 31;
        if (rd < 31) FexcPageSpan[rd] = 0;
      }
    }
    if (!Cleared) {
      bool Any = false;
      for (uint32_t r = 2; r < 31; ++r) Any |= FexcPageSpan[r] != 0;
      FexcPageSpanActive = Any;
    }
  }
}

void Arm64JITCore::FexcRecordOp(const IR::IROp_Header* IROp, IR::Ref Node, uint32_t Begin) {
  const uint32_t End = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
  using IR::IROps;

  if (IROp->Op == IROps::OP_GUESTOPCODE) {
    const auto Op = IROp->C<IR::IROp_GuestOpcode>();
    FexcGuest = uint32_t(Op->GuestEntryOffset);
    FexcInsnNative = Begin;
    FexcNzcvWritten = FexcNzcvSaved = FexcStoreSeen = false;
    FexcLoadSite = -1;
    FexcCf = fexc_cf_inverted.get(Op->GuestEntryOffset);
    for (auto i : FexcPendingFused) fexc_sites[i].guest_offset2 = FexcGuest;
    FexcPendingFused.clear();
    fexc_insns.push_back({FexcGuest, Begin, FexcCf});
    FexcX87HoldEnd(*this);   // M2 task 4: the instruction before is complete
    fexc_x87_fp_seen = false;
    fexc_x87_hold_wanted = (fexc_x87_hold_all ? fexc_x87.count(Op->GuestEntryOffset + FexcGuestBase(Entry)) : fexc_x87_hold.count(Op->GuestEntryOffset + FexcGuestBase(Entry))) != 0 && !FexcX87TrapFlags() && FexcX87Lazy();   // (the set first: FexcX87TrapFlags and FexcX87Lazy read request arguments)
    if (fexc_slice1 && fexc_x87_waiting.count(Op->GuestEntryOffset + FexcGuestBase(Entry))) FexcPendingCheck();   // I5c: #MF before it runs
    if (fexc_slice1 && fexc_pre_nzcv.count(Op->GuestEntryOffset)) {
      static_assert(FexcPrecision::PreNzcvReg == 25);
      mrs(ARMEmitter::XReg::x25, ARMEmitter::SystemRegister::NZCV);   // the incoming NZCV (patch 5)
      FexcNzcvSaved = true;
    }
    return;
  }
  // The switch below records GuestMemOp's ops (its cases) and FexcIsOtherMemoryOp's; any other op only notes an NZCV write (its
  // default case), before the record is built.
  const auto& Names = FexcNamesByOp();
  if (!FexcPrecision::GuestMemOp(IROp->Op) && !Names.other_memory[IROp->Op]) {
    if (Names.nzcv_writer[IROp->Op] || (fexc_slice1 && IR::ImplicitFlagClobber(IROp->Op))) FexcNzcvWritten = true;
    return;
  }

  FexcSiteInfo S {};
  S.guest_offset = FexcGuest;
  S.guest_offset2 = FEXC_NONE32;
  S.insn_native_offset = FexcInsnNative;
  S.index_reg = 0xff;
  S.cf_inverted = FexcCf;
  S.flags_written_before = FexcNzcvWritten;
  // Profile slice1 (precision patches): the incoming NZCV is in x25 if the instruction saved it (patch 5), and the
  // site is precise unless the recorder sees an earlier store site or an unsaved NZCV write in the same instruction
  // (verify_precision.py checks the emitted code itself).
  S.nzcv = fexc_slice1 && FexcNzcvSaved;
  S.completed_effects = fexc_slice1 && !FexcStoreSeen && (!FexcNzcvWritten || FexcNzcvSaved) ? 0 : 1;
  S.ir_op = IR::GetName(IROp->Op).data();
  S.access_native_offset = FEXC_NONE32;

  // Index/offset form of LoadMem/StoreMem(TSO): none, constant, or register with extend and shift.
  auto Form = [&](IR::OrderedNodeWrapper Offset, IR::MemOffsetType Type, uint8_t Scale) {
    if (Offset.IsInvalid()) return;
    uint64_t Const;
    if (IsInlineConstant(Offset, &Const)) { S.imm = int32_t(int64_t(Const)); return; }
    S.index_reg = GetReg(Offset).Idx();
    S.shift = uint8_t(FEXCore::ilog2(Scale));
    S.extend = Type == IR::MemOffsetType::UXTW ? 1 : Type == IR::MemOffsetType::SXTW ? 2 : 3;
  };
  auto DataReg = [&](int i, IR::OrderedNodeWrapper N, IR::RegClass C, bool Zeroable) {
    S.data_class = C == IR::RegClass::GPR ? 0 : 1;
    S.data_reg[i] = C == IR::RegClass::GPR ? (Zeroable ? GetZeroableReg(N).Idx() : GetReg(N).Idx()) : GetVReg(N).Idx();
  };
  const uint8_t Size = uint8_t(IR::OpSizeToSize(IROp->Size));
  bool Record = true;

  switch (IROp->Op) {
  case IROps::OP_LOADMEM: {
    const auto Op = IROp->C<IR::IROp_LoadMem>();
    S.kind = FEXC_SITE_LOAD; S.width = Size; Form(Op->Offset, Op->OffsetType, Op->OffsetScale);
    S.data_class = Op->Class == IR::RegClass::GPR ? 0 : 1;
    S.data_reg[0] = Op->Class == IR::RegClass::GPR ? GetReg(Node).Idx() : GetVReg(Node).Idx();
    break;
  }
  case IROps::OP_LOADMEMTSO: {
    const auto Op = IROp->C<IR::IROp_LoadMemTSO>();
    S.kind = FEXC_SITE_LOAD; S.width = Size; Form(Op->Offset, Op->OffsetType, Op->OffsetScale);
    S.data_class = Op->Class == IR::RegClass::GPR ? 0 : 1;
    S.data_reg[0] = Op->Class == IR::RegClass::GPR ? GetReg(Node).Idx() : GetVReg(Node).Idx();
    S.ordering = Op->Class == IR::RegClass::GPR ? 1 : 0;
    break;
  }
  case IROps::OP_STOREMEM: {
    const auto Op = IROp->C<IR::IROp_StoreMem>();
    S.kind = FEXC_SITE_STORE; S.width = Size; S.intent = 1; Form(Op->Offset, Op->OffsetType, Op->OffsetScale);
    DataReg(0, Op->Value, Op->Class, true);
    break;
  }
  case IROps::OP_STOREMEMTSO: {
    const auto Op = IROp->C<IR::IROp_StoreMemTSO>();
    S.kind = FEXC_SITE_STORE; S.width = Size; S.intent = 1; Form(Op->Offset, Op->OffsetType, Op->OffsetScale);
    DataReg(0, Op->Value, Op->Class, true);
    S.ordering = Op->Class == IR::RegClass::GPR ? 2 : 0;
    break;
  }
  case IROps::OP_LOADMEMPAIR: {
    const auto Op = IROp->C<IR::IROp_LoadMemPair>();
    S.kind = FEXC_SITE_LOAD_PAIR; S.width = uint8_t(2 * Size); S.imm = int32_t(Op->Offset);
    DataReg(0, Op->OutValue1, Op->Class, false); DataReg(1, Op->OutValue2, Op->Class, false);
    break;
  }
  case IROps::OP_STOREMEMPAIR: {
    const auto Op = IROp->C<IR::IROp_StoreMemPair>();
    S.kind = FEXC_SITE_STORE_PAIR; S.width = uint8_t(2 * Size); S.intent = 1; S.imm = int32_t(Op->Offset);
    DataReg(0, Op->Value1, Op->Class, true); DataReg(1, Op->Value2, Op->Class, true);
    break;
  }
  case IROps::OP_PUSH: {
    const auto Op = IROp->C<IR::IROp_Push>();
    S.kind = FEXC_SITE_PUSH; S.width = uint8_t(IR::OpSizeToSize(Op->ValueSize)); S.intent = 1;
    S.data_reg[0] = GetReg(Op->Value).Idx();
    break;
  }
  case IROps::OP_PUSHTWO: {
    const auto Op = IROp->C<IR::IROp_PushTwo>();
    S.kind = FEXC_SITE_PUSH_PAIR; S.width = uint8_t(2 * IR::OpSizeToSize(Op->ValueSize)); S.intent = 1;
    S.data_reg[0] = GetReg(Op->Value1).Idx(); S.data_reg[1] = GetReg(Op->Value2).Idx();
    break;
  }
  case IROps::OP_POP: {
    const auto Op = IROp->C<IR::IROp_Pop>();
    S.kind = FEXC_SITE_POP; S.width = uint8_t(IR::OpSizeToSize(Op->Size));
    S.data_reg[0] = GetReg(Op->OutValue).Idx();
    break;
  }
  case IROps::OP_POPTWO: {
    const auto Op = IROp->C<IR::IROp_PopTwo>();
    S.kind = FEXC_SITE_POP_PAIR; S.width = uint8_t(2 * IR::OpSizeToSize(Op->Size));
    auto D1 = GetReg(Op->OutValue1); const auto D2 = GetReg(Op->OutValue2);
    S.data_reg[0] = D1 == D2 ? 31 : D1.Idx(); S.data_reg[1] = D2.Idx(); // the handler encodes a duplicate as xzr
    break;
  }
  case IROps::OP_ATOMICSWAP: {   // memory xchg: `swpal Rs, Rt, [Rn]` (SupportsAtomics), nothing written if it faults
    S.kind = FEXC_SITE_SWAP; S.width = Size; S.intent = 1;
    break;
  }
  // LOCK read-modify-writes (I3), one LSE word each with SupportsAtomics: `ld{add,clr,eor,set}al Rs, Rt, [Rn]`, `casal Rs,
  // Rt, [Rn]`, `caspal Rs, Rs+1, Rt, Rt+1, [Rn]` (CMPXCHG8B/16B: both elements). A write access that commits nothing if it
  // aborts; an operand crossing 16 bytes takes an alignment fault there (LSE2; caspal of two X registers: unless 16-aligned).
  case IROps::OP_ATOMICFETCHADD: case IROps::OP_ATOMICFETCHSUB: case IROps::OP_ATOMICFETCHAND: case IROps::OP_ATOMICFETCHCLR:
  case IROps::OP_ATOMICFETCHOR: case IROps::OP_ATOMICFETCHXOR: case IROps::OP_CAS:
    S.kind = FEXC_SITE_ATOMIC; S.width = Size; S.intent = 1;
    break;
  case IROps::OP_CASPAIR:
    S.kind = FEXC_SITE_ATOMIC; S.width = uint8_t(2 * IR::OpSizeToSize(IROp->ElementSize)); S.intent = 1;
    break;
  case IROps::OP_FEXCREPSTOS:   // perf chunk 26: the bulk loop's `stp` (found below), at an iteration boundary
  case IROps::OP_FEXCREPMOVS:   // bulk REP plan: the same, and its `ldp` (the word before the `stp`, recorded below)
    S.kind = FEXC_SITE_STORE_PAIR; S.width = 16; S.intent = 1; S.data_class = 0;
    break;
  case IROps::OP_FEXCGATHERLOAD:   // gather plan (2.3): the element's `ldr s|d` (found below), marked as a gather's element
    S.kind = FEXC_SITE_LOAD; S.width = Size; S.data_class = 1; S.data_reg[0] = GetVReg(Node).Idx();
    S.guest_offset2 = FEXC_GATHER_ELEMENT;
    break;
  case IROps::OP_FEXCMASKLOAD:
    S.kind = FEXC_SITE_LOAD; S.width = uint8_t(IR::OpSizeToSize(IROp->ElementSize)); S.data_class = 1; S.data_reg[0] = GetVReg(Node).Idx();
    S.guest_offset2 = FEXC_MASKMOV_ELEMENT;
    break;
  case IROps::OP_FEXCMASKSTORE:
    S.kind = FEXC_SITE_STORE; S.width = uint8_t(IR::OpSizeToSize(IROp->ElementSize)); S.intent = 1; S.data_class = 1;
    S.guest_offset2 = FEXC_MASKMOV_ELEMENT;
    break;
  case IROps::OP_ATOMICFETCHNEG: {
    if (!fexc_slice1) { S.kind = FEXC_SITE_OTHER; break; }   // FEX's CAS loop
    // FexcLockNeg: `ldr` (the read-modify-write load, recorded here) then `casal` (the atomic site, found below).
    FexcSiteInfo L = S;
    uint32_t w;
    std::memcpy(&w, CodeData.BlockBegin + FexcNegLoad, 4);
    L.kind = FEXC_SITE_LOAD; L.width = Size; L.native_offset = FexcNegLoad; L.located = 1;
    L.base_reg = uint8_t((w >> 5) & 31); L.data_reg[0] = uint8_t(w & 31); L.imm = 0;
    FexcLoadSite = int(fexc_sites.size());
    fexc_sites.push_back(L);
    S.kind = FEXC_SITE_ATOMIC; S.width = Size; S.intent = 1;
    break;
  }
  default:
    Record = false;
    if (Names.nzcv_writer[IROp->Op] || (fexc_slice1 && IR::ImplicitFlagClobber(IROp->Op))) FexcNzcvWritten = true;
    if (Names.other_memory[IROp->Op]) { S.kind = FEXC_SITE_OTHER; Record = true; }
    break;
  }
  if (!Record) return;

  // The faulting word is the last load/store-class word of the op's own range whose base is not the state
  // frame (x28) or sp: the handlers emit the access last, followed at most by a nop/dmb/sub. The base register
  // and any writeback come from that word, because for push/pop the base is the register the handler picked.
  S.native_offset = End ? End - 4 : 0;
  S.base_reg = 0xff;
  for (uint32_t off = End; off >= Begin + 4 && S.kind != FEXC_SITE_OTHER; off -= 4) {
    uint32_t w;
    std::memcpy(&w, CodeData.BlockBegin + off - 4, 4);
    const uint32_t rn = (w >> 5) & 31;
    if (!FexcIsMemWord(w) || rn == 28 || rn == 31) continue;
    S.native_offset = off - 4; S.base_reg = uint8_t(rn); S.located = 1;
    // The transfer register(s) actually encoded (e.g. a push of the base register stores a TMP copy in the default profile).
    S.data_reg[0] = uint8_t(w & 31);
    if (((w >> 27) & 7) == 5) S.data_reg[1] = uint8_t((w >> 10) & 31);
    if (S.kind == FEXC_SITE_SWAP || S.kind == FEXC_SITE_ATOMIC) S.data_reg[1] = uint8_t((w >> 16) & 31);   // Rs
    const FexcAddr A = FexcDecodeAddr(w);
    if (A.imm_form) { S.imm = A.imm; S.index_reg = 0xff; S.extend = 0; S.shift = 0; S.writeback = A.wb; S.writeback_delta = A.delta; }
    break;
  }
  if (S.kind == FEXC_SITE_OTHER) { S.native_offset = Begin; S.completed_effects = 1; }
  for (auto i : FexcPendingLink) fexc_sites[i].access_native_offset = S.native_offset;   // this op's guard/split stubs
  FexcPendingLink.clear();

  // A memory-destination read-modify-write loads then stores the one explicit memory operand, so the load of
  // an instruction that also has a plain store site is the RMW load and must be walked with write intent
  // (x86 reports such a fault as a write). Valid because the admitted instructions have at most one explicit
  // memory operand, but MOVS (I2: its load reads DS:RSI, its store writes ES:RDI); implicit stack accesses are
  // push/pop kinds and never match. LOCK NEG (I3) loads, then compare-and-swaps the same operand: the same pair.
  const int Index = int(fexc_sites.size());
  if (S.kind == FEXC_SITE_LOAD) { FexcLoadSite = Index; }
  else if ((S.kind == FEXC_SITE_STORE || S.kind == FEXC_SITE_ATOMIC) && FexcLoadSite >= 0 && fexc_sites[FexcLoadSite].width == S.width &&
           !fexc_movs.count(FexcGuestBase(Entry) + FexcGuest)) {
    fexc_sites[FexcLoadSite].rmw = 1; fexc_sites[FexcLoadSite].intent = 1; S.rmw = 2;
  }
  if (S.kind == FEXC_SITE_PUSH_PAIR || S.kind == FEXC_SITE_POP_PAIR) FexcPendingFused.push_back(size_t(Index));
  // (Perf chunk 26: a bulk REP STOS's stores leave RCX/RDI at an iteration boundary, so the one-element pass after them still
  // starts from the state at the instruction: they do not count as committed effects.)
  if ((S.kind == FEXC_SITE_STORE || S.kind == FEXC_SITE_STORE_PAIR || S.kind == FEXC_SITE_PUSH || S.kind == FEXC_SITE_PUSH_PAIR ||
       S.kind == FEXC_SITE_OTHER || S.kind == FEXC_SITE_SWAP || S.kind == FEXC_SITE_ATOMIC) && IROp->Op != IROps::OP_FEXCREPSTOS &&
      IROp->Op != IROps::OP_FEXCREPMOVS) FexcStoreSeen = true;
  // Perf chunk 26: FexcRepStos has three stores in one op, each a STORE_PAIR site in native order: the 64-byte loop's two
  // 32-byte `stp q0, q0` (width 32, FPR) and the 16-byte tail loop's `stp xD, xD` (width 16, GPR).
  if (IROp->Op == IROps::OP_FEXCREPSTOS) {
    for (uint32_t off = Begin; off < End; off += 4) {
      uint32_t w;
      std::memcpy(&w, CodeData.BlockBegin + off, 4);
      const uint32_t rn = (w >> 5) & 31;
      if (!FexcIsMemWord(w) || rn == 28 || rn == 31) continue;
      FexcSiteInfo T = S;
      T.native_offset = off; T.base_reg = uint8_t(rn); T.located = 1; T.imm = 0; T.index_reg = 0xff; T.extend = 0; T.shift = 0;
      T.writeback = 0; T.writeback_delta = 0;
      T.kind = FEXC_SITE_STORE_PAIR; T.intent = 1;
      const bool fpr = ((w >> 26) & 1) != 0;
      T.data_class = fpr ? 1 : 0;
      T.width = fpr ? 32 : 16;
      T.data_reg[0] = uint8_t(w & 31);
      T.data_reg[1] = uint8_t((w >> 10) & 31);
      fexc_sites.push_back(T);
    }
    return;
  }
  // Bulk REP plan (section 14): FexcRepMovs has four accesses in one op, each a site in native order: the rounds' `ldp` (a
  // 16-byte load pair, read) and `stp` (store pair), the element loop's `ldr`/`ldrb` (a load, read) and `str`/`strb` (a store).
  if (IROp->Op == IROps::OP_FEXCREPMOVS) {
    for (uint32_t off = Begin; off < End; off += 4) {
      uint32_t w;
      std::memcpy(&w, CodeData.BlockBegin + off, 4);
      const uint32_t rn = (w >> 5) & 31;
      if (!FexcIsMemWord(w) || rn == 28 || rn == 31) continue;
      FexcSiteInfo T = S;
      T.native_offset = off; T.base_reg = uint8_t(rn); T.located = 1; T.imm = 0; T.index_reg = 0xff; T.extend = 0; T.shift = 0;
      T.writeback = 0; T.writeback_delta = 0; T.data_class = 0; T.data_reg[0] = uint8_t(w & 31); T.data_reg[1] = 0;
      switch (w & 0xffc00000u) {
      case 0xa9400000u: T.kind = FEXC_SITE_LOAD_PAIR; T.width = 16; T.intent = 0; T.data_reg[1] = uint8_t((w >> 10) & 31); break;
      case 0xa9000000u: T.kind = FEXC_SITE_STORE_PAIR; T.width = 16; T.intent = 1; T.data_reg[1] = uint8_t((w >> 10) & 31); break;
      case 0x39400000u: T.kind = FEXC_SITE_LOAD; T.width = 1; T.intent = 0; break;
      case 0xf9400000u: T.kind = FEXC_SITE_LOAD; T.width = 8; T.intent = 0; break;
      case 0x39000000u: T.kind = FEXC_SITE_STORE; T.width = 1; T.intent = 1; break;
      case 0xf9000000u: T.kind = FEXC_SITE_STORE; T.width = 8; T.intent = 1; break;
      default: T.kind = FEXC_SITE_OTHER; break;
      }
      fexc_sites.push_back(T);
    }
    return;
  }
  // Inline masked store: emit all N conditional `str s|d` sites in native order (skipping `ldrb w1, [x28, #WATCH_ARMED]`).
  if (IROp->Op == IROps::OP_FEXCMASKSTORE) {
    for (uint32_t off = Begin; off < End; off += 4) {
      uint32_t w;
      std::memcpy(&w, CodeData.BlockBegin + off, 4);
      const uint32_t rn = (w >> 5) & 31;
      if (!FexcIsMemWord(w) || rn == 28 || rn == 31) continue;
      FexcSiteInfo T = S;
      T.native_offset = off; T.base_reg = uint8_t(rn); T.located = 1; T.index_reg = 0xff; T.extend = 0; T.shift = 0;
      T.writeback = 0; T.writeback_delta = 0; T.data_class = 1; T.data_reg[0] = uint8_t(w & 31); T.data_reg[1] = 0;
      const FexcAddr A = FexcDecodeAddr(w);
      T.imm = A.imm_form ? A.imm : 0;
      fexc_sites.push_back(T);
    }
    return;
  }
  // M2 task 4 (fexc_hook.h): the store of a FISTP m64 that stores its block's FILD m64's integer.
  if (S.kind == FEXC_SITE_STORE && S.width == 8 && S.data_class == 0 && fexc_x87_int_pair.count(FexcGuestBase(Entry) + FexcGuest)) S.guest_offset2 = FEXC_X87_INT64;
  FexcX87SiteCheck();
  fexc_sites.push_back(S);
}

// ---------------------------------------------------------------------------------------------
// Profile slice1: split-store check (contract §1 patch 8) and branch-target check.
//
// Each check branches with tbnz to an out-of-line `brk` stub emitted after the block body (FexcEmitStubs). The stub's
// PC is a split or guard site: the runtime finds it by ELR like any site. The checks use only TMP1/TMP2 (x0/x1, never
// allocated by the RA and dead between IR ops), do not write NZCV, and sit right before the access op (or right after
// the branch target is defined), so at a stub the guest state is exactly that of the access site: the state before the
// guest instruction, with no effect of it committed. No helper call, no new IR op.
//   split   [add/sub x1, base, index|imm;] add x0, A, #w-1; eor x0, x0, A; tbnz x0, #12, stub
//                                                            store wider than 1 byte crossing a 4 KiB page (A = base or x1)
//   target  eor x0, T, T, lsl #16; tbnz x0, #63, stub       indirect jmp/call/ret: T = the exit's computed RIP (x86 raises
//                                                            #GP at the branch, before its push, pop or RIP change)
// There is no address guard (E3): apart from the selected EL0 guest-state frame alias, non-canonical addresses are
// unmapped, EL1-only or execute-only. A hardware fault at an access site becomes #GP/#SS; the randomized frame alias
// remains guest-accessible as a documented deviation.
// A RIP-relative address (base = EntrypointOffset, no index) is a compile-time constant: a page-crossing store gets an
// unconditional `b` to its split stub instead. Direct branches to non-canonical targets are cut at decode (FexcSlice1::Cut).
// ---------------------------------------------------------------------------------------------
namespace {
constexpr bool FexcCanonical(uint64_t A) { return uint64_t(int64_t(A << 16) >> 16) == A; }
constexpr uint32_t FexcBrkGuard = 1, FexcBrkSplit = 2, FexcBrkDivide = 3, FexcBrkAlign = 4, FexcBrkSimd = 5, FexcBrkX87 = 7, FexcBrkPending = 8, FexcBrkDenorm = 9, FexcBrkStack = 10, FexcBrkFldcw = 11, FexcBrkX87Tag = 12, FexcBrkX87Guess = 13, FexcBrkSegment = 14, FexcBrkLdmxcsr = 15, FexcBrkCr8 = 16, FexcBrkMaskmov = 17;   // brk immediates (the runtime keys on the PC); 1: branch target (6 is the resident's stop word)
} // namespace

// A new guard/split site for the current guest instruction, recorded like an access site at this point (width, intent,
// segment and data registers are copied from the linked access by fexc; the caller sets the address). Returns its label.
void Arm64JITCore::FexcCarryJump(IR::OrderedNodeWrapper Target) {
  const uint32_t ID = IR->GetOp<IR::IROp_CodeBlock>(Target)->ID;
  auto& C = FexcCarried[ID];
  C.Mask = C.Seen ? C.Mask & FexcAlignedMask : FexcAlignedMask;
  C.Mask16 = C.Seen ? C.Mask16 & FexcAligned16Mask : FexcAligned16Mask;
  C.Mask32 = C.Seen ? C.Mask32 & FexcAligned32Mask : FexcAligned32Mask;
  C.Seen = true;
  if (fexc_region && ID < FexcAlignEmitted.size() && FexcAlignEmitted[ID]) {
    if (FexcAlignIn[ID] & ~FexcAlignedMask) {
      FexcAlignSeed[ID] &= FexcAlignedMask;
      FexcAlignRestart = true;
    }
    if (FexcAlign16In[ID] & ~FexcAligned16Mask) {
      FexcAlign16Seed[ID] &= FexcAligned16Mask;
      FexcAlignRestart = true;
    }
    if (FexcAlign32In[ID] & ~FexcAligned32Mask) {
      FexcAlign32Seed[ID] &= FexcAligned32Mask;
      FexcAlignRestart = true;
    }
  }
}
ARMEmitter::ForwardLabel* Arm64JITCore::FexcStub(uint8_t Kind, bool Link) {
  FexcSiteInfo S {};
  S.kind = Kind;
  S.guest_offset = FexcGuest;
  S.guest_offset2 = FEXC_NONE32;
  S.insn_native_offset = FexcInsnNative;
  S.base_reg = S.index_reg = 0xff;
  S.cf_inverted = FexcCf;
  S.flags_written_before = FexcNzcvWritten;
  S.nzcv = FexcNzcvSaved;
  S.completed_effects = !FexcStoreSeen && (!FexcNzcvWritten || FexcNzcvSaved) ? 0 : 1;
  S.located = 1;
  S.access_native_offset = FEXC_NONE32;
  S.ir_op = Kind == FEXC_SITE_SEGMENT ? "segment" : Kind == FEXC_SITE_SPLIT ? "split" : Kind == FEXC_SITE_DIVIDE ? "divide" : Kind == FEXC_SITE_ALIGN ? "align" :
            Kind == FEXC_SITE_SIMD ? "simd" : Kind == FEXC_SITE_X87 ? "x87" : Kind == FEXC_SITE_PENDING ? "pending" : Kind == FEXC_SITE_DENORM ? "denorm" : Kind == FEXC_SITE_STACK ? "stack" : Kind == FEXC_SITE_FLDCW ? "fldcw" : Kind == FEXC_SITE_X87TAG ? "x87tag" : Kind == FEXC_SITE_X87GUESS ? "x87guess" :
            Kind == FEXC_SITE_LDMXCSR ? "ldmxcsr" : Kind == FEXC_SITE_CR8 ? "cr8" : Kind == FEXC_SITE_MASKMOV ? "maskmov" : "guard";
  const size_t Index = fexc_sites.size();
  FexcX87SiteCheck();
  fexc_sites.push_back(S);
  if (Link) FexcPendingLink.push_back(Index);
  return &FexcStubs[Index];
}

// After the node FexcPrecision::Prescan chose (the target's definition, or the instruction's GuestOpcode), check the indirect exit's
// target: in its register (a static register for jmp/call reg), or at compile time for a materialised constant.
void Arm64JITCore::FexcCheckTarget(IR::Ref Node) {
  if (FexcTargetsDone == fexc_target_check.size()) return;   // (every target checked: each node comes once)
  const auto it = fexc_target_check.find(IR->GetID(Node).Value);
  if (it == fexc_target_check.end()) return;
  ++FexcTargetsDone;
  const auto Def = IR->GetNode(IR::OrderedNodeWrapper::WrapOffset(it->second.def * sizeof(IR::OrderedNode)));
  const auto DefOp = IR->GetOp<IR::IROp_Header>(Def);
  if (it->second.sra < 0 && DefOp->Op == IR::IROps::OP_CONSTANT) {
    if (!FexcCanonical(DefOp->C<IR::IROp_Constant>()->Constant)) {
      b_OrRestart(FexcStub(FEXC_SITE_GUARD, false));
      std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
      FexcPageSpanActive = false;
    }
    return;
  }
  const auto T = it->second.sra >= 0 ? ARMEmitter::Register(StaticRegisters[it->second.sra]) : GetReg(Def);
  auto* L = FexcStub(FEXC_SITE_GUARD, false);
  fexc_sites.back().base_reg = uint8_t(T.Idx());
  eor(ARMEmitter::Size::i64Bit, TMP1, T.X(), T.X(), ARMEmitter::ShiftType::LSL, 16);
  tbnz_OrRestart(TMP1, 63, L);
}

bool Arm64JITCore::FexcBeforeOp(const IR::IROp_Header* IROp, IR::Ref Node) {
  using IR::IROps;
  if (FexcPageSpanActive && std::binary_search(FexcBlockStartIds.begin(), FexcBlockStartIds.end(), IR->GetID(Node).Value)) {
    std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
    FexcPageSpanActive = false;
  }
  if (fexc_x87_held && (IROp->Op == IROps::OP_JUMP || IROp->Op == IROps::OP_CONDJUMP || IROp->Op == IROps::OP_EXITFUNCTION || IROp->Op == IROps::OP_BREAK))
    FexcX87HoldEnd(*this);   // (an x87 instruction that ends its IR block)
  const bool Leaves = IROp->Op == IROps::OP_JUMP || IROp->Op == IROps::OP_CONDJUMP || IROp->Op == IROps::OP_EXITFUNCTION || IROp->Op == IROps::OP_BREAK;
  if (Leaves && FexcPageSpanActive) {
    std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
    FexcPageSpanActive = false;
  }
  if (fexc_x87_run != FEXC_RUN_CLOSED || FexcX87Op(IROp)) {   // M2 task 4: where an x87 run ends (fexc_hook.h)
    const bool X87 = fexc_x87.count(FexcGuestBase(Entry) + FexcGuest) != 0;
    fexc_x87_m32_convert = X87 && IROp->Op == IROps::OP_FLOAT_FTOF && IR::OpSizeToSize(IROp->C<IR::IROp_Float_FToF>()->SrcElementSize) == 4;
    // (The x87 map's ops emit nothing and stand at the end of any instruction, an integer one too: no end of a run.)
    const bool Other = !X87 && FexcRunSensitive(IROp->Op);
    // 64-bit code: a run ends where its IR block does (a block of SSE code is entered with FPSR its own, unchecked).
    // 32-bit code, where x87 is the usual floating point: the run stays open across blocks, and the next IR block asks the byte.
    // (FLDCW: the next x87 op starts a run under the new rounding control.)
    if (Other || IROp->Op == IROps::OP_FEXCFLDCW || (Leaves && !fexc_bits32)) FexcX87RunEnd(*this);
  }
  if (Leaves && fexc_x87_run_entry == FEXC_RUN_UNKNOWN && !fexc_x87_run_top) fexc_x87_run = FEXC_RUN_UNKNOWN;
  {   // the aligned registers each jump carries to its target block (JIT.cpp FexcCarried)
    if (IROp->Op == IROps::OP_JUMP) FexcCarryJump(IROp->C<IR::IROp_Jump>()->TargetBlock);
    if (IROp->Op == IROps::OP_CONDJUMP) {
      FexcCarryJump(IROp->C<IR::IROp_CondJump>()->TrueBlock);
      FexcCarryJump(IROp->C<IR::IROp_CondJump>()->FalseBlock);
    }
  }
  if (FexcQuietOp(IROp)) {
    const bool Scalar = FexcApproxScalar(IROp), Recp = FexcApproxRecp(IROp);
    const auto Dst = GetVReg(Node), Src = GetVReg(IROp->Args[Scalar ? 1 : 0]);
    if (FexcX87TrapFlags()) {
      FexcQuietFast = false;
      ldr(TMP4.W(), STATE, FEXC_CUR_FPCR);
      and_(ARMEmitter::Size::i64Bit, TMP1, TMP4, ~(uint64_t(0x1f) << 8));
      msr(ARMEmitter::SystemRegister::FPCR, TMP1);
      FexcQuietPreOp(*this, Scalar, Recp, Dst, Src);
      if (Dst == Src && Recp && Scalar) FexcFlushWords(Src, Src, 4, true, true, false);
    } else if (HostSupportsRPRES || fexc_sse_pe_set) {
      // Fast path avoiding mrs/msr FPSR:
      // - With FEAT_RPRES (FPCR.AH=1), frecpe/frsqrte on safe lanes raise ZERO FPSR flags (not even IXC), so this
      //   applies even when MXCSR.PE == 0.
      // - Without FEAT_RPRES, fdiv/fsqrt+fdiv can raise IXC, so require MXCSR.PM == 1 && MXCSR.PE == 1 (--pe-set).
      // Packed 128-bit f32 forms also accept +-0.0f (RCP) and +0.0f (RSQRT) on the fast path by substituting +-1.0f
      // into VTMP1 (zero DZC/IOC) and patching zero lanes to +-Inf (0x7f80_0000 / 0xff80_0000) without touching Src.
      FexcQuietFast = true;
      FexcQuietSlow = {};
      FexcQuietBegin = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
      constexpr auto S = ARMEmitter::SubRegSize::i32Bit;
      if (Scalar) {
        fmov(ARMEmitter::Size::i32Bit, TMP1, Src.S());
        if (Recp) {
          ubfx(ARMEmitter::Size::i32Bit, TMP1, TMP1, 23, 8);
          sub(ARMEmitter::Size::i32Bit, TMP1, TMP1, 1);
          sub(ARMEmitter::Size::i64Bit, TMP1, TMP1, 252);
        } else {
          lsr(ARMEmitter::Size::i32Bit, TMP1, TMP1, 23);
          sub(ARMEmitter::Size::i32Bit, TMP1, TMP1, 1);
          sub(ARMEmitter::Size::i64Bit, TMP1, TMP1, 254);
        }
        (void)tbz(TMP1, 63, &FexcQuietSlow);
      } else {
        if (Recp) {
          // Accept 1 <= exp <= 252 OR +-0.0f: u = |Src|<<1; d = u + 0xFF00_0000 (= u - 0x0100_0000);
          // d == 0xFF00_0000 iff Src is +-0.0f (unique among all 2^32 float32 bit patterns).
          shl(S, VTMP1.Q(), Src.Q(), 1);
          movi(S, VTMP2.Q(), 0xff, 24);
          add(S, VTMP1.Q(), VTMP1.Q(), VTMP2.Q());
          cmeq(S, VTMP2.Q(), VTMP1.Q(), VTMP2.Q());   // VTMP2 = Z (all 1s iff +-0.0f)
          bic(VTMP1.Q(), VTMP1.Q(), VTMP2.Q());       // clear +-0.0f lanes to 0
          umaxv(S, VTMP1.Q(), VTMP1.Q());
          fmov(ARMEmitter::Size::i32Bit, TMP1, VTMP1.S());
          lsr(ARMEmitter::Size::i32Bit, TMP1, TMP1, 24);
          sub(ARMEmitter::Size::i64Bit, TMP1, TMP1, 252);
          (void)tbz(TMP1, 63, &FexcQuietSlow);
          // Build safe_src in VTMP1: +-0.0f -> +-1.0f (sign preserved), normal lanes unchanged, Src untouched.
          fmov(S, VTMP1.Q(), 1.0f);
          and_(VTMP1.Q(), VTMP2.Q(), VTMP1.Q());
          orr(VTMP1.Q(), Src.Q(), VTMP1.Q());
          if (HostSupportsRPRES) {
            frecpe(S, Dst.Q(), VTMP1.Q());
            dc32(0x4f02'7400 | VTMP1.Idx());          // orr v0.4s, #0x40, lsl #24: +-1.0f -> +-Inf
            bit(Dst.Q(), VTMP1.Q(), VTMP2.Q());
          } else {
            fmov(S, Dst.Q(), 1.0f);
            fdiv(S, Dst.Q(), Dst.Q(), VTMP1.Q());     // 1.0 / +-1.0 == +-1.0 bit-exact in all 4 rounding modes
            movi(S, VTMP1.Q(), 0x40, 24);
            and_(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
            orr(Dst.Q(), Dst.Q(), VTMP2.Q());         // +-1.0f | 0x4000_0000 == +-Inf
          }
        } else {
          // Accept (sign == 0 && 1 <= exp <= 254) OR +0.0f (-0.0f falls to SLOW -> -Inf).
          cmeq(S, VTMP2.Q(), Src.Q());                // VTMP2 = Z (all 1s iff +0.0f)
          movi(S, VTMP1.Q(), 0x80, 16);
          sub(S, VTMP1.Q(), Src.Q(), VTMP1.Q());
          bic(VTMP1.Q(), VTMP1.Q(), VTMP2.Q());       // clear +0.0f lanes to 0
          umaxv(S, VTMP1.Q(), VTMP1.Q());
          fmov(ARMEmitter::Size::i32Bit, TMP1, VTMP1.S());
          lsr(ARMEmitter::Size::i32Bit, TMP1, TMP1, 24);
          sub(ARMEmitter::Size::i64Bit, TMP1, TMP1, 0x7f);
          (void)tbz(TMP1, 63, &FexcQuietSlow);
          // Build safe_src in VTMP1: +0.0f -> +1.0f, +normal unchanged, Src untouched.
          fmov(S, VTMP1.Q(), 1.0f);
          and_(VTMP1.Q(), VTMP2.Q(), VTMP1.Q());
          orr(VTMP1.Q(), Src.Q(), VTMP1.Q());
          if (HostSupportsRPRES) {
            frsqrte(S, Dst.Q(), VTMP1.Q());
            dc32(0x4f02'7400 | VTMP1.Idx());          // orr v0.4s, #0x40, lsl #24: +1.0f -> +Inf
            bit(Dst.Q(), VTMP1.Q(), VTMP2.Q());
          } else {
            fsqrt(S, VTMP1.Q(), VTMP1.Q());           // sqrt(+1.0) == +1.0 bit-exact
            fmov(S, Dst.Q(), 1.0f);
            fdiv(S, Dst.Q(), Dst.Q(), VTMP1.Q());     // 1.0 / +1.0 == +1.0 bit-exact in all 4 rounding modes
            movi(S, VTMP1.Q(), 0x40, 24);
            and_(VTMP2.Q(), VTMP2.Q(), VTMP1.Q());
            orr(Dst.Q(), Dst.Q(), VTMP2.Q());         // +1.0f | 0x4000_0000 == +Inf
          }
        }
        return true;
      }
    } else {
      FexcQuietFast = false;
      mrs(TMP4, ARMEmitter::SystemRegister::FPSR);
      FexcQuietPreOp(*this, Scalar, Recp, Dst, Src);
      if (Dst == Src && Recp && Scalar) FexcFlushWords(Src, Src, 4, true, true, false);
    }
  }
  if (FexcX87Op(IROp)) FexcX87Begin();
  if (FexcX87NanOp(IROp)) {   // the sources the op overwrites, for the NaN fix-up (FexcAfterOp)
    const auto Dst = GetVReg(Node), A = GetVReg(IROp->Args[0]), B = GetVReg(IROp->Args[IROp->Op == IROps::OP_VFSQRT ? 0 : 1]);
    if (Dst == A) mov(VTMP1.Q(), A.Q());
    if (Dst == B && A != B) mov(VTMP2.Q(), B.Q());
  }
  const IR::OrderedNodeWrapper* Addr = nullptr;
  const IR::OrderedNodeWrapper* Offset = nullptr;
  IR::MemOffsetType Type = IR::MemOffsetType::SXTX;
  uint8_t Scale = 1;
  int64_t Imm = 0;
  uint32_t W = IR::OpSizeToSize(IROp->Size);
  bool Store = false, Pair = false;
  if (!FexcPrecision::FaultPoint(IROp->Op)) return false;   // (the cases below are fault points; the default returns)
  switch (IROp->Op) {
#define FEXC_MEM(OP, T, ST) \
  case IROps::OP: { const auto Op = IROp->C<IR::T>(); Addr = &Op->Addr; Offset = &Op->Offset; Type = Op->OffsetType; \
                    Scale = Op->OffsetScale; Store = ST; break; }
  FEXC_MEM(OP_LOADMEM, IROp_LoadMem, false)
  FEXC_MEM(OP_LOADMEMTSO, IROp_LoadMemTSO, false)
  FEXC_MEM(OP_STOREMEM, IROp_StoreMem, true)
  FEXC_MEM(OP_STOREMEMTSO, IROp_StoreMemTSO, true)
#undef FEXC_MEM
  // (I5a: MOVAPS/MOVAPD/MOVDQA m128 are an X-register pair, patch 0018: `Pair`, alignment-checked like a plain access.)
  // (I8: the pair's offset is a signed imm7 multiple, held unsigned in the IR: a VEX.256 operand at [base - 32] is -32.)
  case IROps::OP_LOADMEMPAIR: {
    const auto Op = IROp->C<IR::IROp_LoadMemPair>(); Addr = &Op->Addr; Imm = int32_t(Op->Offset); W *= 2; Pair = true; break;
  }
  case IROps::OP_STOREMEMPAIR: {
    const auto Op = IROp->C<IR::IROp_StoreMemPair>(); Addr = &Op->Addr; Imm = int32_t(Op->Offset); W *= 2; Store = true; Pair = true;
    break;
  }
  case IROps::OP_PUSH: {
    const auto Op = IROp->C<IR::IROp_Push>(); Addr = &Op->Addr; W = IR::OpSizeToSize(Op->ValueSize); Imm = -int64_t(W); Store = true;
    break;
  }
  case IROps::OP_POP: { const auto Op = IROp->C<IR::IROp_Pop>(); Addr = &Op->InoutAddr; W = IR::OpSizeToSize(Op->Size); break; }
  // Memory xchg: no split check: an operand crossing 16 bytes (a page included) takes an alignment fault at the swap
  // itself, before any effect (LSE2), which the runtime stops as unsupported.
  case IROps::OP_ATOMICSWAP: return false;   // likewise every LOCK atomic (I3; the default case)
  case IROps::OP_UDIV: case IROps::OP_DIV: FexcDivCheck(IROp); return false;
  default: return false;
  }
  // Every store wider than one byte gets the split check, read-modify-write stores included: with both pages already
  // shadowed readable the load does not fault, only the store faults on the second page, and Arm may commit the first
  // part (DDI0487 B2.8.2.1). Loads, byte stores and swaps need no check: a fault anywhere commits nothing.
  // I5a: the first access of a legacy SSE instruction whose 16-byte operand must be 16-byte aligned (FexcSlice1::Sse) gets
  // the alignment check first: `and x0, A, #15; cbnz x0, stub` (#GP(0) at the stub, before any walk: QEMU's order; an
  // aligned 16-byte operand never crosses a page). FEX may load fewer bytes than the x86 operand (e.g. punpcklbw's low
  // half); the check is on the operand's address all the same.
  // I8: VMOVAPS/VMOVAPD/VMOVDQA/VMOVNT* ymm: 32-byte alignment (`and x0, A, #31`); their VEX.128 forms are fexc_align16's.
  const bool Align32 = fexc_slice1 && fexc_align32.count(FexcGuestBase(Entry) + FexcGuest);
  const bool Align = fexc_slice1 && (Offset || Pair) && FexcLoadSite < 0 && !FexcStoreSeen && (Align32 || fexc_align16.count(FexcGuestBase(Entry) + FexcGuest));
  const uint64_t AlignMask = Align32 ? 31 : 15;
  const bool Split = Store && W >= 2;
  if (!Align && !Split) return false;
  bool Index = false;
  uint64_t C;
  if (Offset && !Offset->IsInvalid()) {
    if (IsInlineConstant(*Offset, &C)) Imm += int64_t(C);
    else Index = true;
  }
  const auto Base = GetReg(*Addr).X();
  // A stub site records the address as it is at the stub: register + imm (the checked register, or the RIP-relative base).
  auto Stub = [&](ARMEmitter::Register R, int64_t Off, uint8_t Kind = FEXC_SITE_SPLIT) {
    auto* L = FexcStub(Kind, true);
    fexc_sites.back().base_reg = uint8_t(R.Idx());
    fexc_sites.back().imm = int32_t(Off);
    return L;
  };
  const auto Rip = fexc_rip_relative.find(IR->GetID(Node).Value);
  if (Rip != fexc_rip_relative.end() && !Index) {   // RIP-relative: a compile-time address
    const uint64_t A = Entry + Rip->second + Imm;
    if (Align && (A & AlignMask)) {
      b_OrRestart(Stub(Base, Imm, FEXC_SITE_ALIGN));
      std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
      FexcPageSpanActive = false;
      return false;
    }
    if (Split && ((A ^ (A + W - 1)) & 0x1000)) {
      b_OrRestart(Stub(Base, Imm));
      std::memset(FexcPageSpan, 0, sizeof FexcPageSpan);
      FexcPageSpanActive = false;
    }
    return false;
  }
  // --push-run: a store of 2, 4 or 8 bytes (push, call's push, `mov [rsp + k], r`, a spill or argument save) at base + k*width,
  // its base 8-byte aligned, is naturally aligned and stays inside its page: no split check. The base is known aligned after
  // `and x0, xB, #7; cbnz x0, stub` (emitted here strictly for the guest RSP, whose alignment the ABIs keep, so unaligned
  // general pointers never trip STACK_TRAP_LIMIT) and through words that keep it so (FexcAlignedAfter: pushes, pops,
  // `add/sub rsp, 8n`, `mov rbp, rsp`). At the stub (B not aligned) the state is the state before the instruction, as at a split
  // stub; the resident steps it alone, in a max-insts 1 unit, which has the split check as before (fexc_step_unit).
  // M2 task 4, 32-bit code: the slot is 4 bytes, so the check is `and x0, xB, #3` and covers stores of 2 or 4 bytes; an 8-byte
  // store (an x87 double on the stack) keeps its split check.
  if (fexc_push_run && !fexc_step_unit && Split && !Index && !Pair && !Align && W <= FexcSlot() && Imm % int64_t(W) == 0) {
    const uint32_t R = Base.Idx();
    if (R > 1 && R < 31 && (FexcAlignedMask >> R & 1)) return false;
    if (StaticRegisters.size() > 4 && Base == StaticRegisters[4]) {   // the guest RSP only
      auto* L = Stub(Base, 0, FEXC_SITE_STACK);
      and_(ARMEmitter::Size::i64Bit, TMP1, Base, FexcSlot() - 1);
      cbnz_OrRestart(ARMEmitter::Size::i64Bit, TMP1, L);
      FexcAlignedMask |= 1u << R;
      return false;
    }
  }
  // Same-page range check for non-RSP naturally-aligned multi-store runs inside one straight-line IR block:
  // Hot: `add x0, xR, #(span-1); eor x0, x0, xR; tbnz w0, #12, cold_stub` (`FEXC_SITE_STACK` with `imm = span`, 2 <= span <= 128).
  // Cold: `and x0, xR, #(slot-1); cbz x0, resume; brk #10` so aligned pointers NEVER trap to EL1 even when straddling
  // a 4 KiB page, unaligned non-straddling pointers pass on the hot path, and only unaligned straddlers step alone
  // (without touching `stack_traps` or disabling `--push-run`).
  if (fexc_push_run && !fexc_step_unit && !RequiresFarARM64Jumps && Split && !Index && !Pair && !Align
      && W >= 2 && W <= uint32_t(FexcSlot()) && Imm >= 0 && Imm % int64_t(W) == 0) {
    const uint32_t R = Base.Idx();
    const uint32_t RspIdx = StaticRegisters.size() > 4 ? StaticRegisters[4].Idx() : 0xffu;
    if (R > 1 && R < 31 && R != RspIdx) {
      if (FexcPageSpan[R] && Imm <= int64_t(FexcPageSpan[R]) - int64_t(W)) return false;
      if (const auto It = FexcRangeSeed.find(IR->GetID(Node).Value);
          It != FexcRangeSeed.end() && Imm <= int64_t(It->second) - int64_t(W)) {
        const uint32_t Span = It->second;
        add(ARMEmitter::Size::i64Bit, TMP1, Base, Span - 1);
        eor(ARMEmitter::Size::i64Bit, TMP1, TMP1, Base);
        auto* L = Stub(Base, int64_t(Span), FEXC_SITE_STACK);
        tbnz_OrRestart(TMP1, 12, L);
        (void)Bind(&FexcRangeBacks[fexc_sites.size() - 1]);
        FexcPageSpan[R] = uint16_t(Span);
        FexcPageSpanActive = true;
        return false;
      }
    }
  }
  // Skip duplicate 16-byte or 32-byte alignment (and split) check when Base is already proven aligned and Imm is a multiple.
  if (Align && !fexc_step_unit && !Index) {
    const uint32_t R = Base.Idx();
    if (R > 1 && R < 31) {
      if (!Align32 && Imm % 16 == 0 && W <= 16 && (FexcAligned16Mask >> R & 1)) return false;
      if (Align32 && Imm % 32 == 0 && W <= 32 && (FexcAligned32Mask >> R & 1)) return false;
    }
  }
  ARMEmitter::Register A = Base;
  if (Index) {
    const auto Ext = Type == IR::MemOffsetType::UXTW ? ARMEmitter::ExtendedType::UXTW :
                     Type == IR::MemOffsetType::SXTW ? ARMEmitter::ExtendedType::SXTW : ARMEmitter::ExtendedType::SXTX;
    add(ARMEmitter::Size::i64Bit, TMP2, Base, GetReg(*Offset).X(), Ext, FEXCore::ilog2(Scale));
    A = TMP2;
  } else if (Imm) {
    if (Imm > 0 && Imm < 4096) add(ARMEmitter::Size::i64Bit, TMP2, Base, uint32_t(Imm));
    else if (Imm < 0 && Imm > -4096) sub(ARMEmitter::Size::i64Bit, TMP2, Base, uint32_t(-Imm));
    else { LoadConstant(ARMEmitter::Size::i64Bit, TMP2, uint64_t(Imm)); add(ARMEmitter::Size::i64Bit, TMP2, Base, TMP2); }
    A = TMP2;
  }
  if (Align) {
    and_(ARMEmitter::Size::i64Bit, TMP1, A, AlignMask);
    cbnz_OrRestart(ARMEmitter::Size::i64Bit, TMP1, Stub(A, 0, FEXC_SITE_ALIGN));
    if (!fexc_step_unit && !Index) {
      const uint32_t R = Base.Idx();
      if (R > 1 && R < 31) {
        if (fexc_push_run && Imm % int64_t(FexcSlot()) == 0) FexcAlignedMask |= 1u << R;
        if (Imm % 16 == 0) FexcAligned16Mask |= 1u << R;
        if (Align32 && Imm % 32 == 0) FexcAligned32Mask |= 1u << R;
      }
    }
    if (W <= AlignMask + 1) return false;   // aligned to AlignMask+1 (16 or 32), which divides 4096: cannot cross a page
  }
  if (!Split) return false;
  add(ARMEmitter::Size::i64Bit, TMP1, A, W - 1);
  eor(ARMEmitter::Size::i64Bit, TMP1, TMP1, A);
  auto* L = Stub(A, 0);
  tbnz_OrRestart(TMP1, 12, L);
  // The stub probes both pages through its shared probe and comes back here (FexcEmitStubs); a step unit keeps the `brk`,
  // and so does a store with no shared probe (a width but 2, 4, 8, 16 or 32 bytes).
  if (!fexc_step_unit && FexcProbeThunk(fexc_bits32, A.Idx(), uint32_t(W)) >= 0) {
    auto& P = FexcProbes[fexc_sites.size() - 1];
    P.Reg = uint8_t(A.Idx());
    P.Width = uint32_t(W);
    Bind(&P.Back);
  }
  return false;
}

// The stubs, after the block body (reached only by their checks; the body before them ends in an exit: `svc #1` or the
// dispatch `b`).
void Arm64JITCore::FexcEmitStubs() {
  fexc_probe_branches.clear();   // (per attempt: a restarted compile emits its stubs again)
  if (FexcTargetsDone != fexc_target_check.size()) {
    ERROR_AND_DIE_FMT("fexc slice1: {} of {} indirect branch targets were not checked", fexc_target_check.size() - FexcTargetsDone,
                      fexc_target_check.size());
  }
  // The run's end of the unit's top test, before the check stubs (so it is the last of the body's words): nine words and
  // the branch back to the unit's third word.
  if (FexcRunEndUsed) {
    (void)Bind(&FexcRunEndStub);
    fexc_x87_run = FEXC_RUN_OPEN;
    FexcX87RunEnd(*this);
    (void)b(&FexcRunEndBack);
  }
  for (auto& [Index, Label] : FexcStubs) {
    BindOrRestart(&Label);
    fexc_sites[Index].native_offset = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
    // A store that crosses a page without a trap: the split stub is two words, `adr x0, <the word after the check>; b <its
    // shared probe>`. The shared probes are the resident's, one per (bitness, address register, width) in its code area's head
    // (natemu_abi::execution::probe): each writes one byte of each page (an atomic add of zero: it always writes, so a page
    // this vCPU's shadow does not hold writable faults there) and returns through x0, which it keeps in d0 (FEX's VTMP1, dead
    // between ops like x0 and x1) while it uses x0:
    //   fmov d0, x0; ldrb w0, [x28, #WATCH]; cbnz w0, brk          a breakpoint is armed (DR7; the resident's byte): the `brk`
    //   add x0, xA, #w-1
    //   64-bit code  bic x0, xA, x0; lsr x0, x0, #63; cbnz x0, brk     the store wraps at 2^64: the `brk`
    //   32-bit code  orr x0, x0, xA; lsr x0, x0, #32; cbnz x0, brk     an address above 4 GiB: the `brk`
    //   staddb wzr, [xA]; add x0, xA, #w-1; staddb wzr, [x0]; fmov x0, d0; br x0
    //   brk: brk #2
    // The `b` is a placeholder `b .` exported as a `probe_branch` relocation (its value the probe's index), which the
    // resident points at the probe wherever it places the block. A fault at either probe, or the `brk`, is the resident's
    // split store as at a `brk` stub (the site found from d0, the word after the check), resumed after the access.
    // LOAD-BEARING: after two probes that passed, the store cannot fault. The shadow tables are this vCPU's own and change
    // only in its synchronous resident entries; between the probes and the store there is none (an interrupt only arms a
    // stop), and every return of the resident into this sequence is to the stub's first word, never to the second probe.
    // That covers aborts, not watchpoints (a store that crossed a page and then met one might have written part): hence
    // the first test. 32-bit code: an address above 4 GiB (FEX's 64-bit address arithmetic; a store that runs across
    // 4 GiB) is not probed, since the tables may map something there for the task's 64-bit code.
    if (const auto It = FexcProbes.find(Index); It != FexcProbes.end()) {
      (void)adr(TMP1, &It->second.Back);
      fexc_probe_branches.push_back({uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin),
                                     uint32_t(FexcProbeThunk(fexc_bits32, It->second.Reg, It->second.Width))});
      dc32(0x14000000);
      continue;
    }
    if (const auto It = FexcRangeBacks.find(Index); It != FexcRangeBacks.end()) {
      and_(ARMEmitter::Size::i64Bit, TMP1, ARMEmitter::Register(fexc_sites[Index].base_reg).X(), FexcSlot() - 1);
      (void)cbz(ARMEmitter::Size::i64Bit, TMP1, &It->second);
      fexc_sites[Index].native_offset = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
      brk(FexcBrkStack);
      continue;
    }
    const uint8_t K = fexc_sites[Index].kind;
    brk(K == FEXC_SITE_SEGMENT ? FexcBrkSegment : K == FEXC_SITE_X87GUESS ? FexcBrkX87Guess : K == FEXC_SITE_X87TAG ? FexcBrkX87Tag : K == FEXC_SITE_FLDCW ? FexcBrkFldcw : K == FEXC_SITE_STACK ? FexcBrkStack : K == FEXC_SITE_SPLIT ? FexcBrkSplit : K == FEXC_SITE_DIVIDE ? FexcBrkDivide : K == FEXC_SITE_ALIGN ? FexcBrkAlign :
        K == FEXC_SITE_SIMD ? FexcBrkSimd : K == FEXC_SITE_X87 ? FexcBrkX87 : K == FEXC_SITE_PENDING ? FexcBrkPending : K == FEXC_SITE_DENORM ? FexcBrkDenorm :
        K == FEXC_SITE_LDMXCSR ? FexcBrkLdmxcsr : K == FEXC_SITE_CR8 ? FexcBrkCr8 : K == FEXC_SITE_MASKMOV ? FexcBrkMaskmov : FexcBrkGuard);
  }
}

// ---------------------------------------------------------------------------------------------
// Profile slice1: #DE for div/idiv (contract S1f). FEX raises none (Arm udiv/sdiv return 0 for a zero divisor and wrap on
// overflow). Right before the divide op, which is the first op of the instruction to write anything but temporaries, a
// flag-free check on FEX's own operand registers of the op branches to a `brk #3` divide stub (one stub per branch), so
// the state at the stub is the state before the instruction, its memory divisor already loaded (a #PF there comes first,
// as on x86). Only x0/x1 are written. W is the x86 width the dispatcher recorded (FEX widens the 8-bit forms).
//   DIV  W<64  #DE iff high >= divisor (a zero divisor included), high = AH | DX | EDX:
//              {ubfx x0, lo, #8, #8 | uxth w0, wHi | mov w0, wHi}; sub x0, x0, wD, uxt{b,h,w}; tbz x0, #63, stub
//   DIV  64    cbz xD, stub; a nonzero RDX takes FEX's LUDIV helper, which reports high >= divisor (FexcDivAfterCall)
//   IDIV W<64  sxt{b,h,w} x1, wD; cbz x1, stub; x0 = dividend (sign-correct in 32 or 64 bits); sdiv x0, x0, x1;
//              sub x0, x0, w0, sxt{b,h,w}; cbnz x0, stub     (the quotient does not fit W bits; -2^63 / -1 included)
//   IDIV 64    cbz xD, stub; RDX:RAX = -2^63 with divisor -1 (FEX's inline path, whose sdiv would wrap):
//              eor x0, xLo, #1<<63; add x1, xHi, #1; orr x0, x0, x1; add x1, xD, #1; orr x0, x0, x1; cbz x0, stub;
//              a dividend that needs 128 bits takes FEX's LDIV helper, which reports any other overflow.
// ---------------------------------------------------------------------------------------------
void Arm64JITCore::FexcDivCheck(const IR::IROp_Header* IROp) {
  using ARMEmitter::ExtendedType;
  using Sz = ARMEmitter::Size;
  const auto it = fexc_div_width.find(FexcGuestBase(Entry) + FexcGuest);
  if (it == fexc_div_width.end()) ERROR_AND_DIE_FMT("fexc slice1: a divide op outside a guest div/idiv");
  const bool Signed = IROp->Op == IR::IROps::OP_DIV;
  IR::OrderedNodeWrapper Lower, Upper, Divisor;
  if (Signed) { const auto Op = IROp->C<IR::IROp_Div>(); Lower = Op->Lower; Upper = Op->Upper; Divisor = Op->Divisor; }
  else { const auto Op = IROp->C<IR::IROp_UDiv>(); Lower = Op->Lower; Upper = Op->Upper; Divisor = Op->Divisor; }
  const unsigned W = 8 * it->second;
  if ((W == 8) != Upper.IsInvalid()) ERROR_AND_DIE_FMT("fexc slice1: unexpected divide form for a {}-bit div/idiv", W);
  const auto L = GetReg(Lower), D = GetReg(Divisor);
  const auto H = W == 8 ? L : GetReg(Upper);
  auto Stub = [&] { return FexcStub(FEXC_SITE_DIVIDE, false); };
  const ExtendedType Uxt = W == 8 ? ExtendedType::UXTB : W == 16 ? ExtendedType::UXTH : ExtendedType::UXTW;
  const ExtendedType Sxt = W == 8 ? ExtendedType::SXTB : W == 16 ? ExtendedType::SXTH : ExtendedType::SXTW;
  if (W == 64) {
    cbz_OrRestart(Sz::i64Bit, D.X(), Stub());
    if (!Signed) return;
    eor(Sz::i64Bit, TMP1, L.X(), uint64_t(1) << 63);
    add(Sz::i64Bit, TMP2, H.X(), 1);
    orr(Sz::i64Bit, TMP1, TMP1, TMP2);
    add(Sz::i64Bit, TMP2, D.X(), 1);
    orr(Sz::i64Bit, TMP1, TMP1, TMP2);
    cbz_OrRestart(Sz::i64Bit, TMP1, Stub());
  } else if (!Signed) {
    if (W == 8) ubfx(Sz::i64Bit, TMP1, L.X(), 8, 8);
    else if (W == 16) uxth(Sz::i32Bit, TMP1, H);
    else mov(Sz::i32Bit, TMP1, H);
    sub(Sz::i64Bit, TMP1, TMP1, D, Uxt);
    tbz_OrRestart(TMP1, 63, Stub());
  } else {
    const Sz S = W == 32 ? Sz::i64Bit : Sz::i32Bit;   // the dividend: 16 bits (W = 8), 32 (16) or 64 (32)
    if (W == 8) sxtb(Sz::i32Bit, TMP2, D);
    else if (W == 16) sxth(Sz::i32Bit, TMP2, D);
    else sxtw(TMP2, D.W());
    cbz_OrRestart(S, TMP2, Stub());
    if (W == 8) sxth(Sz::i32Bit, TMP1, L);
    else if (W == 16) { uxth(Sz::i32Bit, TMP1, L); bfi(Sz::i32Bit, TMP1, H, 16, 16); }
    else { mov(Sz::i32Bit, TMP1, L); bfi(Sz::i64Bit, TMP1, H, 32, 32); }
    sdiv(S, TMP1, TMP1, TMP2);
    sub(S, TMP1, TMP1, TMP1, Sxt);
    cbnz_OrRestart(S, TMP1, Stub());
  }
}

// LOCK NEG m (I3, patch 0016). FEX lowers AtomicFetchNeg to a compare-and-swap loop, a native backward branch that admission
// refuses and the unlinking stop could not interrupt. Under slice1: ONE attempt; a lost race leaves through a literal exit to
// the instruction's own RIP, where the next pass starts (the instruction ends its block, FexcSlice1::Cut). Only x0-x3 are
// written before that exit and the dispatcher completed the flags and put CF in the exit ABI's form first, so the exit holds
// exactly the state before the instruction, as its two sites do:
//   ldr   x1, [A]            load site, the read-modify-write load (write intent)
//   neg   x2, x1; mov x3, x1
//   casal x1, x2, [A]        atomic site: x1 := memory; -x1 stored iff memory still held x1 (acquire + release)
//   sub   x2, x1, x3; cbz x2, done
//   movz/movk x0, #RIP; svc #LINK                lost the race: retry
// done: mov Dst, x1          the old value (the dispatcher computes NEG's flags from it)
void Arm64JITCore::FexcLockNeg(const IR::IROp_Header* IROp, IR::Ref Node) {
  const auto Op = IROp->C<IR::IROp_AtomicFetchNeg>();
  const auto EmitSize = ConvertSize(IROp);
  const auto SubEmitSize = ConvertSubRegSize8(IROp->Size);
  const auto MemSrc = GetReg(Op->Addr);
  FexcNegLoad = uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin);
  ldr(SubEmitSize, TMP2, MemSrc);
  neg(EmitSize, TMP3, TMP2);
  mov(EmitSize, TMP4, TMP2);
  casal(SubEmitSize, TMP2, TMP3, MemSrc);
  sub(EmitSize, TMP3, TMP2, TMP4);
  ARMEmitter::ForwardLabel Done;
  (void)cbz(EmitSize, TMP3, &Done);
  InsertGuestRIPMove(TMP1, FexcGuestBase(Entry) + FexcGuest);
  svc(FEXC_SVC_LINK);
  (void)Bind(&Done);
  mov(EmitSize, GetReg(Node), TMP2.R());
}

// A computed exit (its RIP already in x0) branches to the resident's dispatcher: a placeholder `b .` the resident
// relocates when it places the block (its offset is exported as a `dispatch_branch` relocation).
void Arm64JITCore::FexcDispatchExit() {
  if (fexc_region) {
    FexcSharedDispatchUsed = true;
    b_OrRestart(&FexcSharedDispatchLabel);
    return;
  }
  fexc_dispatch_exits.push_back(uint32_t(GetCursorAddress<uint8_t*>() - CodeData.BlockBegin));
  dc32(0x14000000);
}

// After the resident's 128/64 division (`svc #FEXC_SVC_DIV_U/S`, which replaces FEX's LUDIV/LDIV helper call for a 64-bit
// div/idiv whose dividend needs 128 bits): x2 != 0 reports #DE (quotient does not fit 64 bits, or a zero divisor). The
// resident changes only x0-x2 and leaves NZCV and every other register as they were, so the state at the stub is still
// the state before the instruction (no write to the destination registers has happened yet).
void Arm64JITCore::FexcDivAfterCall() {
  cbnz_OrRestart(ARMEmitter::Size::i64Bit, TMP3, FexcStub(FEXC_SITE_DIVIDE, false));
}
