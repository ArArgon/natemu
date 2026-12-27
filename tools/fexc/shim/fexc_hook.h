// natemu export hook: the only interface between the patched FEXCore and the fexc driver.
#pragma once
#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <map>
#include <memory_resource>
#include <set>
#include <string_view>
#include <vector>

namespace FEXCore::Core {
struct InternalThreadState;
struct DebugData;
} // namespace FEXCore::Core
namespace FEXCore::IR {
class IRListView;
} // namespace FEXCore::IR

struct FexcCompileInfo {
  uint64_t GuestRIP;          // entry RIP of the compiled unit
  uint64_t DecodedStart;      // lowest / highest guest address FEX decoded (end - start = length)
  uint64_t DecodedLength;
  uint64_t TotalInstructions; // guest instructions translated (not just decoded)
  uint64_t TotalLength;       // bytes of those instructions
};

// The per-request tables below (every one ResetGlobals clears, fexc.cpp) take their nodes from one arena that ResetGlobals releases
// after clearing them all: a request's inserts are pointer bumps and its reset frees nothing node by node (allocation was a fifth
// of a compile). Only tables cleared there may use it; a table kept across requests would point into released memory.
alignas(64) inline std::byte fexc_request_buffer[256 << 10];
inline std::pmr::monotonic_buffer_resource fexc_request_arena {fexc_request_buffer, sizeof fexc_request_buffer, std::pmr::new_delete_resource()};
template<class K> struct FexcSetT : std::pmr::set<K> { FexcSetT() : std::pmr::set<K>(&fexc_request_arena) {} };
template<class K, class V> struct FexcMapT : std::pmr::map<K, V> { FexcMapT() : std::pmr::map<K, V>(&fexc_request_arena) {} };
// Called after CPUBackend::CompileCode with the finished block (still in FEX's code buffer).
inline void (*fexc_compile_hook)(FEXCore::Core::InternalThreadState*, const FexcCompileInfo&, const uint8_t* Code, size_t Size,
                                 const FEXCore::Core::DebugData&) = nullptr;
// Make FEX emit a guest-PC entry for every guest instruction (it normally records only those that can fault).
inline bool fexc_dense_pc_table = false;

