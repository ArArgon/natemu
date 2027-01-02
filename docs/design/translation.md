# Translation: from x86 bytes to code that runs in the VM

Status: current as of January 2, 2027 (`MODE = 83`, FEX `3a371bb`; `82`: hot/cold dedup and `Block::tramp_mask: u16`,
`83`: XOR-hashed CTLB, `GUARD_MISS_ADR_PIC = 52`, and `fkeys::hash_translation`). Written from the code; where an
older page says otherwise, the code holds. Numbers live on [the benchmarks page](../dev/benchmarks.md); how a compile's
cost is measured is in [fexc-compile-cost.md](../dev/fexc-compile-cost.md).

## In one paragraph

Every vCPU runs x86 code as ARM64 blocks inside the VM. A small resident (`crates/runtime`, at EL1) keeps the state
bank, the lookup tables and the code store; generated code runs at EL0. When the resident cannot find a block for the
next RIP it asks the host (`hvc #TRANSLATE_HVC`); the host copies the guest bytes, has **fexc** (natemu's fork of FEX's
compiler) compile one block, **admits** the object and hands it back; the resident places it in the **unified code
store**, which every vCPU maps at one address, and enters it. Block exits are **linked** into direct branches where that
is safe, and otherwise go through a per-context **dispatcher slot** that probes a data table (the L1). A write to a page
holding code **kills** that page's blocks for every vCPU. The shared types and layouts are `crates/abi`; the host side is
`crates/host/src/execution.rs`; the older contract this grew from is [arm64-execution-abi.md](arm64-execution-abi.md).

## FEX and fexc

