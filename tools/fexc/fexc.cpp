// fexc: compile x86 guest bytes with FEXCore (native macOS) and describe the
// resulting ARM64 block as one JSON document. Nothing is executed.
//
//   fexc (--hex HEX | --file PATH) --rip N [--bitness 32|64] [--max-insts N]
//        [--profile default|slice1] [--multiblock] [--sparse-pc] [--no-end-marker] [--feature NAME=0|1]... [--config NAME=VALUE]... [--out FILE] [--object FILE]
//
// General by construction: input bytes + RIP + mode + feature profile in, code +
// FEX metadata out. Nothing here is keyed by program name.
#include "FEXCore/Debug/InternalThreadState.h"
#include "Interface/Context/Context.h"
#include "Interface/Core/CPUBackend.h"
#include "Interface/Core/Frontend.h"
#include "Interface/Core/JIT/DebugData.h"
#include "Interface/Core/JIT/Relocations.h"
#include "Interface/Core/OpcodeDispatcher.h"
#include <FEXCore/Config/Config.h>
#include <FEXCore/Core/Context.h>
#include <FEXCore/Core/CoreState.h>
#include <FEXCore/Core/HostFeatures.h>
#include <FEXCore/Core/SignalDelegator.h>
#include <FEXCore/HLE/SyscallHandler.h>
#include <FEXCore/Utils/LogManager.h>
#include <FEXCore/fextl/memory.h>
#include <fexc_features.h>
#include <fexc_hook.h>

#include <os/os_sync_wait_on_address.h>
#include <mach/mach_time.h>
#include <poll.h>
#include <mach/mach.h>
#include <mach/task_policy.h>
#include <pthread.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <bit>
#include <climits>
#include <unordered_map>
#include <map>
#include <stdexcept>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <functional>
#include <iterator>
#include <mutex>
#include <string>
#include <type_traits>
#include <vector>

using namespace FEXCore;
#include <fexc_slice1.inc>

// ---------------------------------------------------------------- features
// The ONE place that defines the target CPU feature set handed to FEX. Today a
// fixed profile matching the old Linux producer (see README); later this table
// is to be filled from what the VM's vCPU exposes.
// Profile "old-producer-compat+m4": the bits the old Linux producer logged (SVE, LRCPC, LRCPC2, RPRES, WFXT off;
// LSE, preserve_all on) are pinned to the old values; every other bit is Apple M4's ID-register view.
struct FeatureDef {
  const char* name;
  void (*set)(HostFeatures&, bool);
  bool (*get)(const HostFeatures&);
  bool value; // profile default
};
#define FEAT(field, json, dflt) {json, [](HostFeatures& h, bool v) { h.field = v; }, [](const HostFeatures& h) { return bool(h.field); }, dflt}
// Built once (perf chunk 20: it was rebuilt for every request); a request's overrides go to a copy of the values (Configure).
static const std::vector<FeatureDef>& FeatureTable() {
  static const std::vector<FeatureDef> table = {
    // Needed to match the old producer exactly (rpres and wfxt off as well).
    FEAT(SupportsAtomics, "atomics_lse", true), FEAT(SupportsRCPC, "lrcpc", false), FEAT(SupportsTSOImm9, "lrcpc2", false),
    FEAT(SupportsSVE128, "sve128", false), FEAT(SupportsSVE256, "sve256", false), FEAT(SupportsPreserveAllABI, "preserve_all_abi", true),
    FEAT(SupportsRPRES, "rpres", false), FEAT(SupportsWFXT, "wfxt", false),
    // Everything below is the Apple M4 ID-register view (sysctl hw.optional.arm.*); the old Linux VM's view is unverified.
    FEAT(SupportsFlagM, "flagm", true), FEAT(SupportsFlagM2, "flagm2", true), FEAT(SupportsFCMA, "fcma", true),
    FEAT(SupportsCRC, "crc32", true), FEAT(SupportsAES, "aes", true), FEAT(SupportsSHA, "sha", true),
    FEAT(SupportsPMULL_128Bit, "pmull128", true), FEAT(SupportsRAND, "rng", false), FEAT(SupportsCSSC, "cssc", false),
    FEAT(SupportsAFP, "afp", true), FEAT(SupportsFRINTTS, "frintts", true),
    FEAT(SupportsMOPS, "mops", false), FEAT(SupportsI8MM, "i8mm", true), FEAT(SupportsDotProd, "dotprod", true),
    FEAT(SupportsECV, "ecv", true), FEAT(SupportsCLZERO, "clzero", false),
    FEAT(SupportsSVEBitPerm, "svebitperm", false), FEAT(SupportsFloatExceptions, "float_exceptions", false),
    FEAT(SupportsCacheMaintenanceOps, "cache_maintenance_ops", true), FEAT(PreferZVAForVZero, "prefer_zva_for_vzero", false),
    // What FEX itself force-enables for the guest-visible x86 feature set. `x86_avx` selects FEX's VEX decode table (BMI's
    // too): on whenever the catalogue advertises a VEX feature (AVX, BMI1, BMI2, FMA, F16C; fexc_features.h, generated from
    // cpu_profile.json). `x86_aes256`, `x86_3dnow` and `x86_sse4a` only feed FEX's CPUID.cpp, which natemu never calls: pinned.
    FEAT(SupportsAVX, "x86_avx", GF_AVX || GF_BMI1 || GF_BMI2 || GF_FMA || GF_F16C), FEAT(SupportsAES256, "x86_aes256", true),
    FEAT(Supports3DNow, "x86_3dnow", true), FEAT(SupportsSSE4a, "x86_sse4a", false),
  };
  return table;
}
// Profile "slice1" (slice-1 contract §2): 64-bit only, hardware TSO (FEX TSO emulation off), no end marker, dense PC table,
// multiblock off, FlagM required; block cutting at an allowlist (fexc_slice1.inc) and every exit through the resident
// dispatcher gate (no block linking, L1 lookup or call-return stack). "default" keeps FEX's own behaviour.
struct Settings {
  std::string profile = "default";
  bool tso = true;             // x86-TSO memory ordering (acquire/release loads and stores)
  bool multiblock = false;     // follow branches into further blocks inside the input window
  bool dense_pc = true;        // guest-PC table entry for every guest instruction (sites need it: see --sparse-pc)
  bool end_marker = true;      // FEX's InstCount marker (udf #0x420f) after the block body
  bool region = false;         // Stage 2 Variant C single-page multiblock region (--region)
  int64_t max_insts = 0;       // 0 = FEX default
  int ext_conds = 0;           // extended blocks, up to N conditional branches per unit (fexc_hook.h)
  uint32_t dcache_line_log2 = 4;
};

// ---------------------------------------------------------------- JSON
struct Json {
  std::string s;
  std::vector<bool> first {true};
  void sep() { if (!first.back()) s += ','; first.back() = false; }
  void open(char c) { s += c; first.push_back(true); }
  void close(char c) { s += c; first.pop_back(); }
  static std::string esc(const std::string& v) {
    std::string o;
    for (unsigned char c : v) {
      if (c == '"' || c == '\\') { o += '\\'; o += char(c); }
      else if (c < 0x20) { char b[8]; snprintf(b, sizeof b, "\\u%04x", c); o += b; }
      else o += char(c);
    }
    return o;
  }
  // key + value helpers; values never need separators of their own
  Json& kv(const char* k, const std::string& v) { sep(); s += '"'; s += k; s += "\":\""; s += esc(v); s += '"'; return *this; }
  Json& kv(const char* k, const char* v) { return kv(k, std::string(v)); }
  template<class T, std::enable_if_t<std::is_integral_v<T> && !std::is_same_v<T, bool>, int> = 0>
  Json& kv(const char* k, T v) {
    sep(); s += '"'; s += k; s += "\":";
    s += std::is_signed_v<T> ? std::to_string((long long)v) : std::to_string((unsigned long long)v);
    return *this;
  }
  Json& kv(const char* k, bool v) { sep(); s += '"'; s += k; s += "\":"; s += v ? "true" : "false"; return *this; }
  Json& null(const char* k) { sep(); s += '"'; s += k; s += "\":null"; return *this; }
  Json& obj(const char* k) { sep(); s += '"'; s += k; s += "\":{"; first.push_back(true); return *this; }
  Json& arr(const char* k) { sep(); s += '"'; s += k; s += "\":["; first.push_back(true); return *this; }
  Json& elem_obj() { sep(); s += '{'; first.push_back(true); return *this; }
  Json& end_obj() { s += '}'; first.pop_back(); return *this; }
  Json& end_arr() { s += ']'; first.pop_back(); return *this; }
};
static std::string Hex(const uint8_t* p, size_t n) {
  static const char* d = "0123456789abcdef";
  std::string o;
  for (size_t i = 0; i < n; ++i) { o += d[p[i] >> 4]; o += d[p[i] & 15]; }
  return o;
}
static std::string Hex64(uint64_t v) { char b[24]; snprintf(b, sizeof b, "0x%llx", (unsigned long long)v); return b; }

// ---------------------------------------------------------------- guest window
namespace {
struct Window { uint64_t base = 0, size = 0; const uint8_t* bytes = nullptr; } W;
// The end (offset from the window base) of every guest range the compile checked or read, saturating (an address below the
// base counts as the whole address space). Every look at the guest bytes or at the window's size goes through InWindow: FEX's
// decoder learns the size from QueryGuestExecutableRange but only checks a range with it before reading that range. So the
// compile depends on bytes[0, Extent) alone and, when Extent < size, not on the size: the host keys its cache on that prefix.
uint64_t Extent = 0;
bool InWindow(uint64_t a, uint64_t n) {
  const uint64_t off = a - W.base;
  Extent = std::max(Extent, a < W.base || off + n < off ? UINT64_MAX : off + n);
  return a >= W.base && off <= W.size && n <= W.size - off;
}

struct Handler final : HLE::SyscallHandler {
  void HandleSyscall(Core::CpuStateFrame*) override {}
  // Only the supplied bytes are executable code; anything else ends the block (NOEXEC).
  HLE::ExecutableRangeInfo QueryGuestExecutableRange(Core::InternalThreadState*, uint64_t a) override {
    if (!InWindow(a, 1)) return {a, 0, false};
    return {W.base, W.size, false};
  }
  std::optional<ExecutableFileSectionInfo> LookupExecutableFileSection(Core::InternalThreadState*, uint64_t) override { return std::nullopt; }
  const uint8_t* ResolveGuestCodePointer(uint64_t a, uint64_t n, const uint8_t*) override {
    return InWindow(a, n) ? W.bytes + (a - W.base) : nullptr;
  }
};
struct Signals final : SignalDelegator {};

std::vector<std::string> Diagnostics;
void MsgHandler(LogMan::DebugLevels level, const char* msg) { Diagnostics.push_back(std::string(LogMan::DebugLevelStr(level)) + ": " + msg); }
void AssertHandler(const char* msg) { Diagnostics.push_back(std::string("ASSERT: ") + msg); }

// ---------------------------------------------------------------- hook capture
struct Capture {
  bool fired = false;
  FexcCompileInfo info {};
  std::vector<uint8_t> code;
  std::vector<std::pair<uint64_t, uint64_t>> pcs, subblocks, prologues;
  std::vector<CPU::Relocation> relocs;
  std::vector<uint32_t> dispatch_exits;   // slice1: computed exits' `b` to the resident dispatcher (relocated at placement)
  std::vector<std::pair<uint32_t, uint32_t>> probe_branches;   // slice1: probing split stubs' `b` to a shared probe (offset, index)
  std::vector<uint8_t> sra_gpr, sra_fpr;
  // The explicit x86 memory operand FEX decoded (base/index are x86 register numbers, -1 = none).
  struct X86Mem { bool present = false, rip_relative = false; int base = -1, index = -1; unsigned scale = 1; int64_t disp = 0; };
  // seg: the FS/GS override FEX applies (4 fs, 5 gs, 0 none: the last FS/GS prefix; CS/DS/ES/SS are ignored in 64-bit mode).
  struct Inst { uint64_t pc; unsigned size; std::string name; bool block_end; bool sets_rip; X86Mem mem; int seg; int primary_op; uint8_t modrm_reg; };
  struct Block { uint64_t entry, size, count; int status; bool entry_point; };
  std::vector<Inst> insts;
  std::vector<Block> blocks;
  std::vector<FexcSiteInfo> sites;
  std::vector<FexcX87MapInfo> x87_maps;
  std::vector<FexcAvxHighMapInfo> avx_high_maps;
  std::vector<FexcInsnInfo> insn_info;
  std::vector<FexcRegionStop> region_stops;
  uint32_t spill_bytes = 0;
  // Emptied for the next request with every vector's storage kept (a fresh Capture freed and regrew them all each time).
  void Clear() {
    fired = false; info = {}; spill_bytes = 0;
    code.clear(); pcs.clear(); subblocks.clear(); prologues.clear(); relocs.clear(); dispatch_exits.clear(); probe_branches.clear(); sra_gpr.clear(); sra_fpr.clear();
    insts.clear(); blocks.clear(); sites.clear(); x87_maps.clear(); avx_high_maps.clear(); insn_info.clear(); region_stops.clear();
  }
} Cap;

Capture::X86Mem MemOperand(const X86Tables::DecodedInst& d) {
  Capture::X86Mem m;
  for (const auto* o : {&d.Dest, &d.Src[0], &d.Src[1], &d.Src[2]}) {
    if (o->IsGPRDirect()) { m = {true, false, o->Data.GPR.GPR, -1, 1, 0}; }
    else if (o->IsGPRIndirect()) { m = {true, false, o->Data.GPRIndirect.GPR, -1, 1, o->Data.GPRIndirect.Displacement}; }
    else if (o->IsRIPRelative()) { m = {true, true, -1, -1, 1, o->Data.RIPLiteral.Value}; }
    else if (o->IsSIB()) {
      const auto& s = o->Data.SIB;
      m = {true, false, s.Base == 0xff ? -1 : s.Base, s.Index == 0xff ? -1 : s.Index, s.Scale, s.Offset};
    } else continue;
    break; // the admitted instructions have at most one explicit memory operand
  }
  return m;
}

// The guest offsets of the access sites (JoinSites fills it, MmioRecord counts in it).
static std::vector<uint32_t> MmioAccesses;

// CF inversion at the start of the guest instruction whose PC entry is (guest, native), for the report's pc_table: 1/0, or -1 if the entry
// is not an instruction start. The block entry (prologue) is in the ABI state, inverted.
int CfInverted(uint64_t guest, uint64_t native) {
  for (auto& i : Cap.insn_info) if (i.guest_offset == guest && i.native_offset == native) return i.cf_inverted;
  for (auto& p : Cap.prologues) if (p.first == guest) {
    for (auto& g : Cap.pcs) if (g.first == guest && g.second == native) return 1;
  }
  return -1;
}

int SegmentOverride(uint32_t flags) {
  const uint32_t s = flags & X86Tables::DecodeFlags::FLAG_SEGMENTS;
  // (FEX's decoder records ES/CS/SS/DS prefixes only in 32-bit code, where they apply: x86's segment register numbers.)
  using namespace X86Tables::DecodeFlags;
  return s == FLAG_FS_PREFIX ? 4 : s == FLAG_GS_PREFIX ? 5 : s == FLAG_ES_PREFIX ? 6 : s == FLAG_CS_PREFIX ? 1 : s == FLAG_SS_PREFIX ? 2 : s == FLAG_DS_PREFIX ? 3 : 0;
}
// Join each site with FEX's own decode of its guest instruction: segment (stack ops use SS, which decides #SS(0) vs #GP(0)
// for a non-canonical address; an explicit operand uses SS with an RSP/RBP base, else DS: CS/DS/ES/SS prefixes are ignored,
// owner decision of November 3, as on the reference AMD machine; an FS/GS-overridden operand is FS/GS, #GP(0), whatever its
// base) and the x86 addressing form.
// A load of a RIP-setting instruction without an explicit memory operand is the implicit stack access of slice1's ret;
// leave's load of [RBP] (slice1: a plain load, then RSP and RBP) is a stack access too.
// Guard/split/alignment stubs (slice1) take the width, intent, segment and data registers of the access they cover (their own
// base_reg + imm is the address as it is at the stub); a branch-target guard (no access) has its target register in
// base_reg and is DS (#GP(0)).
// (A0: each join below finds its partner through an index sorted by the key it searched for, the first match in the old
// scan's order kept by a stable sort, where it scanned every instruction or site per site.)
template <class Key> void SortedIndex(std::vector<std::pair<Key, uint32_t>>& v) {
  if (!std::is_sorted(v.begin(), v.end(), [](const auto& a, const auto& b) { return a.first < b.first; }))
    std::stable_sort(v.begin(), v.end(), [](const auto& a, const auto& b) { return a.first < b.first; });
}
// The first entry of `v` (SortedIndex'd) with key `k`, or nullptr.
template <class Key> const std::pair<Key, uint32_t>* FirstOf(const std::vector<std::pair<Key, uint32_t>>& v, Key k) {
  auto it = std::lower_bound(v.begin(), v.end(), k, [](const auto& a, Key b) { return a.first < b; });
  return it != v.end() && it->first == k ? &*it : nullptr;
}
void JoinSites(uint64_t rip) {
  uint32_t last_load_instruction = FEXC_NONE32;
  static std::vector<std::pair<uint64_t, uint32_t>> insn_at;   // (guest offset, index in Cap.insts); kept, as `code`
  insn_at.clear();
  for (uint32_t k = 0; k < Cap.insts.size(); ++k) insn_at.push_back({Cap.insts[k].pc - rip, k});
  SortedIndex(insn_at);
  for (auto& s : Cap.sites) {
    if (s.kind == FEXC_SITE_SEGMENT) continue;   // below, once its instruction's access sites are joined
    s.segment = (s.kind == FEXC_SITE_PUSH || s.kind == FEXC_SITE_POP || s.kind == FEXC_SITE_PUSH_PAIR || s.kind == FEXC_SITE_POP_PAIR) ? 1 : 0;
    if (s.kind == FEXC_SITE_LOAD || s.kind == FEXC_SITE_STORE || s.kind == FEXC_SITE_SWAP || s.kind == FEXC_SITE_ATOMIC ||
        s.kind == FEXC_SITE_LOAD_PAIR || s.kind == FEXC_SITE_STORE_PAIR)   // (I5a: MOVAPS m128's X pair: its operand's segment)
      if (const auto* f = FirstOf<uint64_t>(insn_at, s.guest_offset)) {
        const auto& i = Cap.insts[f->second];
        if (i.mem.present) {
          // M2 checkpoint C: in 32-bit code an FS or GS operand's sites say so (4, 5): an access of theirs that runs across
          // 4 GiB is the segment's to judge, not a flat segment's limit fault.
          s.segment = fexc_bits32 && (i.seg == 4 || i.seg == 5) ? i.seg : i.seg ? i.seg == 2 : i.mem.base == 4 || i.mem.base == 5;
        } else if (i.sets_rip || i.name == "LEAVE") {
          s.segment = 1;
        } else if (fexc_bits32 && (i.seg == 4 || i.seg == 5) && ((i.primary_op >= 0xa0 && i.primary_op <= 0xa3) || i.primary_op == 0xd7)) {
          s.segment = i.seg;   // moffs, XLAT (an FS or GS string source is the resident's)
        } else if (i.seg == 2) {
          // In compatibility code SS can override a moffs, XLAT or string source. String destinations
          // always use ES. FexcStringOp emits CMPS's destination load first, then its source load.
          switch (i.primary_op) {
          case 0xa0: case 0xa1: case 0xa2: case 0xa3: // moffs
          case 0xac: case 0xad: case 0xd7: s.segment = 1; break; // LODS, XLAT
          case 0xa4: case 0xa5: s.segment = s.kind == FEXC_SITE_LOAD; break; // MOVS
          case 0xa6: case 0xa7: s.segment = last_load_instruction == s.insn_native_offset; break; // CMPS
          }
        }
        if (s.kind == FEXC_SITE_LOAD) last_load_instruction = s.insn_native_offset;
      }
  }
  // M2 checkpoint C: the operand check of an instruction (FexcSegmentBase) takes its width and intent from the instruction's
  // own accesses through that segment: the widest, and a write if any writes (a read-modify-write's and a LOCK form's whole
  // operand is checked for writing before its read). The width goes into the check's `sub x2, x2, #W`. The host does not
  // trust it: admission compares both with its own decode of the instruction.
  for (auto& s : Cap.sites) {
    if (s.kind != FEXC_SITE_SEGMENT) continue;
    for (auto& a : Cap.sites) {
      if (a.guest_offset != s.guest_offset || a.segment != s.segment) continue;
      const bool store = a.kind == FEXC_SITE_STORE || a.kind == FEXC_SITE_STORE_PAIR || a.kind == FEXC_SITE_SWAP || a.kind == FEXC_SITE_ATOMIC;
      if (!store && a.kind != FEXC_SITE_LOAD && a.kind != FEXC_SITE_LOAD_PAIR) continue;
      s.width = std::max(s.width, a.width);
      s.intent |= uint8_t(store);
    }
    uint32_t w;
    if (s.access_native_offset + 4 > Cap.code.size()) std::abort();
    std::memcpy(&w, Cap.code.data() + s.access_native_offset, 4);
    if (w != 0xd1000042 || s.width > 64) std::abort();   // a hard check: sub x2, x2, #0
    w |= uint32_t(s.width) << 10;
    std::memcpy(Cap.code.data() + s.access_native_offset, &w, 4);
  }
  const auto stub = [](uint8_t k) { return k == FEXC_SITE_GUARD || k == FEXC_SITE_SPLIT || k == FEXC_SITE_ALIGN || k == FEXC_SITE_STACK; };
  static std::vector<std::pair<uint32_t, uint32_t>> access_at;   // (native offset, index in Cap.sites) of the sites no stub
  access_at.clear();
  bool stubs = false;
  for (uint32_t k = 0; k < Cap.sites.size(); ++k) {
    if (!stub(Cap.sites[k].kind)) access_at.push_back({Cap.sites[k].native_offset, k});
    else stubs |= Cap.sites[k].access_native_offset != FEXC_NONE32;
  }
  if (stubs) {
    SortedIndex(access_at);
    for (auto& s : Cap.sites) {
      if (!stub(s.kind) || s.access_native_offset == FEXC_NONE32) continue;
      if (const auto* f = FirstOf<uint32_t>(access_at, s.access_native_offset)) {
        const auto& a = Cap.sites[f->second];
        s.width = a.width; s.intent = a.intent; s.rmw = a.rmw; s.segment = a.segment; s.data_reg[0] = a.data_reg[0];
        s.data_reg[1] = a.data_reg[1]; s.data_class = a.data_class; s.ordering = a.ordering;
      }
    }
  }
  // MmioRecord's count: the guest offsets of the sites that are accesses (no stub, no check), sorted. (Kind and guest offset
  // no longer change after the joins above.)
  MmioAccesses.clear();
  for (auto& a : Cap.sites)
    if (a.kind != FEXC_SITE_SEGMENT && a.kind != FEXC_SITE_GUARD && a.kind != FEXC_SITE_SPLIT && a.kind != FEXC_SITE_ALIGN && a.kind != FEXC_SITE_STACK &&
        a.kind != FEXC_SITE_DIVIDE && a.kind < FEXC_SITE_SIMD)
      MmioAccesses.push_back(a.guest_offset);
  if (!std::is_sorted(MmioAccesses.begin(), MmioAccesses.end())) std::sort(MmioAccesses.begin(), MmioAccesses.end());
}
// M3: the completion record of a site (shim/fexc_mmio.inc), or 0:
// - scalar MOV (r >> 30 == 2): the instruction's only access, a plain load/store of a general register matching width and direction.
// - string op (r >> 30 == 1): any non-RMW access site of MOVS/STOS/LODS/CMPS/SCAS matching its element or bulk pair shape.
// The binary object carries it in the site's guest_offset2 slot, the JSON as "mmio".
uint32_t MmioRecord(const FexcSiteInfo& s, uint64_t rip) {
  if (s.rmw != 0) return 0;
  const auto it = fexc_mmio.find(rip + s.guest_offset);
  if (it == fexc_mmio.end()) return 0;
  const uint32_t r = it->second;
  if ((r >> 30) == 2) {
    if ((s.kind != FEXC_SITE_LOAD && s.kind != FEXC_SITE_STORE) || s.data_class != 0) return 0;
    const auto [lo, hi] = std::equal_range(MmioAccesses.begin(), MmioAccesses.end(), s.guest_offset);
    const auto accesses = hi - lo;
    return accesses == 1 && (1u << ((r >> 12) & 3)) == s.width && ((r >> 4) & 1) == uint32_t(s.kind == FEXC_SITE_STORE) ? r : 0;
  }
  if ((r >> 30) == 1) {
    const uint32_t str_op = (r >> 4) & 7;
    const uint32_t w = 1u << ((r >> 7) & 3);
    const uint32_t rep = (r >> 9) & 3;
    const bool scalar = s.data_class == 0 && s.width == w;
    switch (str_op) {
    case 0: // MOVS
      return (scalar && (s.kind == FEXC_SITE_LOAD || s.kind == FEXC_SITE_STORE)) ||
                     (rep == 1 && (w == 1 || w == 8) && (s.kind == FEXC_SITE_LOAD_PAIR || s.kind == FEXC_SITE_STORE_PAIR) &&
                      s.data_class == 0 && s.width == 16)
                 ? r
                 : 0;
    case 1: // STOS
      return (scalar && s.kind == FEXC_SITE_STORE) ||
                     (rep == 1 && s.kind == FEXC_SITE_STORE_PAIR &&
                      ((s.data_class == 0 && s.width == 16) || (s.data_class == 1 && s.width == 32)))
                 ? r
                 : 0;
    case 2: // LODS
    case 3: // CMPS
    case 4: // SCAS
      return scalar && s.kind == FEXC_SITE_LOAD ? r : 0;
    default: return 0;
    }
  }
  return 0;
}
const char* const KindName[] = {"load", "store", "load_pair", "store_pair", "push", "pop", "guard", "split", "push_pair", "pop_pair", "other", "divide", "swap", "atomic", "align",
                                "simd", "x87", "pending", "fma", "denorm", "stack", "fldcw", "x87tag", "x87guess", "x87map", "segment", "ldmxcsr", "cr8", "maskmov", "avxhighmap"};
const char* const ExtendName[] = {"none", "uxtw", "sxtw", "sxtx"};
const char* const RmwName[] = {"none", "load", "store"};
const char* const OrderingName[] = {"plain", "acquire", "release"};
const char* const WritebackName[] = {"none", "pre", "post"};

void Hook(Core::InternalThreadState* t, const FexcCompileInfo& info, const uint8_t* code, size_t size, const Core::DebugData& dd) {
  Cap.fired = true;
  Cap.info = info;
  Cap.code.assign(code, code + size);
  for (auto& g : dd.GuestOpcodes) Cap.pcs.push_back({g.GuestEntryOffset, uint64_t(g.HostEntryOffset)});
  for (auto& s : dd.Subblocks) Cap.subblocks.push_back({s.HostCodeOffset, s.HostCodeSize});
  Cap.prologues = {dd.FexcEntryPrologues.begin(), dd.FexcEntryPrologues.end()};
  if (dd.Relocations) Cap.relocs.assign(dd.Relocations->begin(), dd.Relocations->end());
  Cap.dispatch_exits = fexc_dispatch_exits;
  Cap.probe_branches = fexc_probe_branches;
  Cap.sra_gpr.assign(dd.FexcSRAGPR, dd.FexcSRAGPR + dd.FexcSRAGPRCount);
  Cap.sra_fpr.assign(dd.FexcSRAFPR, dd.FexcSRAFPR + dd.FexcSRAFPRCount);
  Cap.sites = fexc_sites;
  Cap.x87_maps = fexc_x87_maps;
  Cap.avx_high_maps = fexc_avx_high_maps;
  Cap.insn_info = fexc_insns;
  Cap.region_stops = fexc_region_stops;
  Cap.spill_bytes = fexc_spill_bytes;
  const auto* bi = t->FrontendDecoder->GetDecodedBlockInfo();
  for (auto& b : bi->Blocks) {
    Cap.blocks.push_back({b.Entry, b.Size, b.NumInstructions, int(b.BlockStatus), b.IsEntryPoint});
    for (uint64_t i = 0; i < b.NumInstructions; ++i) {
      auto& d = b.DecodedInstructions[i];
      Cap.insts.push_back({d.PC, d.InstSize, d.TableInfo && d.TableInfo->Name ? d.TableInfo->Name : "?",
                           d.TableInfo && (d.TableInfo->Flags & X86Tables::InstFlags::FLAGS_BLOCK_END),
                           d.TableInfo && (d.TableInfo->Flags & X86Tables::InstFlags::FLAGS_SETS_RIP), MemOperand(d),
                           SegmentOverride(d.Flags), d.FexcMap == FEXC_MAP_PRIMARY ? d.OPRaw : -1,
                           uint8_t(d.FexcMap == FEXC_MAP_TWO && (d.OPRaw & 0xf0) == 0x90 ? d.OPRaw & 15 :  // SETcc ignores ModRM.reg.
                                   d.Flags & X86Tables::DecodeFlags::FLAG_DECODED_MODRM ? (d.ModRM >> 3) & 7 : 0)});
    }
  }
}
} // namespace