// ---------------------------------------------------------------------------------------------
// Access sites (natemu-fexc-v2). Recorded by Arm64JITCore::FexcAfterOp (shim/fexc_sites.inc) right
// after each IR op is emitted, so the guest instruction identity is the GuestOpcode op in force and
// the IR op supplies kind, width and operands. The numeric codes are shared with the binary record
// in crates/abi/src/code_object.rs; keep them in sync.
// ---------------------------------------------------------------------------------------------
enum FexcSiteKind : uint8_t {
  FEXC_SITE_LOAD = 0, FEXC_SITE_STORE = 1, FEXC_SITE_LOAD_PAIR = 2, FEXC_SITE_STORE_PAIR = 3,
  FEXC_SITE_PUSH = 4, FEXC_SITE_POP = 5,
  FEXC_SITE_GUARD = 6, FEXC_SITE_SPLIT = 7, // slice1 stubs (branch-target check; series4-12 also the address guard, split-store check)
  FEXC_SITE_PUSH_PAIR = 8, FEXC_SITE_POP_PAIR = 9, // FEX fused two guest push/pop into one stp/ldp
  FEXC_SITE_OTHER = 10,                     // guest-memory IR op the site record cannot describe
  FEXC_SITE_DIVIDE = 11,                    // slice1 stub: div/idiv #DE (zero divisor or quotient overflow)
  FEXC_SITE_SWAP = 12,                      // memory xchg: swpal (data_reg[0] = Rt, the old value; data_reg[1] = Rs, the new)
  FEXC_SITE_ATOMIC = 13,                    // slice1 (I3): a LOCK read-modify-write, one ld{add,clr,eor,set}al / casal / caspal
                                            // (data_reg[0] = Rt, data_reg[1] = Rs; caspal: the even registers of both pairs)
  FEXC_SITE_ALIGN = 14,                     // slice1 stub (I5a): a legacy SSE 16-byte memory operand not 16-byte aligned (#GP(0))
  FEXC_SITE_SIMD = 15,                      // slice1 stub (I5c): an SSE/AVX instruction raised an unmasked SIMD exception (#XM/#UD)
  FEXC_SITE_X87 = 16,                       // slice1 stub (I5c): an x87 instruction raised an unmasked exception that leaves its
                                            // operands unaltered (width: the instruction's length; w0: its check word)
  FEXC_SITE_PENDING = 17,                   // slice1 stub (I5c): a waiting x87, WAIT or MMX instruction with an x87 exception pending (#MF)
  FEXC_SITE_FMA = 18,                       // slice1 (AFP accurate plan, chunk 4): the NaN check of a fused multiply-add, in the body (FexcFmaCheck)
  FEXC_SITE_DENORM = 19,                    // slice1 stub (in-block DE screen skip): the resident's FP trap handler left a denormal result since the
                                            // last check; exit to the dispatcher at this instruction (no access, no address, the state before it)
  FEXC_SITE_STACK = 20,                     // slice1 stub (--push-run): the guest RSP is not 8-byte aligned (32-bit code: ESP not 4-byte aligned) at a store it would cover; the
                                            // resident steps the instruction alone (its step unit has the split check)
  FEXC_SITE_X87TAG = 22,                    // slice1 stub (M2 task 4): an x87 instruction's stack check (FexcX87Tag), at its start: a register
                                            // it reads is empty or the one it pushes onto is not; the resident steps the instruction alone
                                            // (its step unit has the masked response)
  FEXC_SITE_X87GUESS = 23,                  // slice1 stub (M2 task 4): the unit was compiled for another x87 stack top or tag byte than the
                                            // guest state holds (FexcX87Guess, at an IR block's first x87 instruction): the resident retires
                                            // the unit and goes on at this instruction
  FEXC_SITE_X87MAP = 24,                    // slice1 (M2 task 4), no access and no stub: the x87 stack state at the fault points of one guest
                                            // instruction (fexc_x87_maps; in the binary site table at the instruction's native offset + 1)
  FEXC_SITE_SEGMENT = 25,                   // slice1 stub (M2 checkpoint C): the check of an instruction's whole operand through a limited FS or GS (FexcSegmentBase;
                                            // brk #14): segment 4/5, width and intent the operand's, base_reg the offset's register, imm the continuation's native
                                            // offset, where the resident resumes with the base in x1
  FEXC_SITE_FLDCW = 21,                     // slice1 stub (M2 task 4): an inline FLDCW's control word has other exception masks than the one
                                            // in the guest state: the resident runs the instruction (it steps it alone; in a step unit FLDCW is cut)
  FEXC_SITE_LDMXCSR = 26,                   // slice1 stub: inline (V)LDMXCSR control/mask-change or reserved-bit fallback (brk #15): base_reg = value register, width = guest instruction length, imm = continuation native offset
  FEXC_SITE_CR8 = 27,                       // slice1 stub: inline MOV CR8, r64 fallback (>= 16 or lowering TPR with IRR pending; brk #16)
  FEXC_SITE_MASKMOV = 28,                   // slice1 stub: inline VMASKMOV/VPMASKMOV store page-cross/watchpoint fallback (brk #17)
  FEXC_SITE_AVXHIGHMAP = 29,                // slice1, no access and no stub: deferred YMM upper-128-bit state at fault points (insn_native_offset | 2)
};
inline constexpr uint8_t FEXC_AVX_HIGH_ZERO = 0xFEu;
inline constexpr uint32_t FEXC_NONE32 = 0xFFFFFFFFu;
struct FexcSiteInfo {
  uint32_t native_offset;        // the faulting native instruction, from the start of the FEX block
  uint32_t guest_offset;         // guest instruction (offset from the block RIP) the access belongs to
  uint32_t guest_offset2;        // push_pair/pop_pair: the second guest instruction, else FEXC_NONE32
  uint32_t insn_native_offset;   // native offset where that guest instruction's translation starts (PC table entry)
  int32_t imm;                   // constant address offset (0 with an index register)
  uint8_t kind;                  // FexcSiteKind
  uint8_t width;                 // bytes accessed by the native instruction (pairs: both registers)
  uint8_t intent;                // 0 read, 1 write
  uint8_t rmw;                   // 0 none, 1 load half of a read-modify-write, 2 store half
  uint8_t segment;               // 0 ds, 1 ss (filled by fexc from FEX's decode)
  uint8_t base_reg;              // native register number of the base (x31 = sp)
  uint8_t index_reg;             // 0xff = none
  uint8_t extend;                // index extend: 0 none, 1 uxtw, 2 sxtw, 3 sxtx
  uint8_t shift;                 // index shift
  uint8_t writeback;             // 0 none, 1 pre-index, 2 post-index (base register updated by the access)
  int8_t writeback_delta;
  uint8_t data_reg[2];           // transfer register(s), 31 = xzr; second only for pairs
  uint8_t data_class;            // 0 gpr, 1 fpr
  uint8_t nzcv;                  // 0 = guest NZCV in PSTATE at the site, 1 = saved in the frame (precision patch only)
  uint8_t cf_inverted;           // guest CF is inverted in PSTATE at the instruction start
  uint8_t flags_written_before;  // an NZCV-writing IR op of this guest instruction precedes the site
  uint8_t ordering;              // 0 plain, 1 acquire (ldar/ldapr family), 2 release (stlr family)
  uint8_t located;               // 1 if the faulting word was found in the op's emitted range
  uint8_t completed_effects;     // 0 none (slice1: state at the site = state before the instruction), 1 unverified
  uint32_t access_native_offset; // guard/split: native offset of the access site the stub covers (FEXC_NONE32 for a
                                 // branch-target guard, whose base_reg is the target register); FEXC_NONE32 otherwise.
                                 // The binary record carries it in guest_offset2 (pairs never occur with stubs)
  const char* ir_op;             // IR op name (diagnostic, not exported to the binary record)
};
struct FexcInsnInfo { uint32_t guest_offset; uint32_t native_offset; bool cf_inverted; };
inline std::vector<FexcSiteInfo> fexc_sites;
// M2 task 4, the x87 map (FEX's x87 stack pass: FexcX87Slot, FexcX87Map): at every fault point of the guest instruction whose
// translation starts at `insn_native_offset`, the x87 stack state is the guest-state page's with register r (its number) from
// the low 64 bits of host register v<reg[r]> (0xff: the page's), TOP = `top` and the tag byte `tags`. The compiler wrote
// nothing of it before the instruction; the resident does when it banks the state at one of those points.
struct FexcX87MapInfo { uint32_t insn_native_offset; uint32_t guest_offset; uint8_t top; uint8_t tags; uint8_t reg[8]; };
inline std::vector<FexcX87MapInfo> fexc_x87_maps;
inline uint8_t fexc_x87_slots[8] = {0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff};   // the FexcX87Slot ops since the last FexcX87Map
inline uint32_t fexc_x87_slots_guest = ~0u;    // the guest instruction those slots were recorded in (a map takes its own instruction's only)
struct FexcAvxHighMapInfo { uint32_t insn_native_offset; uint32_t guest_offset; uint8_t reg[16]; };
inline std::vector<FexcAvxHighMapInfo> fexc_avx_high_maps;
inline uint8_t fexc_avx_high_slots[16] = {
  0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
};
inline uint32_t fexc_avx_high_slots_guest = ~0u;
// Tier 3: Variant C region-wide pinned avx_high halves (stored in top K FPR temps v{16-K}..v15 across internal branches/loops).
inline uint8_t fexc_region_pin_count = 0;
inline uint8_t fexc_region_pin_xmm[4] = {};
inline bool    fexc_region_pin_ro[4] = {};
inline int8_t  fexc_region_xmm_to_pin[16] = {-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1,-1};
inline std::vector<FexcInsnInfo> fexc_insns;
// guest offset -> CF inversion at that instruction's start (dispatcher state): the dispatcher sets one per instruction in
// order (`[off] = v`), the JIT asks for them in about the same order (get: the last value set, true when none), so a vector
// with a cursor answers instead of a map; an order that is not increasing is sorted once, the last value of a key kept.
struct FexcCfTable {
  std::vector<std::pair<uint64_t, bool>> v;
  size_t cur = 0;
  bool sorted = true;
  struct Ref { FexcCfTable& t; uint64_t k; void operator=(bool b) { t.set(k, b); } };
  Ref operator[](uint64_t k) { return {*this, k}; }
  void set(uint64_t k, bool b) {
    if (!v.empty() && k <= v.back().first) sorted = false;
    v.push_back({k, b});
  }
  bool get(uint64_t k) {
    if (!sorted) {
      std::stable_sort(v.begin(), v.end(), [](const auto& a, const auto& b) { return a.first < b.first; });
      size_t o = 0;   // keep the last of each key (the map's overwrite)
      for (size_t i = 0; i < v.size(); ++i) { if (o && v[o - 1].first == v[i].first) v[o - 1] = v[i]; else v[o++] = v[i]; }
      v.resize(o); sorted = true; cur = 0;
    }
    if (cur < v.size() && v[cur].first == k) return v[cur++].second;
    const auto it = std::lower_bound(v.begin(), v.end(), k, [](const auto& e, uint64_t x) { return e.first < x; });
    if (it == v.end() || it->first != k) return true;
    cur = size_t(it - v.begin()) + 1;
    return it->second;
  }
  void clear() { v.clear(); cur = 0; sorted = true; }
};
inline FexcCfTable fexc_cf_inverted;
inline uint32_t fexc_spill_bytes = 0;             // bytes the entry prologue subtracts from sp (ResetStack restores them)

