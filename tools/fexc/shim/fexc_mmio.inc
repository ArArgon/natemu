// M3 (fexc series23-m3, `tools/fexc/shim/fexc_mmio.inc`): completion records for device accesses. Included by
// fexc_slice1.inc inside namespace FexcSlice1 (FEXCore::X86Tables in scope), called from Cut for every instruction
// slice 1 translates.
//
// Scalar MOV forms (r >> 30 == 2, crates/abi code_object::completion):
//   88/89/8A/8B with a memory operand, C6/C7 /0, A0..A3, 63 (MOVSXD), 0F B6/B7/BE/BF; with LOCK or REP/REPNE none.
//   bits 0-3 length, 4 store, 5-8 register, 9 high byte (AH..BH), 10-11 log2 destination size, 12-13 log2 width,
//   14 sign-extend, 31 set (30 clear: never FEXC_NONE32).
//
// String forms (r >> 30 == 1, crates/abi code_object::string_completion):
//   A4..A7, AA..AF (MOVS, STOS, LODS, CMPS, SCAS), without LOCK (or F2+F3, or F2 on MOVS/STOS/LODS).
//   bits 0-3 length, 4-6 op (0 MOVS, 1 STOS, 2 LODS, 3 CMPS, 4 SCAS), 7-8 log2 width,
//   9-10 repeat (0 none, 1 REP/REPE F3, 2 REPNE F2), 11 addr32 (0x67 in 64-bit mode),
//   12-14 src_seg (0 ES, 1 CS, 2 SS, 3 DS, 4 FS, 5 GS; always 3 for STOS/SCAS), 30 set (31 clear).
inline void FexcMmioRecord(const DecodedInst& d, uint64_t rip) {
  using namespace DecodeFlags;
  const uint32_t f = d.Flags;
  if (f & FLAG_LOCK) return;
  const uint8_t op = d.OPRaw;
  const auto bytes = [](uint32_t code) -> uint32_t { return code == SIZE_8BIT ? 1 : code == SIZE_16BIT ? 2 : code == SIZE_32BIT ? 4 : code == SIZE_64BIT ? 8 : 0; };
  const auto log2 = [](uint32_t n) -> int { return n == 1 ? 0 : n == 2 ? 1 : n == 4 ? 2 : n == 8 ? 3 : -1; };
  const bool primary = d.FexcMap == FEXC_MAP_PRIMARY;
  if (primary && ((op >= 0xA4 && op <= 0xA7) || (op >= 0xAA && op <= 0xAF))) {
    const bool f3 = f & FLAG_REP_PREFIX, f2 = f & FLAG_REPNE_PREFIX;
    const bool compare = op == 0xA6 || op == 0xA7 || op == 0xAE || op == 0xAF;
    if ((f3 && f2) || (f2 && !compare)) return;
    if (fexc_bits32 && (f & FLAG_ADDRESS_SIZE)) return;
    const uint32_t w = bytes((f >> FLAG_SIZE_SRC_OFF) & SIZE_MASK);
    const int lw = log2(w);
    if (lw < 0 || (fexc_bits32 && w > 4) || d.InstSize == 0 || d.InstSize > 15) return;
    const uint32_t str_op = (op <= 0xA5) ? 0 : (op <= 0xA7) ? 3 : (op <= 0xAB) ? 1 : (op <= 0xAD) ? 2 : 4;
    const uint32_t rep = f3 ? 1 : f2 ? 2 : 0;
    const uint32_t addr32 = (!fexc_bits32 && (f & FLAG_ADDRESS_SIZE)) ? 1 : 0;
    uint32_t src_seg = 3; // DS
    if (str_op == 0 || str_op == 2 || str_op == 3) {
      const uint32_t seg = f & FLAG_SEGMENTS;
      if (!fexc_bits32) {
        src_seg = seg == FLAG_FS_PREFIX ? 4 : seg == FLAG_GS_PREFIX ? 5 : 3;
      } else {
        src_seg = seg == FLAG_ES_PREFIX ? 0 : seg == FLAG_CS_PREFIX ? 1 : seg == FLAG_SS_PREFIX ? 2 :
                  seg == FLAG_FS_PREFIX ? 4 : seg == FLAG_GS_PREFIX ? 5 : 3;
      }
    }
    fexc_mmio[rip] = uint32_t(d.InstSize) | (str_op << 4) | (uint32_t(lw) << 7) | (rep << 9) |
                     (addr32 << 11) | (src_seg << 12) | (1u << 30);
    return;
  }
  if (d.FexcMap != FEXC_MAP_PRIMARY && d.FexcMap != FEXC_MAP_TWO) return;
  if (f & (FLAG_REP_PREFIX | FLAG_REPNE_PREFIX)) return;
  const bool modrm = f & FLAG_DECODED_MODRM;
  const bool memory = modrm && (d.ModRM >> 6) != 3;
  const uint32_t dst = bytes((f >> FLAG_SIZE_DST_OFF) & SIZE_MASK), src = bytes((f >> FLAG_SIZE_SRC_OFF) & SIZE_MASK);
  uint32_t width = 0, dest = 0, reg = 0, store = 0, sign = 0;
  bool has_reg = false;
  if (primary && op >= 0x88 && op <= 0x8B && memory) {          // MOV r/m, r and MOV r, r/m (FEX's sizes: the operand's)
    store = !(op & 2);
    width = store ? dst : src;
    dest = width;
    has_reg = !store;
  } else if (primary && (op == 0xC6 || op == 0xC7) && memory && ((d.ModRM >> 3) & 7) == 0) {
    store = 1;
    width = dst;
  } else if (primary && op >= 0xA0 && op <= 0xA3) {             // moffs64: AL/rAX
    store = (op & 2) != 0;
    width = store ? dst : src;
    dest = width;
  } else if (primary && op == 0x63 && memory) {                 // MOVSXD as FEX lowers it (MOVSXDOp): 66 without REX.W a
    const bool w = f & FLAG_REX_WIDENING;                       // 16-bit MOV, REX.W sign-extends m32, else a 32-bit MOV
    width = (f & FLAG_OPERAND_SIZE) && !w ? 2 : 4; dest = w ? 8 : width; sign = w; has_reg = true;
  } else if (!primary && (op == 0xB6 || op == 0xB7 || op == 0xBE || op == 0xBF) && memory) {
    // No-stop change: a sign extension only when it widens (66 0f bf, MOVSX r16, m16, is a 16-bit move; its record with the
    // sign bit set was refused by admission, ending the run).
    width = src; dest = dst; sign = op >= 0xBE && dst > src; has_reg = true;
  } else {
    return;
  }
  if (log2(width) < 0 || (!store && (log2(dest) < 0 || dest < width)) || d.InstSize == 0 || d.InstSize > 15) return;
  uint32_t high = 0;
  if (has_reg) {
    reg = ((d.ModRM >> 3) & 7) | ((f & FLAG_REX_XGPR_R) ? 8 : 0);
    if (dest == 1 && !(f & FLAG_REX_PREFIX) && reg >= 4 && reg < 8) { reg -= 4; high = 1; }   // AH, CH, DH, BH
  }
  fexc_mmio[rip] = uint32_t(d.InstSize) | store << 4 | reg << 5 | high << 9 | uint32_t(store ? 0 : log2(dest)) << 10 |
                   uint32_t(log2(width)) << 12 | sign << 14 | 1u << 31;
}