static const char* StatusName(int s) {
  using S = Frontend::Decoder::DecodedBlockStatus;
  switch (S(s)) {
  case S::SUCCESS: return "success";
  case S::INVALID_INST: return "invalid_instruction";
  case S::NOEXEC_INST: return "not_executable";
  case S::PARTIAL_DECODE_INST: return "partial_decode";
  case S::BAD_RELOCATION: return "bad_relocation";
  case S::UNIMPLEMENTED_INST: return "unimplemented_instruction";
  case S::TOO_LONG_INST: return "instruction_too_long";
  }
  return "unknown";
}

// A served request's result (--serve): exit code as the CLI would return it, the JSON report and the binary object.
struct Reply { int code = 0; std::string json; std::vector<uint8_t> object; uint32_t extent = 0, args_read = 0; };
static Reply* Served = nullptr;   // set while a --serve request is compiled
static bool ServeReport = false;  // --serve --report: each reply carries the full JSON report (test_serve.py)

static int Fail(const std::string& msg, int code = 2) {
  if (Served) Served->json = msg; else fprintf(stderr, "fexc: %s\n", msg.c_str());
  return code;
}

// Codes shared with crates/abi/src/code_object.rs (end_reason).
static uint8_t EndReasonCode(const std::string& r) {
  static const char* const names[] = {"", "end_of_input", "block_ending_instruction", "max_instructions", "fex_instruction_limit", "system_instruction",
    "unsupported_form", "dispatch_failure", "invalid_instruction", "partial_decode", "not_executable", "bad_relocation", "unimplemented_instruction", "instruction_too_long"};
  for (size_t i = 1; i < sizeof names / sizeof *names; ++i) if (r == names[i]) return uint8_t(i);
  return 255;
}
static const char* CutReasonName() {
  if (fexc_cut.reason == FEXC_CUT_STRING) return "block_ending_instruction";
  return fexc_cut.reason == FEXC_CUT_SYSTEM ? "system_instruction" : fexc_cut.reason == FEXC_CUT_DECODER ? StatusName(fexc_cut.status) : "unsupported_form";
}
static std::string CutDetail() {
  if (fexc_cut.reason == FEXC_CUT_DECODER) return "at " + Hex64(fexc_cut.rip) + " (decoder status on the first instruction; no code, no NoExec block)";
  if (fexc_cut.reason == FEXC_CUT_STRING) return "an instruction that exits to its own RIP (a REP string instruction until it is done, a LOCK NEG until its compare-and-swap succeeds)";
  char b[64]; snprintf(b, sizeof b, "opcode map %d opcode 0x%02x", int(fexc_cut.map), fexc_cut.opcode);
  return std::string(fexc_cut.why) + " (" + b + (fexc_cut.has_modrm ? (std::string(" /") + std::to_string((fexc_cut.modrm >> 3) & 7)) : "") +
         ", FEX decoded it as '" + fexc_cut.name + "')";
}
static void CutJson(Json& j) {
  j.obj("end").kv("rip", Hex64(fexc_cut.rip)).kv("reason", CutReasonName()).kv("detail", CutDetail());
  if (fexc_cut.reason != FEXC_CUT_DECODER && fexc_cut.reason != FEXC_CUT_STRING) j.kv("cut_opcode_map", int(fexc_cut.map)).kv("cut_opcode", int(fexc_cut.opcode)).kv("cut_fex_name", fexc_cut.name);
  if (fexc_cut.gated_null) j.kv("cut_gated", "null_segment");
  else if (fexc_cut.gated_mmx) j.kv("cut_gated", "mmx");
  else if (fexc_cut.gated) j.kv("cut_gated", true);
  if (fexc_cut.ud) j.kv("cut_ud", true);
  j.end_obj();
}

// FEX config option by name (the enum name without CONFIG_, e.g. X87REDUCEDPRECISION; a leading FEX_ is accepted, case ignored).
static bool ConfigOptionByName(std::string n, Config::ConfigOption& out) {
  static const std::pair<const char*, Config::ConfigOption> opts[] = {
#define OPT_BASE(type, group, enum, json, default) {#enum, Config::CONFIG_##enum},
#include <FEXCore/Config/ConfigValues.inl>
  };
  for (auto& c : n) c = char(toupper(c));
  if (n.rfind("FEX_", 0) == 0) n = n.substr(4);
  for (auto& o : opts) if (n == o.first) { out = o.second; return true; }
  return false;
}

// Everything the compile reads from process-wide state is reset here, so a request never sees an earlier one's.
static void ResetGlobals() {
  Cap.Clear();
  Diagnostics.clear();
  W = {};
  fexc_sites.clear(); fexc_x87_maps.clear(); memset(fexc_x87_slots, 0xff, 8); fexc_x87_slots_guest = ~0u; fexc_avx_high_maps.clear(); memset(fexc_avx_high_slots, 0xff, 16); fexc_avx_high_slots_guest = ~0u; fexc_insns.clear(); fexc_cf_inverted.clear(); fexc_spill_bytes = 0; fexc_cut = {}; fexc_after_rep = 0; fexc_self_exits = 0;
  fexc_rip_relative.clear(); fexc_target_check.clear(); fexc_div_width.clear(); fexc_movs.clear(); fexc_lock_cas.clear();
  fexc_align16.clear(); fexc_align32.clear(); fexc_avx_gated = false; fexc_sse_gated = false; fexc_alignment_gated = false; fexc_fp_signal.clear(); fexc_fp_quiet.clear(); fexc_round_inexact.clear(); fexc_mmio.clear();
  fexc_x87_gated = false; fexc_wait_gated = false; fexc_cpl0 = false; fexc_tsc = false; fexc_bulk = false; fexc_no_bulk_movs = false; fexc_no_inline_gather = false; fexc_no_inline_maskmov = false; fexc_fp_trap_flags = false; fexc_string_svc = false; fexc_x87_fpcr = 0; fexc_x87.clear();
  fexc_simd_unmasked = 0; fexc_x87_unmasked = 0; fexc_x87_guess = 0; fexc_daz = false; fexc_ftz = false; fexc_no_afp = false; fexc_accurate = false; fexc_sse_pe_set = false; fexc_x87_waiting.clear(); fexc_x87_store.clear(); fexc_x87_m32.clear(); fexc_x87_length.clear(); fexc_ldmxcsr_length.clear(); fexc_x87_quiet.clear(); fexc_x87_int_pair.clear(); fexc_x87_fp.clear(); fexc_x87_hold.clear(); fexc_x87_hold_wanted = fexc_x87_held = fexc_x87_fp_seen = fexc_x87_hold_missing = fexc_x87_hold_all = false; fexc_simd_checked.clear(); fexc_simd_de_masked.clear(); fexc_x87_extra.clear(); FexcKeepList.clear();
  fexc_args_read = 0; Extent = 0; fexc_null_segments = 0; fexc_limited_segments = 0; fexc_x87_run = FEXC_RUN_CLOSED; fexc_probe_branches.clear();
  fexc_region = false; fexc_region_cut = false; fexc_region_edges.clear(); fexc_region_stop_guest_offs.clear(); fexc_region_limit_links = false; fexc_region_link_targets.clear(); fexc_region_link_calls.clear(); fexc_region_stop_blocks.clear(); fexc_region_stops.clear();
  fexc_region_pin_count = 0; std::memset(fexc_region_xmm_to_pin, -1, sizeof(fexc_region_xmm_to_pin));
  fexc_exit_flags_live = nullptr;
  fexc_request_arena.release();   // (after the clears above: every table on the arena is empty now)
}

// One FEX context per configuration (everything fixed at its creation: the Config values set below, the host features, the
// profile), created at its first request and kept: a context is never torn down (FEX's destructors assume a running emulator
// thread). A request leaves nothing behind in it (see the compile below), so a kept context compiles exactly as a new one.
struct Ctx { fextl::unique_ptr<Context::Context> ctx; Core::InternalThreadState* thread = nullptr; fextl::unique_ptr<Frontend::Decoder> lookahead_decoder; Handler handler; Signals signals; Core::CPUState::gdt_segment gdt[32] {}; };

// Everything a request's arguments decide (ParseArgs, with the Config values), and what follows from them alone (Configure: the
// host features, the kept context). --serve keeps one per distinct argument list less the --rip value (Serve, perf chunk 20).
struct Setup {
  std::string hex, file, out, object;
  bool have_rip = false;
  uint64_t rip = 0, bitness = 64;
  int rip_arg = 0;   // index in args of the --rip value used (the last --rip's)
  Settings st;
  bool sparse_flag = false, slice1 = false;
  std::vector<std::pair<std::string, bool>> overrides;
  std::vector<std::pair<std::string, std::string>> configs;   // --config NAME=VALUE, applied after fexc's own Config::Set calls
  // The gating arguments (shim FexcArg values; Arm sets them for each request).
  bool sse_gated = false, avx_gated = false, alignment_gated = false, x87_gated = false, wait_gated = false, cpl0 = false, tsc = false, bulk = false, no_bulk_movs = false, no_inline_gather = false, no_inline_maskmov = false, fp_trap_flags = false, string_svc = false, no_flag_lookahead = false, daz = false, ftz = false, accurate = false, push_run = false, sse_pe_set = false, narrow_cmp = false;
  uint64_t x87_fpcr = 0, simd_unmasked = 0, x87_unmasked = 0, x87_guess = 0;
  uint8_t limited_segments = 0;   // M2 checkpoint C (--fs-limited 1, --gs-limited 2): 32-bit code only
  uint8_t null_segments = 0;   // M2 task 3a (--fs-null 1, --gs-null 2, --ds-null 4, --es-null 8): 32-bit code only
  std::vector<uint32_t> region_cuts;   // --region-cuts: caller-supplied page offsets in [0, 4096) to cut at
  std::vector<std::pair<Config::ConfigOption, std::string>> sets;   // the Config values (ParseArgs)
  // Configure:
  HostFeatures hf {};
  Ctx* kc = nullptr;
};

// The CLI's arguments (args[0] is the program name) into `s`: 0, or Fail's code. `serve`: from --serve (no --hex/--file).
static int ParseArgs(const std::vector<std::string>& args, Setup& s, bool serve) {
  const int argc = int(args.size());
  Settings& st = s.st;
  std::string missing;
  for (int i = 1; i < argc && missing.empty(); ++i) {
    const std::string& a = args[i];
    auto next = [&]() -> const char* { if (i + 1 >= argc) { missing = a; return ""; } return args[++i].c_str(); };
    if (a == "--hex") s.hex = next();
    else if (a == "--file") s.file = next();
    else if (a == "--rip") { s.rip = strtoull(next(), nullptr, 0); s.have_rip = true; s.rip_arg = i; }
    else if (a == "--bitness") s.bitness = strtoull(next(), nullptr, 0);
    else if (a == "--max-insts") st.max_insts = strtoll(next(), nullptr, 0);
    else if (a == "--profile") {
      st.profile = next();
      if (st.profile == "slice1") { st.tso = false; st.end_marker = false; st.dense_pc = true; st.multiblock = false; }
      else if (st.profile != "default") return Fail("--profile must be default or slice1");
    }
    else if (a == "--multiblock") st.multiblock = true;
    else if (a == "--region") st.region = true;
    else if (a == "--region-cuts") {
      std::string list = next();
      size_t pos = 0;
      while (pos < list.size()) {
        size_t comma = list.find(',', pos);
        std::string tok = list.substr(pos, comma == std::string::npos ? std::string::npos : comma - pos);
        if (!tok.empty()) {
          char* endp = nullptr;
          unsigned long v = strtoul(tok.c_str(), &endp, 0);
          if (!endp || *endp != '\0' || v >= 4096) return Fail("--region-cuts values must be offsets in 0..4095");
          s.region_cuts.push_back(uint32_t(v));
        }
        if (comma == std::string::npos) break;
        pos = comma + 1;
      }
    }
    else if (a == "--ext-conds") st.ext_conds = int(strtol(next(), nullptr, 0));   // extended blocks (slice1 only; the host always asks for 4)
    else if (a == "--dense-pc") st.dense_pc = true; // default since v2
    else if (a == "--sparse-pc") { st.dense_pc = false; s.sparse_flag = true; } // diagnostic only: an instruction without a GuestOpcode (e.g. moffs movabs) is then attributed to the previous one
    else if (a == "--no-end-marker") st.end_marker = false;
    else if (a == "--no-tso") st.tso = false;
    else if (a == "--sse-gated") s.sse_gated = true;   // slice1 (I5a): CR0.EM/TS or no CR4.OSFXSR: SSE forms are system cuts
    else if (a == "--avx-gated") s.avx_gated = true;   // slice1 (I8): no OSXSAVE, XCR0[2:1] != 11b or CR0.TS: VEX AVX forms are system cuts
    else if (a == "--alignment-gated") s.alignment_gated = true;   // slice1 (X2): alignment checking on: BT* memory forms are system cuts
    else if (a == "--x87-gated") s.x87_gated = true;   // slice1 (I6): CR0.EM or CR0.TS: x87 forms are system cuts (#NM)
    else if (a == "--cpl0") s.cpl0 = true;             // slice1 (perf chunk 15): a CPL-0 request: CLI/STI inline (Cut)
    else if (a == "--no-bulk-movs") s.no_bulk_movs = true;   // replay.py only: --bulk without FexcRepMovs
    else if (a == "--no-inline-gather") s.no_inline_gather = true;   // slice1 (gather plan): every AVX2 gather a system cut, as without --bulk
    else if (a == "--no-inline-maskmov") s.no_inline_maskmov = true; // slice1: every VMASKMOV/VPMASKMOV a system cut, as without --bulk
    else if (a == "--fp-trap-flags") s.fp_trap_flags = true;   // slice1 (Fix 2): trap-once sticky FP flag tracking in 32-bit masked fast mode without AFP
    else if (a == "--string-svc") s.string_svc = true; // slice1, tests only: PCMPxSTRx through the resident's `svc #STRING`, not inline
    else if (a == "--no-flag-lookahead") s.no_flag_lookahead = true; // slice1: disable same-page cross-block flag liveness lookahead
    else if (a == "--bulk") s.bulk = true;             // slice1 (perf chunk 26): not a step, no alignment gating: bulk REP STOS
    else if (a == "--push-run") s.push_run = true;     // (slice1; the host always asks) one RSP alignment check covers aligned stack stores (fexc_hook.h)
    else if (a == "--pe-set") s.sse_pe_set = true;     // slice1: MXCSR.PM == 1 && MXCSR.PE == 1 && !trap_flags_mode
    else if (a == "--narrow-cmp") s.narrow_cmp = true; // (slice1; the host always asks) 8/16-bit compares with an inline constant (fexc_hook.h)
    else if (a == "--tsc") s.tsc = true;               // slice1 (perf chunk 15): CPL 0, a 24 MHz counter: RDTSC inline
    else if (a == "--fs-null") s.null_segments |= 1;   // slice1 (M2 task 3a), 32-bit code: FS is null: an access through it is a system cut (#GP)
    else if (a == "--gs-null") s.null_segments |= 2;   // the same for GS,
    else if (a == "--ds-null") s.null_segments |= 4;   // DS (the default segment of most accesses)
    else if (a == "--es-null") s.null_segments |= 8;   // and ES (string destinations)
    else if (a == "--fs-limited") s.limited_segments |= 1;   // slice1 (M2 checkpoint C), 32-bit user code: FS is not a flat-limit segment: operands through it are checked
    else if (a == "--gs-limited") s.limited_segments |= 2;   // the same for GS
    else if (a == "--wait-gated") s.wait_gated = true; // slice1 (I6): CR0.TS and CR0.MP: WAIT/FWAIT is a system cut (#NM)
    else if (a == "--x87-fpcr") s.x87_fpcr = strtoull(next(), nullptr, 0);   // slice1 (I6): FPCR of x87 arithmetic when MXCSR's differs
    else if (a == "--simd-unmasked") s.simd_unmasked = strtoull(next(), nullptr, 0) & 0x3f;   // slice1 (I5c): MXCSR's unmasked exceptions
    else if (a == "--x87-guess") s.x87_guess = strtoull(next(), nullptr, 0) & 0x17ff;       // slice1 (M2 task 4): 0x1000 | TOP << 8 | tags
    else if (a == "--x87-unmasked") s.x87_unmasked = strtoull(next(), nullptr, 0) & 0x3f;     // slice1 (I5c): FCW's unmasked exceptions
    else if (a == "--daz") s.daz = true;               // slice1 (AFP fallback 3a): MXCSR.DAZ, without AFP only
    else if (a == "--ftz") s.ftz = true;               // slice1 (AFP fallback 3a): FTZ with UM masked, without AFP only
    else if (a == "--accurate") s.accurate = true;     // slice1 (AFP accurate plan 1): accurate FP mode, without AFP only
    else if (a == "--feature") { std::string v = next(); auto eq = v.find('='); if (eq == std::string::npos) return Fail("--feature NAME=0|1"); s.overrides.push_back({v.substr(0, eq), v.substr(eq + 1) != "0"}); }
    else if (a == "--config") { std::string v = next(); auto eq = v.find('='); Config::ConfigOption o; if (eq == std::string::npos || !ConfigOptionByName(v.substr(0, eq), o)) return Fail("--config NAME=VALUE (NAME: a FEX config option, e.g. X87REDUCEDPRECISION)"); s.configs.push_back({v.substr(0, eq), v.substr(eq + 1)}); }
    else if (a == "--out") s.out = next();
    else if (a == "--object") s.object = next();
    else return Fail("unknown argument " + a);
  }
  if (!missing.empty()) return Fail(missing + " needs a value");
  if (!s.have_rip || (!serve && s.hex.empty() == s.file.empty())) return Fail("usage: fexc (--hex HEX | --file PATH) --rip N [--bitness 32|64] [--max-insts N] [--profile default|slice1] [--multiblock] [--sparse-pc] [--no-end-marker] [--no-tso] [--sse-gated] [--avx-gated] [--alignment-gated] [--x87-gated] [--wait-gated] [--fs-null] [--gs-null] [--ds-null] [--es-null] [--cpl0] [--tsc] [--bulk] [--no-inline-gather] [--x87-fpcr V] [--simd-unmasked M] [--x87-unmasked M] [--daz] [--ftz] [--feature NAME=0|1] [--config NAME=VALUE] [--out FILE] [--object FILE]");
  if (s.bitness != 32 && s.bitness != 64) return Fail("--bitness must be 32 or 64");
  s.slice1 = st.profile == "slice1";
  // The inline CPL-0 forms are 64-bit code's: SWAPGS is #UD outside 64-bit mode, MOV r64, CR2 is a 64-bit load, and the
  // inline CLI/STI, VERW and RDTSC are untested there. In 32-bit code they stay the resident's.
  if ((s.cpl0 || s.tsc) && s.bitness != 64) return Fail("--cpl0 and --tsc are 64-bit only");
  if (s.limited_segments && s.bitness != 32) return Fail("--fs-limited and --gs-limited are 32-bit only");
  if (st.ext_conds && (!s.slice1 || st.ext_conds < 0 || st.ext_conds > 8)) return Fail("--ext-conds needs profile slice1 and N in 0..8");
  if (st.region && (!s.slice1 || s.bitness != 64 || st.multiblock || st.ext_conds != 0 || st.max_insts != 0))
    return Fail("--region needs profile slice1, 64-bit mode, no --multiblock, no --ext-conds, and no --max-insts");
  if (!s.region_cuts.empty() && !st.region) return Fail("--region-cuts requires --region");
  if (s.slice1 && s.sparse_flag) return Fail("profile slice1 needs the dense PC table (sites would be attributed to the previous instruction)");
  if (s.slice1 && (st.tso || st.multiblock || st.end_marker)) return Fail("profile slice1 fixes TSO emulation off, multiblock off and no end marker");
  for (auto& c : s.configs) {   // slice1 (I6): x87 runs in reduced precision only (the resident's state model is doubles)
    Config::ConfigOption o;
    if (s.slice1 && ConfigOptionByName(c.first, o) && o == Config::CONFIG_X87REDUCEDPRECISION && c.second != "1")
      return Fail("profile slice1 fixes X87REDUCEDPRECISION=1");
  }
  s.sets = {
    {Config::CONFIG_IS64BIT_MODE, s.bitness == 64 ? "1" : "0"}, {Config::CONFIG_DISABLETELEMETRY, "1"},
    {Config::CONFIG_MULTIBLOCK, st.multiblock ? "1" : "0"}, {Config::CONFIG_TSOENABLED, st.tso ? "1" : "0"},
    {Config::CONFIG_VECTORTSOENABLED, st.tso ? "1" : "0"}, {Config::CONFIG_MEMCPYSETTSOENABLED, st.tso ? "1" : "0"}};
  // slice1 (I6): x87 in FEX's reduced-precision mode (doubles; owner direction, boot-features plan I6).
  if (s.slice1) s.sets.push_back({Config::CONFIG_X87REDUCEDPRECISION, "1"});
  for (auto& c : s.configs) { Config::ConfigOption o; ConfigOptionByName(c.first, o); s.sets.push_back({o, c.second}); }
  return 0;
}

// The input window must lie inside the guest address space of the chosen mode: 0, or Fail's code.
static bool IsCanonical64(uint64_t addr) {
  return uint64_t(int64_t(addr << 16) >> 16) == addr;
}
static int CheckWindow(uint64_t rip, uint64_t bitness, size_t size, bool region = false) {
  if (region) {
    if (bitness != 64) return Fail("--region is 64-bit only");
    if (size == 0 || size > 4096) return Fail("--region input must be 1..4096 bytes");
    const uint64_t page_base = rip & ~0xfffULL;
    if (!IsCanonical64(page_base) || (rip & 4095) >= size)
      return Fail("--region RIP page is non-canonical or entry offset exceeds input size");
    return 0;
  }
  if (size == 0 || size > 65536) return Fail("input must be 1..65536 bytes");
  if (bitness == 32 ? (rip > 0xffffffffull || size > 0x100000000ull - rip)
                    : (size - 1 > UINT64_MAX - rip || (rip >> 47 != 0 && rip >> 47 != 0x1ffff) ||
                       ((rip + size - 1) >> 47 != 0 && (rip + size - 1) >> 47 != 0x1ffff) || ((rip >> 47) != ((rip + size - 1) >> 47))))
    return Fail("RIP window is outside the guest address space (non-canonical, wraps, or exceeds 32 bits)");
  return 0;
}