// ---------------------------------------------------------------------------------------------
// Profile slice1 (slice-1 contract §2): block cutting before instructions outside the allowlist, and the
// single-gate exit (FEX's BLOCK_DEBUGGING branch of ExitFunction, enabled by this runtime flag instead of the
// global constant, which would also force one instruction per block).
// ---------------------------------------------------------------------------------------------
inline bool fexc_slice1 = false;
// M2: the request is for 32-bit code (--bitness 32; its own FEX context). Not a FexcArg: the host's code identity holds the mode.
inline bool fexc_bits32 = false;
// M2 task 3a, 32-bit code: FS (bit 0), GS (bit 1), DS (bit 2), ES (bit 3) hold a null selector (--fs-null, --gs-null, --ds-null,
// --es-null, from the host's code identity):
// an access through that segment is cut as a system instruction, which the resident raises as #GP(0) (SDM Vol.3 3.4.4). Not
// FexcArgs: the host keeps no answer of a 32-bit request.
inline uint8_t fexc_null_segments = 0;
// M2 checkpoint C, 32-bit user code: FS (bit 0), GS (bit 1) is loaded and not a writable expand-up data segment with a 4 GiB limit
// (--fs-limited, --gs-limited, from the host's code identity): an instruction's operand through it is checked once, inline, against
// the vCPU's read-only record (FEX FexcSegmentCheck; shim/fexc_sites.inc FexcSegmentBase), and FEX gets the base from that check
// alone. Clear: FEX adds fs_cached/gs_cached with no check. Not FexcArgs, as the null bits.
inline uint8_t fexc_limited_segments = 0;
// Extended blocks (--ext-conds N): after a conditional branch (jcc, loop, jrcxz) the decoder goes on with the
// fall-through instructions in the same unit while the unit has fewer than N conditional branches and the fall-through
// starts in the unit's first page; the taken edge stays an ordinary exit. 0: off (FEX's single basic block).
// fexc_ext_stop: set by GenerateIR to the last decoded block a retry may keep (a cut or early end inside a non-final one).
inline int fexc_ext_conds = 0;
inline int fexc_ext_stop = -1;
// Asked by GenerateIR with the dispatcher's IR, before the passes (fexc.cpp ExtAbandon): true when the extended-block loop would
// compile the unit again anyway; GenerateIR then returns no IR and sets fexc_ext_abandoned (the caller resets it).
inline bool (*fexc_ext_abandon)(FEXCore::IR::IRListView&) = nullptr;
inline bool fexc_ext_abandoned = false;
// Request arguments (the host always sends them; fexc's own default is off): --push-run drops the split check of 2/4/8-byte stores at an 8-byte aligned base +
// 8k, the guest RSP's alignment checked once (shim/fexc_sites.inc FexcBeforeOp, FexcAlignedAfter; in 32-bit code the slot is 4 bytes: 2/4-byte stores at a 4-byte aligned base); --narrow-cmp compares 8/16-bit
// operands with a constant without materialising it (FEX Flags.cpp CalculateFlags_SUB, JIT ALUOps.cpp SubNZCV). fexc_step_unit:
// the request is a step (--max-insts 1), whose split checks stay (the resident steps an instruction whose alignment check fails).
inline bool fexc_narrow_cmp = false, fexc_step_unit = false;
// Profile slice1: the guest bytes [Address, Address + Size) the compile was given, or nullptr (set by fexc). The allowlist
// reads an instruction's prefix bytes with it (FEX's decode keeps only the last segment prefix).
inline const uint8_t* (*fexc_guest_bytes)(uint64_t Address, uint64_t Size) = nullptr;
// Profile slice1: `svc` immediates of the resident entries generated code makes (crates/abi/src/execution.rs `svc`):
// a literal exit (RIP in x0), the dispatcher's L1 miss (resident code, listed for completeness) and the 128/64
// unsigned / signed division (FEX's helper registers: x0 high, x1 low, x2 divisor in; quotient, remainder, #DE out).
enum FexcSvc : uint16_t { FEXC_SVC_LINK = 1, FEXC_SVC_MISS = 2, FEXC_SVC_DIV_U = 3, FEXC_SVC_DIV_S = 4, FEXC_SVC_X87 = 5, FEXC_SVC_STRING = 6, FEXC_SVC_F80 = 7 };
// Profile slice1: native offsets of the computed exits' `b` to the resident dispatcher (placeholder `b .`, relocated by
// the resident when it places the block), per compile attempt.
inline std::vector<uint32_t> fexc_dispatch_exits;
// The probing split stubs' `b` placeholders (FexcEmitStubs): (native offset, shared probe index), exported as `probe_branch`
// relocations. The index (natemu_abi::execution::probe::index): 160 for 32-bit code, + 32 * the width's position in 2, 4, 8,
// 16, 32, + the address register; -1: none (x0, x28, sp/xzr, another width), and the store keeps its `brk` stub.
inline std::vector<std::pair<uint32_t, uint32_t>> fexc_probe_branches;
inline int FexcProbeThunk(bool bits32, uint32_t reg, uint32_t width) {
  const int w = width == 2 ? 0 : width == 4 ? 1 : width == 8 ? 2 : width == 16 ? 3 : width == 32 ? 4 : -1;
  if (w < 0 || reg == 0 || reg == 28 || reg >= 31) return -1;
  return (bits32 ? 160 : 0) + 32 * w + int(reg);
}
// Profile slice1: guest offsets of the instructions whose incoming NZCV the JIT saves in FexcPrecision::PreNzcvReg at
// their start (an NZCV write precedes one of their fault points), chosen by the flag-elimination pass.
inline std::set<uint64_t> fexc_pre_nzcv;
// Which opcode map produced a decoded instruction (DecodedInst::FexcMap, set by the patched decoder).
enum FexcMap : uint8_t { FEXC_MAP_PRIMARY = 0, FEXC_MAP_TWO = 1, FEXC_MAP_TWO_F3 = 2, FEXC_MAP_TWO_F2 = 3, FEXC_MAP_TWO_66 = 4,
                         FEXC_MAP_0F38 = 5, FEXC_MAP_0F3A = 6, FEXC_MAP_3DNOW = 7, FEXC_MAP_VEX = 8 };
// L=0 scalar BMI encodings. The slice allowlist applies the guest feature gate.
enum class FexcBmiFamily { None, Bmi1, Bmi2 };
inline FexcBmiFamily FexcBmiEncoding(uint8_t vex, uint8_t opcode, bool has_modrm, uint8_t group) {
  const uint8_t map = vex & 3, pp = vex >> 2 & 3;
  if (vex & 16) return FexcBmiFamily::None;
  if (map == 2) {
    if (pp == 0 && (opcode == 0xF2 || (opcode == 0xF3 && has_modrm && group >= 1 && group <= 3) || opcode == 0xF7))
      return FexcBmiFamily::Bmi1;  // ANDN, BLS group, BEXTR
    if ((opcode == 0xF5 && pp != 1) || (opcode == 0xF6 && pp == 3) || (opcode == 0xF7 && pp != 0))
      return FexcBmiFamily::Bmi2;  // BZHI, PEXT/PDEP, MULX, SHLX/SARX/SHRX
  }
  if (map == 3 && opcode == 0xF0 && pp == 3) return FexcBmiFamily::Bmi2;  // RORX
  return FexcBmiFamily::None;
}