- **The fork.** `third_party/FEX` is natemu's fork (`natemu` branch of `ArArgon/natemu-fex`), upstream `48d71752` plus a
  series of natemu commits; `tools/fexc/build.sh` holds the pin (it must equal the submodule's gitlink) and builds
  FEXCore natively on macOS. The fork is never contributed upstream (AGENTS.md, "The FEX fork").
- **fexc** (`tools/fexc/fexc.cpp` plus `tools/fexc/shim/`) is the compiler front end: profile `slice1` cuts blocks before
  every instruction the resident executes itself ("system" instructions), emits `natemu-fexc-v2` code objects
  (`crates/abi/src/code_object.rs`) with access sites, check stubs, guest-RIP relocations and PC entries. Numeric codes
  are shared with `tools/fexc/shim/fexc_hook.h`. `tools/fexc/README.md` is the reference for its flags and history.
- **In-process `libfexc.dylib` and opt-in subprocess server.** `Compiler` (`crates/host/src/execution.rs`) loads sibling
  `libfexc.dylib` once per `(dev, ino)` (`InProcessFexc` via `dlopen`) next to `engine.fexc` (`tools/fexc/fexc.cpp`),
  calling `fexc_compile_in_process` directly and bypassing pipe/channel IPC and spin loops. Missing or unloadable
  `libfexc.dylib` is an error at startup by default (`tools/setup_lib.py` installs it beside `fexc`). For subprocess mode,
  `debug.translation.fexc_subprocess = true` (or a testing hook requiring a subprocess PID, `Hook::needs_subprocess`,
  including `--flush-peers`) opts into spawning one `fexc --serve` process per vCPU talking through a shared mapping
  (`Channel`, `--channel`), with every reply byte bounds-checked and copied before use and `COMPILE_DEADLINE` (30 s) per request.
- **Request arguments** are part of the request body (`Compiler::body_buf` formatted without per-request heap churn),
  so of every cache key: always `--ext-conds 4` (`TRANSLATION_ARGS`) and `--narrow-cmp`; `--push-run` unless the vCPU's
  stack check fired `STACK_TRAP_LIMIT` (16) times since its last CR3 load; `--cpl0`, `--tsc` (inline CLI/STI, SWAPGS,
  MOV from CR2, RDTSC at CPL 0 and at CPL 3 when `CR4.TSD = 0`, tracked in `CODE_CONTEXT_BITS = 37` bit 36); `--bulk`
  (REP strings and gathers inside the block, never in a step); the gating arguments for SSE/AVX/x87/alignment controls,
  unmasked FP exceptions and accurate FP (`x87_args`, `sse_gated`, `avx_gated`); for 32-bit code `--bitness 32`, the
  null/limited segment flags and the x87 guess. Gated forms are cut as system instructions and raised as #UD/#NM/#GP by
  the resident.

## Admission: what generated code may do

Every object, whether fresh from fexc, from a cache or relocated, passes single-pass site partitioning and validation
in `crates/host/src/admission.rs` and `admission/structure.rs` before it reaches the VM. **Object validation** (always): header, profile, sizes, the feature
profile against the vCPU's ID registers, sorted access sites of known kinds, check stubs, relocations; and the code:
x28 (FEX's guest-state base) is never written and reaches only the guest-state fields listed in `frame::GUEST_STATE`;
x25 is written only by the pre-NZCV save; the only `svc`s are `#LINK`, `#DIV_U`, `#DIV_S`, `#X87`, `#STRING`; direct
branches go forward inside the region (except a bulk REP STOS loop, a probing split stub's return, and Stage 2
`SETTING_REGION` loops verified by `verify_region()`); every path ends
at a link point, the one computed exit (`mov x0, xR; b .`) or a check stub. The **code-shape check** (that fexc emitted
exactly the x86 checks and nothing else) is a debug option (`--code-shape`, on in the test suites).

Containment does not rest on fexc: generated code runs at EL0, every private page is EL1-only except the code area
(EL0 execute-only), so a producer bug stays inside its guest. One deviation is documented: the guest-state page's EL0
alias (a random non-canonical page per VM, `GUEST_STATE_SLOT`) is reachable by guest code that forms its address, as
are the dispatcher's L1 tables beside it (user code sees only the user tables).

## Answers, reuse and the persistent cache

- **Answers in memory** (`Answers`): one 64-shard map (`SHARDS = 64`, with an `AtomicBool` `has_dropped` fast path) per
  run for compilers with the same features, keyed by block limit, the RIP's half and page offset and the leading bytes
  the answer read; a hit at another RIP is relocated (`crates/host/src/relocation.rs`: byte-identical to a fresh
  compile or refused) and admitted again. Cap: a quarter of the guest's RAM within what the host leaves (`answer_cap`,
  `ANSWERS_PER_GUEST_RAM`, `ANSWER_RESERVE`).
- **Persistent compile cache** (`crates/host/src/compile_cache.rs`): fexc's raw answers in immutable pack files keyed by
  SHA-256 over the fexc build and the request; CPL-3 requests only (kernel code moves with KASLR), and not code on pages
  with D set (a JIT's). A hit is admitted like a fresh object. Cap `compile_cache_mb` (default the guest's RAM, at most a
  tenth of free disk, at least 1 GiB); at start other builds' packs go first, then least recently used, down to 3/4.
- **Template pool** (`crates/abi/src/pool.rs`, writer `crates/host/src/publisher.rs`): admitted templates in a
  read-only ring every resident maps, found by content; a resident copies a pooled template (`cache::copy_pooled`)
  without a host request. Containment rests on the reader's position and tail checks, argued in `pool.rs`'s header.

## The unified code store

One area holds every block, its record and the exact lookup table (L2), mapped by every vCPU at `store::CODE_VA` (code),
a writable alias and the records span (`crates/abi/src/execution.rs`, `cache::store`). A vCPU that misses finds a
block a peer placed and enters it as is. Each vCPU keeps only what a CPU keeps: its L1 tables, its code TLB, its
dispatcher and a private head (dispatcher, step slot, tail slot), its pending stop. Requirements, all met by the code:

- **R1** x86 semantics only; TLB rules are the SDM's (4.10). Nothing depends on the guest OS.
- **R2** shared code changes only between `b`, `nop` and `svc` words (`shared::patchable`), the Arm ARM's legal
  concurrent modifications.
- **R3** no shared word is written for one vCPU's TLB event.
- **R4** a write to code kills the page's blocks once for every vCPU, by the page's generation (`store::PAGE_GENS`):
  before a store, `cache::written` clears the code bits, bumps the generation and posts the page to peers; after a
  completed store through the RAM alias or host DMA, `cache::rechecked` fences, bumps, then clears and posts.
- **R5** nothing is freed except with every vCPU stopped: a full store (code, records, L2) or a generation wrap
  triggers the VM-wide flush barrier (`shared::Barrier`, `cache::store_barrier`, `reclaim_store_stopped`), which
  counts parked vCPUs, vCPUs in the host and vCPUs in a device access.
- **R6** sized from guest RAM and host memory: `store_budget` (default an eighth of guest RAM, in regions of 126 MiB of
  code, at most 16; `machine.shared_code_mib` overrides); a host that cannot fit it runs a smaller store and flushes
  more often.
- **R7** a block is published only when complete: relocated, its code synchronized, sites and per-chunk PC-ownership
  entries in place, the final page check passed, then the L2 compare-and-swap (`cache::publish`, `cache_s1`).

Placement (`cache::place`) fills 256 KiB chunks claimed atomically; each code chunk has a table mapping PCs to records
(`ChunkTable`), backed by an O(1) 512 KiB 4-way set-associative `cache::PC_HINTS_TABLE` (kept in the existing alignment
gap ahead of `DL1`, preserving `LOOKUP_BYTES = 78 MiB`) and a narrowed hot-zone `ChunkTable` scan used by `block_at`,
the host's audits and symbolization. The L2's key includes the RIP's page: a record that runs at one address is filed under
it; shared `TRANSLATION` records use a distinct salted key (`fkeys::hash_translation`) so they do not collide behind
absolute `RELOCATABLE` templates in slot 0 of `fkeys::hash`, queried via the dedicated `cache_s1::find_translation` /
`cache::translation_filtered` path and gated by a lock-free 16 KiB per-frame `has_translation` bitset in
`[LOOKUP_VA + 0x10_4000 .. +0x10_8000)` (set `Release` before L2 publish and cleared at `reclaim_store_stopped`) to skip
L2 probes on frames with no published translation; one shared absolute template per frame key, with a per-vCPU hint.

## Dispatch and links

- **L1.** Each code context has a dispatcher slot (VM-wide numbering, `vm_slot`) that hashes the RIP (bits 14:0 folded
  with 29:15 and 44:30) into a 2-way set-associative data table (`cache::DL1`, 32K sets × 2 ways = 1 MiB/table,
  `L1_SET_BITS = 15`, `L1_WAYS = 2`, `SEGMENT_SLOTS = [3, 5]`; `dispatch_template` in `crates/runtime/src/gates.S`)
  and branches to the entry found, or to `svc #MISS`. Filling or emptying an entry is two stores. `cache::bind_slot`
  delegates to `cache_s1::bind_slot_in`: while `slots_full == 0` it claims a VM slot via `claim_slot`; once
  `slots_full != 0` it falls back to read-only `cache_s1::find_slot` (`SeqCst` scan without `compare_exchange`) so
  contexts that already own a VM slot keep binding it instead of disagreeing with peer vCPUs via `DISPATCH_MISS`. On
  the single `k == 0 && slots_full == 0` transition per epoch (before setting `slots_full = 1`), `bind_slot_in` also
  scans all other live L1 tables (`l1_contexts[o] != NO_CONTEXT && l1_slots[o] == 0`, such as tables retained across
  `cache::reset()`) and binds any peer-owned VM slot via `find_slot`, keeping `select_l1`'s O(1) `c.slots_full == 0`
  fast-path guard intact. A CR3 load empties
  the non-global entries that enter bodies (`cache::tlb`); global ones stay, as do those that enter guard stubs: a stub,
  like a direct link into it, enters its block only on a code-TLB entry, and those were just cleared, so the next pass
  walks the page. A global flush empties the GTLB and every L1 entry, through private EL1-only 128-byte dirty-group
  bitmaps (`Control::l1_dirty_any`, `l1_dirty`, `gtlb_dirty`); the tables keep their contexts and dispatcher slots. The
  entries into stubs could stay there too, but every later global flush would then visit their groups again, and Windows 7
  makes two such flushes for each 4 KB page of a new screen surface. A global flush also tags `LIN_GLOBAL` chains with
  `global_epoch`.
- **The miss.** `miss_fast` (`crates/runtime/src/execution.rs`) serves a dispatcher miss from the gate's frame using the
  per-slot `page_record` (`page_record::answer_or_walk`, walking in-place via `fetch_walk_and_record` on a record miss
  when canonical/32-bit bounds allow): it finds a live block in the L2, fills the L1 and resumes (checking
  `rip == s.stop_at`), with no bank and no host request; anything else (a protection fault, a stop, a step, a miss in
  the L2) declines to `missed`, counted by reason. A guard-stub `svc::MISS` enters `guard_miss_fast`, which validates the
  target record from `frame.x[1]` via `page_record::answer_or_walk`, refills the code TLB (`CTLB_LIST_ENTRIES = 16384`,
  avoiding quadratic overflow scans via `CTLB_OVERFLOW_DIRTY`/`FULL`), checks `stop_at`, and resumes directly without
  touching L2 or L1.
- **System decode hits.** Each vCPU caches admitted, single-page system instructions eligible for fast
  dispatch in 32 two-way sets. INVLPG and #PF drop entries in the affected 2 MiB region. For matching RIP
  and code context, `sys_current` compares the appropriate TLB epoch, drain serial and generation directly.
  On a hit `sys_fast` reuses the admission checks for immutable decode properties. It still checks peer
  debug limits, identifies the source link in one scan and validates its relocated target and liveness.
  Instruction boundaries and continuation lookup retain their own checks. Hot 64-bit CPL-0 `RDMSR`
  (x2APIC `0x802`/`0x808`/`0x810..=0x817`, `FS`/`GS`/`KERNEL_GS_BASE`, `TSC`, Hyper-V `VP_INDEX`/`TIME_REF_COUNT`/`TPR`),
  `WRMSR` (edge-triggered x2APIC `0x80b` and Hyper-V EOI — level-triggered EOI declines to the full path because it
  exits to the host — plus x2APIC `0x808`/`0x830`/`0x838`, `FS`/`GS`/`KERNEL_GS_BASE`, Hyper-V ICR/TPR/stimer),
  CPL-0 `INVLPG`, and shadowed `CLFLUSH` run in-frame via `try_frame_sys` (falling back to `sys_commit` / full path for
  32-bit/compat mode, uncached/faulting cases, or other MSRs). Live `ECX` is re-checked on each visit, and the ordinary
  resident transaction still performs full architectural validation (e.g. APIC mode, lazy EOI sync, `#GP`). The
  `x3-cases` test changes ECX and then disables the APIC at a single RDMSR site.
- **Pure-integer EL1 fast `SYSCALL`/`SYSRET` gate (`fast_sync_gate` in `crates/runtime/src/gates.S`, `Control::fast_sys`).**
  In non-`perf`/`profile`/`io-test-hooks` builds, lower-EL synchronous exceptions (`vector 8`) enter `fast_sync_gate`
  before `save_native`, spilling only 8 non-SRA scratch GPRs (64 B; zero `q0..q31` save/restore and zero `FPCR`/`FPSR`
  writes). When `ESR_EL1` is `svc #LINK`, `fast_sys.armed != 0`, and no `stop_at`, GIC IRQ (`ISR_EL1.I`), local
  invalidation, VM store barrier, I/O window request, LAPIC/Hyper-V timer deadline, or pending `Events` are due, it
  serves cached 64-bit `SYSCALL` (16-entry direct-mapped `syscall_sites` → pre-resolved `lstar_entry`) and 64-bit
  `SYSRET` (4-entry `sysret_sites` with per-slot `sysret_global_mask` → inline 2-way CPL-3 `DL1` probe) directly to
  `eret`, banking/zeroing CPL-0 frame mirrors, updating `RFLAGS`/`CS`/`SS`/`CPL`/`synced`, and switching
  `TTBR1`/`TTBR0`/`TCR_EL1.EPD1` with precomputed roots. Any miss, fault, `TF`/`AC`, non-canonical `RCX`, or active
  `x87` state restores the 8 scratch GPRs and falls straight through to `save_native` → `finish` → `sys_fast`, which
  lazily populates and re-arms `fast_sys` (disarmed on any root/MSR/mode/slot change, 2 MiB region-scoped `INVLPG`/`#PF`
  including forward/backward straddles, or code-page kill). `fast_sys.{syscall,sysret}_hits` fold into `system_counts`
  (`0x23`/`0x24`) on reporting.
- **In-frame operations.** `sys_fast` also runs far JMP/CALL/RET, while non-linking in-frame helpers
  (`RDTSC`/`RDTSCP`/`RDPID`/`CPUID`/`XGETBV`/`NOP_RUN`, 64-bit `SYSCALL`/`SYSRET`, 64-bit
  `XSAVE`/`XSAVEOPT`/`XSAVEC`/`XRSTOR` over single-page Normal-WB guest RAM shadows, CPL-0 Hyper-V `ud2` hypercalls at
  offset 0 of the enabled hypercall page,
  64-bit `MOV_FROM_CR` for `CR0`/`2`/`3`/`4`/`8`, `MOV_TO_CR` for `CR8`, `RDFSBASE` through `WRGSBASE` in 64-bit mode,
  64-bit `(V)LDMXCSR` over Normal-WB guest RAM shadows, register `MOV_FROM_SREG` for `ES`..`GS`, hot 64-bit `RDMSR`/`WRMSR`/`INVLPG`, and shadowed 64-bit `CLFLUSH` via `try_frame_sys`,
  with `page_record::answer_or_walk`) and zero-count `REP` exits (`try_rep_exit_zero`, `RCX == 0`) resolve in-frame
  without raising `svc::LINK` moved traps.
- **Single-step fast paths.** `step_here` and `step` try `try_tier0_step` (`place_step_tier0`, 1-instruction Tier-0 with
  `push_run_ok = false`, no page marking, guarded against `split_wait` TLB shootdowns and `split_gen` movement) before
  falling back to `REQUEST_STEP`. On normal boundary `step_here` calls, non-inlineable `Reply::System` decodes (excluding
  `SET_CPL`/`EVENT_HOOK`/`NOP_RUN` and `REQUEST_STEP`-demoted inlineable 64-bit CPL-0/TSC instructions) are placed in L2
  (at most one attempt per step) so repeated interrupt-shadow system instructions hit `kept_system` without a VM-exit.
  FS and user GS reads use the CPU bank. Kernel GS reads use the live frame because inline `SWAPGS` can
  change it. Base writes check canonicality before updating both copies. 64-bit `SYSCALL`/`SYSRET` update the live
  frame, `FRAME_VA` CPL-0 fields/secrets, `post_pending`, and re-resolve the target block under the post-transition
  `code_context`; `SYSRET` also calls `x87::bind_integer`. Hyper-V `ud2` hypercalls pass live `RCX`/`RDX`/`R8` into
  `hv::hypercall_regs`, write `RAX`, refresh `post_pending`, and fall back at `rip + 2` if an event, timer, I/O
  window, invalidation or barrier is pending; normal `#UD`s decline cleanly. Faults take the full path.
- **Switch instructions.** `XSAVEC` applies SDM Vol.1 §13.10 `XINUSE` init-state checks (omitting components in their
  initial configuration and setting `XSTATE_BV := RFBM & XINUSE`), and `XRSTOR` skips re-zeroing components already in
  their initial configuration (`XSAVE`/`XSAVEOPT` keep `XINUSE` all-ones). Single-page 64-bit
  `XSAVE`/`XSAVEOPT`/`XSAVEC`/`XRSTOR` on verified Normal-WB guest RAM run zero-copy in-frame via
  `try_frame_xsave`/`try_frame_xrstor` (`XSAVE`/`XSAVEOPT`/`XSAVEC` require a writable, non-translated shadow leaf and
  call `cache::rechecked` after writing); page-crossers, read-only/translated targets, faults, and compat mode decline
  to `sys_commit`. For declined `XSAVE`/`XSAVEOPT`/`XSAVEC`/`XRSTOR` and writes to CR3,
  `sys_commit` uses the already checked decode to run the normal `system` transaction, including permission checks,
  faults and invalidations. Only then does it select the resulting code context and look up the continuation. A code
  invalidation, pending peer work or a barrier sends execution through `after_system` so the dispatcher can drain work
  before resuming. This also covers an `XSAVEC` that overwrites translated code.
- **Link forms** (`cache::link`, `link_fast` sharing L1/L2 lookup through `SysFastOutcome`, decided by
  `cache_s1::link_decide`; counted as `unified::FORMS`): **local**, a direct `b` when every page and frame the target
  covers occurs in the source; **guarded**, a direct `b` into the target's guard stub, which checks the target's page,
  frame and generation in the vCPU's code TLB (guard A, `ctlb_fill`, `guard_missed`; `CTLB` indexes slots via the
  bijective XOR hash `ctlb_slot(va) = ((va >> 12) ^ (va >> 27)) & 0x7fff`; `guard_words_pic` folds `va[41:27]` into
  `va[26:12]` via an `eor` at `+4` inside the 64-byte `GUARD_LEAD`, with `GUARD_MISS_ADR_PIC = 52` and `b GUARD_MISS`
  at `+56` for both PIC and non-PIC; global upper-half
  supervisor one-page targets (`GUARDED | GUARDED_GLOBAL`) through `GTLB` (`gtlb_*`), and non-global upper-half
  supervisor one-page targets (`GUARDED` without `GUARDED_GLOBAL`) through per-slot `CTLB` with bit 26 set so their
  `DL1` guard-stub entries survive CR3 switches); **checked**, through the dispatcher slot; **computed**, the block's one indirect exit.
  Direct links are written by `link_fast` or pre-linked at placement (`prelink_placed`, honoring `peek_spec_ok` for
  `x87_varied` blocks) only once every peer has passed through its resident since the target's code was synchronized
  (`synced` against the block's `stamp`) and while no breakpoint is armed; links are never undone before a flush. A dead
  block's guard stub forwards to its successor (`cache::forward`, `cache_s1::plan_guard_forward_in`, requiring matching
  `source_gpa` for direct forwarding), or converts its final `b GUARD_MISS` word to `b dispatcher_slot` (`check_stub`)
  whenever the replacement is out of reach or not a direct-forward successor (such as a non-`PIC`, cross-`source_gpa`,
  or unguarded replacement); `ctlb_fill` always consumes `guard_dead_stub` and non-`fill_l1` exits (`svc::MISS`, cold
  `SYSTEM` commits, `find_from` continues, `try_enter`) clear it so a dead stub never leaks across RIPs. When a
  slow-path host compile or pooled copy replaces a dead `GUARDED | PIC` stub (`cache::dead_stub_is_pic`),
  `maybe_promote_placed_to_pic` immediately promotes the fresh block to `TRANSLATION | PIC` before `fill_l1` so
  `forward` patches the dead `PIC` stub directly to the new `PIC` stub. A live guard stub on a tracked guest-RAM code
  page that suffers repeated wrong-frame direct-link misses also redirects its final `b GUARD_MISS` word to
  `b dispatcher_slot` (`check_live_stub`, marking `BLOCK_GUARD_CHECKED` bit 3) so subsequent cross-frame misses avoid
  trapping into EL1. Plain links across pages are unsound in a shared store and are not made.