// The process-wide state a compile (and a context's creation) reads from `s`: the shim's gating arguments and hooks, the log
// handlers. Set for every request (ResetGlobals clears the gating arguments).
static bool ExtAbandon(IR::IRListView& View);   // (below, with the compile attempt)
static uint32_t LookaheadExitFlags(uint64_t target_rip);   // (below: same-page cross-block flag lookahead)
static void Arm(const Setup& s) {
  fexc_sse_gated = s.sse_gated; fexc_avx_gated = s.avx_gated; fexc_alignment_gated = s.alignment_gated; fexc_x87_gated = s.x87_gated;
  fexc_cpl0 = s.cpl0; fexc_tsc = s.tsc; fexc_bulk = s.bulk; fexc_no_bulk_movs = s.no_bulk_movs; fexc_no_inline_gather = s.no_inline_gather; fexc_no_inline_maskmov = s.no_inline_maskmov; fexc_fp_trap_flags = s.fp_trap_flags; fexc_string_svc = s.string_svc; fexc_wait_gated = s.wait_gated; fexc_x87_fpcr = s.x87_fpcr; fexc_simd_unmasked = s.simd_unmasked;
  fexc_x87_guess = s.x87_guess; fexc_x87_unmasked = s.x87_unmasked; fexc_daz = s.daz; fexc_ftz = s.ftz; fexc_accurate = s.accurate;
  LogMan::Throw::InstallHandler(AssertHandler);
  LogMan::Msg::InstallHandler(MsgHandler);
  fexc_push_run = s.push_run && s.slice1; fexc_sse_pe_set = s.sse_pe_set && s.slice1; fexc_narrow_cmp = s.narrow_cmp && s.slice1; fexc_step_unit = s.st.max_insts == 1;
  fexc_compile_hook = Hook;
  fexc_ext_abandon = ExtAbandon;
  fexc_exit_flags_live = (s.slice1 && s.st.max_insts == 0 && !s.no_flag_lookahead) ? LookaheadExitFlags : nullptr;
  Utils::PoolBufferKeepClaimed = true;   // (one compile thread compiling all the time: FEX's pools keep their buffers)
  fexc_guest_bytes = [](uint64_t a, uint64_t n) -> const uint8_t* { return InWindow(a, n) ? W.bytes + (a - W.base) : nullptr; };
  fexc_dense_pc_table = s.st.dense_pc;
  fexc_slice1 = s.slice1;
  fexc_bits32 = s.bitness == 32;
  fexc_null_segments = fexc_bits32 ? s.null_segments : 0;
  fexc_limited_segments = s.limited_segments;
}

// FEX's Config is process-global: rebuilt from nothing (Shutdown, Initialize, then `sets`) whenever a request needs other values
// than the last one applied, so no earlier request's values (e.g. a --config) remain. Nothing in FEX changes a value after it
// is built (Config::Set is called only here; the reader only caches its conversion of a stored string, GetConv), so values
// left from the previous request with the same `sets` are the same values.
// A context reads it at its creation, the compile reads some options again.
static void ApplyConfig(const std::vector<std::pair<Config::ConfigOption, std::string>>& sets) {
  static std::vector<std::pair<Config::ConfigOption, std::string>> applied;
  static bool any = false;
  if (any && sets == applied) return;
  Config::Shutdown();
  Config::Initialize();
  for (auto& c : sets) Config::Set(c.first, c.second);
  applied = sets; any = true;
}

// Everything process-wide a request's compile (and, on a setup's first request, the context's creation) reads: the guest window,
// the shim's state (Arm) and FEX's Config. Run once per request, before Configure and CompileRequest.
static void Prepare(const Setup& s, uint64_t rip, const uint8_t* data, size_t size) {
  W = {s.st.region ? (rip & ~0xfffULL) : rip, size, data};
  Arm(s);
  ApplyConfig(s.sets);
}

// The host features and kept context of `s`: 0, or Fail's code.
static int Configure(Setup& s) {   // (Prepare has run for this request)
  const Settings& st = s.st;
  HostFeatures hf {};
  const auto& table = FeatureTable();
  std::vector<bool> value;
  for (auto& f : table) value.push_back(f.value);
  for (auto& o : s.overrides) {
    bool found = false;
    for (size_t i = 0; i < table.size(); ++i) if (o.first == table[i].name) { value[i] = o.second; found = true; }
    if (!found) return Fail("unknown feature " + o.first);
  }
  if (s.slice1) for (size_t i = 0; i < table.size(); ++i) if (std::string(table[i].name) == "flagm" && !value[i]) return Fail("profile slice1 requires flagm");
  for (size_t i = 0; i < table.size(); ++i) table[i].set(hf, value[i]);
  // 12-bit FRECPE/FRSQRTE (FEAT_RPRES) requires FPCR.AH=1 (FEAT_AFP); never enable RPRES without AFP.
  if (!hf.SupportsAFP) hf.SupportsRPRES = false;
  hf.DCacheLineLog2 = st.dcache_line_log2;
  hf.IsInstCountCI = st.end_marker;
  hf.HostType = HostFeatures::HostTypeEnum::Linux;
  s.hf = hf;

  static auto& kept = *new std::map<std::string, Ctx*>();
  std::string key = st.profile + (st.dense_pc ? "|d" : "|s") + (st.end_marker ? "e|" : "n|") + std::to_string(st.dcache_line_log2) + "|";
  for (auto& f : table) key += f.get(hf) ? '1' : '0';
  for (auto& c : s.sets) key += "|" + std::to_string(int(c.first)) + "=" + c.second;
  Ctx*& kc = kept[key];
  if (!kc) {
    kc = new Ctx;
    kc->ctx = Context::Context::CreateNewContext(hf);
    kc->ctx->SetSignalDelegator(&kc->signals);
    kc->ctx->SetSyscallHandler(&kc->handler);
    if (!kc->ctx->InitCore()) { kept.erase(key); return Fail("InitCore failed", 3); }
    kc->thread = kc->ctx->CreateThread();
    kc->lookahead_decoder = fextl::make_unique<Frontend::Decoder>(kc->thread);
  }
  s.kc = kc;
  return 0;
}

// The JSON document `j` (closed) as the CLI's stdout or --out, or the reply's.
static void Emit(Json& j, Reply* rep, const std::string& out) {
  j.s += '\n';
  if (rep) rep->json.swap(j.s); else if (out.empty()) fwrite(j.s.data(), 1, j.s.size(), stdout); else std::ofstream(out) << j.s;
}

// The link points a unit's code takes, read from its final IR: one `svc #FEXC_SVC_LINK` per ExitFunction to a constant RIP
// (BranchOps' slice1 form) and per LOCK NEG (FexcLockNeg's lost-race exit), the only two places that emit one.
static int LiteralExits(IR::IRListView& View) {
  int n = 0;
  for (auto [BlockNode, BlockHeader] : View.GetBlocks())
    for (auto [CodeNode, IROp] : View.GetCode(BlockNode)) {
      if (IROp->Op == IR::OP_ATOMICFETCHNEG) ++n;
      if (IROp->Op != IR::OP_EXITFUNCTION) continue;
      const auto RIP = IROp->C<IR::IROp_ExitFunction>()->NewRIP;
      if (RIP.IsImmediate()) continue;   // (post-RA an argument may be an immediate: no node, as the JIT's IsInlineConstant)
      const auto T = View.GetOp<IR::IROp_Header>(RIP)->Op;
      n += T == IR::OP_INLINECONSTANT || T == IR::OP_INLINEENTRYPOINTOFFSET;
    }
  return n;
}

// Whether the extended-block loop would compile this unit again: a cut or early end inside a non-final decoded block
// (fexc_ext_stop), or more literal exits than the resident's link points with a decoded block to drop (the loop's `keep` > 0).
static bool Redo(Core::InternalThreadState* thread, IR::IRListView& View, int& blocks, int& links) {
  blocks = int(thread->FrontendDecoder->GetDecodedBlockInfo()->Blocks.size());
  links = LiteralExits(View);
  return (fexc_ext_stop >= 0 && fexc_ext_stop + 1 < blocks) || (links > 4 && blocks > 1);
}
// fexc_ext_abandon (asked by GenerateIR before the passes, while an Attempt arms it): no pass makes or removes an exit, so the
// count on the dispatcher's IR is the final one; Attempt checks the final IR as well.
static Core::InternalThreadState* AbandonThread = nullptr;
static bool AbandonArmed = false, AbandonAsked = false;
static int AbandonBlocks = 0, AbandonLinks = 0;
static bool ExtAbandon(IR::IRListView& View) {
  if (!AbandonArmed) return false;
  AbandonAsked = true;
  return Redo(AbandonThread, View, AbandonBlocks, AbandonLinks);
}

// One compile attempt: FEX's ContextImpl::CompileCode as fexc runs it (no source map: GDB symbols are off; no lookup-cache race
// check: fexc never enters a block into the cache), except that with `retry` set an attempt the extended-block loop would throw
// away anyway (a cut or early end inside a non-final decoded block, or more literal exits than the resident's link points) stops
// after GenerateIR, before the backend and the hook: false then, and `blocks`/`links` say why. The IR (decode, dispatch, passes)
// is what the full attempt builds, so the decision is the full attempt's, and so are the guest bytes it read (Extent: only the
// frontend reads them); the gating arguments only code generation would have read are not read (args_read: the output does not
// depend on them, the retry being decided before code generation).
static bool Attempt(Context::ContextImpl* impl, Core::InternalThreadState* thread, uint64_t rip, uint64_t max, bool retry,
                    int& blocks, int& links) {
  AbandonThread = thread; AbandonArmed = retry; AbandonAsked = false; fexc_ext_abandoned = false;
  auto [IRView, TotalInstructions, TotalInstructionsLength, StartAddr, Length, NeedsAddGuestCodeRanges] =
    impl->GenerateIR(thread, rip, impl->Config.GDBSymbols() || fexc_dense_pc_table, max);
  (void)NeedsAddGuestCodeRanges;
  AbandonArmed = false;
  if (!IRView) {
    thread->FrontendDecoder->ValidateDisownedOrFree();
    thread->OpDispatcher->ValidateDisownedOrFree();
    if (!fexc_ext_abandoned) return true;
    fexc_ext_abandoned = false;   // (stopped before the passes: ExtAbandon)
    blocks = AbandonBlocks; links = AbandonLinks;
    return false;
  }
  // (After ExtAbandon said no, the final IR's answer is the same: no pass makes or removes an exit, so its walk is not repeated.)
  if (retry && !AbandonAsked) {
    if (Redo(thread, *IRView, blocks, links)) {
      thread->OpDispatcher->DelayedDisownBuffer();
      thread->FrontendDecoder->ValidateDisownedOrFree();
      thread->OpDispatcher->ValidateDisownedOrFree();
      return false;
    }
  }
  // One DebugData for every attempt, in a fresh one's state but for its vectors' storage (they grew by doubling every attempt):
  // the hook copies what it needs, nothing keeps a pointer to it. (Never freed: no destructor runs at exit.)
  static Core::DebugData& DebugData = *new Core::DebugData();
  {
    auto Subblocks = std::move(DebugData.Subblocks);
    auto GuestOpcodes = std::move(DebugData.GuestOpcodes);
    auto Prologues = std::move(DebugData.FexcEntryPrologues);
    DebugData = Core::DebugData();
    Subblocks.clear(); GuestOpcodes.clear(); Prologues.clear();
    DebugData.Subblocks = std::move(Subblocks);
    DebugData.GuestOpcodes = std::move(GuestOpcodes);
    DebugData.FexcEntryPrologues = std::move(Prologues);
  }
  const bool TFSet = thread->CurrentFrame->State.flags[X86State::RFLAG_TF_RAW_LOC];
  auto Code = thread->CPUBackend->CompileCode(rip, Length, TotalInstructions == 1, &*IRView, &DebugData, TFSet);
  if (fexc_compile_hook)
    fexc_compile_hook(thread, FexcCompileInfo {rip, StartAddr, Length, TotalInstructions, TotalInstructionsLength}, Code.BlockBegin,
                      Code.Size, DebugData);
  thread->OpDispatcher->DelayedDisownBuffer();
  thread->FrontendDecoder->ValidateDisownedOrFree();
  thread->OpDispatcher->ValidateDisownedOrFree();
  return true;
}

// ---------------------------------------------------------------- Same-page cross-block flag lookahead
namespace {
struct FlagLookaheadCtx {
  Frontend::Decoder* decoder = nullptr;
  uint64_t page_base = 0;
  bool bits64 = true;
  bool has_cuts = false;
  uint64_t cut_mask[64] {};
} LookaheadCtx;

inline uint32_t CondReadsFex(uint8_t cc) {
  switch ((cc >> 1) & 7) {
  case 0: return FEXC_FLAG_V;
  case 1: return FEXC_FLAG_C;
  case 2: return FEXC_FLAG_Z;
  case 3: return FEXC_FLAG_C | FEXC_FLAG_Z;
  case 4: return FEXC_FLAG_N;
  case 5: return FEXC_FLAG_P;
  case 6: return FEXC_FLAG_N | FEXC_FLAG_V;
  default: return FEXC_FLAG_Z | FEXC_FLAG_N | FEXC_FLAG_V;
  }
}
} // namespace