// FEXC_CUT_DECODER: the FIRST instruction hit a decoder end-of-input status (partial_decode, not_executable, bad_relocation):
// no code, never FEX's NoExec/SIGSEGV block. `status` is the Frontend::Decoder::DecodedBlockStatus value.
// FEXC_CUT_STRING (I2, I3): the instruction after one that exits to its own RIP (a REP string instruction while RCX is not 0,
// a LOCK NEG whose compare-and-swap lost a race), which ends its block like a branch: end reason block_ending_instruction,
// so a block has at most one such instruction and its link points.
enum FexcCutReason : uint8_t { FEXC_CUT_NONE = 0, FEXC_CUT_SYSTEM = 1, FEXC_CUT_UNSUPPORTED = 2, FEXC_CUT_DECODER = 3, FEXC_CUT_STRING = 4 };
struct FexcCut {
  uint8_t reason = FEXC_CUT_NONE; // set when the block ended before an instruction outside the allowlist
  uint64_t rip = 0;               // that instruction
  uint8_t map = 0, opcode = 0, modrm = 0;
  bool has_modrm = false;
  const char* name = "";          // FEX's table name for the instruction ("?" when it did not decode)
  const char* why = "";
  uint8_t status = 0;
  bool gated = false;             // I5a: an SSE instruction cut because the vCPU's CR0/CR4 gate it (#UD or #NM; --sse-gated)
  bool gated_mmx = false;         // I9: an MMX instruction cut by CR0.EM/TS (#UD or #NM; --x87-gated): reported as cut_gated "mmx"
  bool gated_null = false;        // M2 task 3a: an access through a null segment in 32-bit code (#GP): cut_gated "null_segment"
  bool ud = false;                // I10: an encoding the presented CPU raises #UD for (reserved or unadvertised): reported as cut_ud
};
inline FexcCut fexc_cut {};
inline uint64_t fexc_after_rep = 0;   // slice1: the RIP after the block's self-exiting instruction (REP string, LOCK NEG; 0: none yet)
// Perf P2: the inline instructions with an exit to their own RIP translated so far in the block (bit 0 an STI, bit 1 a VERW):
// a block has at most four literal exits (abi MAX_LINK_POINTS), its end and a branch target among them, so at most one such
// instruction (STI or VERW) is translated per block (excluding any STI after an STI or VERW).
inline uint8_t fexc_self_exits = 0;
// Profile slice1, filled by FexcPrecision::Prescan before register allocation (post-RA the JIT sees physical registers,
// not the SSA nodes behind them); keys are IR node IDs, which RA does not change.
inline FexcMapT<uint32_t, int64_t> fexc_rip_relative;   // guest-memory op -> its base EntrypointOffset (offset from the block RIP)
struct FexcTarget { uint32_t def; int sra; };            // the target's node, or (sra >= 0) the static register it reads
inline FexcMapT<uint32_t, FexcTarget> fexc_target_check; // node after which to check an indirect exit's target
// Profile slice1, recorded by the dispatcher's DIVOp/IDIVOp: guest RIP of each div/idiv -> its x86 operand width in bytes
// (the #DE check needs it; FEX's IR widens the 8-bit forms).
inline FexcMapT<uint64_t, uint8_t> fexc_div_width;
// Profile slice1 (I2), recorded by the dispatcher's string instructions: guest RIP of each MOVS, whose load and store are two
// memory operands (DS:RSI read, ES:RDI written), not a read-modify-write of one.
inline FexcSetT<uint64_t> fexc_movs;
// The request arguments that gate forms (`--sse-gated` ... `--x87-fpcr`): reading one through its conversion sets its bit in
// `fexc_args_read` (bit = FexcArg's Bit), so fexc can tell its caller which of them this compile depended on (fexc never read
// the others: the compile is the same under any value of them, which lets the host's cache leave them out of its key).
inline uint32_t fexc_args_read = 0;
template<class T, int Bit>
struct FexcArg {
  T value {};
  operator T() const { fexc_args_read |= 1u << Bit; return value; }
  FexcArg& operator=(T v) { value = v; return *this; }
};
enum : int { FEXC_ARG_SSE_GATED, FEXC_ARG_AVX_GATED, FEXC_ARG_ALIGNMENT_GATED, FEXC_ARG_X87_GATED, FEXC_ARG_WAIT_GATED, FEXC_ARG_X87_FPCR,
             FEXC_ARG_SIMD_UNMASKED, FEXC_ARG_X87_UNMASKED, FEXC_ARG_CPL0, FEXC_ARG_TSC, FEXC_ARG_BULK, FEXC_ARG_DAZ, FEXC_ARG_FTZ,
             FEXC_ARG_ACCURATE, FEXC_ARG_PUSH_RUN, FEXC_ARG_X87_80, FEXC_ARG_X87_GUESS };