- **Position-independent code** (`cache::share`, `Control::pic`, default user code): a template with no absolute
  dependence is rewritten once into a form that reads its page base at run time, and every address shares it.

## Generated code

- **Units.** `--ext-conds 4` continues a conditional branch's fall-through, up to 4 conditional exits; single entry,
  forward only.
- **Hot/cold layout** (`plan_split`, `cache::split_in_place`, `Block::logical_word`, `SegFill::zone`): split blocks
  deduplicate the hot body `[ENTRY_OFFSET, hot_size)` out of the cold region (`Block::code = cold_start - hot_size`
  virtual origin; cold allocation stores only `[hot_size, code_size)`), copying the hot words into a dense hot zone at
  the start of a 32 KiB segment (`area::SEG_BYTES <= 32 KiB`, padded by 0 or 4 bytes so the hot entry PC is 8-byte
  aligned). `Block::tramp_mask` records only cold exits actually targeted from the hot body so dead pre-body
  trampolines are omitted; `Block::logical_word` reconstructs logical code words across hot and cold regions for
  relocation, tailing, sharing, and diagnostics, while exits, metadata and cold stubs stay in the cold region.
- **Stack checks.** `--push-run` checks page crossing once per run of stack stores on a base known aligned; when it
  fires the instruction runs alone in a step block, and after 16 firings the vCPU's code context changes to code with
  one check per store.