static uint32_t LookaheadExitFlags(uint64_t target_rip) {
  using S = Frontend::Decoder::DecodedBlockStatus;
  using namespace X86Tables;
  if (!fexc_slice1 || fexc_step_unit || !LookaheadCtx.decoder || !W.bytes || W.size == 0) {
    return FEXC_FLAG_ALL;
  }
  const uint64_t page_base = LookaheadCtx.page_base;
  if ((target_rip & ~0xfffULL) != page_base) return FEXC_FLAG_ALL;
  if (!LookaheadCtx.bits64 && (target_rip >> 32) != 0) return FEXC_FLAG_ALL;
  if (target_rip < W.base) return FEXC_FLAG_ALL;
  const uint64_t rel_off = target_rip - W.base;
  const uint64_t page_rem = 4096ULL - (W.base & 0xfffULL);
  const uint32_t window_hi = uint32_t(std::min<uint64_t>(W.size, page_rem));
  if (rel_off >= window_hi) {
    // Truncated same-page window (e.g. host stop_at / breakpoint limit): record window-size dependence.
    if (rel_off < page_rem) {
      Extent = std::max<uint64_t>(Extent, W.size);
    }
    return FEXC_FLAG_ALL;
  }

  // Save/restore Extent and fexc_args_read so conservative FEXC_FLAG_ALL stops neither inflate Extent nor pollute args_read.
  const uint64_t saved_extent = Extent;
  const uint32_t saved_args_read = fexc_args_read;

  auto* decoder = LookaheadCtx.decoder;
  const bool bits64 = LookaheadCtx.bits64;
  uint32_t off = uint32_t(rel_off);
  uint32_t read_before_write = 0;
  uint32_t written = 0;
  uint64_t max_end = 0;
  bool hit_trunc_end = false;

  for (int step = 0; step < 16; ++step) {
    if (off >= window_hi) {
      if (window_hi < page_rem) hit_trunc_end = true;
      break;
    }
    const uint32_t page_off = uint32_t((W.base + off) - page_base);
    if (LookaheadCtx.has_cuts && ((LookaheadCtx.cut_mask[page_off >> 6] >> (page_off & 63)) & 1ULL)) break;

    auto res = decoder->DecodeSinglePageOffset(bits64, W.bytes, 0, window_hi, off, W.base);
    if (res.Status != S::SUCCESS) {
      if (window_hi < page_rem && (res.Status == S::PARTIAL_DECODE_INST || res.Status == S::NOEXEC_INST)) {
        hit_trunc_end = true;
      }
      break;
    }
    const auto& d = res.Inst;
    if (d.InstSize == 0 || uint64_t(off) + d.InstSize > window_hi) {
      if (window_hi < page_rem) hit_trunc_end = true;
      break;
    }
    if (LookaheadCtx.has_cuts) {
      bool cut = false;
      for (uint32_t b = page_off; b < page_off + d.InstSize; ++b) {
        if ((LookaheadCtx.cut_mask[b >> 6] >> (b & 63)) & 1ULL) { cut = true; break; }
      }
      if (cut) break;
    }

    const FexcSlice1::Verdict v = FexcSlice1::Classify(d, true);
    if (v.kind != FexcSlice1::ALLOW || v.x87 != 0 || v.mmx || v.mmreg || v.simd || v.avx) break;

    const uint8_t op = d.OPRaw;
    const uint8_t map = d.FexcMap;
    const uint32_t f = d.Flags;
    const bool has_modrm = (f & DecodeFlags::FLAG_DECODED_MODRM) != 0;
    const uint8_t mod = (d.ModRM >> 6) & 3;
    const uint8_t reg = (d.ModRM >> 3) & 7;
    const bool is_mem = has_modrm && mod != 3;

    if ((f & DecodeFlags::FLAG_LOCK) != 0) break;
    // Allow only non-faulting register forms (plus LEA / PREFETCH / hint NOPs which do not access memory).
    const bool is_lea = map == FEXC_MAP_PRIMARY && op == 0x8D;
    const bool is_nop_prefetch = (map == FEXC_MAP_TWO && (op == 0x0D || (op >= 0x18 && op <= 0x1F))) ||
                                 (map == FEXC_MAP_TWO_F3 && op == 0x1E) ||
                                 (map == FEXC_MAP_TWO_66 && (op >= 0x18 && op <= 0x1F));
    if (is_mem && !is_lea && !is_nop_prefetch) break;
    if (f & (DecodeFlags::FLAG_REP_PREFIX | DecodeFlags::FLAG_REPNE_PREFIX)) {
      const bool ok_rep = (map == FEXC_MAP_PRIMARY && op == 0x90 && !(f & DecodeFlags::FLAG_REX_XGPR_B) && !(f & DecodeFlags::FLAG_REPNE_PREFIX)) ||
                          (map == FEXC_MAP_TWO_F3 && (op == 0x1E || op == 0xB8 || op == 0xBC || op == 0xBD));
      if (!ok_rep) break;
    }

    uint32_t reads = 0;
    uint32_t writes = 0;
    bool classified = false;
    bool stop_after_reads = false;

    if (map == FEXC_MAP_PRIMARY) {
      if (op < 0x40 && (op & 7) < 6) {
        const uint8_t alu = (op >> 3) & 7;
        reads = (alu == 2 || alu == 3) ? FEXC_FLAG_C : 0;
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (!bits64 && op >= 0x40 && op <= 0x4F) {
        writes = FEXC_FLAG_ALL & ~FEXC_FLAG_C;
        classified = true;
      } else if (op == 0x63 || (op >= 0x86 && op <= 0x8B) || op == 0x8D || (op >= 0x90 && op <= 0x99) ||
                 (op >= 0xB0 && op <= 0xBF) || ((op == 0xC6 || op == 0xC7) && reg == 0) || op == 0xFC || op == 0xFD || op == 0xF5) {
        classified = true;
      } else if (op == 0x69 || op == 0x6B) {
        writes = FEXC_FLAG_C | FEXC_FLAG_V;
        classified = true;
      } else if (op >= 0x70 && op <= 0x7F) {
        reads = CondReadsFex(op & 15);
        classified = true;
        stop_after_reads = true;
      } else if (op == 0x80 || op == 0x81 || op == 0x83 || (!bits64 && op == 0x82)) {
        reads = (reg == 2 || reg == 3) ? FEXC_FLAG_C : 0;
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (op == 0x84 || op == 0x85 || op == 0xA8 || op == 0xA9) {
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (op == 0x9E) {
        writes = FEXC_FLAG_ALL & ~FEXC_FLAG_V;
        classified = true;
      } else if (op == 0x9F) {
        reads = FEXC_FLAG_ALL & ~FEXC_FLAG_V;
        classified = true;
      } else if (op == 0xC0 || op == 0xC1 || op == 0xD0 || op == 0xD1) {
        const bool is_byte = (op & 1) == 0;
        const bool is_w64 = !is_byte && (f & DecodeFlags::FLAG_REX_WIDENING) != 0;
        const bool is_w16 = !is_byte && !is_w64 && (f & DecodeFlags::FLAG_OPERAND_SIZE) != 0;
        const uint32_t mask = is_w64 ? 63u : 31u;
        const uint32_t count = (op >= 0xD0) ? 1u : (uint32_t(W.bytes[off + d.InstSize - 1]) & mask);
        if (count != 0) {
          if (reg < 2) {
            // ROL, ROR: 8/16-bit zero effective count leaves CF/OF unchanged; OF is undefined for count > 1.
            const uint32_t eff = is_byte ? (count % 8u) : is_w16 ? (count % 16u) : count;
            if (eff != 0) {
              writes = (count == 1u) ? (FEXC_FLAG_C | FEXC_FLAG_V) : FEXC_FLAG_C;
            }
          } else if (reg < 4) {
            // RCL, RCR: 8/16-bit zero effective count (% 9 / % 17) leaves CF/OF unchanged; OF is undefined for count > 1.
            const uint32_t eff = is_byte ? (count % 9u) : is_w16 ? (count % 17u) : count;
            if (eff != 0) {
              reads = FEXC_FLAG_C;
              writes = (count == 1u) ? (FEXC_FLAG_C | FEXC_FLAG_V) : FEXC_FLAG_C;
            }
          } else {
            writes = FEXC_FLAG_ALL;
          }
        }
        classified = true;
      } else if (op == 0xD2 || op == 0xD3) {
        reads = (reg == 2 || reg == 3) ? FEXC_FLAG_C : 0;
        classified = true;
      } else if (op == 0xE0 || op == 0xE1) {
        reads = FEXC_FLAG_Z;
        classified = true;
        stop_after_reads = true;
      } else if (op == 0xE2 || op == 0xE3) {
        classified = true;
        stop_after_reads = true;
      } else if ((op == 0xEB || op == 0xE9) && !(f & DecodeFlags::FLAG_OPERAND_SIZE)) {
        int64_t rel = 0;
        if (op == 0xEB && d.InstSize >= 2) {
          rel = int8_t(W.bytes[off + d.InstSize - 1]);
        } else if (op == 0xE9 && d.InstSize >= 5) {
          int32_t rel32 = 0;
          std::memcpy(&rel32, W.bytes + off + d.InstSize - 4, 4);
          rel = rel32;
        } else {
          break;
        }
        max_end = std::max<uint64_t>(max_end, uint64_t(off) + d.InstSize);
        const int64_t next_off = int64_t(off) + d.InstSize + rel;
        if (next_off >= 0 && uint64_t(next_off) < window_hi) {
          off = uint32_t(next_off);
          continue;
        }
        break;
      } else if (op == 0xF6 || op == 0xF7) {
        if (reg == 0 || reg == 1 || reg == 3) {
          writes = FEXC_FLAG_ALL;
          classified = true;
        } else if (reg == 2) {
          classified = true;
        } else if (reg == 4 || reg == 5) {
          writes = FEXC_FLAG_C | FEXC_FLAG_V;
          classified = true;
        }
      } else if (op == 0xF8 || op == 0xF9) {
        writes = FEXC_FLAG_C;
        classified = true;
      } else if ((op == 0xFE || op == 0xFF) && reg <= 1) {
        writes = FEXC_FLAG_ALL & ~FEXC_FLAG_C;
        classified = true;
      }
    } else if (map == FEXC_MAP_TWO) {
      if (op == 0x0D || (op >= 0x18 && op <= 0x1F) || op == 0xB6 || op == 0xB7 || op == 0xBE || op == 0xBF || (op >= 0xC8 && op <= 0xCF)) {
        classified = true;
      } else if ((op >= 0x40 && op <= 0x4F) || (op >= 0x90 && op <= 0x9F)) {
        reads = CondReadsFex(op & 15);
        classified = true;
      } else if (op >= 0x80 && op <= 0x8F) {
        reads = CondReadsFex(op & 15);
        classified = true;
        stop_after_reads = true;
      } else if (op == 0xA3 || op == 0xAB || op == 0xB3 || op == 0xBB || (op == 0xBA && reg >= 4)) {
        writes = FEXC_FLAG_C;
        classified = true;
      } else if (op == 0xAF) {
        writes = FEXC_FLAG_C | FEXC_FLAG_V;
        classified = true;
      } else if (op == 0xB0 || op == 0xB1 || op == 0xC0 || op == 0xC1) {
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (op == 0xBC || op == 0xBD) {
        writes = FEXC_FLAG_Z;
        classified = true;
      }
    } else if (map == FEXC_MAP_TWO_F3) {
      if (op == 0x1E) {
        classified = true;
      } else if (op == 0xB8) {
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (op == 0xBC || op == 0xBD) {
        writes = FEXC_FLAG_Z | FEXC_FLAG_C;
        classified = true;
      }
    } else if (map == FEXC_MAP_TWO_66) {
      if ((op >= 0x18 && op <= 0x1F) || op == 0xB6 || op == 0xBE) {
        classified = true;
      } else if (op >= 0x40 && op <= 0x4F) {
        reads = CondReadsFex(op & 15);
        classified = true;
      } else if (op == 0xA3 || op == 0xAB || op == 0xB3 || op == 0xBB || (op == 0xBA && reg >= 4)) {
        writes = FEXC_FLAG_C;
        classified = true;
      } else if (op == 0xAF) {
        writes = FEXC_FLAG_C | FEXC_FLAG_V;
        classified = true;
      } else if (op == 0xB1 || op == 0xC1) {
        writes = FEXC_FLAG_ALL;
        classified = true;
      } else if (op == 0xBC || op == 0xBD) {
        writes = FEXC_FLAG_Z;
        classified = true;
      }
    }

    if (!classified) break;
    max_end = std::max<uint64_t>(max_end, uint64_t(off) + d.InstSize);
    read_before_write |= reads & ~written;
    written |= writes;
    if (written == FEXC_FLAG_ALL || stop_after_reads) break;
    off += d.InstSize;
  }

  const uint32_t result = read_before_write | (FEXC_FLAG_ALL & ~written);
  Extent = saved_extent;
  fexc_args_read = saved_args_read;
  if (hit_trunc_end) {
    Extent = std::max<uint64_t>(Extent, W.size);
  } else if (result != FEXC_FLAG_ALL) {
    Extent = std::max(Extent, max_end);
  }
  return result;
}

// ---------------------------------------------------------------- Stage 2 Variant C region discovery & stop bound
namespace {
constexpr uint32_t kRegionNoOff = 0xFFFFFFFFu;
constexpr uint32_t kRegionMaxBlocks = 32;
constexpr uint32_t kRegionMaxInsns = 384;
constexpr uint32_t kRegionMaxLiteralExits = 8;
constexpr uint32_t kRegionMaxWordsToSink = 512;
constexpr uint32_t kRegionMaxBlockBytes = 32768;

enum RegionInsnKind : uint8_t {
  REG_INSN_FALLTHROUGH = 0,
  REG_INSN_JMP = 1,
  REG_INSN_JCC = 2,
  REG_INSN_CALL_DIRECT = 3,
  REG_INSN_COMPUTED = 4,
};

struct RegionClassifiedInsn {
  bool ok = false;
  const char* cut_why = "";
  uint8_t len = 0;
  uint8_t kind = REG_INSN_FALLTHROUGH;
  uint32_t target_off = kRegionNoOff;
  uint64_t target_rip = 0;
  X86Tables::DecodedInst decoded {};
};

static RegionClassifiedInsn ClassifyRegionInsn(Frontend::Decoder* decoder, uint64_t page_base, const uint8_t* page_bytes,
                                               uint32_t window_hi, uint32_t off, const uint64_t cut_mask[64]) {
  using S = Frontend::Decoder::DecodedBlockStatus;
  using namespace X86Tables;
  RegionClassifiedInsn out {};
  if (off >= window_hi) { out.cut_why = "page_boundary"; return out; }
  if ((cut_mask[off >> 6] >> (off & 63)) & 1ULL) { out.cut_why = "caller_cut"; return out; }

  auto res = decoder->DecodeSinglePageOffset(true, page_bytes, 0, window_hi, off, page_base);
  if (res.Status != S::SUCCESS) {
    out.cut_why = (res.Status == S::PARTIAL_DECODE_INST || res.Status == S::NOEXEC_INST) ? "page_boundary" : "decoder_error";
    return out;
  }
  const auto& d = res.Inst;
  if (d.InstSize == 0 || uint64_t(off) + d.InstSize > window_hi) { out.cut_why = "page_boundary"; return out; }
  for (uint32_t b = off; b < off + d.InstSize; ++b) {
    if ((cut_mask[b >> 6] >> (b & 63)) & 1ULL) { out.cut_why = "caller_cut"; return out; }
  }
  out.len = uint8_t(d.InstSize);
  out.decoded = d;

  // Classify via slice1 allowlist: automatically cuts SYSTEM, UNSUPPORTED, XSave/XRstor, STI, VERW, MOV CR8, etc.
  const FexcSlice1::Verdict v = FexcSlice1::Classify(d, true);
  if (v.kind != FexcSlice1::ALLOW) {
    out.cut_why = v.kind == FexcSlice1::SYSTEM ? "system" : "unsupported_form";
    return out;
  }
  // Cut x87, MMX, and MMX-register forms; admit standard SSE/SSE2/SSSE3/SSE4/AVX/AVX2/FMA (!mmreg).
  if (v.x87 != 0 || v.mmx || v.mmreg) {
    out.cut_why = v.x87 ? "x87" : "mmx";
    return out;
  }

  const uint8_t op = d.OPRaw;
  const uint8_t map = d.FexcMap;
  const uint32_t f = d.Flags;
  const bool has_modrm = (f & DecodeFlags::FLAG_DECODED_MODRM) != 0;
  const uint8_t mod = (d.ModRM >> 6) & 3;
  const uint8_t reg = (d.ModRM >> 3) & 7;
  const bool is_mem = has_modrm && mod != 3;
  const bool rex_w = (f & DecodeFlags::FLAG_REX_WIDENING) != 0;

  // Tier 3a: allow inline AVX2 gathers inside Variant C regions when --bulk & inline gather are enabled
  // (FexcSlice1::Classify above already cut non-bulk, gated, 0x67, segment-override, and #UD gather forms).
  if (map == FEXC_MAP_VEX && (d.FexcVex & 3) == 2 && ((d.FexcVex >> 2) & 3) == 1 && d.FexcVexOp >= 0x90 && d.FexcVexOp <= 0x93 &&
      (!fexc_bulk || fexc_no_inline_gather)) {
    out.cut_why = "gather";
    return out;
  }
  // Cut inline LDMXCSR / VLDMXCSR (changes MXCSR control/masks mid-region).
  if ((map >= FEXC_MAP_TWO && map <= FEXC_MAP_TWO_66 && op == 0xAE && is_mem && reg == 2) ||
      (map == FEXC_MAP_VEX && (d.FexcVex & 3) == 1 && ((d.FexcVex >> 2) & 3) == 0 && d.FexcVexOp == 0xAE && is_mem && reg == 2)) {
    out.cut_why = "ldmxcsr";
    return out;
  }
  // Allow inline PCMPxSTRx only when not forced through svc #STRING.
  if (fexc_string_svc &&
      ((map == FEXC_MAP_0F3A && op >= 0x60 && op <= 0x63) ||
       (map == FEXC_MAP_VEX && (d.FexcVex & 3) == 3 && d.FexcVexOp >= 0x60 && d.FexcVexOp <= 0x63))) {
    out.cut_why = "string_svc";
    return out;
  }
  // Cut LOCK NEG (FexcLockNeg emits a literal self-exit on lost CAS race); all other LOCK LSE atomics,
  // memory XCHG, CMPXCHG, XADD, and CMPXCHG8B/16B lower to straight-line single LSE instructions admitted in Variant C.
  if ((f & DecodeFlags::FLAG_LOCK) != 0 && map == FEXC_MAP_PRIMARY && (op == 0xF6 || op == 0xF7) && reg == 3) {
    out.cut_why = "lock_neg";
    return out;
  }
  // Cut string / REP operations (multi-iteration loops).
  if (map == FEXC_MAP_PRIMARY && ((op >= 0xA4 && op <= 0xA7) || (op >= 0xAA && op <= 0xAF))) { out.cut_why = "rep_string"; return out; }
  // 64-bit DIV / IDIV is admitted in Variant C regions (`verify_region` and `divisions()` validate inline + svc #DIV_U/S).
  // Cut ENTER (SYSTEM anyway); CALL [mem], PUSH [mem], POP [mem] are admitted in Variant C regions.
  if (map == FEXC_MAP_PRIMARY && op == 0xC8) {
    out.cut_why = "multi_access";
    return out;
  }

  // Classify control flow.
  const bool is_jmp = map == FEXC_MAP_PRIMARY && (op == 0xEB || op == 0xE9);
  const bool is_loop_jrcxz = map == FEXC_MAP_PRIMARY && (op >= 0xE0 && op <= 0xE3);
  const bool is_jcc = (map == FEXC_MAP_PRIMARY && (op >= 0x70 && op <= 0x7F)) ||
                      is_loop_jrcxz ||
                      (map == FEXC_MAP_TWO && (op >= 0x80 && op <= 0x8F));
  const bool is_call_direct = map == FEXC_MAP_PRIMARY && op == 0xE8;
  const bool is_ret = map == FEXC_MAP_PRIMARY && (op == 0xC2 || op == 0xC3);
  const bool is_indirect_jmp = map == FEXC_MAP_PRIMARY && op == 0xFF && reg == 4;
  const bool is_indirect_call = map == FEXC_MAP_PRIMARY && op == 0xFF && reg == 2;

  if (is_jmp || is_jcc || is_call_direct) {
    const int64_t rel = int64_t(d.Src[0].Literal());
    if (is_call_direct && rel == 0) {
      out.cut_why = "call_plus_zero";
      return out;
    }
    const int64_t delta = int64_t(off) + int64_t(d.InstSize) + rel;
    const uint64_t target_rip = page_base + uint64_t(delta);
    if (!IsCanonical64(target_rip)) {
      out.cut_why = "noncanonical_target";
      return out;
    }
    out.target_rip = target_rip;
    out.target_off = (delta >= 0 && delta < int64_t(window_hi)) ? uint32_t(delta) : kRegionNoOff;
    out.kind = is_jmp ? REG_INSN_JMP : (is_jcc ? REG_INSN_JCC : REG_INSN_CALL_DIRECT);
  } else if (is_ret || is_indirect_jmp || is_indirect_call) {
    out.kind = REG_INSN_COMPUTED;
  } else {
    out.kind = REG_INSN_FALLTHROUGH;
  }

  out.ok = true;
  return out;
}

struct DiscoveredRegion {
  bool ok = false;
  bool has_loop_core_fallback = false;
  std::string decline_reason;
  uint32_t span_lo = 0;
  uint32_t span_hi = 0;
  uint32_t closed_cycles = 0;
  uint32_t join_count = 0;
  uint32_t internal_taken = 0;
  std::vector<X86Tables::DecodedInst> insts;
  std::vector<Frontend::Decoder::RegionBlockDesc> blocks;
  std::vector<FexcRegionEdge> internal_edges;
  std::vector<uint32_t> initial_stop_offs;
  bool limit_links = false;
  std::vector<uint64_t> link_targets;
  std::vector<uint64_t> link_calls;
};

static DiscoveredRegion DiscoverRegion(Frontend::Decoder* decoder, uint64_t rip, const uint8_t* page_bytes,
                                       uint32_t window_hi, const std::vector<uint32_t>& region_cuts,
                                       bool loop_core_only = false) {
  DiscoveredRegion out {};
  const uint64_t page_base = rip & ~0xfffULL;
  const uint32_t entry_off = uint32_t(rip & 4095);
  uint64_t cut_mask[64] {};
  for (uint32_t c : region_cuts) {
    if (c < 4096) cut_mask[c >> 6] |= 1ULL << (c & 63);
  }

  struct WorkInsn {
    uint32_t off = 0;
    uint8_t len = 0;
    X86Tables::DecodedInst decoded {};
  };
  struct OutEdge {
    uint8_t is_taken = 0;
    uint32_t src_insn_off = 0;
    uint32_t target_off = kRegionNoOff;
    uint64_t target_rip = 0;
    bool is_call = false;
    bool is_computed = false;
    bool is_cut = false;
  };
  struct WorkBlock {
    uint32_t start = 0;
    uint32_t end = 0;
    std::vector<WorkInsn> insns;
    std::vector<OutEdge> outs;
  };
  struct Cand {
    int prio = 0;
    uint32_t dist = 0;
    uint32_t target_off = 0;
    int seq = 0;
  };
  struct EvalResult {
    bool reducible = false;
    bool profitable = false;
    uint32_t merged_literal_exits = 0;
    uint32_t closed_cycles = 0;
    uint32_t join_count = 0;
    uint32_t internal_taken = 0;
    bool is_header[kRegionMaxBlocks] {};
    bool is_join[kRegionMaxBlocks] {};
  };

  auto evaluate = [&](const std::vector<WorkBlock>& blks) -> EvalResult {
    EvalResult er {};
    const size_t N = blks.size();
    if (N == 0 || N > kRegionMaxBlocks) return er;
    auto find_start = [&](uint32_t st) -> int {
      for (size_t i = 0; i < N; ++i) if (blks[i].start == st) return int(i);
      return -1;
    };
    std::vector<std::vector<uint8_t>> succs(N);
    uint8_t in_deg[kRegionMaxBlocks] {};
    std::vector<uint64_t> ext_targets;
    uint32_t call_exits = 0;

    for (size_t bi = 0; bi < N; ++bi) {
      std::vector<uint8_t> taken_succs;
      for (const auto& e : blks[bi].outs) {
        if (e.is_computed) continue;
        if (e.is_call) {
          call_exits++;
          continue;
        }
        int dst = (!e.is_cut && e.target_off != kRegionNoOff) ? find_start(e.target_off) : -1;
        if (dst >= 0) {
          if (e.is_taken) {
            taken_succs.push_back(uint8_t(dst));
            er.internal_taken++;
          } else {
            succs[bi].push_back(uint8_t(dst));
          }
          in_deg[dst]++;
        } else {
          if (std::find(ext_targets.begin(), ext_targets.end(), e.target_rip) == ext_targets.end()) {
            ext_targets.push_back(e.target_rip);
          }
        }
      }
      for (uint8_t dst : taken_succs) succs[bi].push_back(dst);
    }
    er.merged_literal_exits = uint32_t(ext_targets.size()) + call_exits;

    // 3-color DFS from block 0 (fallthroughs ordered before taken branches): verifies all N blocks are
    // reachable and marks every DFS backedge target as a canonical loop-header RegionStop (cuts all cycles
    // on both reducible and irreducible multi-entry CFGs).
    uint8_t color[kRegionMaxBlocks] {};
    uint32_t visited = 0;
    uint32_t cycle_edges = 0;
    std::function<void(uint8_t)> dfs = [&](uint8_t u) {
      color[u] = 1;
      visited++;
      for (uint8_t v : succs[u]) {
        if (color[v] == 1) {
          cycle_edges++;
          er.is_header[v] = true;
        } else if (color[v] == 0) {
          dfs(v);
        }
      }
      color[u] = 2;
    };
    dfs(0);
    if (visited != N) return er; // unreachable block

    uint32_t joins = 0;
    for (size_t i = 0; i < N; ++i) {
      const uint32_t eff_in = uint32_t(in_deg[i]) + (i == 0 ? 1u : 0u);
      er.is_join[i] = eff_in >= 2;
      if (er.is_join[i]) joins++;
    }
    er.reducible = true;
    er.closed_cycles = cycle_edges;
    er.join_count = joins;
    er.profitable = (er.closed_cycles > 0 || (er.internal_taken > 0 && er.join_count > 0));
    return er;
  };

  std::vector<WorkBlock> blocks;
  blocks.reserve(kRegionMaxBlocks);
  std::vector<uint32_t> byte_owner(4096, kRegionNoOff);
  std::vector<bool> visited_start(4096, false);
  std::vector<Cand> worklist;
  uint32_t total_insns = 0;
  int next_seq = 0;

  std::vector<WorkBlock> best_blocks;
  EvalResult best_eval {};

  auto maybe_snapshot = [&]() {
    EvalResult er = evaluate(blocks);
    if (er.reducible && er.profitable) {
      best_blocks = blocks;
      best_eval = er;
    }
  };

  auto find_block_by_start = [&](uint32_t st) -> int {
    for (size_t i = 0; i < blocks.size(); ++i) if (blocks[i].start == st) return int(i);
    return -1;
  };
  auto find_block_owning = [&](uint32_t off) -> int {
    for (size_t i = 0; i < blocks.size(); ++i) {
      if (off >= blocks[i].start && off < blocks[i].end) {
        for (const auto& ins : blocks[i].insns) if (ins.off == off) return int(i);
      }
    }
    return -1;
  };
  auto split_block_at = [&](uint32_t target_off) -> int {
    int bi = find_block_by_start(target_off);
    if (bi >= 0) return bi;
    bi = find_block_owning(target_off);
    if (bi < 0 || blocks.size() >= kRegionMaxBlocks) return -1;
    size_t split_i = 0;
    for (; split_i < blocks[bi].insns.size(); ++split_i) {
      if (blocks[bi].insns[split_i].off == target_off) break;
    }
    if (split_i == 0 || split_i >= blocks[bi].insns.size()) return bi;
    WorkBlock tail;
    tail.start = target_off;
    tail.end = blocks[bi].end;
    tail.insns.assign(blocks[bi].insns.begin() + split_i, blocks[bi].insns.end());
    tail.outs = std::move(blocks[bi].outs);

    blocks[bi].insns.resize(split_i);
    blocks[bi].end = target_off;
    blocks[bi].outs.clear();
    OutEdge ft {};
    ft.is_taken = 0;
    ft.src_insn_off = blocks[bi].insns.back().off;
    ft.target_off = target_off;
    ft.target_rip = page_base + target_off;
    blocks[bi].outs.push_back(ft);

    blocks.push_back(std::move(tail));
    return int(blocks.size() - 1);
  };
  auto enqueue_edge = [&](const OutEdge& e) {
    if (e.is_call || e.is_computed || e.is_cut) return;
    if (e.target_off == kRegionNoOff || e.target_off >= window_hi) return;
    Cand c;
    c.target_off = e.target_off;
    c.seq = next_seq++;
    if (byte_owner[e.target_off] == e.target_off) {
      c.prio = 0; c.dist = 0;
    } else if (e.target_off < e.src_insn_off) {
      c.prio = 1; c.dist = e.src_insn_off - e.target_off;
    } else if (!e.is_taken) {
      c.prio = 2; c.dist = 0;
    } else {
      c.prio = 3; c.dist = e.target_off - e.src_insn_off;
    }
    worklist.push_back(c);
  };

  const char* root_cut = "";
  auto build_block = [&](uint32_t start_off, const char*& out_cut) -> int {
    out_cut = "";
    if (blocks.size() >= kRegionMaxBlocks) { out_cut = "budget_blocks"; return -1; }
    if (total_insns >= kRegionMaxInsns) { out_cut = "budget_insns"; return -1; }
    WorkBlock blk;
    blk.start = start_off;
    blk.end = start_off;
    uint32_t cur = start_off;

    while (true) {
      if (cur == window_hi) {
        if (blk.insns.empty()) { out_cut = "page_boundary"; return -1; }
        OutEdge ft {};
        ft.is_taken = 0; ft.is_cut = true;
        ft.src_insn_off = blk.insns.back().off;
        ft.target_rip = page_base + uint64_t(cur);
        blk.outs.push_back(ft);
        break;
      }
      if (byte_owner[cur] != kRegionNoOff) {
        if (byte_owner[cur] == cur && !blk.insns.empty()) {
          OutEdge ft {};
          ft.is_taken = 0;
          ft.src_insn_off = blk.insns.back().off;
          ft.target_off = cur;
          ft.target_rip = page_base + cur;
          blk.outs.push_back(ft);
          break;
        }
        if (blk.insns.empty()) { out_cut = "overlap"; return -1; }
        OutEdge cut {};
        cut.is_taken = 0; cut.is_cut = true;
        cut.src_insn_off = blk.insns.back().off;
        cut.target_rip = page_base + cur;
        blk.outs.push_back(cut);
        break;
      }
      if (total_insns >= kRegionMaxInsns) {
        if (blk.insns.empty()) { out_cut = "budget_insns"; return -1; }
        OutEdge cut {};
        cut.is_taken = 0; cut.is_cut = true;
        cut.src_insn_off = blk.insns.back().off;
        cut.target_rip = page_base + cur;
        blk.outs.push_back(cut);
        break;
      }

      RegionClassifiedInsn ci = ClassifyRegionInsn(decoder, page_base, page_bytes, window_hi, cur, cut_mask);
      if (!ci.ok) {
        if (blk.insns.empty()) { out_cut = ci.cut_why; return -1; }
        OutEdge cut {};
        cut.is_taken = 0; cut.is_cut = true;
        cut.src_insn_off = blk.insns.back().off;
        cut.target_rip = page_base + cur;
        blk.outs.push_back(cut);
        break;
      }
      bool overlaps = false;
      for (uint32_t b = cur; b < cur + ci.len; ++b) {
        if (byte_owner[b] != kRegionNoOff) { overlaps = true; break; }
      }
      if (overlaps) {
        if (blk.insns.empty()) { out_cut = "overlap"; return -1; }
        OutEdge cut {};
        cut.is_taken = 0; cut.is_cut = true;
        cut.src_insn_off = blk.insns.back().off;
        cut.target_rip = page_base + cur;
        blk.outs.push_back(cut);
        break;
      }

      WorkInsn wi {cur, ci.len, ci.decoded};
      blk.insns.push_back(wi);
      for (uint32_t b = cur; b < cur + ci.len; ++b) byte_owner[b] = cur;
      total_insns++;
      const uint32_t next_off = cur + ci.len;
      blk.end = next_off;

      if (ci.kind == REG_INSN_FALLTHROUGH) {
        cur = next_off;
        continue;
      }
      if (ci.kind == REG_INSN_JMP) {
        OutEdge e {};
        e.is_taken = 1; e.src_insn_off = cur;
        e.target_off = ci.target_off; e.target_rip = ci.target_rip;
        blk.outs.push_back(e);
        break;
      }
      if (ci.kind == REG_INSN_JCC) {
        OutEdge taken {};
        taken.is_taken = 1; taken.src_insn_off = cur;
        taken.target_off = ci.target_off; taken.target_rip = ci.target_rip;
        blk.outs.push_back(taken);

        OutEdge ft {};
        ft.is_taken = 0; ft.src_insn_off = cur;
        ft.target_off = next_off < window_hi ? next_off : kRegionNoOff;
        ft.target_rip = page_base + uint64_t(next_off);
        ft.is_cut = next_off >= window_hi;
        blk.outs.push_back(ft);
        break;
      }
      if (ci.kind == REG_INSN_CALL_DIRECT) {
        OutEdge e {};
        e.is_taken = 1; e.is_call = true; e.src_insn_off = cur;
        e.target_off = ci.target_off; e.target_rip = ci.target_rip;
        blk.outs.push_back(e);
        break;
      }
      if (ci.kind == REG_INSN_COMPUTED) {
        OutEdge e {};
        e.is_taken = 1; e.is_computed = true; e.src_insn_off = cur;
        blk.outs.push_back(e);
        break;
      }
      break;
    }

    blocks.push_back(std::move(blk));
    return int(blocks.size() - 1);
  };

  visited_start[entry_off] = true;
  int root = build_block(entry_off, root_cut);
  if (root < 0) {
    out.decline_reason = std::string("root_cut:") + root_cut;
    return out;
  }
  for (const auto& e : blocks[root].outs) enqueue_edge(e);
  maybe_snapshot();

  auto cand_eff_prio = [&](const Cand& c) -> int {
    if (byte_owner[c.target_off] == c.target_off) return 0;
    if (c.target_off < window_hi && page_bytes[c.target_off] == 0xC3) return 0;
    uint32_t incoming = 0;
    for (const auto& blk : blocks) {
      for (const auto& e : blk.outs) {
        if (!e.is_call && !e.is_computed && !e.is_cut && e.target_off == c.target_off) {
          if (++incoming >= 2) return 0;
        }
      }
    }
    return c.prio;
  };

  while (!worklist.empty()) {
    size_t best_idx = 0;
    int best_prio = cand_eff_prio(worklist[0]);
    for (size_t i = 1; i < worklist.size(); ++i) {
      const auto& a = worklist[i];
      const auto& b = worklist[best_idx];
      const int ap = cand_eff_prio(a);
      if (ap != best_prio ? ap < best_prio : (a.dist != b.dist ? a.dist < b.dist : a.seq < b.seq)) {
        best_idx = i;
        best_prio = ap;
      }
    }
    Cand c = worklist[best_idx];
    worklist.erase(worklist.begin() + best_idx);
    if (find_block_by_start(c.target_off) >= 0) continue;

    if (byte_owner[c.target_off] != kRegionNoOff) {
      if (byte_owner[c.target_off] == c.target_off) {
        if (split_block_at(c.target_off) >= 0) maybe_snapshot();
      }
      continue;
    }
    if (visited_start[c.target_off]) continue;
    visited_start[c.target_off] = true;
    const char* cut = "";
    int bi = build_block(c.target_off, cut);
    if (bi >= 0) {
      for (const auto& e : blocks[bi].outs) enqueue_edge(e);
      maybe_snapshot();
    }
  }

  auto extract_loop_core = [&](const std::vector<WorkBlock>& src, std::vector<WorkBlock>& core_out,
                               EvalResult& core_eval) -> bool {
    const size_t n = src.size();
    if (n <= 1 || n > kRegionMaxBlocks) return false;
    auto find_idx = [&](uint32_t st) -> int {
      for (size_t i = 0; i < n; ++i) if (src[i].start == st) return int(i);
      return -1;
    };
    uint32_t reach[kRegionMaxBlocks] {};
    for (size_t u = 0; u < n; ++u) {
      for (const auto& e : src[u].outs) {
        if (e.is_call || e.is_computed || e.is_cut || e.target_off == kRegionNoOff) continue;
        const int v = find_idx(e.target_off);
        if (v >= 0) reach[u] |= uint32_t(1u << v);
      }
    }
    for (size_t k = 0; k < n; ++k) {
      for (size_t i = 0; i < n; ++i) {
        if ((reach[i] >> k) & 1u) reach[i] |= reach[k];
      }
    }
    uint32_t cycle_mask = 0;
    for (size_t u = 0; u < n; ++u) {
      if ((reach[u] >> u) & 1u) cycle_mask |= uint32_t(1u << u);
    }
    if (cycle_mask == 0) return false;
    std::vector<WorkBlock> cand;
    cand.reserve(n);
    for (size_t u = 0; u < n; ++u) {
      if (u == 0 || ((cycle_mask >> u) & 1u) || (reach[u] & cycle_mask) != 0) {
        cand.push_back(src[u]);
      }
    }
    if (cand.size() >= n) return false;
    EvalResult er = evaluate(cand);
    if (er.reducible && er.profitable) {
      core_out = std::move(cand);
      core_eval = er;
      return true;
    }
    return false;
  };

  EvalResult final_eval = evaluate(blocks);
  std::vector<WorkBlock> B;
  EvalResult chosen_eval {};
  if (final_eval.reducible && final_eval.profitable) {
    B = blocks;
    chosen_eval = final_eval;
  } else if (!best_blocks.empty()) {
    B = best_blocks;
    chosen_eval = best_eval;
  } else if (extract_loop_core(blocks, B, chosen_eval)) {
    // Rescued by trimming post-loop cold blocks.
  } else {
    out.decline_reason = "no_multiblock_gain";
    return out;
  }

  // Record whether a strictly smaller valid loop-core exists (used as a fallback if lowering the full region
  // with cold post-loop tails exceeds the stop bound, block bytes, spill, or literal-exit budget).
  {
    std::vector<WorkBlock> core_B;
    EvalResult core_eval {};
    if (extract_loop_core(B, core_B, core_eval)) {
      if (loop_core_only) {
        B = std::move(core_B);
        chosen_eval = core_eval;
      } else {
        out.has_loop_core_fallback = true;
      }
    }
  }

  // Hot-trace / fallthrough-chain block ordering (keeping Block 0 as `entry_off`):
  // keep in-cycle blocks contiguous along their fallthrough chains, then place cold/non-cycle blocks last.
  {
    const size_t n = B.size();
    if (n > 1) {
      auto find_b = [&](uint32_t st) -> int {
        for (size_t i = 0; i < n; ++i) if (B[i].start == st) return int(i);
        return -1;
      };
      int fall_dst[kRegionMaxBlocks];
      int taken_dst[kRegionMaxBlocks];
      uint32_t reach[kRegionMaxBlocks] {};
      for (size_t u = 0; u < n; ++u) {
        fall_dst[u] = -1;
        taken_dst[u] = -1;
        for (const auto& e : B[u].outs) {
          if (e.is_call || e.is_computed || e.is_cut || e.target_off == kRegionNoOff) continue;
          const int v = find_b(e.target_off);
          if (v < 0) continue;
          reach[u] |= uint32_t(1u << v);
          if (e.is_taken) {
            if (taken_dst[u] < 0) taken_dst[u] = v;
          } else {
            if (fall_dst[u] < 0) fall_dst[u] = v;
          }
        }
      }
      for (size_t k = 0; k < n; ++k) {
        for (size_t i = 0; i < n; ++i) {
          if ((reach[i] >> k) & 1u) reach[i] |= reach[k];
        }
      }
      bool in_cycle[kRegionMaxBlocks] {};
      uint32_t cycle_mask = 0;
      for (size_t u = 0; u < n; ++u) {
        in_cycle[u] = ((reach[u] >> u) & 1u) != 0;
        if (in_cycle[u]) cycle_mask |= uint32_t(1u << u);
      }

      bool placed[kRegionMaxBlocks] {};
      std::vector<size_t> order;
      order.reserve(n);
      auto has_unplaced_fall_pred = [&](int v, bool want_cycle) -> bool {
        for (size_t p = 0; p < n; ++p) {
          if (!placed[p] && in_cycle[p] == want_cycle && fall_dst[p] == v) return true;
        }
        return false;
      };
      auto can_reach_cycle = [&](int v) -> bool {
        return v >= 0 && (in_cycle[v] || (reach[v] & cycle_mask) != 0);
      };
      auto follow_chain = [&](int cur, bool restrict_cycle, bool prefer_cycle_entry) {
        while (cur >= 0 && !placed[cur]) {
          placed[cur] = true;
          order.push_back(size_t(cur));
          const bool stay_in_cycle = restrict_cycle || in_cycle[cur];
          const int f = fall_dst[cur];
          const int t = taken_dst[cur];
          if (f >= 0 && !placed[f] && (!stay_in_cycle || in_cycle[f]) &&
              (!prefer_cycle_entry || can_reach_cycle(f))) {
            cur = f;
          } else if (t >= 0 && !placed[t] && (!stay_in_cycle || in_cycle[t]) &&
                     (!prefer_cycle_entry || can_reach_cycle(t)) &&
                     !has_unplaced_fall_pred(t, in_cycle[t])) {
            cur = t;
          } else {
            break;
          }
          prefer_cycle_entry = false;
        }
      };

      follow_chain(0, in_cycle[0], !in_cycle[0] && cycle_mask != 0);

      std::vector<size_t> by_off(n);
      for (size_t i = 0; i < n; ++i) by_off[i] = i;
      std::sort(by_off.begin(), by_off.end(), [&](size_t a, size_t b) { return B[a].start < B[b].start; });
      for (size_t u : by_off) {
        if (!placed[u] && in_cycle[u]) follow_chain(int(u), true, false);
      }
      for (size_t u : by_off) {
        if (!placed[u]) follow_chain(int(u), false, false);
      }

      if (order.size() == n && order[0] == 0) {
        std::vector<WorkBlock> reordered;
        reordered.reserve(n);
        for (size_t idx : order) reordered.push_back(std::move(B[idx]));
        B = std::move(reordered);
        chosen_eval = evaluate(B);
      }
    }
  }

  // Finalize blocks (Block 0 is guaranteed to be `entry_off` with IsEntryPoint = true).
  const size_t N = B.size();
  auto find_chosen = [&](uint32_t st) -> int {
    for (size_t i = 0; i < N; ++i) if (B[i].start == st) return int(i);
    return -1;
  };

  // If total external literal exits exceed the 8 `svc #LINK` slots, select the hottest 8 slots in priority order
  // and route all colder external literal exits through `FexcSharedDispatchLabel` (0 relocs, 0 link slots).
  if (chosen_eval.merged_literal_exits > kRegionMaxLiteralExits) {
    uint32_t reach[kRegionMaxBlocks] {};
    std::vector<std::vector<uint8_t>> adj(N);
    for (size_t u = 0; u < N; ++u) {
      for (const auto& e : B[u].outs) {
        if (e.is_call || e.is_computed || e.is_cut || e.target_off == kRegionNoOff) continue;
        const int v = find_chosen(e.target_off);
        if (v >= 0) {
          reach[u] |= uint32_t(1u << v);
          adj[u].push_back(uint8_t(v));
        }
      }
    }
    for (size_t k = 0; k < N; ++k) {
      for (size_t i = 0; i < N; ++i) {
        if ((reach[i] >> k) & 1u) reach[i] |= reach[k];
      }
    }
    bool in_cycle[kRegionMaxBlocks] {};
    for (size_t u = 0; u < N; ++u) in_cycle[u] = ((reach[u] >> u) & 1u) != 0;

    uint32_t bfs_dist[kRegionMaxBlocks];
    for (size_t u = 0; u < N; ++u) bfs_dist[u] = UINT32_MAX;
    std::vector<uint8_t> bq;
    bq.push_back(0);
    bfs_dist[0] = 0;
    for (size_t qi = 0; qi < bq.size(); ++qi) {
      const uint8_t u = bq[qi];
      for (uint8_t v : adj[u]) {
        if (bfs_dist[v] == UINT32_MAX) {
          bfs_dist[v] = bfs_dist[u] + 1;
          bq.push_back(v);
        }
      }
    }

    struct ExitCand {
      uint32_t tier;
      uint32_t sub1;
      uint32_t sub2;
      uint32_t bi;
      bool is_call;
      uint64_t key; // target_rip for non-call, Op->PC for call
    };
    std::vector<ExitCand> cands;
    for (size_t bi = 0; bi < N; ++bi) {
      for (const auto& e : B[bi].outs) {
        if (e.is_computed) continue;
        if (e.is_call) {
          cands.push_back({3u, in_cycle[bi] ? 0u : 1u, bfs_dist[bi], uint32_t(bi), true, page_base + e.src_insn_off});
          continue;
        }
        const int dst = (!e.is_cut && e.target_off != kRegionNoOff) ? find_chosen(e.target_off) : -1;
        if (dst >= 0) continue;
        if (!e.is_cut && in_cycle[bi]) {
          // 1) non-is_cut non-call exits from in_cycle blocks (fallthrough before taken)
          cands.push_back({1u, e.is_taken ? 1u : 0u, bfs_dist[bi], uint32_t(bi), false, e.target_rip});
        } else if (!e.is_cut) {
          // 2) non-is_cut non-call exits from non-cycle blocks by BFS hop distance from block 0
          cands.push_back({2u, bfs_dist[bi], e.is_taken ? 1u : 0u, uint32_t(bi), false, e.target_rip});
        } else {
          // 4) is_cut exits
          cands.push_back({4u, in_cycle[bi] ? 0u : 1u, bfs_dist[bi], uint32_t(bi), false, e.target_rip});
        }
      }
    }
    std::stable_sort(cands.begin(), cands.end(), [](const ExitCand& a, const ExitCand& b) {
      if (a.tier != b.tier) return a.tier < b.tier;
      if (a.sub1 != b.sub1) return a.sub1 < b.sub1;
      if (a.sub2 != b.sub2) return a.sub2 < b.sub2;
      return a.bi < b.bi;
    });
    out.limit_links = true;
    for (const auto& c : cands) {
      if (out.link_targets.size() + out.link_calls.size() >= kRegionMaxLiteralExits) break;
      if (c.is_call) {
        if (std::find(out.link_calls.begin(), out.link_calls.end(), c.key) == out.link_calls.end()) {
          out.link_calls.push_back(c.key);
        }
      } else {
        if (std::find(out.link_targets.begin(), out.link_targets.end(), c.key) == out.link_targets.end()) {
          out.link_targets.push_back(c.key);
        }
      }
    }
  }
  uint32_t lo = 4096, hi = 0;
  for (size_t bi = 0; bi < N; ++bi) {
    lo = std::min(lo, B[bi].start);
    hi = std::max(hi, B[bi].end);
    Frontend::Decoder::RegionBlockDesc desc {};
    desc.Entry = page_base + B[bi].start;
    desc.Size = B[bi].end - B[bi].start;
    desc.FirstInst = uint32_t(out.insts.size());
    desc.NumInstructions = uint32_t(B[bi].insns.size());
    desc.IsEntryPoint = (bi == 0);
    for (const auto& ins : B[bi].insns) out.insts.push_back(ins.decoded);
    out.blocks.push_back(desc);

    for (const auto& e : B[bi].outs) {
      if (e.is_call || e.is_computed || e.is_cut || e.target_off == kRegionNoOff) continue;
      if (find_chosen(e.target_off) >= 0) {
        out.internal_edges.push_back({page_base + e.src_insn_off, page_base + e.target_off, e.is_taken});
      }
    }
    if (chosen_eval.is_header[bi]) {
      out.initial_stop_offs.push_back(B[bi].start);
    }
  }
  // Every SETTING_REGION object requires stops_count > 0: on an acyclic diamond (no backedges),
  // mark the first non-entry join block (or block 1) as a canonical RegionStop.
  if (out.initial_stop_offs.empty()) {
    uint32_t pick = B.size() > 1 ? B[1].start : B[0].start;
    for (size_t bi = 1; bi < N; ++bi) {
      if (chosen_eval.is_join[bi]) { pick = B[bi].start; break; }
    }
    out.initial_stop_offs.push_back(pick);
  }

  if (lo > entry_off || entry_off >= hi || hi > window_hi || hi - lo == 0) {
    out.decline_reason = "invalid_span";
    return out;
  }
  out.ok = true;
  out.span_lo = lo;
  out.span_hi = hi;
  out.closed_cycles = chosen_eval.closed_cycles;
  out.join_count = chosen_eval.join_count;
  out.internal_taken = chosen_eval.internal_taken;
  return out;
}

struct StopBoundResult {
  bool ok = false;
  bool acyclic = false;
  uint32_t max_words = 0;
  uint32_t argmax_off = 0;
  std::vector<uint32_t> best_next; // indexed by word index (off / 4), kRegionNoOff if sink/stop
  std::vector<uint32_t> dp;        // indexed by word index (off / 4), longest distance to sink/stop
};

// Verify native CFG acyclicity (with edges severed at RegionStops and external exits) and compute exact
// longest-path-to-sink in retired native words from every word in [4, tail_off).
static StopBoundResult AnalyzeRegionStopBound(const std::vector<uint8_t>& code, uint32_t tail_off,
                                              const std::vector<FexcRegionStop>& stops,
                                              const std::vector<uint32_t>& dispatch_exits,
                                              const std::vector<std::pair<uint32_t, uint32_t>>& probe_branches) {
  StopBoundResult res {};
  if (tail_off < 8 || tail_off > code.size() || (tail_off & 3) != 0) return res;
  const uint32_t nwords = tail_off / 4;
  std::vector<uint8_t> is_stop(nwords, 0);
  std::vector<uint8_t> is_dispatch(nwords, 0);
  std::vector<uint32_t> probe_ret(nwords, kRegionNoOff);

  for (const auto& s : stops) {
    if ((s.native_offset & 3) != 0 || s.native_offset <= 4 || s.native_offset >= tail_off) return res;
    if (is_stop[s.native_offset / 4]) return res; // duplicate stop
    is_stop[s.native_offset / 4] = 1;
  }
  for (uint32_t o : dispatch_exits) {
    if ((o & 3) != 0 || o < 4 || o >= tail_off) return res;
    is_dispatch[o / 4] = 1;
  }
  for (auto [o, _] : probe_branches) {
    if ((o & 3) != 0 || o < 8 || o >= tail_off) return res;
    // Preceding word is `adr x0, <Back>`.
    uint32_t pw = 0;
    std::memcpy(&pw, code.data() + o - 4, 4);
    if ((pw & 0x9f000000u) != 0x10000000u) return res;
    const uint32_t immlo = (pw >> 29) & 3u;
    const uint32_t immhi = (pw >> 5) & 0x7ffffu;
    const int32_t simm = int32_t((immhi << 2 | immlo) << 11) >> 11;
    const int64_t back = int64_t(o - 4) + int64_t(simm);
    if (back < 4 || back >= int64_t(tail_off) || (back & 3) != 0) return res;
    probe_ret[o / 4] = uint32_t(back / 4);
  }

  // Decode outgoing edges (succ_word, edge_weight_words) for words in [4, tail_off).
  // Note: FEX's `Align(alignof(JITCodeTail))` may place a single unreachable 0x00000000 padding word at tail_off - 4.
  struct Edge { uint32_t to; uint32_t wt; };
  std::vector<std::array<Edge, 2>> adj(nwords);
  std::vector<uint8_t> deg(nwords, 0);
  std::vector<uint8_t> is_sink(nwords, 0);
  std::vector<uint8_t> invalid_word(nwords, 0);

  for (uint32_t i = 1; i < nwords; ++i) {
    const uint32_t off = i * 4;
    uint32_t w = 0;
    std::memcpy(&w, code.data() + off, 4);
    auto add = [&](int64_t target_off, uint32_t wt) -> bool {
      if (target_off < 4 || target_off >= int64_t(tail_off) || (target_off & 3) != 0) return false;
      adj[i][deg[i]++] = {uint32_t(target_off / 4), wt};
      return true;
    };
    if (is_dispatch[i]) {
      if (is_stop[i]) return res;
      is_sink[i] = 1;
      continue;
    }
    if (probe_ret[i] != kRegionNoOff) {
      if (is_stop[i]) return res;
      adj[i][deg[i]++] = {probe_ret[i], 12}; // shared probe thunk + branch back
      continue;
    }
    if ((w & 0xffe0001fu) == 0xd4200000u) { // brk #imm
      if (is_stop[i]) return res;
      is_sink[i] = 1;
      continue;
    }
    if (w == (0xd4000001u | (uint32_t(FEXC_SVC_LINK) << 5))) { // svc #LINK
      if (is_stop[i]) return res;
      is_sink[i] = 1;
      continue;
    }
    if ((w & 0xffe0001fu) == 0xd4000001u) { // other svc (never a RegionStop)
      if (is_stop[i]) return res;
      if (!add(int64_t(off) + 4, 1)) invalid_word[i] = 1;
      continue;
    }
    if ((w & 0xfc000000u) == 0x14000000u) { // b imm26
      const int64_t imm = int64_t(int32_t(w << 6) >> 6) * 4;
      if (!add(int64_t(off) + imm, 1)) invalid_word[i] = 1;
      continue;
    }
    if ((w & 0xff000010u) == 0x54000000u || (w & 0x7e000000u) == 0x34000000u) { // b.cond / cbz / cbnz
      const int64_t imm = int64_t(int32_t((w >> 5) << 13) >> 13) * 4;
      if (!add(int64_t(off) + 4, 1) || !add(int64_t(off) + imm, 1)) invalid_word[i] = 1;
      continue;
    }
    if ((w & 0x7e000000u) == 0x36000000u) { // tbz / tbnz
      const int64_t imm = int64_t(int32_t((w >> 5) << 18) >> 18) * 4;
      if (!add(int64_t(off) + 4, 1) || !add(int64_t(off) + imm, 1)) invalid_word[i] = 1;
      continue;
    }
    if (w == 0) {
      invalid_word[i] = 1; // alignment padding or invalid udf #0
      continue;
    }
    if (i + 1 < nwords) {
      adj[i][deg[i]++] = {i + 1, 1};
    } else {
      invalid_word[i] = 1;
    }
  }

  // BFS reachability from entry (+4 = word 1): every reachable word must be valid, and every RegionStop must be reachable.
  std::vector<uint8_t> reachable(nwords, 0);
  std::vector<uint32_t> q;
  q.push_back(1);
  reachable[1] = 1;
  for (size_t qi = 0; qi < q.size(); ++qi) {
    const uint32_t u = q[qi];
    if (invalid_word[u]) return res;
    for (uint8_t k = 0; k < deg[u]; ++k) {
      const uint32_t v = adj[u][k].to;
      if (!reachable[v]) {
        reachable[v] = 1;
        q.push_back(v);
      }
    }
  }
  for (const auto& s : stops) {
    if (!reachable[s.native_offset / 4]) return res;
  }

  // DFS over reachable words to check acyclicity and compute DP longest path to sink/stop.
  // Edges INTO a stop/sink node terminate with edge weight (never recurse into a stop node),
  // while starting from a stop node itself measures the full distance until the next stop/sink.
  std::vector<uint8_t> color(nwords, 0);
  std::vector<uint32_t> dp(nwords, 0);
  res.best_next.assign(nwords, kRegionNoOff);
  bool acyclic = true;

  std::function<uint32_t(uint32_t)> solve = [&](uint32_t u) -> uint32_t {
    if (is_sink[u]) return 0;
    if (color[u] == 2) return dp[u];
    if (color[u] == 1) { acyclic = false; return 0; }
    color[u] = 1;
    uint32_t best = 0;
    uint32_t bnext = kRegionNoOff;
    for (uint8_t k = 0; k < deg[u]; ++k) {
      const auto [v, wt] = adj[u][k];
      uint32_t cand = wt;
      if (!is_stop[v] && !is_sink[v]) {
        cand += solve(v);
        if (!acyclic) return 0;
      }
      if (cand > best) {
        best = cand;
        bnext = (!is_stop[v] && !is_sink[v]) ? v : kRegionNoOff;
      }
    }
    color[u] = 2;
    dp[u] = best;
    res.best_next[u] = bnext;
    return best;
  };

  uint32_t max_w = 0, argmax = 4;
  for (uint32_t i = 1; i < nwords && acyclic; ++i) {
    if (!reachable[i]) continue;
    uint32_t d = solve(i);
    if (d > max_w) { max_w = d; argmax = i * 4; }
  }
  res.ok = true;
  res.acyclic = acyclic;
  res.max_words = max_w;
  res.argmax_off = argmax;
  res.dp = std::move(dp);
  return res;
}

// Tier 3b: pick up to max_k (<= kFexcMaxRegionPins = 10) hottest in-cycle YMM registers to pin in top FPR temp
// registers v{16-K}..v15 across internal branches and loop backedges of a Variant C loop region.
// - Skips acyclic regions (`dr.closed_cycles == 0`) to eliminate needless `ldr q` / `str q` prologue/epilogue
//   spills on cross-page loop fragments and diamonds.
// - Prioritizes 256-bit in-cycle YMM registers, then fills remaining slots with 128-bit VEX-written in-cycle
//   registers (unless already zeroed in a non-cycle preheader `B0`, where CFG dataflow elides stores with 0 ops).
static void PlanRegionPinnedAVXHigh(const DiscoveredRegion& dr, uint8_t max_k) {
  fexc_region_pin_count = 0;
  std::memset(fexc_region_xmm_to_pin, -1, sizeof(fexc_region_xmm_to_pin));
  if (max_k == 0 || dr.closed_cycles == 0 || dr.blocks.empty()) return;

  const size_t N = dr.blocks.size();
  // Mid-block stop splits can grow `dr.blocks.size()` beyond `kRegionMaxBlocks` (32) up to 32 + 8 = 40.
  if (N > 64) return;
  std::vector<uint64_t> reach(N, 0);
  for (const auto& e : dr.internal_edges) {
    int u = -1, v = -1;
    for (size_t bi = 0; bi < N; ++bi) {
      if (u < 0 && e.src_pc >= dr.blocks[bi].Entry && e.src_pc < dr.blocks[bi].Entry + dr.blocks[bi].Size) u = int(bi);
      if (v < 0 && e.target_rip == dr.blocks[bi].Entry) v = int(bi);
    }
    if (u >= 0 && v >= 0) reach[u] |= uint64_t(1ULL << v);
  }
  for (size_t k = 0; k < N; ++k) {
    for (size_t i = 0; i < N; ++i) {
      if ((reach[i] >> k) & 1ULL) reach[i] |= reach[k];
    }
  }
  std::vector<uint8_t> in_cycle(N, 0);
  for (size_t bi = 0; bi < N; ++bi) in_cycle[bi] = ((reach[bi] >> bi) & 1ULL) != 0 ? 1 : 0;

  uint32_t uses256[16] {};
  uint32_t writes128[16] {};
  bool written[16] {};
  bool written256_any[16] {};
  bool preheader_zero128[16] {};
  bool has_fp = false;

  auto reg_of = [](const FEXCore::X86Tables::DecodedOperand& o) -> int {
    if (!o.IsGPR()) return -1;
    auto g = o.Data.GPR.GPR;
    if (g >= FEXCore::X86State::REG_XMM_0 && g <= FEXCore::X86State::REG_XMM_15)
      return int(g - FEXCore::X86State::REG_XMM_0);
    return -1;
  };

  for (size_t bi = 0; bi < N; ++bi) {
    const auto& blk = dr.blocks[bi];
    const bool cyc = in_cycle[bi];
    const bool is_preheader = (bi == 0 && !cyc);
    for (uint32_t ii = 0; ii < blk.NumInstructions; ++ii) {
      const auto& d = dr.insts[blk.FirstInst + ii];
      if (d.FexcMap != FEXC_MAP_VEX) {
        const uint8_t M = d.FexcMap, Op = d.OPRaw;
        if ((M >= FEXC_MAP_TWO && M <= FEXC_MAP_TWO_F3 &&
             (Op == 0x2A || (Op >= 0x2C && Op <= 0x2F) || (Op >= 0x51 && Op <= 0x53) ||
              (Op >= 0x58 && Op <= 0x5F) || Op == 0x7C || Op == 0x7D || Op == 0xC2 || Op == 0xD0 || Op == 0xE6)) ||
            (M == FEXC_MAP_0F3A && ((Op >= 0x08 && Op <= 0x0B) || Op == 0x40 || Op == 0x41))) {
          has_fp = true;
        }
        continue;
      }
      const uint8_t map = d.FexcVex & 3;
      const uint8_t pp = (d.FexcVex >> 2) & 3;
      const bool L = (d.FexcVex & 16) != 0;
      const uint8_t vop = d.FexcVexOp;
      if (map == 1 && pp == 0 && vop == 0x77) return; // vzeroupper/vzeroall: skip pinning
      if ((map == 1 && (vop == 0x2A || (vop >= 0x2C && vop <= 0x2F) ||
                        (vop >= 0x51 && vop <= 0x53) || (vop >= 0x58 && vop <= 0x5F) ||
                        vop == 0x7C || vop == 0x7D || vop == 0xC2 || vop == 0xD0 || vop == 0xE6)) ||
          (map == 2 && (vop == 0x13 || (vop >= 0x96 && vop <= 0xBF))) ||
          (map == 3 && ((vop >= 0x08 && vop <= 0x0B) || vop == 0x1D || vop == 0x40 || vop == 0x41))) {
        has_fp = true;
      }
      const bool is_non_writing_vex =
        (map == 1 && (vop == 0x2E || vop == 0x2F)) ||                          // VCOMIS* / VUCOMIS*
        (map == 2 && pp == 1 && (vop == 0x0E || vop == 0x0F || vop == 0x17)) || // VTESTP* / VPTEST
        (map == 3 && pp == 1 && (vop == 0x61 || vop == 0x63));                 // VPCMP*STRI
      const bool is_gather = (map == 2 && pp == 1 && vop >= 0x90 && vop <= 0x93);
      const bool touches_hi = L || (map == 3 && (vop == 0x18 || vop == 0x19 || vop == 0x38 || vop == 0x39));
      if (!is_non_writing_vex) {
        if (int r = reg_of(d.Dest); r >= 0) {
          written[r] = true; // both 128-bit (zeroing) and 256-bit VEX write avx_high[r]
          if (L) written256_any[r] = true;
          if (cyc) {
            if (touches_hi) uses256[r] += 2;
            else writes128[r] += 1;
          } else if (is_preheader && !L && !touches_hi) {
            preheader_zero128[r] = true;
          }
        }
      }
      // VPCMPESTRM (VEX.66.0F3A 60) and VPCMPISTRM (VEX.66.0F3A 62) implicitly write XMM0 (zeroing YMM0[255:128]).
      if (map == 3 && pp == 1 && (vop == 0x60 || vop == 0x62)) {
        written[0] = true;
        if (cyc) writes128[0] += 1;
        else if (is_preheader) preheader_zero128[0] = true;
      }
      if (is_gather) {
        if (int r = reg_of(d.Src[1]); r >= 0) {
          written[r] = true;
          if (cyc) {
            if (touches_hi) uses256[r] += 1;
            else writes128[r] += 1;
          }
        }
      }
      if (cyc && touches_hi) {
        for (int s = 0; s < 3; ++s) {
          if (int r = reg_of(d.Src[s]); r >= 0) uses256[r] += 1;
          if (d.Src[s].IsSIB() || d.Src[s].IsSIBRelocation()) {
            auto idx = d.Src[s].Data.SIB.Index;
            if (idx >= FEXCore::X86State::REG_XMM_0 && idx <= FEXCore::X86State::REG_XMM_15)
              uses256[idx - FEXCore::X86State::REG_XMM_0] += 1;
          }
        }
      }
    }
  }

  uint8_t order[16];
  uint8_t nc = 0;
  for (uint8_t r = 0; r < 16; ++r) {
    if (uses256[r] > 0) {
      order[nc++] = r;
    } else if (writes128[r] > 0 && !(preheader_zero128[r] && !written256_any[r])) {
      order[nc++] = r;
    }
  }
  if (nc == 0) return;
  // Check FP trap modes only when the region has both VEX pin candidates and FP ops (avoids polluting fexc_args_read).
  if (has_fp && (fexc_simd_unmasked != 0 || (fexc_no_afp && fexc_accurate))) return;
  auto is_extra_slot_profitable = [&](uint8_t r) {
    // Beyond 6 pinned slots (leaving < 8 dynamic FPRs in x64::RAFPR), only pin 256-bit read-only constants
    // (0 epilogue stores) or multi-use 256-bit in-cycle registers (e.g. read+write accumulators, uses256 >= 3).
    return uses256[r] > 0 && (!written[r] || uses256[r] >= 3);
  };
  std::sort(order, order + nc, [&](uint8_t a, uint8_t b) {
    const bool a256 = uses256[a] > 0, b256 = uses256[b] > 0;
    if (a256 != b256) return a256;
    if (a256) {
      const bool ap = is_extra_slot_profitable(a), bp = is_extra_slot_profitable(b);
      if (ap != bp) return ap;
      if (uses256[a] != uses256[b]) return uses256[a] > uses256[b];
      if (written[a] != written[b]) return !written[a];
      return a < b;
    }
    if (writes128[a] != writes128[b]) return writes128[a] > writes128[b];
    return a < b;
  });
  uint8_t k = std::min<uint8_t>(nc, std::min<uint8_t>(max_k, kFexcMaxRegionPins));
  while (k > 6 && !is_extra_slot_profitable(order[k - 1])) --k;
  fexc_region_pin_count = k;
  for (uint8_t i = 0; i < k; ++i) {
    const uint8_t r = order[i];
    fexc_region_pin_xmm[i] = r;
    fexc_region_pin_ro[i] = !written[r];
    fexc_region_xmm_to_pin[r] = int8_t(i);
  }
}

// Merge writable pinned avx_high host registers into every fault/stub/FMA site and every RegionStop AVXHIGHMAP.
static void AugmentRegionPinnedAvxHighMaps() {
  if (fexc_region_pin_count == 0) return;
  uint8_t pinned[16];
  std::memset(pinned, 0xFF, 16);
  bool any_rw = false;
  for (uint8_t k = 0; k < fexc_region_pin_count; ++k) {
    if (!fexc_region_pin_ro[k]) {
      pinned[fexc_region_pin_xmm[k]] = uint8_t(16 - fexc_region_pin_count + k);
      any_rw = true;
    }
  }
  if (!any_rw) return;

  std::unordered_set<uint32_t> seen;
  for (auto& m : Cap.avx_high_maps) {
    for (int r = 0; r < 16; ++r) {
      if (pinned[r] != 0xFF) m.reg[r] = pinned[r];
    }
    seen.insert(m.insn_native_offset);
  }
  auto add_if_missing = [&](uint32_t insn_off, uint32_t guest_off) {
    if (insn_off == FEXC_NONE32 || (insn_off & 3u) != 0) return;
    if (!seen.insert(insn_off).second) return;
    FexcAvxHighMapInfo m {};
    m.insn_native_offset = insn_off;
    m.guest_offset = guest_off;
    std::memcpy(m.reg, pinned, 16);
    Cap.avx_high_maps.push_back(m);
  };
  for (const auto& s : Cap.sites) {
    if (s.kind == FEXC_SITE_X87MAP || s.kind == FEXC_SITE_AVXHIGHMAP) continue;
    add_if_missing(s.insn_native_offset, s.guest_offset);
  }
  for (const auto& st : Cap.region_stops) {
    add_if_missing(st.native_offset, st.guest_offset);
  }
}
} // namespace

// One compile of `size` guest bytes at `rip` under the configured setup `s` (ResetGlobals has run; ParseArgs, CheckWindow,
// Prepare and Configure passed). `rep` collects the outputs instead of stdout/--out/--object (set only by --serve).
static int CompileRequest(const Setup& s, uint64_t rip, const uint8_t* data, size_t size, Reply* rep) {
  const Settings& st = s.st;
  const uint64_t bitness = s.bitness;
  const bool slice1 = s.slice1;
  const auto& table = FeatureTable();
  const HostFeatures& hf = s.hf;
  const auto& configs = s.configs;
  Ctx* kc = s.kc;
  auto* thread = kc->thread;
  fexc_no_afp = !hf.SupportsAFP;   // (AFP fallback chunk 3a: what the shim keys DAZ and FTZ on)
  // AFP accurate plan 1: the host sends both only without AFP (accurate mode on an AFP host changes no request).
  if (s.accurate && hf.SupportsAFP) return Fail("--accurate needs --feature afp=0 (a host with AFP is exact already)");
  {
    // Code segment as a flat user CS (same setup FEX's CodeSizeValidation uses).
    auto* gdt = kc->gdt;
    auto& state = thread->CurrentFrame->State;
    state.segment_arrays[Core::CPUState::SEGMENT_ARRAY_INDEX_GDT] = &gdt[0];
    state.segment_arrays[Core::CPUState::SEGMENT_ARRAY_INDEX_LDT] = &gdt[0];
    state.cs_idx = Core::CPUState::DEFAULT_USER_CS << 3;
    auto* g = Core::CPUState::GetSegmentFromIndex(state, state.cs_idx);
    Core::CPUState::SetGDTBase(g, 0);
    Core::CPUState::SetGDTLimit(g, 0xFFFFF);
    state.cs_cached = Core::CPUState::CalculateGDTBase(*g);
    g->L = bitness == 64; g->D = bitness != 64;
  }
  uint32_t region_lo = 0, region_hi = 0, region_max_words = 0;
  std::string region_decline;
  LookaheadCtx = {};
  LookaheadCtx.decoder = kc->lookahead_decoder.get();
  LookaheadCtx.page_base = rip & ~0xfffULL;
  LookaheadCtx.bits64 = bitness == 64;
  if (!s.region_cuts.empty()) {
    LookaheadCtx.has_cuts = true;
    for (uint32_t c : s.region_cuts) {
      if (c < 4096) LookaheadCtx.cut_mask[c >> 6] |= 1ULL << (c & 63);
    }
  }
  struct LookaheadGuard { ~LookaheadGuard() { LookaheadCtx = {}; } } lookahead_guard;
  if (st.region) {
    auto* impl = static_cast<Context::ContextImpl*>(kc->ctx.get());
    for (int core_attempt = 0; core_attempt < 2; ++core_attempt) {
      DiscoveredRegion dr = DiscoverRegion(thread->FrontendDecoder.get(), rip, data, uint32_t(size), s.region_cuts,
                                           core_attempt == 1);
      if (!dr.ok) {
        region_decline = dr.decline_reason;
        break;
      }
      region_lo = dr.span_lo;
      region_hi = dr.span_hi;
      std::vector<uint32_t> stop_offs = dr.initial_stop_offs;
      const uint64_t page_base = rip & ~0xfffULL;
      region_decline.clear();
      uint8_t pin_max_k = kFexcMaxRegionPins;
      int stop_splits = 0;
      for (int pass = 0; pass < 16; ++pass) {
        const Window w = W; const uint64_t extent = Extent; const uint32_t read = fexc_args_read;
        ResetGlobals();
        W = w; Extent = extent; fexc_args_read = read;
        Arm(s);
        fexc_no_afp = !hf.SupportsAFP;
        fexc_region = true;
        fexc_region_cut = false;
        fexc_ext_conds = 0;
        fexc_ext_stop = -1;
        for (const auto& e : dr.internal_edges) fexc_region_edges.insert(e);
        for (uint32_t so : stop_offs) fexc_region_stop_guest_offs.insert(so);
        fexc_region_limit_links = dr.limit_links;
        for (uint64_t t : dr.link_targets) fexc_region_link_targets.insert(t);
        for (uint64_t c : dr.link_calls) fexc_region_link_calls.insert(c);
        fexc_x87_run = fexc_x87_run_entry = FEXC_RUN_CLOSED;
        PlanRegionPinnedAVXHigh(dr, pin_max_k);

        thread->FrontendDecoder->SetupDecodedRegion(
          rip, page_base + region_lo, page_base + region_hi, true,
          dr.insts.data(), dr.insts.size(), dr.blocks.data(), dr.blocks.size());
        int blocks = 0, links = 0;
        (void)Attempt(impl, thread, rip, 0, false, blocks, links);
        thread->CPUBackend->ClearRelocations();
        impl->GetLatest()->Reset();

        if (!Cap.fired || fexc_region_cut) { region_decline = "region_lowering_cut"; break; }
        if (Cap.spill_bytes != 0) {
          if (fexc_region_pin_count > 0) {
            pin_max_k = (fexc_region_pin_count > 2) ? uint8_t(fexc_region_pin_count - 2) : 0;
            continue;
          }
          region_decline = "spill";
          break;
        }
        if (Cap.code.size() > kRegionMaxBlockBytes) { region_decline = "exceeds_max_block_bytes"; break; }
        if (Cap.dispatch_exits.size() > 1) { region_decline = "too_many_dispatch_exits"; break; }
        if (Cap.region_stops.empty()) { region_decline = "no_region_stops"; break; }

        uint32_t tail_off = 0;
        if (Cap.code.size() < 8) { region_decline = "bad_layout"; break; }
        std::memcpy(&tail_off, Cap.code.data(), 4);
        if (tail_off < 8 || tail_off > Cap.code.size()) { region_decline = "bad_layout"; break; }

        int lit_exits = 0;
        for (size_t o = 4; o + 4 <= tail_off; o += 4) {
          uint32_t word; std::memcpy(&word, Cap.code.data() + o, 4);
          lit_exits += word == (0xd4000001u | uint32_t(FEXC_SVC_LINK) << 5);
        }
        if (lit_exits > int(kRegionMaxLiteralExits)) { region_decline = "too_many_literal_exits"; break; }

        std::sort(Cap.region_stops.begin(), Cap.region_stops.end(),
                  [](const FexcRegionStop& a, const FexcRegionStop& b) { return a.native_offset < b.native_offset; });

        StopBoundResult sb = AnalyzeRegionStopBound(Cap.code, tail_off, Cap.region_stops, Cap.dispatch_exits, Cap.probe_branches);
        if (sb.ok && sb.acyclic && sb.max_words <= kRegionMaxWordsToSink) {
          AugmentRegionPinnedAvxHighMaps();
          region_max_words = sb.max_words;
          Extent = std::max<uint64_t>(Extent, region_hi);
          region_decline.clear();
          break;
        }
        if (stop_splits < 8 && sb.ok && sb.acyclic && sb.max_words > kRegionMaxWordsToSink) {
          ++stop_splits;
          // Trace longest path and insert an extra canonical stop on the interior guest block closest to midpoint,
          // or split an oversized block mid-block at the instruction boundary closest to weighted midpoint.
          std::vector<uint32_t> path_offs;
          uint32_t cur = sb.argmax_off / 4;
          while (cur != kRegionNoOff && cur < sb.best_next.size() && path_offs.size() <= sb.max_words + 1) {
            path_offs.push_back(cur * 4);
            cur = sb.best_next[cur];
          }
          const size_t target_step = path_offs.size() / 2;
          uint32_t best_blk_off = kRegionNoOff;
          size_t best_dist = SIZE_MAX;
          auto already_stop = [&](uint32_t goff) {
            return std::find(stop_offs.begin(), stop_offs.end(), goff) != stop_offs.end();
          };
          auto owner_goff = [&](uint32_t noff) -> uint32_t {
            uint32_t goff = kRegionNoOff;
            for (const auto& p : Cap.pcs) {
              if (p.second <= noff) goff = uint32_t(p.first);
              else break;
            }
            return goff;
          };
          size_t start_bi = SIZE_MAX;
          if (!path_offs.empty()) {
            const uint32_t sgoff = owner_goff(path_offs[0]);
            if (sgoff != kRegionNoOff) {
              for (size_t bi = 0; bi < dr.blocks.size(); ++bi) {
                const uint32_t bstart = uint32_t(dr.blocks[bi].Entry - page_base);
                const uint32_t bend = bstart + uint32_t(dr.blocks[bi].Size);
                if (sgoff >= bstart && sgoff < bend) { start_bi = bi; break; }
              }
            }
          }
          for (size_t step = 0; step < path_offs.size(); ++step) {
            const uint32_t goff = owner_goff(path_offs[step]);
            if (goff == kRegionNoOff) continue;
            // Find owning discovered block (skipping `start_bi`, whose block-start precedes `argmax_off` and cannot shorten the path).
            for (size_t bi = 0; bi < dr.blocks.size(); ++bi) {
              const uint32_t bstart = uint32_t(dr.blocks[bi].Entry - page_base);
              const uint32_t bend = bstart + uint32_t(dr.blocks[bi].Size);
              if (goff >= bstart && goff < bend) {
                if (bi != start_bi && !already_stop(bstart)) {
                  const size_t dist = step > target_step ? step - target_step : target_step - step;
                  if (dist < best_dist) { best_dist = dist; best_blk_off = bstart; }
                }
                break;
              }
            }
          }
          if (best_blk_off != kRegionNoOff) {
            stop_offs.push_back(best_blk_off);
            continue;
          }
          // Mid-block stop split: find the interior instruction boundary on `path_offs` closest to `sb.max_words / 2`.
          const uint32_t half_w = sb.max_words / 2;
          std::vector<uint8_t> on_path(sb.dp.size(), 0);
          std::vector<uint32_t> cum_w(sb.dp.size(), 0);
          for (uint32_t noff : path_offs) {
            const uint32_t wi = noff / 4;
            if (wi < on_path.size()) {
              on_path[wi] = 1;
              cum_w[wi] = sb.max_words - sb.dp[wi];
            }
          }
          size_t best_bi = SIZE_MAX;
          uint32_t best_split_idx = 0;
          uint32_t best_goff = kRegionNoOff;
          uint32_t best_diff = UINT32_MAX;
          for (size_t bi = 0; bi < dr.blocks.size(); ++bi) {
            const auto& blk = dr.blocks[bi];
            for (uint32_t si = 1; si < blk.NumInstructions; ++si) {
              const uint32_t goff = uint32_t(dr.insts[blk.FirstInst + si].PC - page_base);
              if (already_stop(goff)) continue;
              for (const auto& p : Cap.pcs) {
                if (uint32_t(p.first) != goff) continue;
                const uint32_t wi = uint32_t(p.second) / 4;
                if (wi < on_path.size() && on_path[wi]) {
                  const uint32_t w = cum_w[wi];
                  const uint32_t diff = w > half_w ? w - half_w : half_w - w;
                  if (diff < best_diff) {
                    best_diff = diff;
                    best_bi = bi;
                    best_split_idx = si;
                    best_goff = goff;
                  }
                }
              }
            }
          }
          if (best_bi != SIZE_MAX) {
            const auto orig = dr.blocks[best_bi];
            const uint64_t split_pc = dr.insts[orig.FirstInst + best_split_idx].PC;
            const uint32_t head_size = uint32_t(split_pc - orig.Entry);
            Frontend::Decoder::RegionBlockDesc tail {};
            tail.Entry = split_pc;
            tail.Size = orig.Size - head_size;
            tail.FirstInst = orig.FirstInst + best_split_idx;
            tail.NumInstructions = orig.NumInstructions - best_split_idx;
            tail.IsEntryPoint = false;
            dr.blocks[best_bi].Size = head_size;
            dr.blocks[best_bi].NumInstructions = best_split_idx;
            dr.blocks.insert(dr.blocks.begin() + best_bi + 1, tail);
            dr.internal_edges.push_back({dr.insts[orig.FirstInst + best_split_idx - 1].PC, split_pc, 0});
            stop_offs.push_back(best_goff);
            continue;
          }
        }
        region_decline = !sb.ok ? "invalid_stop_layout" : (!sb.acyclic ? "unstopped_cycle" : "stop_bound_exceeded");
        break;
      }
      fexc_region = false;
      if (region_decline.empty()) break;
      const bool retry_core =
        core_attempt == 0 && dr.has_loop_core_fallback &&
        (region_decline == "stop_bound_exceeded" || region_decline == "spill" ||
         region_decline == "exceeds_max_block_bytes" || region_decline == "too_many_literal_exits");
      if (!retry_core) break;
    }
    if (!region_decline.empty()) {
      Cap.fired = false;
      Json j;
      j.open('{');
      j.kv("status", "declined").kv("reason", region_decline);
      j.end_obj();
      Emit(j, rep, s.out);
      return 1;
    }
  } else {
    // FEX's CompileBlock without its caches: the block is never entered into the context's lookup cache (which would answer
    // a later request at this RIP with this block), its relocations are cleared and its code buffer is emptied (the hook
    // has copied the code), so the context holds nothing of this request afterwards.
    auto* impl = static_cast<Context::ContextImpl*>(kc->ctx.get());
    const uint64_t max = st.max_insts > 0 ? uint64_t(st.max_insts) : 0;
    // Extended blocks: compiled again with fewer conditional branches per unit while a cut or early end fell
    // inside a non-final decoded block (fexc_ext_stop) or the unit has more literal exits than the resident's link points
    // (4, crates/abi MAX_LINK_POINTS). Each attempt has fewer, so this ends; 0 is the plain block. The guest bytes read
    // (Extent) and gating arguments read accumulate over the attempts (a discarded one's up to its IR: Attempt).
    // An attempt that will be compiled again stops before the backend (Attempt); one that reaches it is still checked on its
    // code, by its `svc #FEXC_SVC_LINK` words as before (a data word with that value counts too, as it always did).
    for (int ext = st.ext_conds;;) {
      fexc_ext_conds = ext; fexc_ext_stop = -1;
      thread->FrontendDecoder->SetupDecodeInstructionsAtEntry(thread, rip, max);
      // (32-bit code under an identity with x87 runs: a run may be open at the unit's entry; shim/fexc_hook.h. The two
      // arguments are read as gating arguments, FexcArg: every 32-bit answer depends on them, and says so in args_read.)
      fexc_x87_run = fexc_x87_run_entry = fexc_bits32 && fexc_slice1 && !FexcX87Exact() && uint64_t(fexc_x87_unmasked) == 0 ? FEXC_RUN_UNKNOWN : FEXC_RUN_CLOSED;
      int blocks = 0, links = 0;
      const bool compiled = Attempt(impl, thread, rip, max, ext > 1, blocks, links);
      if (!fexc_bits32 && fexc_x87_run != FEXC_RUN_CLOSED) std::abort();   // a hard check: an x87 run left open at the unit's end (shim/fexc_hook.h)
      thread->CPUBackend->ClearRelocations();
      impl->GetLatest()->Reset();
      if (fexc_x87_hold_missing && !fexc_x87_hold_all) {
        // M2 task 4 (shim/fexc_hook.h): an x87 form with a fault point after its floating-point op that the hold list lacks:
        // the same unit again with every x87 instruction held.
        const Window w = W; const uint64_t extent = Extent; const uint32_t read = fexc_args_read;
        ResetGlobals();
        W = w; Extent = extent; fexc_args_read = read;
        Arm(s);
        fexc_no_afp = !hf.SupportsAFP;
        fexc_x87_hold_all = true;
        continue;
      }
      if (ext <= 1) break;   // (1 keeps one decoded block: the plain block)
      if (compiled) {
        blocks = int(Cap.blocks.size());
        links = 0;
        for (size_t o = 4; o + 4 <= Cap.code.size(); o += 4) {
          uint32_t w; std::memcpy(&w, Cap.code.data() + o, 4);
          links += w == (0xd4000001u | uint32_t(FEXC_SVC_LINK) << 5);
        }
      }
      // The decoded blocks to keep: through the one that ended early, or one fewer.
      const int keep = fexc_ext_stop >= 0 && fexc_ext_stop + 1 < blocks ? fexc_ext_stop + 1 : links > 4 ? blocks - 1 : 0;
      if (keep <= 0) break;
      ext = std::max(1, std::min(keep, ext - 1));
      const Window w = W; const uint64_t extent = Extent; const uint32_t read = fexc_args_read;
      ResetGlobals();
      W = w; Extent = extent; fexc_args_read = read;
      Arm(s);
      // (ResetGlobals cleared it and Arm does not set it: before M2 task 4 a retried unit was compiled as for a host with AFP
      // on a host without one: no NaN or DE fix-up for its x87 ops, no software flush under DAZ or FTZ alone.)
      fexc_no_afp = !hf.SupportsAFP;
    }
    fexc_ext_conds = 0;
    // (shim/fexc_hook.h) With every x87 instruction held no fault point can lack its hold: a hard failure, not unheld code.
    if (fexc_x87_hold_missing) return Fail("an x87 fault point after a floating-point op without a hold, with every x87 instruction held", 3);
  }

  // ---- describe
  // The report: always for the CLI; from --serve only with --report. Otherwise the server sends what the host reads: nothing
  // for an object, `guest.end` (and the status) for no code. The object, extent and args_read do not depend on it.
  const bool report = !rep || ServeReport;
  // --serve leaves the hex dumps out (input bytes, each instruction's, the code): its caller has the bytes, the object has the
  // code, and dumping them was most of a request's fixed cost.
  const bool dumps = !rep;
  Json j;
  j.open('{');
  if (report) {
    j.kv("format", "natemu-fexc-v2");
    j.obj("producer").kv("tool", "fexc").kv("fex_commit", "48d71752e2a363d5535181f803b0b0e9666c1825").kv("host", "macos-arm64-native").end_obj();
    j.obj("input");
    if (dumps) j.kv("bytes_hex", Hex(data, size));
    j.kv("size", size).kv("rip", Hex64(rip)).kv("bitness", bitness);
    if (st.max_insts > 0) j.kv("max_instructions", st.max_insts); else j.null("max_instructions");
    j.end_obj();
    j.obj("settings").kv("profile", st.profile).kv("block_cutting", slice1 ? "allowlist" : "none")
     .kv("exits", slice1 ? "dispatcher_gate" : "linked").kv("tso", st.tso).kv("multiblock", st.multiblock).kv("dense_pc_table", st.dense_pc).kv("end_marker", st.end_marker)
     .kv("fresh_context_per_request", true);   // (a kept context holds nothing of earlier requests: see the compile above)
    if (st.region) j.kv("region", true);
    if (!configs.empty()) {   // only when given: output without --config is unchanged
      j.obj("config");
      for (auto& c : configs) j.kv(c.first.c_str(), c.second);
      j.end_obj();
    }
    j.end_obj();
    j.obj("features").kv("profile", "old-producer-compat+m4").kv("required_by_settings_profile", slice1 ? "flagm" : "none").kv("dcache_line_log2", uint64_t(st.dcache_line_log2));
    j.obj("host_features");
    for (auto& f : table) j.kv(f.name, f.get(hf));
    j.end_obj().end_obj();
  }

  if (!Cap.fired) {
    j.kv("status", "no_code").kv("error", fexc_cut.reason ? "no native code: the first instruction is outside the profile's allowlist or could not be fetched"
                                                          : "FEX produced no native code (first instruction could not be dispatched)");
    if (fexc_cut.reason) {
      j.obj("guest").kv("instructions_translated", 0).kv("bytes_translated", 0);
      CutJson(j);
      j.end_obj();
    }
    if (st.region) {
      j.obj("region").kv("span_lo", region_lo).kv("span_hi", region_hi).kv("guest_bytes", region_hi - region_lo)
       .kv("max_words_to_stop", region_max_words);
      j.arr("stops");
      for (auto& rs : Cap.region_stops) j.elem_obj().kv("native_offset", rs.native_offset).kv("guest_offset", rs.guest_offset).end_obj();
      j.end_arr().end_obj();
    }
    j.arr("diagnostics"); for (auto& d : Diagnostics) { j.sep(); j.s += '"' + Json::esc(d) + '"'; } j.end_arr();
    j.end_obj();
    Emit(j, rep, s.out);
    return 1;
  }

  const uint64_t guest_base = st.region ? (rip & ~0xfffULL) : rip;
  JoinSites(guest_base);
  std::string end_reason_str;   // guest.end.reason, also recorded in the binary object
  {
    const auto by_native = [](const FexcSiteInfo& a, const FexcSiteInfo& b) { return a.native_offset < b.native_offset; };
    if (!std::is_sorted(Cap.sites.begin(), Cap.sites.end(), by_native)) std::stable_sort(Cap.sites.begin(), Cap.sites.end(), by_native);
  }
  const auto& c = Cap.code;
  uint32_t tail_off = 0; std::memcpy(&tail_off, c.data(), 4);
  CPU::CPUBackend::JITCodeTail tail {};
  const bool layout_ok = c.size() >= sizeof(uint32_t) && tail_off + sizeof(tail) <= c.size();
  if (layout_ok) std::memcpy(&tail, c.data() + tail_off, sizeof tail);

  // Relocation slots hold process-specific host pointers (dispatcher entry) or guest RIPs.
  // The code is exported with literal slots zeroed; the emitted values are listed per relocation.
  static std::vector<uint8_t> code;   // (kept: no allocation per request once it has held the largest)
  code.assign(c.begin(), c.end());
  for (auto& r : Cap.relocs) {
    using T = CPU::RelocationTypes;
    const uint64_t off = r.Header.Offset;
    if ((r.Header.Type == T::RELOC_NAMED_SYMBOL_LITERAL || r.Header.Type == T::RELOC_GUEST_RIP_LITERAL ||
         r.Header.Type == T::RELOC_GUEST_PATCHABLE_RIP_LITERAL) && off + 8 <= code.size())
      std::memset(code.data() + off, 0, 8);
  }
  // layout
  uint64_t marker = UINT64_MAX;
  for (size_t o = 4; o + 4 <= (layout_ok ? tail_off : c.size()); o += 4) {
    uint32_t w; std::memcpy(&w, c.data() + o, 4);
    if (w == 0x0000420f) { marker = o; break; } // udf #0x420f
  }
  // Why translation stopped (guest.end; its reason is also in the object).
  std::string end_detail;
  const uint64_t end_rip = st.region ? (guest_base + region_hi) : (rip + Cap.info.TotalLength);
  {
    const auto& lb = Cap.blocks.back();
    std::string& reason = end_reason_str;
    std::string& detail = end_detail;
    // FEX appends a placeholder "instruction" (no table entry) for whatever stopped the decode.
    if (st.region) {
      reason = "block_ending_instruction"; detail = "region";
    }
    else if (fexc_cut.reason) {
      reason = CutReasonName(); detail = CutDetail();
    }
    else if (Cap.info.TotalInstructions < Cap.insts.size()) {
      const auto& stop = Cap.insts[Cap.info.TotalInstructions];
      const bool no_table = stop.name == "?";
      if (no_table && lb.status == int(Frontend::Decoder::DecodedBlockStatus::NOEXEC_INST) && !InWindow(end_rip, 1)) {
        reason = "end_of_input"; detail = "the next instruction lies outside the supplied bytes";
      } else if (no_table && lb.status != int(Frontend::Decoder::DecodedBlockStatus::SUCCESS)) {
        reason = StatusName(lb.status); detail = "at " + Hex64(stop.pc);
      } else {
        reason = "dispatch_failure"; detail = "instruction " + std::to_string(Cap.info.TotalInstructions) + " (" + stop.name + ") could not be translated by FEX's OpDispatcher";
      }
    }
    else if (lb.status != int(Frontend::Decoder::DecodedBlockStatus::SUCCESS)) { reason = StatusName(lb.status); }
    else if (!Cap.insts.empty() && (Cap.insts.back().block_end || Cap.insts.back().sets_rip)) { reason = "block_ending_instruction"; detail = Cap.insts.back().name; }
    else if (st.max_insts > 0 && Cap.info.TotalInstructions >= uint64_t(st.max_insts)) reason = "max_instructions";
    else if (Cap.info.TotalInstructions >= uint64_t(Config::Get_MAXINST())) { reason = "fex_instruction_limit"; detail = "FEX's per-block default (MAXINST)"; }
    else if (!InWindow(end_rip, 1)) { reason = "end_of_input"; detail = "last instruction ends at the end of the supplied bytes"; }
    else reason = "other"; // e.g. dispatcher-requested block end (system/exception instruction) or FEX's own limit
  }
  const auto end_json = [&] {
    j.obj("end").kv("rip", Hex64(end_rip)).kv("reason", end_reason_str).kv("detail", end_detail);
    if (fexc_cut.reason && fexc_cut.reason != FEXC_CUT_STRING) j.kv("cut_opcode_map", int(fexc_cut.map)).kv("cut_opcode", int(fexc_cut.opcode)).kv("cut_fex_name", fexc_cut.name);
    j.end_obj();
  };

  j.kv("status", Cap.info.TotalInstructions ? "ok" : "no_instructions_translated");
  if (!report) {
    if (!Cap.info.TotalInstructions) { j.obj("guest"); end_json(); j.end_obj(); }
  } else {
    j.obj("code");
    j.arr("relocations");
    for (auto& r : Cap.relocs) {
      using T = CPU::RelocationTypes;
      uint64_t off = r.Header.Offset;
      j.elem_obj().kv("offset", off);
      auto literal = [&](const char* kind) {
        uint64_t v = 0; if (off + 8 <= c.size()) std::memcpy(&v, c.data() + off, 8);
        j.kv("kind", kind).kv("size", 8).kv("emitted_value", Hex64(v));
      };
      switch (r.Header.Type) {
      case T::RELOC_NAMED_SYMBOL_LITERAL:
        literal("named_symbol_literal");
        j.kv("symbol", r.NamedSymbolLiteral.Symbol == CPU::RelocNamedSymbolLiteral::NamedSymbol::SYMBOL_LITERAL_EXITFUNCTION_LINKER
                         ? "exit_function_linker" : "unknown");
        j.kv("meaning", "host address of FEX's dispatcher block-linker; the resident runtime supplies its own");
        break;
      case T::RELOC_GUEST_RIP_LITERAL: literal("guest_rip_literal"); j.kv("guest_rip", Hex64(r.GuestRIP.GuestRIP)); break;
      case T::RELOC_GUEST_PATCHABLE_RIP_LITERAL:
        literal("guest_patchable_rip_literal"); j.kv("site_address", Hex64(r.GuestPatchableData.SiteAddress)).kv("value_size", int(r.GuestPatchableData.ValueSize)); break;
      case T::RELOC_GUEST_RIP_MOVE:
        j.kv("kind", "guest_rip_move").kv("register", int(r.GuestRIP.RegisterIndex)).kv("guest_rip", Hex64(r.GuestRIP.GuestRIP)).null("size");
        break;
      case T::RELOC_NAMED_THUNK_MOVE: j.kv("kind", "named_thunk_move").kv("register", int(r.NamedThunkMove.RegisterIndex)).null("size"); break;
      case T::RELOC_GUEST_PATCHABLE_DATA_MOVE: j.kv("kind", "guest_patchable_data_move").kv("register", int(r.GuestPatchableData.RegisterIndex)).null("size"); break;
      case T::RELOC_GUEST_PATCHABLE_RIP_MOVE: j.kv("kind", "guest_patchable_rip_move").kv("register", int(r.GuestPatchableData.RegisterIndex)).null("size"); break;
      case T::RELOC_GUEST_PATCHABLE_CRC_MOVE: j.kv("kind", "guest_patchable_crc_move").kv("register", int(r.GuestPatchableData.RegisterIndex)).null("size"); break;
      default: j.kv("kind", "unknown").kv("type", uint64_t(r.Header.Type)); break;
      }
      j.end_obj();
    }
    for (auto o : Cap.dispatch_exits)
      j.elem_obj().kv("offset", uint64_t(o)).kv("kind", "dispatch_branch").null("size")
       .kv("meaning", "placeholder `b .`: the resident relocates it to its dispatcher when it places the block").end_obj();
    for (auto [o, k] : Cap.probe_branches)
      j.elem_obj().kv("offset", uint64_t(o)).kv("kind", "probe_branch").kv("probe", uint64_t(k)).null("size")
       .kv("meaning", "placeholder `b .`: the resident points it at its shared probe when it places the block").end_obj();
    j.end_arr();
    // (relocations written inside "code" object after we know zeroed bytes; hex goes last)
    j.kv("size", code.size());
    j.kv("alignment", 16);
    j.obj("layout");
    j.obj("header").kv("offset", 0).kv("size", 4).kv("note", "JITCodeHeader: u32 offset to tail");
    j.end_obj();
    j.arr("entries");
    for (auto& p : Cap.prologues) {
      uint64_t native = 0;
      for (auto& g : Cap.pcs) if (g.first == p.first) { native = g.second; break; }
      j.elem_obj().kv("guest_offset", p.first).kv("entry_native_offset", native).kv("body_native_offset", p.second)
       .kv("note", "[entry, body) is the entry prologue (slice1: the stop `bl` to the pad)").end_obj();
    }
    j.end_arr();
    j.kv("spill_bytes", Cap.spill_bytes); // the entry prologue subtracts this from sp; ResetStack restores it
    if (marker != UINT64_MAX) j.kv("end_marker_offset", marker).kv("end_marker", "udf #0x420f"); else j.null("end_marker_offset");
    if (layout_ok) {
      j.obj("tail").kv("offset", tail_off).kv("size", sizeof(tail)).kv("rip", Hex64(tail.RIP)).kv("guest_size", tail.GuestSize)
       .kv("single_inst", bool(tail.SingleInst)).kv("rip_entry_count", uint64_t(tail.NumberOfRIPEntries))
       .kv("rip_entries_offset", tail_off + tail.OffsetToRIPEntries).kv("note", "JITCodeTail then FEX-encoded (vl64) PC entries; both are runtime-recovery data of FEX's own format").end_obj();
      j.kv("code_region_begin", 4).kv("code_region_end", tail_off);
    } else {
      j.null("tail");
    }
    j.end_obj(); // layout
    if (dumps) {
      j.kv("hex", Hex(code.data(), code.size()));
      j.kv("hex_note", "relocation literal slots are zeroed; emitted values are in relocations[]");
    }
    j.end_obj(); // code

    j.obj("state_abi").kv("state_register", "x28").kv("state_struct", "FEXCore::Core::CpuStateFrame");
    j.arr("static_registers_gpr_order_rax_rcx_rdx_rbx_rsp_rbp_rsi_rdi_r8_to_r15_then_pf_af");
    for (auto g : Cap.sra_gpr) { j.sep(); j.s += std::to_string(g); }
    j.end_arr();
    j.arr("static_registers_xmm0_up");
    for (auto g : Cap.sra_fpr) { j.sep(); j.s += std::to_string(g); }
    j.end_arr();
  #define OFF(n, expr) j.kv(n, uint64_t(offsetof(Core::CpuStateFrame, expr)))
    j.obj("state_offsets");
    OFF("rip", State.rip); OFF("gregs", State.gregs); OFF("xmm", State.xmm); OFF("flags", State.flags); OFF("pf_raw", State.pf_raw);
    OFF("af_raw", State.af_raw); OFF("mxcsr", State.mxcsr); OFF("fs_cached", State.fs_cached); OFF("gs_cached", State.gs_cached);
    OFF("pointers", Pointers); OFF("exit_function_linker", Pointers.ExitFunctionLinker); OFF("dispatcher_loop_top", Pointers.DispatcherLoopTop);
    if (slice1) j.kv("natemu_pre_nzcv_register", 25); // x25: incoming NZCV for nzcv=saved sites (`mrs x25, nzcv` at the instruction start)
    j.end_obj();
    // External references that are not relocations: helper/dispatch pointers loaded from the state frame.
    j.arr("state_pointer_loads");
    {
      const uint64_t pb = offsetof(Core::CpuStateFrame, Pointers), pe = pb + sizeof(Core::JITPointers);
      struct Named { const char* n; uint64_t o; };
  #define P(f) {#f, offsetof(Core::CpuStateFrame, Pointers.f)}
      const Named named[] = {P(PrintValue), P(PrintVectorValue), P(PrintMsgValue), P(ThreadRemoveCodeEntryFromJIT), P(CPUIDObj), P(CPUIDFunction),
        P(XCRFunction), P(SyscallHandlerObj), P(SyscallHandlerFunc), P(ExitFunctionLink), P(MonoBackpatcherWrite), P(LUDIV), P(LDIV),
        P(RDRANDFallback), P(ThunkCallbackRet), P(ExitFunctionEC), P(DispatcherLoopTop), P(DispatcherLoopTopFillSRA), P(ExitFunctionLinker),
        P(ThreadStopHandlerSpillSRA), P(ThreadPauseHandlerSpillSRA), P(GuestSignal_SIGILL), P(GuestSignal_SIGTRAP), P(GuestSignal_SIGSEGV),
        P(SignalReturnHandler), P(SignalReturnHandlerRT), P(L2Pointer), P(LUDIVHandler), P(LDIVHandler), P(F64SinHandler), P(F64CosHandler),
        P(F64TanHandler), P(F64F2XM1Handler), P(F64ScaleHandler), P(F64AtanHandler), P(F64FYL2XHandler), P(F64FYL2XP1Handler), P(F64FPREMHandler),
        P(F64FPREM1Handler)};
      const size_t end = layout_ok ? tail_off : c.size();
      for (size_t o = 4; o + 4 <= end; o += 4) {
        uint32_t w; std::memcpy(&w, c.data() + o, 4);
        if ((w & 0xFFC00000u) != 0xF9400000u || ((w >> 5) & 31) != 28) continue; // ldr Xt, [x28, #imm]
        uint64_t off = uint64_t((w >> 10) & 0xFFF) * 8;
        if (off < pb || off >= pe) continue;
        const char* nm = nullptr;
        for (auto& n : named) if (n.o == off) nm = n.n;
        j.elem_obj().kv("native_offset", o).kv("state_offset", off).kv("dest_register", int(w & 31));
        if (nm) j.kv("pointer", nm); else j.kv("pointer", "indexed_table_entry (fallback handlers / vector constants / telemetry)");
        j.end_obj();
      }
    }
    j.end_arr().end_obj();

    j.obj("guest");
    j.kv("instructions_translated", Cap.info.TotalInstructions).kv("bytes_translated", Cap.info.TotalLength)
     .kv("decoded_start", Hex64(Cap.info.DecodedStart)).kv("decoded_length", Cap.info.DecodedLength);
    j.arr("blocks");
    for (auto& b : Cap.blocks)
      j.elem_obj().kv("entry", Hex64(b.entry)).kv("size", b.size).kv("instructions", b.count).kv("status", StatusName(b.status)).kv("is_entry_point", b.entry_point).end_obj();
    j.end_arr();
    j.arr("instructions");
    uint64_t idx = 0;
    for (auto& i : Cap.insts) {
      j.elem_obj().kv("translated", idx++ < Cap.info.TotalInstructions).kv("rip", Hex64(i.pc)).kv("offset", i.pc - guest_base).kv("size", i.size).kv("name", i.name).kv("ends_block", i.block_end).kv("sets_rip", i.sets_rip);
      if (dumps && InWindow(i.pc, i.size)) j.kv("bytes_hex", Hex(W.bytes + (i.pc - W.base), i.size));
      j.end_obj();
    }
    j.end_arr();
    end_json();
    j.end_obj(); // guest

    j.obj("pc_table").kv("density", st.dense_pc ? "every_guest_instruction" : "fex_default_instructions_that_can_fault_or_have_side_effects")
     .kv("note", "FEX's DebugData.GuestOpcodes: guest offset from block RIP -> native offset from code start, in emission order; an entry marks the native instruction where the guest instruction's translation begins");
    j.arr("entries");
    for (auto& p : Cap.pcs) {
      j.elem_obj().kv("guest_offset", p.first).kv("native_offset", p.second);
      int cf = CfInverted(p.first, p.second);
      if (cf < 0) j.null("cf_inverted"); else j.kv("cf_inverted", cf != 0);
      j.end_obj();
    }
    j.end_arr().end_obj();
    j.arr("subblocks");
    for (auto& s : Cap.subblocks) j.elem_obj().kv("native_offset", s.first).kv("size", s.second).end_obj();
    j.end_arr();

    // Access sites: every native instruction FEX emitted for a guest memory access, recorded at emission.
    // M2 task 4 (shim/fexc_hook.h): the x87 stack state at the fault points of an instruction, where the code did not write it.
    j.arr("x87_maps");
    for (auto& m : Cap.x87_maps) {
      j.elem_obj().kv("insn_native_offset", m.insn_native_offset).kv("guest_offset", m.guest_offset).kv("top", int(m.top)).kv("tags", int(m.tags));
      j.arr("regs"); for (uint8_t r : m.reg) { j.sep(); j.s += std::to_string(r); } j.end_arr();
      j.end_obj();
    }
    j.end_arr();
    j.arr("avx_high_maps");
    for (auto& m : Cap.avx_high_maps) {
      j.elem_obj().kv("insn_native_offset", m.insn_native_offset).kv("guest_offset", m.guest_offset);
      j.arr("regs"); for (uint8_t r : m.reg) { j.sep(); j.s += std::to_string(r); } j.end_arr();
      j.end_obj();
    }
    j.end_arr();
    j.arr("sites");
    for (auto& s : Cap.sites) {
      j.elem_obj().kv("native_offset", s.native_offset).kv("guest_offset", s.guest_offset);
      if (s.guest_offset2 != FEXC_NONE32) j.kv("guest_offset2", s.guest_offset2); else j.null("guest_offset2");
      if (const uint32_t m = MmioRecord(s, guest_base)) j.kv("mmio", m);   // M3
      j.kv("insn_native_offset", s.insn_native_offset).kv("ir_op", s.ir_op).kv("kind", KindName[s.kind]).kv("width", int(s.width))
       .kv("intent", s.intent ? "write" : "read").kv("rmw", RmwName[s.rmw]).kv("segment", s.segment == 4 ? "fs" : s.segment == 5 ? "gs" : s.segment ? "ss" : "ds")
       .kv("base_reg", int(s.base_reg));
      if (s.index_reg != 0xff) j.kv("index_reg", int(s.index_reg)); else j.null("index_reg");
      j.kv("extend", ExtendName[s.extend]).kv("shift", int(s.shift)).kv("imm", s.imm);
      j.arr("data_regs"); j.sep(); j.s += std::to_string(s.data_reg[0]);
      if (s.kind == FEXC_SITE_LOAD_PAIR || s.kind == FEXC_SITE_STORE_PAIR || s.kind == FEXC_SITE_PUSH_PAIR || s.kind == FEXC_SITE_POP_PAIR ||
          s.kind == FEXC_SITE_SWAP || s.kind == FEXC_SITE_ATOMIC) { j.sep(); j.s += std::to_string(s.data_reg[1]); }
      j.end_arr();
      j.kv("data_class", s.data_class ? "fpr" : "gpr").kv("writeback", WritebackName[s.writeback]).kv("writeback_delta", int(s.writeback_delta))
       .kv("ordering", OrderingName[s.ordering]).kv("nzcv", s.nzcv ? "saved" : "pstate").kv("cf_inverted", bool(s.cf_inverted))
       .kv("flags_written_before_site", bool(s.flags_written_before))
       .kv("completed_effects", s.completed_effects ? "unverified" : "none").kv("located", bool(s.located));
      if (slice1) {
        if (s.access_native_offset != FEXC_NONE32) j.kv("access_native_offset", s.access_native_offset); else j.null("access_native_offset");
      }
      const Capture::Inst* in = nullptr;
      for (auto& i : Cap.insts) if (i.pc - guest_base == s.guest_offset) { if (i.mem.present) in = &i; break; }
      if (in && (s.kind == FEXC_SITE_LOAD || s.kind == FEXC_SITE_STORE || s.kind == FEXC_SITE_SWAP || s.kind == FEXC_SITE_ATOMIC)) {
        const auto* m = &in->mem;
        j.obj("x86").kv("rip_relative", m->rip_relative).kv("base", m->base).kv("index", m->index).kv("scale", m->scale).kv("disp", m->disp);
        if (in->seg) j.kv("segment_override", in->seg == 4 ? "fs" : in->seg == 5 ? "gs" : in->seg == 6 ? "es" : in->seg == 1 ? "cs" : in->seg == 2 ? "ss" : "ds"); else j.null("segment_override");
        j.end_obj();
      } else j.null("x86");
      j.end_obj();
    }
    j.end_arr();

    j.obj("recovery");
    j.kv("per_access", "present: sites[] (native offset, guest instruction, kind, width, intent, address registers and offset form, segment, writeback, data registers)");
    if (slice1) {
      j.kv("flag_location_at_site", "nzcv=pstate (PSTATE) or nzcv=saved (in register state_abi.state_offsets.natemu_pre_nzcv_register, saved at the instruction start), with cf_inverted at the guest instruction start");
      j.kv("guest_state_at_fault", "present (precision patches 2-5): at each site with completed_effects=none, static registers, PF/AF and NZCV (per nzcv) hold the state before the site's guest instruction; checked on the code by verify_precision.py. Guard sites (brk stubs): the check of every indirect branch target (base_reg = target register, #GP(0)); no address guard (E3: hardware faults are classified at their access site; the selected EL0 guest-state frame alias remains accessible as a documented deviation); split sites: a store wider than 1 byte (read-modify-write included) crossing a 4 KiB page (the runtime completes it all-or-nothing and resumes after access_native_offset). Same state at a stub as at its access; checked by verify_precision.py");
      j.kv("committed_effects", "completed_effects=none per site (unverified if the recorder saw an earlier store site or an unsaved NZCV write in the instruction)");
    } else {
      j.kv("flag_location_at_site", "nzcv=pstate with cf_inverted at the guest instruction start, plus flags_written_before_site; the saved copy (nzcv=saved) is absent until the precision patches");
      j.kv("guest_state_at_fault", "absent: not guaranteed (no precision patches yet: flag elimination, static-register hoisting, push/pop fusion and the address guard are unmodified)");
      j.kv("committed_effects", "unverified: completed_effects=unverified on every site");
    }
    j.kv("pc_table", st.dense_pc ? "present_dense" : "present_sparse");
    j.kv("static_register_map", "present").kv("flag_representation", "NZCV in PSTATE with carry inverted per cf_inverted; PF/AF in x26/x27 (see state_abi)");
    j.kv("spill_bytes", "present: code.layout.spill_bytes");
    j.kv("note", slice1 ? "Sites are recorded from the final IR after register allocation, so each is exact for the emitted code. Profile slice1 adds the precision patches, block cutting, single-gate exits, branch-target and split stubs."
                         : "Sites are recorded from the final IR after register allocation, so each is exact for the emitted code. What is still absent is the guarantee that guest state at a site equals the state before its guest instruction (slice-1 chunk S1b), the address guard and split-store check, and block cutting/exits (S1c).");
    j.end_obj();
    if (st.region) {
      j.obj("region").kv("span_lo", region_lo).kv("span_hi", region_hi).kv("guest_bytes", region_hi - region_lo)
       .kv("max_words_to_stop", region_max_words);
      j.arr("stops");
      for (auto& rs : Cap.region_stops) j.elem_obj().kv("native_offset", rs.native_offset).kv("guest_offset", rs.guest_offset).end_obj();
      j.end_arr().end_obj();
    }
    j.arr("diagnostics");
    for (auto& d : Diagnostics) { j.sep(); j.s += '"' + Json::esc(d) + '"'; }
    j.end_arr();
  }
  j.end_obj();

  Emit(j, rep, s.out);

  // Binary object (crates/abi/src/code_object.rs): header, code with zeroed relocation slots, then the tables.
  // Only for a successful compile (status ok): nothing is written for a block without translated instructions.
  if ((rep || !s.object.empty()) && layout_ok && !Cap.prologues.empty() && Cap.info.TotalInstructions) {
    std::vector<uint8_t> file;
    auto& f = rep ? rep->object : file;   // --serve: built in the reply (whose buffer the server reuses)
    f.assign(128, 0);
    auto put = [&](size_t at, uint64_t v, int n) { for (int i = 0; i < n; ++i) f[at + i] = uint8_t(v >> (8 * i)); };
    auto pad = [&](size_t a) { while (f.size() % a) f.push_back(0); };
    auto push = [&](uint64_t v, int n) { for (int i = 0; i < n; ++i) f.push_back(uint8_t(v >> (8 * i))); };
    memcpy(f.data(), "NFXOBJ\0\x01", 8);
    put(8, bitness == 32 ? 8 : 6, 4); put(12, 128, 4); put(20, bitness, 4); put(24, rip, 8);
    put(32, st.region ? (region_hi - region_lo) : Cap.info.TotalLength, 4); put(36, Cap.info.TotalInstructions, 4);
    put(40, f.size(), 4); put(44, code.size(), 4);
    put(48, Cap.prologues[0].second, 4); put(52, marker == UINT64_MAX ? 0xFFFFFFFFull : marker, 4);
    put(56, tail_off, 4); put(60, Cap.spill_bytes, 4);
    f.insert(f.end(), code.begin(), code.end());
    pad(8);
    // The site table: the access sites and stubs, and each x87 map as a record of kind X87MAP at its instruction's native
    // offset + 1 (no word is there: found by that key alone): TOP and the tag byte in guest_offset2, the eight host registers
    // in imm (registers 0..3) and base_reg, index_reg, extend, shift (4..7).
    static std::vector<FexcSiteInfo> rows;   // (kept, as `code`)
    rows.assign(Cap.sites.begin(), Cap.sites.end());
    for (auto& m : Cap.x87_maps) {
      FexcSiteInfo s {};
      s.native_offset = m.insn_native_offset | 1; s.guest_offset = m.guest_offset; s.guest_offset2 = uint32_t(m.top) | uint32_t(m.tags) << 8;
      s.insn_native_offset = m.insn_native_offset; s.kind = FEXC_SITE_X87MAP; s.located = 1;
      s.imm = int32_t(uint32_t(m.reg[0]) | uint32_t(m.reg[1]) << 8 | uint32_t(m.reg[2]) << 16 | uint32_t(m.reg[3]) << 24);
      s.base_reg = m.reg[4]; s.index_reg = m.reg[5]; s.extend = m.reg[6]; s.shift = m.reg[7];
      s.access_native_offset = FEXC_NONE32; s.ir_op = "x87map";
      rows.push_back(s);
    }
    for (auto& m : Cap.avx_high_maps) {
      FexcSiteInfo s {};
      s.native_offset = m.insn_native_offset | 2; s.guest_offset = m.guest_offset;
      s.guest_offset2 = uint32_t(m.reg[0]) | uint32_t(m.reg[1]) << 8 | uint32_t(m.reg[2]) << 16 | uint32_t(m.reg[3]) << 24;
      s.insn_native_offset = m.insn_native_offset; s.kind = FEXC_SITE_AVXHIGHMAP; s.located = 1;
      s.imm = int32_t(uint32_t(m.reg[4]) | uint32_t(m.reg[5]) << 8 | uint32_t(m.reg[6]) << 16 | uint32_t(m.reg[7]) << 24);
      s.width = m.reg[8]; s.intent = m.reg[9]; s.rmw = m.reg[10]; s.segment = m.reg[11];
      s.base_reg = m.reg[12]; s.index_reg = m.reg[13]; s.extend = m.reg[14]; s.shift = m.reg[15];
      s.access_native_offset = FEXC_NONE32; s.ir_op = "avxhighmap";
      rows.push_back(s);
    }
    if (!Cap.x87_maps.empty() || !Cap.avx_high_maps.empty())   // (Cap.sites is sorted already: only the maps can be out of order)
      std::stable_sort(rows.begin(), rows.end(), [](const FexcSiteInfo& a, const FexcSiteInfo& b) { return a.native_offset < b.native_offset; });
    put(64, f.size(), 4); put(68, rows.size(), 4);
    // Fixed-size records written in place (a push_back per byte was most of the writer's time).
    const auto put32 = [](uint8_t* p, uint32_t v) { std::memcpy(p, &v, 4); };
    size_t at = f.size();
    f.resize(at + rows.size() * 40);
    for (auto& s : rows) {
      uint8_t* p = f.data() + at; at += 40;
      const bool stub = s.kind == FEXC_SITE_SEGMENT || s.kind == FEXC_SITE_GUARD || s.kind == FEXC_SITE_SPLIT || s.kind == FEXC_SITE_ALIGN || s.kind == FEXC_SITE_STACK;   // a stub's guest_offset2 is its access site
      const uint32_t mmio = stub || s.kind == FEXC_SITE_X87MAP || s.kind == FEXC_SITE_AVXHIGHMAP || s.guest_offset2 == FEXC_GATHER_ELEMENT || s.guest_offset2 == FEXC_MASKMOV_ELEMENT ? 0 : MmioRecord(s, guest_base);
      put32(p, s.native_offset); put32(p + 4, s.guest_offset); put32(p + 8, stub ? s.access_native_offset : mmio ? mmio : s.guest_offset2);
      put32(p + 12, s.insn_native_offset); put32(p + 16, uint32_t(s.imm));
      const uint8_t b[20] = {s.kind, s.width, s.intent, s.rmw, s.segment, s.base_reg, s.index_reg, s.extend, s.shift, s.writeback,
                             uint8_t(s.writeback_delta), s.data_reg[0], s.data_reg[1], s.data_class, s.nzcv, s.cf_inverted,
                             s.flags_written_before, s.ordering, s.completed_effects, s.located};
      std::memcpy(p + 20, b, 20);
    }
    pad(8);
    // Object version 6 (32-bit: 8): words 72 and 76 hold stops_offset / stops_count for SETTING_REGION objects (0 otherwise).
    if (st.region && !Cap.region_stops.empty()) {
      put(72, f.size(), 4); put(76, Cap.region_stops.size(), 4);
      for (auto& rs : Cap.region_stops) { push(rs.native_offset, 4); push(rs.guest_offset, 4); }
      pad(8);
    }
    put(80, f.size(), 4); put(84, Cap.relocs.size() + Cap.dispatch_exits.size() + Cap.probe_branches.size(), 4);
    for (auto& r : Cap.relocs) {
      using T = CPU::RelocationTypes;
      uint8_t kind = 255, reg = 0, size = 0; uint64_t value = 0;
      switch (r.Header.Type) {
      case T::RELOC_NAMED_SYMBOL_LITERAL: kind = 2; size = 8; break;
      case T::RELOC_GUEST_RIP_LITERAL: kind = 1; size = 8; value = r.GuestRIP.GuestRIP; break;
      case T::RELOC_GUEST_RIP_MOVE: kind = 3; reg = r.GuestRIP.RegisterIndex; value = r.GuestRIP.GuestRIP; break;
      default: break;
      }
      push(r.Header.Offset, 4); push(kind, 1); push(reg, 1); push(size, 1); push(0, 1); push(value, 8);
    }
    for (auto o : Cap.dispatch_exits) { push(o, 4); push(4, 1); push(0, 1); push(0, 1); push(0, 1); push(0, 8); }   // dispatch_branch
    for (auto [o, k] : Cap.probe_branches) { push(o, 4); push(5, 1); push(0, 1); push(0, 1); push(0, 1); push(k, 8); }   // probe_branch
    for (size_t i = 0; i < Cap.sra_gpr.size() && i < 20; ++i) f[88 + i] = Cap.sra_gpr[i];
    f[108] = uint8_t(Cap.sra_gpr.size());
    // Profile, end reason, settings and the feature profile (same values as the JSON `settings`, `guest.end` and `features`).
    f[109] = slice1 ? 1 : 0;
    f[110] = EndReasonCode(end_reason_str);
    f[111] = uint8_t((st.tso ? 1 : 0) | (st.multiblock ? 2 : 0) | (st.dense_pc ? 4 : 0) | (st.end_marker ? 8 : 0) | (st.region ? 16 : 0));
    uint64_t fbits = 0;   // bit i = FeatureTable() entry i = the i-th member of JSON features.host_features
    for (size_t i = 0; i < table.size() && i < 64; ++i) if (table[i].get(hf)) fbits |= 1ull << i;
    put(112, fbits, 8); f[120] = uint8_t(table.size()); f[121] = uint8_t(st.dcache_line_log2);
    put(122, st.region ? region_lo : 0, 2);
    put(124, slice1 ? 25u : 0xFFFFFFFFu, 4);   // = JSON natemu_pre_nzcv_register
    put(16, f.size(), 4);
    if (!rep) std::ofstream(s.object, std::ios::binary).write(reinterpret_cast<const char*>(f.data()), std::streamsize(f.size()));
  }
  return Cap.info.TotalInstructions ? 0 : 1;
}

// ---------------------------------------------------------------- --serve
// Framing, all integers little-endian u32. Request: len, then payload = args_len, args (NUL-terminated strings, the CLI's
// arguments without --hex/--file/--out/--object), then the guest bytes. Reply: len, then payload = code (i32, the CLI's exit
// code: 0 object, 1 no code (json: below), >=2 error (json = message)), json_len, object_len, extent, args_read, json, object.
// extent: the compile read or checked only guest bytes [0, extent) and, if extent < the bytes' length, would be the same for
// any longer input with that prefix (saturating). args_read: bit i set if the compile read the gating argument FEXC_ARG_* i;
// it is the same under any value of the others. Both are 0 for an error. json: with --report, the CLI's report less its hex
// dumps; without (the host's server), only what the host reads: {"status":"ok"} for an object, the status and guest.end for
// no code (with the CLI's status, error and diagnostics when FEX emitted nothing). The object, extent and args_read are the same.
// EOF on stdin ends the server. One request at a time, in order.
//
// --channel FD (perf chunk 21; the host's server): the same payloads through a shared mapping of FD (the host's, at least
// kChanBytes) instead of stdin and stdout, which then carry nothing (stdin's EOF still ends the server). Layout: at 0 the
// request word, at 4 the request's payload length, at 8 the host's kChanMagic (the layout's version, checked at start); at 64
// the reply word, at 68 the reply's payload length, at 72 kChanMagic (written at start, checked by the host); the request
// payload at kReqAt (at most kReqCap bytes), the reply payload at kRepAt (at most kRepCap). Request n (n = 1, 2, ... mod
// 2^31) is posted by storing its payload and length, then n << 1 in the request word; the server answers with its payload
// and length, then n << 1 in the reply word. Bit 0 of a word: its reader sleeps (os_sync_wait_on_address) and the poster
// wakes it; a reader first spins (kServerSpinNs here, the host its own). A request of length 0 ends the server. A reply over
// kRepCap is an error reply (code 2) instead. The host treats the mapping as untrusted input, as it does the pipe.
// --channel-reply-cap N (tests only, test_channel.py): a smaller reply cap, to reach that error reply.
static constexpr uint32_t kChanMagic = 0x314e4843;   // "CHN1"; the host's Channel::MAGIC
static constexpr size_t kChanBytes = 16u << 20, kReqAt = 4096, kReqCap = 1u << 20, kRepAt = kReqAt + kReqCap, kRepCap = kChanBytes - kRepAt;
// Both sides spin: with either one asleep the woken side's wake-up costs about as much as the pipe did, the gain is the
// wake-ups avoided. 100 us: in a Speedometer boot (4 vCPUs) 57% of the host's next requests came within 20 us of a reply,
// 89% within 100 us, and a request that found the server asleep took about 10 us longer (experiment, M3, fexc profile);
// the price is at most 100 us of a core after each reply.
static constexpr uint64_t kServerSpinNs = 100000;
static uint8_t* Chan = nullptr;
static size_t ChanRepCap = kRepCap;
static uint32_t* ChanWord(size_t at) { return reinterpret_cast<uint32_t*>(Chan + at); }
static uint64_t NowNs() {
  static const double scale = [] { mach_timebase_info_data_t t; mach_timebase_info(&t); return double(t.numer) / t.denom; }();
  return uint64_t(double(mach_absolute_time()) * scale);
}
// Waits for request `n`; false when the host is gone (stdin at EOF: checked whenever a sleep times out, every 100 ms).
static bool AwaitRequest(uint32_t n) {
  uint32_t* const w = ChanWord(0);
  const uint32_t want = n & 0x7fffffff;
  for (const uint64_t spin = NowNs() + kServerSpinNs;;) {
    uint32_t v = __atomic_load_n(w, __ATOMIC_ACQUIRE);
    if (v >> 1 == want) return true;
    if (NowNs() < spin) continue;
    if (!(v & 1) && !__atomic_compare_exchange_n(w, &v, v | 1, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) continue;
    if (os_sync_wait_on_address_with_timeout(w, v | 1, 4, OS_SYNC_WAIT_ON_ADDRESS_SHARED, OS_CLOCK_MACH_ABSOLUTE_TIME, 100000000) < 0) {
      // EINTR, ENOMEM and EFAULT (a failed copyin of a valid address) are retried, as os/os_sync_wait_on_address.h says.
      if (errno == ETIMEDOUT) { pollfd p {0, POLLIN, 0}; if (poll(&p, 1, 0) > 0) return false; }
      else if (errno != EINTR && errno != ENOMEM && errno != EFAULT) _exit(3);
    }
  }
}
static void PostReply(uint32_t n) {
  if (__atomic_exchange_n(ChanWord(64), (n & 0x7fffffff) << 1, __ATOMIC_SEQ_CST) & 1)
    os_sync_wake_by_address_any(ChanWord(64), 4, OS_SYNC_WAKE_BY_ADDRESS_SHARED);
}
static bool ReadAll(int fd, void* p, size_t n) {
  for (auto* c = static_cast<char*>(p); n;) { ssize_t r = read(fd, c, n); if (r <= 0) return false; c += r; n -= size_t(r); }
  return true;
}
static void WriteAll(int fd, const void* p, size_t n) {
  for (auto* c = static_cast<const char*>(p); n;) { ssize_t r = write(fd, c, n); if (r <= 0) _exit(3); c += r; n -= size_t(r); }
}
// Reply `n`: through the channel when there is one (header, JSON and object copied in), else one writev to stdout.
static void SendReply(const Reply& r, uint32_t n) {
  static_assert(std::endian::native == std::endian::little);
  const uint64_t total = 20 + uint64_t(r.json.size()) + uint64_t(r.object.size());   // no wrap: each part is under 2^63
  if (total > (Chan ? uint64_t(ChanRepCap) : uint64_t(UINT32_MAX))) {
    Reply e; e.code = 2; e.json = "reply of " + std::to_string(total) + (Chan ? " bytes exceeds the channel" : " bytes exceeds the protocol");
    return SendReply(e, n);
  }
  const uint32_t h[6] = {uint32_t(total), uint32_t(r.code), uint32_t(r.json.size()), uint32_t(r.object.size()),
                         r.code < 2 ? r.extent : 0, r.code < 2 ? r.args_read : 0};
  if (Chan) {
    uint8_t* p = Chan + kRepAt;
    memcpy(p, h + 1, 20); memcpy(p + 20, r.json.data(), r.json.size()); memcpy(p + 20 + r.json.size(), r.object.data(), r.object.size());
    __atomic_store_n(ChanWord(68), h[0], __ATOMIC_RELAXED);
    return PostReply(n);
  }
  iovec v[3] = {{const_cast<uint32_t*>(h), sizeof h}, {const_cast<char*>(r.json.data()), r.json.size()},
                {const_cast<uint8_t*>(r.object.data()), r.object.size()}};
  iovec *p = v, *const e = v + 3;
  while (p != e) {
    const ssize_t n = writev(1, p, int(e - p));
    if (n <= 0) _exit(3);
    for (size_t k = size_t(n); p != e && k; ) {   // skip what was written; a part written in part starts later
      const size_t d = std::min(k, p->iov_len);
      p->iov_base = static_cast<char*>(p->iov_base) + d; p->iov_len -= d; k -= d;
      if (!p->iov_len) ++p;
    }
    while (p != e && !p->iov_len) ++p;
  }
}

// --serve's parsed setups (perf chunk 20): one per distinct argument list less the --rip value, kept for the server's life (the
// host sends a handful: profile, gating arguments, feature overrides, block limit). A request whose arguments equal a kept list
// everywhere but that one value is parsed and configured exactly as that list was, but for its RIP: the parse consumes the same
// tokens in the same order (none of its choices depends on --rip's value), CheckWindow is the only check that reads the RIP,
// and everything Configure derives depends on the setup alone. The key is the argument bytes before and after the value of the
// first "--rip" token, with that value's offset; a list is kept only when that token is the value the parse used (the last
// --rip's), so an unusual list (two --rip, "--rip" as another option's value) is parsed every time, as before.
// ponytail: unbounded map; a server sees as many entries as the host has distinct settings (6 in an installer boot).
static auto& Setups = *new std::unordered_map<std::string, Setup>();

// One request: the argument strings (NUL-terminated, a[alen - 1] == 0 when alen) and the guest bytes.
static void Compile(const char* a, size_t alen, const uint8_t* bytes, size_t size, Reply& r) {
  Served = &r;
  ResetGlobals();
  r.code = 0; r.json.clear(); r.object.clear(); r.extent = r.args_read = 0;
  size_t vo = SIZE_MAX, ve = 0;
  int guess = 0;   // the index in args (args[0] = "fexc") of the token after the first "--rip"
  for (size_t i = 0, t = 1; i < alen; ++t) {
    const size_t e = i + strlen(a + i);
    if (e - i == 5 && !memcmp(a + i, "--rip", 5) && e + 1 < alen) { vo = e + 1; ve = vo + strlen(a + vo); guess = int(t + 1); break; }
    i = e + 1;
  }
  // The kept setup of the last request that had one, compared with these arguments in place: most requests repeat the
  // last one's arguments but for the RIP, and then the key is neither built nor hashed.
  static auto& key = *new std::string();
  static auto& last_key = *new std::string();
  static Setup* last = nullptr;
  const bool same = last && vo != SIZE_MAX && last_key.size() == vo + (alen - ve) + sizeof vo &&
                    !memcmp(last_key.data() + last_key.size() - sizeof vo, &vo, sizeof vo) && !memcmp(last_key.data(), a, vo) &&
                    !memcmp(last_key.data() + vo, a + ve, alen - ve);
  if (vo != SIZE_MAX && !same) { key.assign(a, vo); key.append(a + ve, alen - ve); key.append(reinterpret_cast<const char*>(&vo), sizeof vo); }
  Setup* s = nullptr;
  uint64_t rip = 0;
  Setup* kept = same ? last : nullptr;
  if (!kept && vo != SIZE_MAX) if (auto it = Setups.find(key); it != Setups.end()) { kept = last = &it->second; last_key = key; }
  if (kept) {
    s = kept;
    rip = strtoull(a + vo, nullptr, 0);
    if ((r.code = CheckWindow(rip, s->bitness, size, s->st.region))) { Served = nullptr; return; }
    Prepare(*s, rip, bytes, size);
  } else {
    std::vector<std::string> args {"fexc"};
    for (size_t i = 0; i < alen; i += args.back().size() + 1) args.push_back(a + i);
    Setup fresh;
    if ((r.code = ParseArgs(args, fresh, true)) || (r.code = CheckWindow(fresh.rip, fresh.bitness, size, fresh.st.region))) { Served = nullptr; return; }
    Prepare(fresh, fresh.rip, bytes, size);
    if ((r.code = Configure(fresh))) { Served = nullptr; return; }
    rip = fresh.rip;
    if (vo != SIZE_MAX && fresh.rip_arg == guess && fresh.region_cuts.empty()) { s = last = &Setups.emplace(key, std::move(fresh)).first->second; last_key = key; }
    else { static auto& once = *new Setup(); once = std::move(fresh); s = &once; }
  }
  r.code = CompileRequest(*s, rip, bytes, size, &r);
  r.extent = uint32_t(std::min<uint64_t>(Extent, UINT32_MAX));
  r.args_read = fexc_args_read;
  Served = nullptr;
}
#ifdef FEXC_LIBRARY
struct FexcCReply {
  int32_t code;
  uint32_t extent;
  uint32_t args_read;
  uint32_t json_len;
  uint32_t object_len;
  const uint8_t* json;
  const uint8_t* object;
};
using FexcReplyFn = void (*)(void* ctx, const FexcCReply* reply);

extern "C" __attribute__((visibility("default")))
int fexc_compile_in_process(const char* args, size_t args_len,
                            const uint8_t* bytes, size_t bytes_len,
                            FexcReplyFn cb, void* ctx) {
  if (!cb || (args_len && (!args || args[args_len - 1] != '\0')) || (bytes_len && !bytes)) return -1;
  static auto& mu = *new std::mutex();
  static auto& rep = *new Reply();
  std::lock_guard<std::mutex> lk(mu);
  Compile(args, args_len, bytes, bytes_len, rep);
  const FexcCReply out {
    int32_t(rep.code),
    rep.extent,
    rep.args_read,
    uint32_t(rep.json.size()),
    uint32_t(rep.object.size()),
    reinterpret_cast<const uint8_t*>(rep.json.data()),
    rep.object.data(),
  };
  cb(ctx, &out);
  return 0;
}
#else
// mode "reuse" (the default): every request in this process, in the kept context of its configuration (CompileRequest);
// "fork" (debugging): each request in a forked child of a server that never compiles, so nothing at all crosses requests and
// a crash costs one request (about 0.5 ms more per request).
static int Serve(const std::string& mode) {
  std::vector<uint8_t> req;   // reused: no allocation per request once it has held the largest
  Reply r;
  for (uint32_t n = 1;; ++n) {
    uint32_t len;
    if (Chan) {
      if (!AwaitRequest(n)) return 0;
      len = __atomic_load_n(ChanWord(4), __ATOMIC_RELAXED);
      if (!len) return 0;
      if (len > kReqCap) return 3;
      req.assign(Chan + kReqAt, Chan + kReqAt + len);
    } else {
      if (!ReadAll(0, &len, 4)) return 0;
      req.resize(len);
      if (!ReadAll(0, req.data(), len)) return 3;
    }
    if (len < 4) return 3;
    uint32_t alen = req[0] | req[1] << 8 | req[2] << 16 | uint32_t(req[3]) << 24;
    if (alen > len - 4 || (alen && req[3 + alen]) ) return 3;   // the arguments end with a NUL
    const char* args = reinterpret_cast<const char*>(req.data() + 4);
    const uint8_t* bytes = req.data() + 4 + alen;
    if (mode == "fork") {
      pid_t pid = fork();
      if (pid == 0) { Compile(args, alen, bytes, len - 4 - alen, r); SendReply(r, n); _exit(0); }
      int status = 0;
      waitpid(pid, &status, 0);
      if (!WIFEXITED(status) || WEXITSTATUS(status)) { r = {}; r.code = 4; r.json = "fexc child died, status " + std::to_string(status); SendReply(r, n); }
    } else { Compile(args, alen, bytes, len - 4 - alen, r); SendReply(r, n); }
  }
}

int main(int argc, char** argv) {
  if (argc >= 2 && std::string(argv[1]) == "--serve") {   // fexc --serve [--serve-mode reuse|fork] [--report] [--channel FD]
    std::string mode = "reuse";
    long channel = -1, cap = -1;
    const auto number = [](const char* v, long& out) { char* e; errno = 0; out = strtol(v, &e, 10); return !errno && *v && !*e && out >= 0; };
    for (int i = 2; i < argc; ++i) {
      const std::string a = argv[i];
      if (a == "--serve-mode" && i + 1 < argc) mode = argv[++i];
      else if (a == "--report") ServeReport = true;
      else if (a == "--channel" && i + 1 < argc && number(argv[i + 1], channel) && channel <= INT_MAX) ++i;
      else if (a == "--channel-reply-cap" && i + 1 < argc && number(argv[i + 1], cap)) ++i;
      else return Fail("--serve [--serve-mode reuse|fork] [--report] [--channel FD [--channel-reply-cap N]]");
    }
    if (mode != "fork" && mode != "reuse") return Fail("--serve-mode reuse|fork");
    // A vCPU waits for each reply, so the server runs above the vCPUs, at the class of natemu's own threads that serve them
    // (crates/host/src/priority.rs). A child inherits neither the class nor the task role without which macOS ignores it.
    task_category_policy_data_t role = {.role = TASK_DEFAULT_APPLICATION};
    task_policy_set(mach_task_self(), TASK_CATEGORY_POLICY, task_policy_t(&role), TASK_CATEGORY_POLICY_COUNT);
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    if (cap >= 0 && (channel < 0 || cap < 20 || size_t(cap) > kRepCap)) return Fail("--channel-reply-cap: 20 to " + std::to_string(kRepCap) + ", with --channel");
    if (channel >= 0) {
      struct stat st;
      if (fstat(int(channel), &st) || st.st_size < off_t(kChanBytes)) return Fail("--channel: not a mapping of at least " + std::to_string(kChanBytes) + " bytes");
      void* m = mmap(nullptr, kChanBytes, PROT_READ | PROT_WRITE, MAP_SHARED, int(channel), 0);
      if (m == MAP_FAILED) return Fail(std::string("--channel: mmap: ") + strerror(errno));
      close(int(channel));
      Chan = static_cast<uint8_t*>(m);
      if (__atomic_load_n(ChanWord(8), __ATOMIC_ACQUIRE) != kChanMagic) return Fail("--channel: not a natemu channel (magic)");
      __atomic_store_n(ChanWord(72), kChanMagic, __ATOMIC_RELEASE);
      if (cap >= 0) ChanRepCap = size_t(cap);
    }
    return Serve(mode);   // stdin EOF; contexts are never torn down (see Ctx), so leave without destructors
  }
  ResetGlobals();
  Setup s;
  int code = ParseArgs(std::vector<std::string>(argv, argv + argc), s, false);
  std::vector<uint8_t> bytes;
  if (!code && !s.file.empty()) {
    std::ifstream f(s.file, std::ios::binary);
    if (!f) code = Fail("cannot read " + s.file);
    else bytes.assign(std::istreambuf_iterator<char>(f), {});
  } else if (!code) {
    if (s.hex.size() % 2) code = Fail("odd-length hex");
    for (size_t i = 0; !code && i < s.hex.size(); i += 2) {
      char b[3] = {s.hex[i], s.hex[i + 1], 0}; char* e;
      unsigned v = strtoul(b, &e, 16);
      if (*e) code = Fail("bad hex");
      bytes.push_back(uint8_t(v));
    }
  }
  if (!code) code = CheckWindow(s.rip, s.bitness, bytes.size(), s.st.region);
  if (!code) { Prepare(s, s.rip, bytes.data(), bytes.size()); code = Configure(s); }
  if (!code) code = CompileRequest(s, s.rip, bytes.data(), bytes.size(), nullptr);
  // Do not tear the context down: FEX's destructors assume a running emulator thread.
  fflush(nullptr);
  _exit(code);
}
#endif