// `--push-run` (the host asks for it unless the vCPU's stack pointer keeps tripping the run check): a gating argument, so an answer
// compiled with it is not reused for a request without it.
inline FexcArg<bool, FEXC_ARG_PUSH_RUN> fexc_push_run;
// Profile slice1 (perf chunk 26): the host asks for bulk REP STOS (`--bulk`: never for a single-instruction step, nor while
// alignment checking or a data breakpoint, DR7 R/W 01 or 11, gates the block: the host's `Cpu::bit_tests_cut`, part of the
// code context): FexcStringOp stores the part of the string inside RDI's page
// first (FEX's `FexcRepStos`, JIT form in fexc_sites.inc).
inline FexcArg<bool, FEXC_ARG_BULK> fexc_bulk;
// Bulk REP plan (section 14): `--no-bulk-movs`, for tools/fexc/replay.py only (the host never sends it): `--bulk` without
// FexcRepMovs, so a reply that differs from the old compiler's is checked to differ by that op alone.
inline bool fexc_no_bulk_movs;
// Gather plan (docs/restructure/gather-fast-path-plan.md): `--no-inline-gather` (the host's `[debug] inline_gather = false`): every
// AVX2 gather stays the system cut, as without `--bulk`. Without it, a gather of a `--bulk` request in 64-bit code with no 0x67,
// FS or GS runs inside the block (AVX128_VPGATHER: one FexcGatherLoad per element). Not a FexcArg: fixed for the host process,
// and part of the request (so of the persistent cache's key).
inline bool fexc_no_inline_gather;
// Inline VMASKMOVPS/PD and VPMASKMOVD/Q: --no-inline-maskmov keeps every masked move a system cut (replay.py / tests).
inline bool fexc_no_inline_maskmov;
// Fix 2 (trap-once sticky FP flags): in 32-bit masked fast mode without FEAT_AFP, DAZ or FTZ, sticky FP exception flags
// are tracked in EL1 via per-flag FPCR traps instead of per-run/per-store mrs/msr FPSR and per-run unconditional msr FPCR.
inline bool fexc_fp_trap_flags;
// --string-svc (tests only): PCMPxSTRx through the resident (`svc #STRING`, the oracle) instead of inline (FexcStringSvc).
inline bool fexc_string_svc;
// Profile slice1 (perf chunk 15): the request is at CPL 0 (`--cpl0`, from the host; never for a single-instruction step):
// the one-byte CLI and STI are translated inline (patch 0031, `FexcInterruptFlagOp`; the rules are `Cut`'s).
inline FexcArg<bool, FEXC_ARG_CPL0> fexc_cpl0;
// The flag byte (FEX's flags[22], no FEX code uses it) the resident sets when an interrupt would be taken were IF set: an
// inline STI reads it (frame::EVENT_PENDING on the host).
constexpr unsigned FEXC_EVENT_PENDING_LOC = 22;
// Perf chunk 26: the flag byte (FEX's flags[23], no FEX code uses it) holding IA32_MISC_ENABLE's fast-string bit, which the
// resident writes at every entry (frame::FAST_STRINGS on the host); a bulk REP STOS stores in bulk only while it is 1.
constexpr unsigned FEXC_FAST_STRINGS_LOC = 23;
// Profile slice1 (perf chunk 15): a CPL-0 request on a host whose counter runs at 24 MHz (`--tsc`): the two-byte RDTSC is
// translated inline (patch 0032, the resident's exact formula), reading the vCPU's TSC offset at FEXC_TSC_OFFSET (FEX's
// `_pad1`, which no FEX code uses; the resident writes it at every entry: frame::TSC_OFFSET on the host).
inline FexcArg<bool, FEXC_ARG_TSC> fexc_tsc;
constexpr uint32_t FEXC_TSC_OFFSET = 0xb8, FEXC_TSC_AUX = 0x48;
// Profile slice1 (perf chunk 17): with `--cpl0` the plain SWAPGS (0f 01 f8) is translated inline (patch 0033), exchanging FEX's
// gs_cached with IA32_KERNEL_GS_BASE, which the resident keeps at FEXC_KERNEL_GS_BASE (FEX's `L1Pointer`, which no generated
// code uses) while a CPL-0 block runs (frame::KERNEL_GS_BASE on the host).
constexpr uint32_t FEXC_KERNEL_GS_BASE = 0xa0;
// Profile slice1 (perf chunk 26): with `--cpl0` MOV r64, CR2 (0f 20 /r, reg 2, mod 11, no prefix but a REX without R) is
// translated inline, a load of CR2 from FEXC_CR2 (FEX's `L1Mask`, which no generated code uses), which the resident writes
// at every entry while a CPL-0 block runs (frame::CR2 on the host).
constexpr uint32_t FEXC_CR2 = 0xa8;
// Profile slice1 (perf P2): with `--cpl0` VERW m16 (0f 00 /5, no prefix but a REX; never first in its block) is translated
// inline (FEX's FexcVerwOp): ZF = 1 for a writable data segment of the GDT with DPL >= RPL, read through the shadow; anything
// else exits to the VERW's RIP, which the resident runs. The resident writes the GDT base and its limit less 7 (0 when the
// inline form may not read the table) at every entry while a CPL-0 block runs, in FEX's `segment_arrays` (which no 64-bit
// code uses): frame::VERW_GDT_BASE and frame::VERW_GDT_LIMIT on the host.
constexpr uint32_t FEXC_VERW_GDT_BASE = 0x4a0;
constexpr uint32_t FEXC_VERW_GDT_LIMIT = 0x4a8;
// Profile slice1 (I3), recorded by the dispatcher: guest RIP of each LOCK CMPXCHG / CMPXCHG8B / CMPXCHG16B, whose casal/caspal
// the JIT precedes with `dmb ish` (x86 orders a failing locked compare; a failing Arm CAS writes nothing, acquire only).
inline FexcSetT<uint64_t> fexc_lock_cas;
// Profile slice1 (I5a): the vCPU runs with CR0.EM or CR0.TS set or CR4.OSFXSR clear (`--sse-gated`, from the host): every SSE
// form is cut as a system instruction (the resident raises #UD or #NM, SDM Vol.3 Table 2-2 and the SSE exception tables).
inline FexcArg<bool, FEXC_ARG_SSE_GATED> fexc_sse_gated;
// Profile slice1 (X2): the vCPU runs under x86 alignment checking (CR0.AM, RFLAGS.AC, CPL 3; `--alignment-gated`, from the
// host): BT/BTS/BTR/BTC with a memory operand are cut as system instructions. FEX accesses the one byte holding the bit, so the
// operand-size access x86 checks (#AC) never happens natively; the resident checks the operand's alignment, then steps it.
inline FexcArg<bool, FEXC_ARG_ALIGNMENT_GATED> fexc_alignment_gated;
// Profile slice1 (I5a), recorded by the allowlist: guest RIP of each legacy SSE instruction whose 16-byte memory operand must be
// 16-byte aligned (#GP(0) otherwise: SDM Vol.2 2.5, exception classes 1, 2 and 4); its first access gets an alignment check.
inline FexcSetT<uint64_t> fexc_align16;
// Profile slice1 (I8): the same for VMOVAPS/VMOVAPD/VMOVDQA/VMOVNT* ymm, whose 32-byte memory operand must be 32-byte aligned.
inline FexcSetT<uint64_t> fexc_align32;
// Profile slice1 (I8): the vCPU's controls gate the VEX AVX forms (`--avx-gated`, from the host: CR4.OSXSAVE clear, XCR0[2:1]
// not 11b, or CR0.TS): every one is cut as a system instruction (the resident raises #UD, else #NM).
inline FexcArg<bool, FEXC_ARG_AVX_GATED> fexc_avx_gated;
// Profile slice1 (I5a), recorded by the allowlist so the JIT raises the MXCSR exception flags x86 does (FPSR is MXCSR's flags):
// COMISS/COMISD compare signalling (`fcmpe`: IE for a QNaN too; FEX emits UCOMIS's quiet `fcmp` for both); RCPPS/RCPSS/
// RSQRTPS/RSQRTSS raise none (FEX divides exactly: FPSR is saved and restored around the op) and get the SDM's fixed results for
// denormal sources and RCP's tiny results (integer words around the op, shim/fexc_sites.inc FexcApproxScalar); ROUNDPS/PD/SS/SD with imm8
// bit 3 clear raise PE when inexact (`frintx`, into v1 beside the op when imm8 bit 2 is clear).
inline FexcSetT<uint64_t> fexc_fp_signal, fexc_fp_quiet, fexc_round_inexact;
// Profile slice1 (M3), recorded by the allowlist: guest RIP of each MOV-family instruction -> its completion record for a
// device access (shim/fexc_mmio.inc); fexc.cpp attaches it to the instruction's one load or store site.
inline FexcMapT<uint64_t, uint32_t> fexc_mmio;
// Profile slice1 (I6): x87 in FEX's reduced-precision mode (X87REDUCEDPRECISION, set by fexc for slice1): ST(i) as doubles in
// the guest-state page (`mm[i]`, low 8 bytes), TOP/C0..C3 in FEX's flag bytes, FCW and the abridged tag word in their FEX
// fields. From the host: `--x87-gated` (CR0.EM or CR0.TS) cuts every x87 form d8..df as a system instruction (#NM),
// `--wait-gated` (CR0.TS and CR0.MP) cuts WAIT/FWAIT (9b) likewise; `--x87-fpcr V` (V nonzero) is the FPCR x87 arithmetic
// runs under (FCW.RC, no flush to zero) when it differs from MXCSR's (the resident enters blocks with MXCSR's FPCR). V's low 32 bits
// are the FPCR and bit 32 only makes V nonzero for an all-zero FPCR (AFP fallback chunk 1: without AFP, nearest rounding with no
// flush is FPCR 0, which must still switch; the host sets bit 32 then, `X87_FPCR_EXPLICIT`).
// `--x87-80` (accurate mode, on every host): ST(i) are 80-bit values in `mm[i]`'s 10 bytes, computed in integer registers
// (shim/f80.S); no FPCR or FPSR is involved, each operation puts its flags into the exception word itself.
inline FexcArg<bool, FEXC_ARG_X87_80> fexc_x87_80;
inline FexcArg<bool, FEXC_ARG_X87_GATED> fexc_x87_gated;
inline FexcArg<bool, FEXC_ARG_WAIT_GATED> fexc_wait_gated;
inline FexcArg<uint64_t, FEXC_ARG_X87_FPCR> fexc_x87_fpcr;
// Profile slice1 (I6), recorded by the allowlist: guest RIP of each admitted x87 instruction. Its floating-point ops run
// with FPSR cleared (MXCSR's flags saved around them) and, with `fexc_x87_fpcr`, under that FPCR; the cumulative FPSR flags
// they raise are or-ed into the x87 exception word at FEXC_X87_EXCEPTIONS (a guest-state field in FEX's CPUState padding
// after AbridgedFTW: FPSR bit order, IOC IE, DZC ZE, OFC OE, UFC UE, IXC PE, IDC DE; bit 6 is the resident's stack fault SF).
inline FexcSetT<uint64_t> fexc_x87;
constexpr uint32_t FEXC_X87_EXCEPTIONS = 0x4b4;
// Profile slice1 (I5c): unmasked floating-point exceptions. From the host, in x86 flag order (bit 0 IE, 1 DE, 2 ZE, 3 OE, 4 UE,
// 5 PE): `--simd-unmasked M`, the MXCSR exceptions whose mask is clear (DE left out under DAZ, which never raises it), and
// `--x87-unmasked M`, the FCW exceptions whose mask is clear. 0 (both, as Linux runs): every exception masked, no check emitted.
// Under them the compiled code checks each instruction's exception flags before it commits anything (shim/fexc_sites.inc).
inline FexcArg<uint64_t, FEXC_ARG_SIMD_UNMASKED> fexc_simd_unmasked;
inline FexcArg<uint64_t, FEXC_ARG_X87_UNMASKED> fexc_x87_unmasked;
// AFP fallback chunk 3a (plan rows 4-6 and row 3's unmasked-PE part). The host without FEAT_AFP (`--feature afp=0`: `fexc_no_afp`, set
// per request from the features) keys its code on MXCSR.DAZ (`--daz`) and on effective FTZ, FTZ with UM masked (`--ftz`; the same
// condition abi `fpcr` uses), and neither is ever sent otherwise. Both are read only where a SIMD floating-point op needs them
// (FexcPrecision::PlaceFlushes and the PE check mask), and only when `fexc_no_afp`, so no answer of a host with AFP reads them.
// FPCR.FZ is then 1 with DAZ and FTZ both (hardware flush, as the M4's FIZ and FZ), else 0: DAZ alone is a software input flush
// per FP source (behind an exact exponent screen, `FexcFlush` mode bit 2: AFP accurate plan chunk 6b), FTZ alone a software output flush with UFC and IXC for each flushed lane (FexcFlush); DAZ and FTZ both flush
// only the raw result MIN/MAX select. x87 is left alone; RCP/RSQRT fix their SDM results themselves, whatever DAZ and FTZ say.
inline bool fexc_no_afp = false;
inline FexcArg<bool, FEXC_ARG_DAZ> fexc_daz;
inline FexcArg<bool, FEXC_ARG_FTZ> fexc_ftz;
// AFP accurate plan, chunk 1 (the frame): `--accurate` (accurate floating-point mode, host without AFP). Sent only without AFP; fexc refuses
// it with AFP. Read only where a SIMD floating-point op needs it (chunks 2 and 4: the masked-DE test, the FMA NaN check). (Chunk 1's
// `--exact-step` is gone: traps replaced the exact steps, plan section 5.)
inline FexcArg<bool, FEXC_ARG_ACCURATE> fexc_accurate;
// AFP fallback, decision C (the unmasked case): FexcKeep ops (placed right before a SIMD check, only without AFP and with MXCSR.UM clear)
// name the operands of the instruction's multiplies, divides, FMAs and narrowing converts, each with a tag (crates/abi `tiny`: the
// descriptor's meta byte | position << 8 | half << 10); the JIT collects (tag, vector register) here and the check that follows takes
// them into its stub's site: `width` = meta, `imm` = five bits per register by slot (3 * half + position), `guest_offset2` = the native
// offset after the check's `cbnz` (the resident resumes there when it finds no operand lane tiny after rounding).
inline std::vector<std::pair<uint32_t, uint8_t>> FexcKeepList;
// Two bytes of FEX's flag array no FEX code uses (X87FLAG_DE_LOC, X87FLAG_ZE_LOC), guest-state fields for I5c, both in FPSR's
// flag order: the MXCSR flags SIMD-checked instructions raised since the last resident entry (folded there into MXCSR), and the
// flags the x87 ops of the current x87 instruction raised so far (folded into the x87 exception word at its end).
constexpr uint32_t FEXC_SIMD_FLAGS = 0x3f0 + 33, FEXC_X87_PENDING = 0x3f0 + 34;
// M2 task 4: x87 runs. Writing FPSR costs about 11 ns on an M4 and the wrapper above wrote it twice per x87 op (and FPCR twice
// more under `fexc_x87_fpcr`), which was 86% of an x87-heavy program's time. With every x87 exception masked on a host with AFP,
// FPSR (and the x87 FPCR) is switched once per run instead: from the first x87 floating-point op to the next op that is not
// x87's and reads or writes FPSR or FPCR (an SSE/AVX floating-point op, a check, STMXCSR) or the block's next jump or exit.
// At the run's start FPSR's flags (MXCSR's) move into the SIMD flag byte, which the resident ORs into MXCSR at every entry,
// and FPSR is cleared; each x87 op then only reads FPSR into the pending byte (flags are sticky and are committed to the x87
// exception word at each instruction's end, so reading the run's flags again commits nothing new); the run's end clears FPSR.
// FEXC_X87_RUN (FEX's X87FLAG_UE_LOC byte, which no FEX code uses) is 1 during a run: at a fault inside one the resident does
// not take FPSR for MXCSR's flags. FEXC_X87_FPCR (FEX's callret_sp, unused in slice1): the FPCR the run started with.
// A stack fault drops its instruction's own flags; inside a run they stay in FPSR, but with AFP the only flag such an
// instruction's ops can raise is IOC (an SNaN beside the substituted QNaN, a compare or integer conversion of it), and the
// stack fault itself sets IE, so nothing changes. An instruction converting an m32 operand has a DE fix-up that reads its
// own ops' DZC and IDC: it clears FPSR first when the run left one of them set. Kept per op, as before: unmasked exceptions,
// and accurate mode on a host without AFP (its NaN and DE fix-ups read each op's flags; fast mode there runs in runs and
// does without them: FexcX87Exact below, docs/restructure/m2-fast-x87-findings.md).
// 64-bit code: a run ends at its IR block's end (every block of SSE code is entered with FPSR holding MXCSR's flags, as
// before, and no SSE code changes). 32-bit code, where x87 is the usual floating point: a run stays open across blocks (links
// and the dispatcher's hits keep FPSR, FPCR and the byte), each IR block's first x87 op asking the byte whether to start one
// and its first FPSR or FPCR user that is not x87's whether to end one: a load and a branch per block. Every full entry from
// the resident starts closed (FPSR clear, MXCSR's FPCR, the byte 0), and every change of mode or identity is one.
// ponytail: 64-bit code pays two FPSR writes per block with x87; the 32-bit scheme there would put the load and branch in
// every block of SSE code.
// The cast fix (M2 task 4): a run's FPCR is made from FCW.RC when the run starts (AH and NEP, RMode from RC, no flush to
// zero), so x87 rounding is honoured per run whatever MXCSR says and the rounding control is no part of the code identity;
// FLDCW is translated when it keeps the exception masks (`FexcFldcwInline`): it ends the run and stores the word.
constexpr uint32_t FEXC_X87_RUN = 0x3f0 + 36, FEXC_X87_FPCR = 0xb0;
constexpr uint32_t FEXC_X87_FPCR_TARGET = 0x50, FEXC_CUR_FPCR = 0x54, FEXC_SSE_FPCR_TARGET = 0x58;
constexpr uint32_t FEXC_WATCH_ARMED = 0xb4;   // (frame::WATCH_ARMED: DR7 arms a breakpoint; a split stub reads it, fexc_sites.inc)
constexpr uint32_t FEXC_CR8 = 0xb5, FEXC_IRR_ANY = 0xb6;   // CPL-0 cached TPR (`s.cpu.cr8 as u8`) and pending IRR indicator (inline MOV CR8)
// M2 task 4, lazy x87 flags: where x87 ops run in runs, FPSR keeps the flags of the run's x87 instructions and nothing copies
// them per op or per instruction. They are or-ed into the exception word where it is read or FPSR is taken back: a run's end,
// FNSTSW (FexcX87Fold), and the resident's bank inside a run. An instruction that may have to drop its own flags saves FPSR's
// flag byte, with bit 5 set, in the pending byte before its first floating-point op and clears the byte at its end (a "hold"):
// one whose floating-point op comes before a fault site of its own (the narrowing stores: fexc_x87_hold, checked when a site
// is recorded), and one with a stack check (FexcX87Hold, FexcX87Release: after a stack fault FPSR's flags are the saved ones
// again). At a bank inside a run the resident takes the saved byte when bit 5 is set, else FPSR.
// Fast x87 without AFP: a host without AFP keeps the per-op wrapper (its NaN fix-up and software DE read each op's flags) in
// accurate mode only; fast mode there runs x87 as a host with AFP does, with the deviations of docs/design/floating-point.md.
// (`fexc_accurate` is read only without AFP, so no answer of a host with AFP depends on it.) 80-bit x87 needs no wrapper: its
// operations write the exception word themselves, and FPCR and FPSR play no part in them.
inline bool FexcX87Exact() { return fexc_no_afp && fexc_accurate && !fexc_x87_80; }
// (80-bit x87, whose flags are not FPSR's: not in a step unit, where a stack fault drops the instruction's own flags.)
inline bool FexcX87Lazy() { return fexc_slice1 && !FexcX87Exact() && uint64_t(fexc_x87_unmasked) == 0 && !(fexc_x87_80 && fexc_step_unit); }
inline bool FexcX87TrapFlags() {
  return fexc_slice1 && fexc_bits32 && !fexc_step_unit && fexc_fp_trap_flags &&
         fexc_no_afp && !fexc_accurate && uint64_t(fexc_x87_unmasked) == 0 &&
         uint64_t(fexc_simd_unmasked) == 0 && !fexc_daz && !fexc_ftz;
}
// M2 task 4, `--x87-guess V` (32-bit code; V = 0x1000 | TOP << 8 | the tag byte, as the guest state held them when the unit
// was requested; 0: none): the x87 stack pass compiles the unit for that pair (FEX's x87StackOptimizationPass, TopAbs).
inline FexcArg<uint64_t, FEXC_ARG_X87_GUESS> fexc_x87_guess;
// FEXC_X87_EXACT: 64-bit integers through the x87, whose registers are doubles. Beside its double (the low half) a vector
// register or a slot of the guest-state page holds, in its upper half, the exact 64-bit integer it stands for: FILD m64
// puts it there, FISTP m64 stores it, and FXCH, FLD ST(i), FCMOV and a write-back move all 16 bytes. 0: the value is the
// double. An integer has its double's sign; an upper half of the other sign is the resident's (an 80-bit value it keeps,
// natemu_abi::execution::Wide) and means nothing here. Nothing compares or converts it again, so every other writer of an
// x87 register must clear it: arithmetic does, a scalar result zeroing the rest of its register, which is why FPCR.NEP is
// clear in x87 code (FexcX87RunStart, `x87_fpcr`); with NEP set, on a host with AFP, a sum would keep its operand's integer.
// M2 task 4: guest RIP of each admitted x87 instruction that computes: every form but the loads and stores of doubles, the
// moves on the register stack, the constants and the control and status word forms. A unit with none (32-bit SSE code around
// a call that returns a double in ST(0)) loads a double without the quieting multiply, so without an x87 run (FEX's FLDF64).
inline std::set<uint64_t> fexc_x87_fp;
// Gather plan (2.3): the guest_offset2 of each element load of an inline AVX2 gather (FexcGatherLoad: kind LOAD, FPR, 4 or 8
// bytes): a guest fault there, or a page that is not plain RAM, runs the gather alone through the resident's transaction.
constexpr uint32_t FEXC_GATHER_ELEMENT = 0xC000'0002u;
// Inline masked moves: guest_offset2 of each element load or store (FexcMaskLoad / FexcMaskStore: kind LOAD or STORE,
// FPR, 4 or 8 bytes): a guest fault, device/mapped page, or store page-cross/watchpoint steps through system::MASKMOV.
constexpr uint32_t FEXC_MASKMOV_ELEMENT = 0xC000'0003u;
inline std::set<uint64_t> fexc_x87_hold;       // guest RIP of each x87 store to memory that converts first (FST m32, FIST*, FISTTP; 80-bit x87: FST m64)
// 80-bit x87: whether the instruction's flags wait in the pending byte until it has committed (it may have to drop or check them,
// or fault at its store); else its operations put them into the exception word.
inline bool FexcF80Pending(uint64_t Rip) { return fexc_x87_80 && (!FexcX87Lazy() || fexc_x87_hold.count(Rip)); }
inline bool fexc_x87_hold_wanted = false, fexc_x87_held = false, fexc_x87_fp_seen = false;   // the instruction at the emit cursor
// A fault point after a floating-point op of its own x87 instruction that fexc_x87_hold does not list (none known): the unit is
// compiled again with every x87 instruction held (fexc.cpp), which is exact for any form.
inline bool fexc_x87_hold_missing = false, fexc_x87_hold_all = false;
inline bool FexcFldcwInline() { return fexc_slice1 && !fexc_step_unit && !FexcX87Exact() && uint64_t(fexc_x87_unmasked) == 0; }
inline bool FexcLdmxcsrInline() { return fexc_slice1 && !fexc_step_unit; }
enum : int { FEXC_RUN_CLOSED, FEXC_RUN_OPEN, FEXC_RUN_UNKNOWN };
// fexc_x87_run_entry: what it is at the unit's entry (a JIT attempt that starts over starts from it again).
// fexc_x87_run_top (M2 task 4, the second entry): the unit is 32-bit code with no x87 instruction and an SSE instruction that
// needs the run closed: its test for an open run stands at the unit's top (two words; the run's end behind the body) and
// nowhere else, no run is open anywhere behind it, and so at none of its exits. The resident's linker enters such a unit behind the test from another
// such unit (crates/runtime cache.rs `link`).
inline int fexc_x87_run_entry = FEXC_RUN_CLOSED;
inline bool fexc_x87_run_top = false;
inline int fexc_x87_run = FEXC_RUN_CLOSED;     // whether an x87 run is open at the emit cursor (unknown: 32-bit code, at an IR block's start)
inline bool fexc_x87_m32_convert = false;      // the op being emitted is an x87 instruction's m32 convert (FexcX87Begin)
// FEX's X87FLAG_OE_LOC byte (no FEX code uses it): set by the resident's FP trap handler when it writes a result that may be a denormal
// (DAZ and FTZ clear), cleared by the resident at a DENORM stub; the in-block DE screen skip's check reads it (`frame::DE_PENDING`).
constexpr uint32_t FEXC_DE_PENDING = 0x3f0 + 35;
// Recorded by the allowlist (I5c): guest RIP of each waiting x87 instruction, WAIT/FWAIT and MMX instruction (it delivers a
// pending x87 exception, #MF, before it runs: SDM Vol.1 8.7.1), of each FST/FSTP m32/m64 (an unmasked OE/UE stores nothing)
// and each x87 instruction's length (the resident resumes after one whose unmasked exception left its operands unaltered).
inline FexcSetT<uint64_t> fexc_x87_waiting, fexc_x87_store, fexc_x87_m32;   // fexc_x87_m32: x87 instructions with an m32 convert (AFP hosts' DE fix-up)
inline FexcMapT<uint64_t, uint8_t> fexc_x87_length;
inline FexcMapT<uint64_t, uint8_t> fexc_ldmxcsr_length;
// M2 task 4: guest RIP of each admitted x87 instruction with a register operand only (ModRM.mod = 3): it has no access site,
// and with every x87 exception masked no stub. The x87 stack pass keeps what such instructions change in registers and writes
// it to the guest-state page before the next instruction that is not one of them (FEX's x87StackOptimizationPass, FexcCache).
inline std::set<uint64_t> fexc_x87_quiet;
// The x87 lowering's check operands per guest RIP (I5c; IR nodes, FEX's Ref): stack fault, stack overflow, invalid operand
// (FST m64's SNaN, FIST's out-of-range value) and exact tiny (FST m64), each a 0/1 value or null.
// fist_*: FISTP m64's nodes that hold what is converted, the result, the result or the kept integer, and what is stored.
struct FexcX87Extras { void *fault {}, *overflow {}, *invalid {}, *tiny {}, *fist_double {}, *fist_converted {}, *fist_either {}, *fist_stored {}; };
inline FexcMapT<uint64_t, FexcX87Extras> fexc_x87_extra;
// Filled when the checks are placed (I5c): guest RIP of each instruction given a SIMD exception check.
inline FexcSetT<uint64_t> fexc_simd_checked;
// AFP accurate plan, chunk 2 (B): the instructions (RIPs) whose software DE flag is set with DE masked (accurate mode, no AFP, MXCSR.DM set, no
// DAZ): PlaceFPChecks fills it, FexcDenormalStep (DPPS/DPPD's add levels, inside the JIT) reads it.
inline FexcSetT<uint64_t> fexc_simd_de_masked;