- **Page-crossing stores, direct-to-SRA loads & SSE compare flags.** A store that may cross a page has a split check;
  the stub may probe (`FexcProbes`) and return to its store; the resident completes split stores from the site record.
  Naturally aligned 16-byte SSE/AVX moves (`MOVAPS`/`MOVAPD`/`MOVDQA`/`VMOVAPS`/`VMOVAPD`/`VMOVDQA`) emit direct
  `ldr q`/`str q` (single-copy atomic under required `FEAT_LSE2`) instead of GPR `ldp`/`stp` + `fmov` crossings, elide
  split checks once aligned, and track 16-byte base alignment (`FexcAligned16Mask`, verified by `Verifier::aligned_for(16, false)`)
  to skip duplicate `#GP` alignment checks on subsequent `Base + 16k` accesses (32-byte aligned AVX stores likewise
  elide split checks). `COMISS`/`UCOMISS`/`COMISD`/`UCOMISD` followed by `ja`/`jbe`/`jb`/`jae` fold `axflag` into raw
  Arm `fcmpe`/`fcmp` branch conditions (`b.gt`/`b.le`/`b.lt`/`b.ge`) when NZCV is dead, and sink `cset x26, vc`,
  `mov w27, #0`, and `axflag` into single-predecessor cold exits when the other path overwrites flags before any fault.
  32-, 64-, and 128-bit `OP_LOADMEM`/`OP_LOADMEMTSO` loads write directly into the destination SRA register (`x4..x29`
  or `v16..v31`) when the load cannot fault after partial destination corruption (verified by the EL0 4 KiB page-crossing
  fault test `tests/faults/run_fexc_load_sra_fault.py`), and unlocked memory RMWs (`ADD`/`SUB`/`AND`/`OR`/`XOR`/`INC`/
  `DEC`/`NEG`/`NOT` to memory) commit their store before clobbering guest flags (`FEX 5f7ee31`) while pure-ALU ops
  preserve `RegToSSA` values across block IR.
- **REP strings.** With `--bulk`, REP STOS (64-byte `Loop64` `dup v0.2d, xD` + two `stp q0, q0, [x11]` rounds ahead of a
  16-byte `Loop16` tail in 64-bit mode, pinned in `admission/structure.rs:bulk_loop`) and REP MOVSB/MOVSQ move the part inside the page(s) in bulk, each store a site
  at an iteration boundary; a step runs one element. When any string instruction (`MOVS`/`STOS`/`LODS`/`CMPS`/`SCAS`,
  with or without `REP*`, single-element or bulk) reaches non-RAM/MMIO, `fexc` tags the site with a `StringCompletion`
  record and the resident completes that iteration cleanly in `execution/strings.rs` ([memory](memory.md)).