// ---------------------------------------------------------------------------------------------
// Stage 2 Variant C multiblock regions (--region): single-page reducible CFG with selective canonical stops.
// Guest offsets (GuestOpcode, CodeBlock::GuestEntryOffset, Site::guest_offset, RegionStop::guest_offset) are
// relative to PageBase (`Entry & ~0xfffULL`) in region mode so `H < A` never underflows u32; signed i64
// EntrypointOffset / InlineEntrypointOffset stay relative to `Entry` (`A`).
// ---------------------------------------------------------------------------------------------
inline bool fexc_region = false;
inline bool fexc_region_cut = false;
inline uint64_t FexcGuestBase(uint64_t Entry) { return fexc_region ? (Entry & ~0xfffULL) : Entry; }
struct FexcRegionEdge {
  uint64_t src_pc;
  uint64_t target_rip;
  uint8_t is_taken;
  bool operator<(const FexcRegionEdge& o) const {
    if (src_pc != o.src_pc) return src_pc < o.src_pc;
    if (target_rip != o.target_rip) return target_rip < o.target_rip;
    return is_taken < o.is_taken;
  }
};
inline FexcSetT<FexcRegionEdge> fexc_region_edges;
inline bool FexcRegionHasInternalEdge(uint64_t SrcPC, uint64_t TargetRIP, bool IsTaken) {
  return fexc_region_edges.count({SrcPC, TargetRIP, uint8_t(IsTaken ? 1 : 0)}) != 0;
}
inline FexcSetT<uint32_t> fexc_region_stop_guest_offs;
inline bool fexc_region_limit_links = false;
inline FexcSetT<uint64_t> fexc_region_link_targets;
inline FexcSetT<uint64_t> fexc_region_link_calls;
inline std::vector<uint8_t> fexc_region_stop_blocks;
inline bool FexcIsCanonicalStop(uint32_t BlockID) {
  return fexc_region && BlockID < fexc_region_stop_blocks.size() && fexc_region_stop_blocks[BlockID] != 0;
}
struct FexcRegionStop {
  uint32_t native_offset;
  uint32_t guest_offset;
};
inline std::vector<FexcRegionStop> fexc_region_stops;