- **Gathers, masked moves, AVX2 deferred `avx_high`, and string compares.** AVX2 gathers run inside `--bulk` blocks
  and Variant C regions (64-bit or 32-bit without `0x67`, `FS`, or `GS`), one load per element (64-bit 32-bit-index
  VSIB packs index pairs and uses `FexcAddSxtw` `add xD, xBase, wIdx, sxtw #s` for even lanes and `asr #(32-s)` for odd
  lanes; an all-ones mask peephole omits per-lane `umov`/`tbz` when the 128-bit mask is provably all-ones, admitted as
  unconditional `ldr s|d` with no preceding branch and per-half uniformity), and fall back to the resident's transaction
  (`execution/gather.rs`) at a fault or an unusual page. `VMASKMOVPS/PD` and `VPMASKMOVD/Q` likewise run inside
  `--bulk` blocks and Variant C regions (64-bit or 32-bit without `0x67` or segment overrides): loads emit per-element
  `FexcMaskLoad` (`MASKMOV_ELEMENT`) sites and mask off inactive lanes after the last load, while stores emit one
  self-contained `FexcMaskStore` with an all-zero-mask fast exit and a single-branch watchpoint + 4 KiB page-cross
  preflight to a `kind::MASKMOV` (`brk #17`) stub before any store executes; faults, non-RAM pages, page crossings, or armed
  watchpoints step through `execution/maskmov.rs` (`MASKMOVQ`/`MASKMOVDQU`/`VMASKMOVDQU` stay on `system::MASKMOV`).
  256-bit `VPMOVMSKB` fuses both 128-bit halves into one 3-step `addp` tree and single 32-bit extract, with a 2-level
  `IsByteBoolMask` peephole omitting the sign-shift after byte compares (`vpcmpeqb`/`vpcmpgtb` + bitwise ops).
  Single-block `fexc` defers `ymm[255:128]` (`avx_high`) writebacks in an LRU register cache (eliding redundant zero
  stores via `AVXHighZeroInMem`) across a strict pure-register allowlist (`CanDeferWithoutMap`) and across faulting
  memory/gather ops (`CanUseAvxHighMap`) via `kind::AVXHIGHMAP` (`29`, `native_offset = insn_native_offset | 2`,
  `AVX_HIGH_ZERO = 0xFE`) side-table records (`FexcNoSRACoalesce` pins live deferred host vector registers past fault
  points); `BankSite::bank` applies `apply_avx_high_map` on fault, stub, or trap recovery, while non-allowlisted ops
  flush dirty `avx_high` before executing. PCMPxSTRx runs inline (the `svc #STRING` form is the tests' oracle).
- **Helpers.** 128/64 division (`svc #DIV_U/#DIV_S`), x87 transcendentals (`svc #X87`) and string compares are resident
  calls; everything else a block cannot do is a system instruction executed by the resident as a transaction.
- **Resident trips.** The gate resumes from its own frame where it can. Full exits and entries still transfer
  every live GPR and XMM register between that frame and the x86 bank. `each_register` gives the compiler fixed
  offsets. In 32-bit code the upper eight slots are scratch, zeroed on entry and ignored on return.
  `try_enter` writes the guest flag bytes directly at their ABI offsets on every full entry. It clears
  supervisor-only fields on entry to user code. The syscall handlers and full entry resolve fixed MSR indices
  at compile time and read the current vCPU's values at run time.

## Faults, stops and self-modifying code

- **Precise faults.** Every load and store is an access site in the block's record; a shadow miss or fault at a site
  is served in the resident by walking the guest tables, then the instruction is retried or the x86 exception is
  delivered with the guest state recovered at that instruction's boundary.
- **Precise stops.** A doorbell (host SPI or a peer's SGI) stops a vCPU at a block boundary: the rest of the
  interrupted block runs from a private copy whose exits are `STOP_WORD` (`cache::tail`), so no shared word is patched;
  a block with no tail form is stepped to its next exit.
- **Self-modifying code.** A write to a page holding translations kills its blocks (R4); when the running block came from
  that page, the writing instruction runs alone in the step slot (`code_written`). Host instruction fetches in
  `crates/host/src/execution.rs:copy_out` read naturally aligned 8-byte words via `AtomicU64::load(Relaxed)` (falling
  back to aligned `AtomicU32`/`AtomicU8` only at sub-8-byte end-of-RAM edges, with `gpa.checked_add(length)`), so
  concurrent naturally aligned 4-byte/8-byte cross-modifying code stores (such as x86 `xchgl` -> ARM64 `SWPAL`) are
  never torn across unaligned prefix/suffix fetches.
- **No stop for guest instructions.** No instruction a guest can execute stops the machine: it gets x86 behaviour or a
  recorded, guest-visible deviation (owner rule, November 6).

## 32-bit code

- **Mode.** A context bit says the code segment is 32-bit; the host sends `--bitness 32` and admission applies its
  32-bit rules (`admit_mode`). Mode switches are system instructions, so no link crosses modes, and a 32-bit and a
  64-bit block at one address are kept apart. Far JMP/CALL/RET between flat 32- and 64-bit user code, IRET, SYSRETL and
  SYSEXIT into 32-bit code run; non-flat default segments and 16-bit segments raise #GP at CPL 3 (deferred until a
  workload needs them); CPL-0 compatibility code goes to the boot interpreter.
- **Address wrap.** 32-bit user code runs under a third pair of shadow roots that map only the user space below 4 GiB
  (`shadow::COMPAT_LOWER_ROOT`, `crates/runtime/src/tables.rs`), so addresses wrap at 4 GiB with no extra code.
- **Segments.** Null FS/GS/DS/ES are context bits: an access through one compiles to a #GP. A limited FS or GS gets
  one limit check per instruction (`--fs-limited`, `--gs-limited`); Linux's 4 GiB thread segment needs none.
- **Reuse.** 32-bit answers share the 64-bit machinery: kept answers carry a tagged RIP (`tag32`: bit 62, the segment
  flags and the x87 guess), are relocated, cached on disk and pooled; 32-bit user code is shared position-independent
  (every guest-RIP move is `movz w; movk w; nop`).
- **x87.** Values are doubles in the fast mode; a unit of 32-bit code is compiled for the x87 stack top and tags of its
  request (`--x87-guess`) and keeps the stack in host registers across the block. The floating-point page owns the
  precision rules.
- **Resident instructions.** ARPL, BOUND, PUSHA/POPA and AAM (`execution/compat.rs`); string ops with an FS/GS source
  (`execution/strings.rs`).

## EL1 Tier-0 template compiler

`crates/abi/src/tier0/` is a zero-allocation, single-pass x86 / x86-64 → ARM64 template compiler that runs synchronously
inside the EL1 resident (`try_tier0` inside `reused()` in `crates/runtime/src/execution.rs`), avoiding the
`hvc #TRANSLATE` round trip, FEX IR/register allocation, and host admission for covered 64-bit and 32-bit compatibility
blocks.

- **Switch (`debug.translation.tier0`, default `true`):**
  - `true` (default): on an L2/reuse miss (after `apply_first` and `template` lookup, before `pooled()`),
    `try_tier0` compiles the block in EL1 and places it into the unified store; anything it declines falls straight
    through to synchronous blocking `fexc`. Admits all 64-bit privilege levels (CPL-0 and CPL-3) and 32-bit CPL-3
    compatibility mode (`CodeMode::Compat32`, `rip >> 32 == 0`, `compat_refused().is_none()`); declines under
    `REUSE_OFF`, debug/stepping, fences, and non-RAM pages.
  - `false`: synchronous blocking `fexc` path, with a single early return in `try_tier0` and zero layout or fast-path
    changes. Orthogonal to `debug.translation.promotion` (all four `(tier0, promotion)` combinations are valid; with
    `tier0 = false, promotion = true`, hot `fexc` pages still promote to Variant C multiblock regions).
- **Subset & ABI contract:** covers core 32- and 64-bit integer instructions — including `DIV`/`IDIV` (8/16/32-bit
  inline without modifying `NZCV` + cold `kind::DIVIDE` `brk #3`; 64-bit via resident `svc::DIV_U`/`svc::DIV_S` + cold
  `kind::DIVIDE` `brk #3`),
  `SHLD`/`SHRD` (32/64-bit and 16-bit imm8 `<= 16`), `POPCNT`, `SAHF`/`LAHF`, `PUSHF`/`PUSHFD`/`PUSHFQ`, `XLAT`,
  `LOOPNE`/`LOOPE`/`LOOP`/`JECXZ`/`JRCXZ`, `LFENCE`/`MFENCE`/`SFENCE`, `MOVNTI`, `RCL`/`RCR` (except memory `CL` and
  zero-count imm8), `CMPXCHG8B`/`CMPXCHG16B` (`caspal`), and 32-bit 1-byte `INC`/`DEC` — plus `LOCK` atomics / memory `XCHG`,
  and leaf SSE moves/XORs (gated on `CR0.EM`/`CR0.TS`/`CR4.OSFXSR`). Leaves `REP`/string operations (`MOVS`, `STOS`,
  `LODS`, `CMPS`, `SCAS` — which `fexc` compiles into zero-trap native EL0 loops), FP/SIMD beyond leaf moves, `0x67`
  addressing, system instructions, and a first instruction that crosses the page to `fexc`. Emits directly to FEX's
  exact `slice1` register map (`SRA`, where `SRA32 == SRA[0..8]`), boundary flag convention (`NZCV` with `C = !CF`,
  `x26` PF, `x27` AF), and commit-after-memory `Site` contracts so faults, split stores, split locks, and doorbell
  `cache::tail` stops work identically to `fexc` blocks.
- **32-bit compatibility mode & segments (`EmitConfig::{bits32, seg_null, seg_limited}`):** reuses the 64-bit decoder,
  liveness pass, and emitter with 32-bit pointer/stack width (`and x0, x8, #3` stack checks, 32-bit EA wrap, 3-word
  `load_rip_u32` relocations for lazy `cache::share` PIC, and a `base == index` `DirectIndex` guard so `access_aborted`
  never double-scales on 4 GiB wrap). Flat `FS`/`GS` add 32-bit base and tag `SEG_FS`/`SEG_GS`; null `FS`/`GS`/`DS`/`ES`
  emit `kind::GUARD` (`brk #1` `#GP(0)`, leaving `LEA`/`PREFETCH` untouched); limited `FS`/`GS` emit `fexc`'s 10-word
  inline check + `kind::SEGMENT` (`brk #14`) against `SEGMENT_SLOTS`. Hot 32-bit Tier-0 pages warm up and promote
  `Tier-0 -> fexc` through `HotPageRegionMode` (`shared_fast`/`reused`), while Variant C multiblock regions remain
  64-bit-only (`region_request` requires 64-bit mode).
- **Whole-block handoff.** Where straight-line code reaches an instruction Tier-0 does not support but `fexc` translates
  inside a block (FP/SIMD/VEX/x87 while SSE is enabled, `LOCK ADC`/`SBB`: `fexc_joins` in `tier0/mod.rs`), Tier-0
  declines the whole block, so `fexc` makes one block instead of a Tier-0 prefix and a `fexc` rest. The decision uses
  the decode loop's state at the stop; nothing has been emitted or placed. The block is still cut before that
  instruction when a conditional exit precedes it (it may never run), and before what would not join: system
  instructions, `LOCK NEG`, and forms `fexc` cuts or the resident runs. `blocks_cut` counts every block Tier-0 declined
  but for a first system instruction (`blocks_system`) or one that crosses the page (`blocks_cross_page`): handoffs, an
  unsupported first instruction, truncated bytes, a full emission buffer. `stop_index` counts the instruction each of
  those stopped at, and also the one that ended a block Tier-0 compiled.
- **Local instruction selection and fusion.** The emitter uses the existing flag liveness results to choose the
  destination of a compare or test, fold `ands`/`tst`/`subs`/`adds`/`IMUL`/`NOT` and narrow ALU sequences, and avoid
  copies on constant shifts and rotates. A 32- or 64-bit register `MOV` can supply the source of the next same-width
  register shift, rotate, or simple ALU operation if it overwrites the copied register (substituting both reads when the
  second instruction reads its destination twice), and `try_emit_mov_pair` pairs adjacent compatible loads/stores.
  Additional density peepholes emit `ldrsb`/`ldrsh`/`ldrsw` sign-extending loads directly, fuse `SIB+disp` addressing,
  fold flat `fs`/`gs:[const]` bases, elide redundant RIP `lo` moves in direct-PIC mode, fuse `SETcc+MOVZX`, emit
  direct-`x0` `RET`/`CALL`/`JMP` exits, and shrink `ColdStub::Split` stubs to 3–4 words with `cbz` returns. These
  choices add no extra block pass or allocation.
- **Lazy `PF`/`AF`, conditional exits, and cross-block lookahead (`debug.translation.flag_lookahead`, default `true`).**
  Both Tier-0 (`crates/abi/src/tier0/liveness.rs`) and `fexc` (`LookaheadExitFlags` in `tools/fexc/fexc.cpp`, gated by
  `--no-flag-lookahead`) look up to 16 instructions ahead on the same 4 KiB page across non-step, unfenced block exits
  (stopping conservatively with all 6 arithmetic flags live before any faulting site, unsupported/system op, or page
  boundary) to elide provably dead exit flag updates. Setting `debug.translation.flag_lookahead = false` disables this
  lookahead in both compilers (`Control::flag_lookahead_off` for Tier-0, `--no-flag-lookahead` for `fexc`, part of the
  compile cache key). Dual-track flag liveness defers `PF` and `AF` materialization across straight-line instructions
  via 0-byte `DeferredFlags` metadata encoded in `Site` (recovered lazily by `BankSite::bank` on fault, stub, or trap),
  and carries deferred flags into cold `ExitStub`s when the taken target needs them. Within a block, an adjacent `TEST`
  or 32/64-bit `CMP` can move flag setup into the taken exit stub when the branch target is canonical, the condition
  does not read parity, and neither PF nor AF is live on fallthrough; wide self-`TEST` followed by `JZ`/`JNZ` fuses to
  `CBZ`/`CBNZ` even across intermediate `Site` barriers when fallthrough flags are dead. Cold exit branches always use
  `cbz`/`cbnz`/`b.cond` (±1 MiB reach, never `tbz`/`tbnz`). Memory operands retain their original fault site and the
  stub uses the loaded value, so no memory access is repeated.
- **MOV & stack store checks.** Forward per-block 8-byte GPR alignment tracking (`aligned_mask`, gated by
  `EmitConfig::push_run_ok` bound to `stack_traps < STACK_TRAP_LIMIT`) lets the first naturally aligned 2/4/8-byte `RSP`
  store emit `fexc`'s 2-word `kind::STACK` check (`and x0, x8, #7; cbnz x0, brk #10`) and propagate alignment across
  stack/frame instructions. In `fexc`, straight-line runs of >=2 naturally aligned 4- or 8-byte stores to a non-`RSP`
  general register covering a bounded span (`span <= 128`, `Imm % W == 0`) emit a single same-page range check
  (`add x0, xR, #(span-1); eor x0, x0, xR; tbnz w0, #12, cold`) with a 2-instruction EL0 cold alignment filter
  (`and x0, xR, #7|#3; cbz x0, resume; brk #10`, `site.imm = span` without incrementing `stack_traps`) so aligned
  runs crossing a 4 KiB page boundary stay in EL0 without trapping to `step_from`. In Tier-0, generalized `StoreRun`
  merges two to eight consecutive stores sharing a plain common base and naturally aligned displacements behind one
  base alignment test (supporting mixed widths, interleaved byte stores, nonzero immediates, and SSE stores). The
  aligned path issues the stores in guest order; the unaligned path checks each access in turn, so a completed split
  resumes before any later check. This costs one extra `Site` per store except the last, whose original store
  instruction is reused.
  A RIP-relative store can omit the split test if its last byte fits on the same page as its first. Template reuse
  and PIC sharing preserve the page offset. Neither optimization applies to FS or GS overrides.
- **Unified store integration (R1–R7 unchanged):** single-page blocks only (`source_gpa[1] == u64::MAX`), body starting
  at `ENTRY_OFFSET` (`code + 4`, zero prologue slots or detached bodies). `EmittedBlock::hot_body_end` gives the exact
  hot/cold split point so Tier-0 blocks split in `cache::place_tier0` and `cache::copy` (`cache::split` re-points cold
  `kind::SPLIT` stub returns to `hot_at()`, restored by `admitted_tier0_return()` in `unlinked_word`/`share`/`copy`).
  Eligible 64-bit user Tier-0 blocks on ASLR-shared pages (`is_multi_va(gpa0)`, tracked in a
  lock-free 16 KiB per-store-epoch bitset when a second distinct VA maps the same physical frame, so
  single-process V8/SpiderMonkey JIT pages stay non-PIC; `EmitConfig::pic = true`, non-global,
  lower-half `rip >> 63 == 0`, `pic::reaches`, `REUSE_ON`, unfenced) emit `fexc`-PIC-ABI-identical code directly in one
  pass (`pic::STORE_BASE` at `+0`, `pic::form` 2–3 word RIP moves within `±16 MiB` and 4-word `pic::form_wide` via
  `SCR_T4` (`x24`) for `16 MiB <= |k| < 2 GiB` (`pic::WIDE_REACH`, matched by `pic_page(va)` / lower-half
  `pic::reaches`; upper-half `pic::reaches` keeps `±16 MiB` since direct Tier-0 PIC requires `rip >> 63 == 0` and
  `shared_at_ok` preserves bit 63, so upper-half PIC translations come only from `±16 MiB` `pic::rewrite`), aborting with
  `StopReason::PicReach` to retry with `pic = false` on `|k| >= 2 GiB` or non-canonical branches) and place directly as
  `TRANSLATION | PIC | TIER0` (`| GUARDED` when lower-half `ctlb_frame_ok`) with a split-PIC hot zone (`pic_pad = 8` in
  `Block::hot_body_for` and `cache::split`, placing `AND_PAGE` at `hot_body - 4` and `STORE_BASE` at `hot_body + 0`
  so `guard_words_pic` and `full_entry_at` enter the hot copy directly; `low_cr3()` L1 fills bypass `guard_words_pic`
  straight to `full_entry_at`, with the `LowCr3` window paused during `HLT` sleep and never entered on a CR3 load). When `reused()` matches a non-PIC `TIER0` template at a second ASLR virtual page, it marks `multi_va` and
  upgrades directly via `try_tier0(pic = true)` instead of `cache::copy`. When `tier0` is enabled and
  `is_multi_va(gpa0)` is set, eligible single-page 64-bit user `fexc` blocks also place directly as
  `TRANSLATION | PIC` (`| GUARDED` when lower-half, preserving hot/cold splitting), `prelink_placed` prelinks direct
  `Form::Local` / `Form::GuardedPic` exits out of `TRANSLATION | PIC` sources (checking `pic::reaches`,
  `WALK_GLOBAL == 0`, and `shared_at_ok`), and `lookup_with_page_record` probes `shared_fast` (frame-key L2) before linear L2 on
  `multi_va` 64-bit user misses. Non-PIC Tier-0 blocks keep `RELOC_MOVE` relocations so lazy `cache::share` applies
  automatically. Tier-0 blocks share the exact same lifetime as `fexc` blocks
  (R4 page-gen kill, R5 whole-store flush). `Block::flags` bit `TIER0` (`1 << 26`) is diagnostic only.
- **Counters (`Tier0Stats`, `k1.tier0`):** per-vCPU compilation, refusal, size, stage-tick (`mark`/`decode`/`emit`/`icache`/
  `publish`), and 512-bucket `stop_index` counters on the slow compile path, omitted from `k1` JSON when all zero.

### Hot-page Variant C multiblock promotion

`debug.translation.promotion = true` (default `true`; orthogonal to `debug.translation.tier0`) is natemu's sole
promotion mechanism (`MODE = 71`). It samples executing blocks at 100 Hz, tracks 4 KiB code-page hotness across vCPUs,
switches warm pages from Tier-0 to `fexc`, and promotes persistently hot single-page 64-bit CFGs (including SSE/AVX)
directly into unified-store Variant C multiblock regions with one page turnover and zero entry-slot or detached-body
machinery. Fast paths (`shared_fast`, `miss_fast`, `guard_miss_fast`, `link_fast`, `sys_fast`) stay clean of promotion
bookkeeping.

- **Sampling & hot-page state (`PromotionStore::hot_pages`):** a single `bell_intid` in per-vCPU `cache::Control`
  (`bell_intid`, `bell_held`, `bell_ready`, `profile_active`) serves both the EL0 profiler (`250 us` in `profile`
  builds) and promotion (`10_000 us` / 100 Hz default, configurable via `debug.translation.promotion_interval_us`).
  Halted vCPUs (`Events::halted` / `park_state`) are skipped on the host, and `bell::bells_only`/`bell::wfi` consume
  pending bells without waking or charging guest IRQs. `bell::hot_page_sample` (`hot_page_sample_gate_in`) samples
  live non-`REGION` blocks with `STEP | TAIL_FLAG | SYSTEM | INTERPRETED == 0` (both `TIER0` and single-block `fexc`,
  including split/copied and `TRANSLATION | PIC`), aggregating per 4 KiB frame `(store_epoch, frame)` in the 16K
  disjoint 8-way lock-free seqlock table `PromotionStore::hot_pages` (2,048 sets of 32-byte `HotPageEntry`, 512 KiB
  plus 256 B `hot_page_set_locks` inside the existing 2 MiB store `Header`, cleared on quiescent
  `reclaim_store_stopped` / `host_flush` and expired automatically by `Header::epoch`).
- **ABI (`MODE = 71`, `NFXOBJ` v6):** `code_object::Header` (128 B unchanged) carries `SETTING_REGION = 16`,
  `stops_offset: u32`, `stops_count: u32`, and `span_lo: u16` (lowest covered guest page offset,
  `guest_bytes == span_hi - span_lo`), naming a sorted table of 8-byte `RegionStop { native_offset, guest_offset }`
  records. `cache::Block` (size and 16 B alignment unchanged) carries `Block::REGION = 1 << 29`, reuses `_pad_spec` as
  `(span_lo: u16, region_stops: u16)`, and lays out trailing record metadata contiguously as
  `[Site[]][RegionStop[] (if REGION)][u32 Reloc[] (if RELOCATABLE)]` so relocatable and direct-PIC regions carry both
  stops and guest-RIP relocations.
- **Qualification & single turnover (`HOT_PAGE_STATE_REGION = 5`):**
  - `TIER0` samples advance `Cold -> Warm` (`promotion_warm_threshold`, default `4`, publishing `prefer_fexc`
    immediately so new misses skip Tier-0) and then `Warm -> TurnoverPending` (`promotion_hot_threshold`, default `12`,
    `0` = `Warm`-only; fallback stop at `K_hot + F` via `Ring::Promote`, `promotion_fallback_samples`, default `2`).
  - Non-`TIER0`, non-`REGION` `fexc` samples count in both `Cold` and `Warm` (covering `tier0 = false`, pure-`fexc`
    FP/SIMD pages, and mixed pages) toward `promotion_region_threshold` (default `20`, `0` disables `fexc -> region`
    turnover; fallback at `K_region + F`) -> `TurnoverPending`.
  - Servicing `Control::hot_page_queue` at `find_from` enforces a single turnover winner per `(store_epoch, F, G)` via
    publish-before-bump CAS `(Warm|TurnoverPending, G) -> (Claimed, G + 1)` before calling
    `cache::retire_page_for_promotion(F, G)` (code-only conditional `SeqCst` CAS on `PAGE_GENS` with `GEN_ROLLED - 1`
    and 16-bit wrap guards, keeping `CODE_PAGES` intact under `recheck_after_store`'s R4 ordering), committing
    `Claimed -> HOT_PAGE_STATE_REGION` directly on success or rolling back to `Cold` on failure so `prefer_fexc` never
    leaks across SMC/OS page reuse. Once in `HOT_PAGE_STATE_REGION`, neither `TIER0` nor `fexc` samples re-trigger
    turnover. `HotPageRegionMode::{None, Claimed, Active}` distinguishes the in-flight publish-before-bump window
    (`Claimed`) from post-bump `Active` (`HOT_PAGE_STATE_REGION && current_gen == expected_gen`), while
    `page_prefers_fexc` remains active across `{Warm, TurnoverPending, Claimed, Region}`.
- **Diagnostics:** `Sample` v3 (`crates/abi/src/sample.rs`, `VERSION = 3`, 48-byte records carrying `block_id`,
  `code_class`, and full 64-bit `store_epoch`; `bell::classify_code_class` checks `TIER0` before `hot_size != 0`),
  `K1.promotion` (`PromotionStats`: `warm_pages`, `turnover_attempts`, `turnover_committed`, `turnover_aborted`,
  `fallback_stops`; omitted when all zero), and per-vCPU `natemu-promotion` JSON lines on stderr under
  `debug.run.counters`.
- **Unified ASLR sharing (`HotPageRegionMode`, direct-to-PIC regions & host `RegionAnswers`):** in `Claimed`,
  `shared_fast()` declines and `reused()` skips straight to `REQUEST_TRANSLATE`; in `Active`, `PAGE_GENS` has already
  bumped so any `gens_live` non-`TIER0` `TRANSLATION` is post-turnover (either a `TRANSLATION | PIC | REGION` or a
  declined-fallback `TRANSLATION | PIC` single-block `fexc`), allowing `shared_fast()` and `reused()` to serve it via
  `template_filtered(..., allow_tier0 = false)` with zero host exits (skipping `try_tier0` and `pooled` on miss). On a
  64-bit non-step `REQUEST_TRANSLATE` miss on a region-preferred page, the resident sets `State::region_request = 1`;
  the host reads the 4 KiB page directly from `Area::ram` at `s.fetch[0]`, checks `Answers`'s sharded `RegionAnswers`
  cache (keyed by `(half, page_off, inline_flags, sha256(page[0..4096]))` with full `(read, [u64; GATING])` matching;
  admitted entries share `AnswerAllowance` and relocate via `relocation::object`/`relocation::kept`, while declined
  entries live in a standalone 65,536-entry ring), and sets
  `state.relocatable = u64::from(cuts.is_empty() && safe_32bit_window(rip & !0xfff))`. Eligible relocatable regions place
  directly as `TRANSLATION | PIC | REGION` (`| GUARDED` when `ctlb_frame_ok`) inside `cache::place`, allowing dead
  `GUARDED | PIC | TIER0` stubs to forward directly (`NOP -> b`) to the new `GUARDED | PIC | REGION` stub; `guest_rip_at`
  and `try_step_region_entry_shadow` recover exact alias RIPs via `cache::running_rip(b)`.
- **Variant C (+ SSE/AVX) CFG compiler (`tools/fexc/fexc.cpp` `DiscoverRegion` & FEX `3a371bb`):** discovers
  single-page `[0, 4096)` CFGs (both reducible and irreducible multi-entry loops) within budgets of `<= 32` blocks and
  `<= 384` instructions, requiring at least one closed loop or internal taken edge plus join. `MAX_LINK_POINTS = 8`
  ranks the hottest 8 external literal exits into `svc #LINK` slots (in-cycle non-cut
  fallthrough/taken -> non-cycle non-cut by BFS hop -> `CALL` -> cut; `CALL` exits never merge) and routes any `>8`
  colder external literal exits through `FexcSharedDispatchLabel` (`InsertGuestRIPMove(TMP1, NewRIP)` +
  `FexcDispatchExit()`, carrying `RELOC_GUEST_RIP_MOVE` verified by admission `computed_exits()`, 0 link slots;
  `fexc_region_limit_links`). Admits integer, `DIV`/`IDIV` (including 64-bit via `svc::DIV_U`/`svc::DIV_S`), plain
  non-`LOCK` memory RMWs, straight-line LSE atomics (`LOCK` arithmetic/logic, memory `XCHG`, `CMPXCHG`, `XADD`,
  `CMPXCHG8B`/`16B`; only `LOCK NEG` cuts), `CALL [mem]`/`PUSH [mem]`/
  `POP [mem]`, and standard SSE/SSE2/SSSE3/SSE4/AVX/AVX2/FMA/`VMASKMOV*` scalar/vector ops plus `--bulk` inline AVX2
  gathers (setting `admitted.bulk`, keyed by `RegionKey.inline_flags`, cutting `x87`, `MMX`, `mmreg`, non-bulk or
  `--no-inline-gather` gathers, `XSAVE`/`XRSTOR`, `LOCK NEG`, `REP`/strings,
  `SYSTEM`, CPL-0 inline self-exits, `CALL +0` fallthrough, non-root `EVEX`/`decoder_error` as external
  exits while declining root `EVEX`, and any host breakpoint/limit/fence on the page). For 256-bit AVX2 loops (without
  `vzeroupper`/`vzeroall` or trapping FP modes on FP regions), `PlanRegionPinnedAVXHigh` pins up to `K <= 10` hottest
  `avx_high` halves across internal branches and backedges in `v{16-K}..v15` (`FPRFixed` 16..25, shrinking RA's FPR
  pool by `K` with adaptive `K -> K-2 -> ... -> 0` spill backoff, gating extra slots `6..9` to 256-bit read-only
  constants or multi-use in-cycle 256-bit registers and scaling `Core.cpp`'s `FexcAVXHighBudget` to the free `RAFPR`
  pool): the entry prologue emits `ldr q{16-K+k}, [x28, #avx_high]`
  before the first PC entry, external exits emit epilogue `str`s for every writable pinned slot (including implicit
  `YMM0` zeroing by `VPCMPESTRM`/`VPCMPISTRM`, guarded in depth by clearing `fexc_region_pin_ro` in `StoreContext`),
  and `AugmentRegionPinnedAvxHighMaps` merges writable pinned slots into every site and `RegionStop` `AVXHIGHMAP`. Multiple `RET`/computed exits and `>8` cold
  literal exits share one `RELOC_DISPATCH_BRANCH` (`b .`) tail word (each exit loads its target RIP into `x0` and
  branches there). Irreducible multi-entry loops are handled via 3-color DFS from block 0 (fallthroughs ordered before
  taken edges), marking every DFS backedge target as a canonical `RegionStop` header. Finalized blocks are emitted in
  hot-trace / fallthrough-chain order (entry first, in-cycle chains contiguous, cold blocks last), with a `loop_core`
  fallback when cold post-loop tails exceed stop-bound, spill, byte, or exit budgets, and mid-block `RegionStop`
  splitting across up to 8 splits / 16 lowering passes (`AnalyzeRegionStopBound` weighted DP) when a single block exceeds 512 native
  words. `FexcAlignedMask`/`FexcAligned16Mask`/`FexcAligned32Mask` alignment propagation runs as a monotone fixed point across the CFG (including non-entry
  `RegionStop`s and loop backedges, intersecting incoming masks at joins in `JIT.cpp`). Every region emits an
  unconditional `+4` entry `NOP` and a `NOP` at each canonical `RegionStop` header, with `FLAG_ALL` pinned on canonical
  stops in `RedundantFlagCalculationElimination`, `FoldBranch` forbidden into canonical stops, and `OptimizeParity`
  iterated to fixed point across the CFG.
- **Mandatory release admission & debug `iced-x86` cross-check (`crates/host/src/admission.rs`, `structure.rs`):**
  `verify_region()` runs unconditionally in release builds (independent of `--code-shape`) and enforces:
  `0 <= span_lo <= (rip & 4095) < hi <= 4096`, `guest_bytes == hi - span_lo`, `spill_bytes == 0`, matching `RELOC_GUEST_RIP_MOVE` on every `ComputedExit::Literal`,
  `stops_count > 0`; `RegionStop` exclusion from `+0`/`+4`/exits/`svc`/`dispatch`/stubs/FMA/interior sealed moves,
  pinned `avx_high` epilogue stores, and access-site instructions; `region_exit_entry` matching only exact `(rt, imm)`
  epilogue `str q{6..15}, [x28, #0xc0..0x1b0]` pairs loaded in the entry prologue `(ENTRY_OFFSET..prologue_end)` in
  strictly increasing `rt` order and rejecting any branch into `(entry, exit_end]` (skipping epilogue stores or exit
  move words); `ComputedExit::Literal` verification (0..=3 `movk` walkback, `move_sequence`, empty
  `branches_into(entry, src)`, `stop_forbidden` on `entry..=branch_at`, skipping `GUARD` for literals);
  region `link_point` sealing via `branches_into(at, words.end)` blocking backward branches from after `svc #LINK` into
  `(lp.offset, svc_off]`; reachability and 3-color DFS acyclicity after cutting at `RegionStop`s and external sinks;
  DP longest-path `<= 512` retired native words from every reachable interruptible word (including inside probes via
  their return offset) to a stop or sink; `NZCV_SAVED`/`NZCV_PSTATE`/`cf_inverted` proof across all paths to sites,
  stubs, and computed exits; unified 16-step cycle-safe `walk_trivial_chain` (accepting only pure architectural x86
  NOPs and 64-bit unconditional direct near `jmp`s `0xeb`/`0xe9` without `0x66`) shared by `trivial_chain_reaches`,
  `push_trivial_chain_targets`, and `verify_region_iced` (with a dynamic `vec![false; entries.len()]` visited bitset so
  `>64` `PcEntry` items at one `native_offset` cannot shift-overflow); and monotone fixed-point alignment proof
  (`Verifier::aligned()`, intersecting incoming masks across non-entry `RegionStop`s and loop backedges while preserving
  `ProbeBranch` return edges). Debug/test builds and
  `--code-shape` additionally run an independent `iced-x86` decode over `snapshot[lo..hi]` verifying instruction
  boundaries and CFG edge fidelity.
- **Resident execution, inclusive span, bounded stops & guards (`crates/runtime/src/cache.rs`, `cache_s1.rs`,
  `execution.rs`):** `REGION` blocks place unsplit (`hot_size = 0`) with single-page `guard_lead` (`crosses = false`).
  All span consumers (`limited`, `debug_refuses`, `lin_keys`, `l1_filter_mark`, `check_l1_lists`, `check_invlpg`,
  `direct_limits_held`, `forward`, `check_links`, `region_evidence`) use inclusive `(first, last)` `block_span`
  (`last = first + guest_bytes - 1`, preventing wrap on the top canonical page). Private tail copies preserve
  `TAIL_FLAG | REGION` and `span_lo` (reading `RegionStop[]` through epoch-checked `tail_origin`); `cache::tail` arms
  every `RegionStop.native_offset` with `STOP_WORD`, and `doorbell`/`stopped` recognize `region_stop_boundary` to bank
  canonical architectural state (`cf_inverted = true`) and apply the stop's `AVXHIGHMAP` (`stop_at_region`). Fault, MMIO, step, and diagnostic paths resolve RIPs via
  page-base `guest_rip_at(b, guest_offset)` (`(rip & !0xfff) + guest_offset` when `REGION` is set). Under `RFLAGS.RF`
  or interrupt shadows, `region_needs_step(s)` only forces single-stepping on `REGION` blocks when `mov_ss != 0`, or
  when `RFLAGS.RF` is set alongside active debug breakpoints (`DR7_ENABLES != 0`), `RFLAGS.TF`, or `s.debug != 0` —
  plain `RF` (set on `#PF` `IRETQ` frames with `DR7 == 0`) and `sti_shadow` (without `mov_ss`) enter `REGION` directly
  (`first_test_fires` checks `entry_goff = (block.rip & 0xfff) as u32` for `!AFP` `DENORM` checks at region entry).
  When a loop-header `REGION` entered under `sti_shadow` (`shadow_entry`) or `RFLAGS.RF` (`rf_entry_pc`) is interrupted
  in `[ENTRY_OFFSET..=stops[0].native_offset]`, shared `try_step_region_entry_shadow` (invoked by both `doorbell` and
  `resume_interrupted` before `cache::tail(b, true)`) banks canonical state at `b.rip` (applying `stops[0]`'s
  `AVXHIGHMAP` when `offset == stop_off` so loop-carried pinned `ymm[255:128]` writes survive), clears stepping state, restores
  `sti_shadow` if active, and steps one instruction via `step_here`; `step_taken` preserves `rf_entry_pc` while `elr`
  remains within `[ENTRY_OFFSET..=stops[0].native_offset]` and clears it once past `stops[0]`. `aborted_slow`,
  `step_fp_site`, and `step_taken` continue to exclude `REGION` origins from first-site `RF` ownership.

### Promotion design constraints

Every single-block promotion mechanism (and future multiblock or worker follow-up) adheres to these five invariants:

1. **Entry-only hand-over (no partial incoming-caller tracking):** switch traffic at the superseded block's entry
   (`nop → b` when legal and in reach, lazy trap fallback otherwise); never maintain partial caller lists (`patch[4]`).
2. **Quiescent bulk reclaim (no live ID reuse):** never reclaim or reuse block IDs or code while any vCPU or table can
   still reference them; free only whole units (whole store, or whole Tier-0 generations) at a quiescent barrier that
   drops all private holders wholesale — no selective per-vCPU purge and no scattered epoch/liveness checks.
3. **Strict lifetime ordering (no long-lived → short-lived links):** a longer-lived block (Tier-1, or an older
   generation) must never hold a direct link or guard-forward into a shorter-lived block unless both share the exact
   same lifetime (whole-store flush).
4. **Near-zero off-path cost and clean fast paths:** when Tier-0 is off, layout and fast paths (`miss_fast`, `link_fast`,
   `guard_miss_fast`) stay untouched (no R0 reservation); when promotion is on, never drain completions or run promotion
   bookkeeping on fast paths.
5. **Branch reach is an optimization, never a correctness invariant (and promote only the hot minority):** never tie
   safety to `±128 MiB` `b` reach (no far-stub claim races or region-layout fights), and avoid low thresholds (`K = 16`)
   that compile most blocks twice and shatter Tier-1 hot-zone locality in completion order.

### Ruled-out tiering and tracing designs

- **EL0 interpreter (`el0-interp`):** 3–200 execution dead zone, async queue shattered hot-zone spatial locality
  (`+8.6%` warm guest regression), `stale_seq` drops, and P-core contention from spinning workers.
- **Profile-based linear traces (`exp-trace`):** tail duplication doubled user code bytes, hurt PIC sharing, and
  exploded `l1_miss_traps`.
- **`SLOTTED`/`DETACHED` single-block entry-slot promotion (`MODE = 66`):** replaced `TIER0` blocks in-place via entry
  `NOP -> B` slots and separate detached chunks; superseded by unslotted hot-page Variant C multiblock promotion and
  removed in `MODE = 71` (~8,000 lines deleted).

## Open items

- A guard or computed-exit check tests bits 63 and 47 only: a non-canonical target may #GP late (unverified).
- A host device copy can publish before stale code on its pages is drained (the clear-to-post window; unfixed).
- `guest-mem` at 1 vCPU trails `main`: the kernel's guard stubs between global pages and three resident costs (U7).
- Returns still go through the dispatcher (return prediction was removed, November 24, at the owner's request).
- Load flakes in `shared-stop-d5`, `shared-flush-store` and `k1-place-global@3`, seen at the store's landing gate.
- Active Direction-2 / web-performance work is tracked in
  [web-perf-directions-2026-12.md](../work/web-perf-directions-2026-12.md), leaving three remaining high-leverage leads vs
  user-space FEX: collapsing the translation pipeline (below-FEX Tier-0 / async compilation), trimming inline safety
  checks and L1i code density, and cutting V8/sparse shadow paging overhead (such as 2 MiB descriptors); earlier parked
  designs are listed on [the decisions page](decisions.md).
