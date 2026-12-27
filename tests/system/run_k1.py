#!/usr/bin/env python3
"""K1 checks: the code cache across CR3 loads, INVLPG and control changes (boot-features plan, K1).

The cases are k1.py's (suite `k1`). run_pic.py, run_stop.py, run_s4a.py and run_fault_around_mutations.py still start this file:

    tests/system/run_k1.py --fexc FEXC --out DIR [--launch FILE] [--cpus 1 2 3 4] [--programs a,b] [--check-block-at]
        [--host HOST --runtime RUNTIME]

Each CPU i of N runs the same body (`programs.sys_text`: CPL 0, its own tables A and B at `programs.SYS_T(i, k)`) and
calls the code at linear V = SYS_D(i) (`lea r13, ...; jmp` V; the code is `mov eax, k; jmp r13`), which table A maps to
frame F1 (k = 1) and table B to F2 (k = 2):
- `remap-invlpg`: V's PTE in A changed to F2, then INVLPG: the next call runs F2's bytes; back to F1, INVLPG: F1's.
- `remap-invlpg-a32` (I10): the same with `invlpg [eax]` (0x67) and a garbage upper half in RAX: the truncated address.
- `remap-cr3`: the same change followed by a CR3 reload instead of INVLPG.
- `cr3-switch`: K rounds of CR3 A, call, CR3 B, call: each space's own bytes every time (r8 = K, r9 = 2K).
- `dormant-write`: F2's code rewritten through its identity address while A is loaded (the block from it idle in the
  cache): back in B the call runs the new bytes.
- `remap-link`, `cr3-link`: `remap-invlpg` (three calls each side) and `cr3-switch` through direct jumps, which the
  linker links to V's block: a link into a block whose mapping changed must not be taken.
- `cross`: an instruction crossing into a remapped page: INVLPG of its second page alone, then a third frame with a CR3
  reload (only the second page's walk tells the blocks apart).
- `straddle`: the same at 0x1ffffe, across a 2 MiB boundary (the INVLPG region filter must see the block's last byte).
These eight run at block sizes default and 1 at N CPUs and are compared with the whole final state the program leaves
(tests/system/k1_expected.py: written from the program; QEMU system mode's answers, which decided it before, are equal to it).
"Compared with QEMU" below means compared with that expected state.
- `no-invlpg` (natemu only, the TLB rule): the PTE changed with no invalidation: the next call may run either frame's
  bytes; after INVLPG, F2's.
- `global` (natemu only): CR4.PGE on, A's V global: after a CR3 reload (the block found global) and two loads of B the
  architecture allows either frame (MOV CR3 keeps global entries, SDM Vol.3 4.10.4.1), and natemu must keep the global
  block: r9 = r10 = 1 asserted; after a CR4.PGE toggle, F2's; A's PTE then changed to F2 with a CR3 reload: either; after
  INVLPG, F2's.
- `walk` (natemu only): the revalidation walk under B writes the A bit of a PTE on the block's own frame, the PTE being
  the instruction's immediate: the block dies in its own lookup and the new bytes run.
- `pf-remap` (natemu only): V made not present without INVLPG, a load faults, the handler maps F2 without INVLPG: the #PF
  invalidated V, so the call runs F2's bytes.
- `contexts` (natemu only, perf chunk 5): one block called through the dispatcher under six code contexts in turn (MXCSR
  masks, CR0.TS), more than the dispatcher's L1 tables: each runs, or takes #NM or #XM, by its own context only; then an
  INVLPG, a code write and a CR3 reload made under one context reach the block another context's table holds. Perf
  chunk 19: two RIPs sharing one L1 entry (the same low 16 bits) called in turn each run their own code, and a CR3 reload
  under another context reaches the entry's last owner. Two-way L1: three such RIPs (one set, three RIPs: they evict each
  other) run under every context of every round, tables cleared and reused around them.
Perf chunk 8 (links kept across TLB events):
- `place-global` (natemu only): a block placed from a global page under CR4.PGE is global at once: V remapped with no
  INVLPG and a CR3 reload, natemu keeps the old frame (the architecture allows either; r9 = 1 asserted); INVLPG: the new.
  A block crossing from a global page into a non-global one placed, its second page remapped with no INVLPG, a CR3
  reload: the new bytes (rsi = 0x200, required). PGE off: a block placed from a page with G set is not global (rbp = 1).
- `invlpg-page` (natemu only): INVLPG of one 4 KiB page leaves the blocks and links of another page in its 2 MiB region:
  three calls of N from one jump site (linked), N remapped with no INVLPG, INVLPG of V, three more calls through the kept
  link run the old frame (r9 = 3; the architecture allows 3-6); INVLPG of N: the new.
- `invlpg-large` (natemu only): code in a 2 MiB page, its PDE changed with no INVLPG of the code's page, INVLPG of another
  4 KiB address in the large page: a load and the call both see the new frame (rbx = 0x22, r9 = 2; every TLB entry of the
  large page goes, SDM Vol.3 4.10.4.1). QEMU 11.1.2 loads 0x22 but runs the old block (r9 = 1): its jump cache keeps it.
- `pf-large` (natemu only, perf chunk 19): `invlpg-large` with a #PF instead of the INVLPG: the PDE made not present (no
  INVLPG), a load from another 4 KiB page of the large page faults, the handler maps LF2 (no INVLPG): the call runs LF2's
  code (r14 = 1, r9 = 2; a #PF invalidates the entries for the faulting address, every one of a larger page).
- `large-alias` (natemu only, perf chunk 19): a large block at LP + 2 GiB (the same bit of `Control::large_regions`) placed
  before LP's: an INVLPG of another page of LP still cuts LP's block (r9 = 2).
- `large-reval` (natemu only, perf chunk 19): LP mapped by 4 KiB pages, then by the large page of the same frames with a CR3
  reload: the block is revalidated as large, and an INVLPG of another page of LP cuts it (r9 = 2).
- `large-64`, `large-65` (natemu only, perf chunk 19): large blocks in 64 and 65 regions (as many as `Control::large_list`
  holds, and one more): an INVLPG of another page of the last region cuts its block (r8 = 64 or 65, r9 = 2).
- `pf-relist` (natemu only; linear chains hold only current blocks): B on V run, made stale by a CR3 reload and called
  (revalidated while still on its chain: it must not be pushed again), stale again; an INVLPG of V drops it from its linear
  chain without cutting it; B called again (revalidated: back on its chain); then `pf-remap`'s sequence: the #PF must still
  reach B, so the call runs F2's bytes (r8 = r12 = r10 = 1, r14 = 1, r9 = 2). `pf-relist-cross`: the
  crossing block of `cross`, the INVLPG and the #PF on its second page (its second chain); `pf-relist-straddle` the same at
  0x1ffffe; `pf-relist-global`: V global under PGE, stale by a global flush, and a CR3 reload before the #PF (the block stays
  current through it: the #PF must cut it, not drop it); `pf-relist-large`: the block of `pf-large`, the INVLPG and the #PF
  at another 4 KiB page of its 2 MiB page.
- `cross-link`: `cross` through a direct jump from the first page into the crossing instruction: the link is not local (its
  target has a page its source lacks) and goes at the INVLPG of the second page alone.
- `local-gpa` (natemu only): a link from S into T on S's page made after the page was remapped with no INVLPG (S from F1,
  T from F2); back to F1 with no INVLPG and a CR3 reload: S runs and must reach F1's T (r10 = 1): the link is not local.
- `local-write`: V global (PGE), three linked calls R -> S -> T from one jump site R (S and T on V's page); INVLPG of V
  (S -> T stays, local; R -> S goes); three calls; a CR3 reload (R -> S stays: S global); CPU (i + 1) % N rewrites T's
  immediate (CPU i's own at N = 1) and the CPUs hand over (CPUID after): three calls from R must run the new bytes.
- `kill-out` (drain fix): S on V's page (`mov esi, 1; jmp T`) links to T on another page (three linked calls from one jump
  site); CPU (i + 1) % N rewrites S's immediate (CPU i's own at N = 1): S dies with a live link out to T, which stays;
  three calls run S's new bytes (rsi = 3) and T again.
- the independent review's adversarial programs (`adv_setup`: NX, SMEP and U/S changes, code remapping its own page,
  one frame at two linear addresses rewritten, global/non-global crossings, a fetch #PF then remap), against QEMU but
  `pf-fetch` (either outcome by the TLB rules).
Perf chunk 10 (reuse inside the resident, natemu only; aliases above 4 GiB, values and least copies asserted):
- `reuse-alias`: a frame at RV1 in table A and RV2 in B: RV2's blocks are copies, with RV2's `lea [rel]` and return address.
- `reuse-write`: the frame written after a copy: the copy dies with its template; a third alias is not copied from a dead one.
- `reuse-remap`: B's alias remapped to another frame with INVLPG: its own bytes, not a copy of the first frame's block.
- `reuse-cross`: a block crossing into a second page is copied where both frames are the template's, not where the second
  differs (a refusal counted).
PIC study stage 3 (shared translations, natemu only; the program driver shares every privilege level's templates, so these
CPL-0 programs run shared code; values asserted, and the least instances, checked and local links): frame RL holds Y
(`mov ebx, k; lea rax, [rel $$]; jmp .b; .b: call .n; .n: pop rsi; jmp r13`: rax = the alias, rsi = alias + YN, a local
link inside it) and, at 0x800, X (`jmp` to Y); frame RT a trampoline page (`jmp` RV3 at 0, `jmp` RV1 at 0x100):
- `pic-two`: RL at RV1 and RV3 of one address space: Y placed at RV1, shared at RV3 (an instance, its local link), entered
  at RV3 through an L1 entry and through a checked link from RT, then at RV1 again through RT and through L1.
- `pic-fork`: Y shared, its instance at RV1; the same address RV1 in table B (a forked child's): the instance found again.
- `pic-invlpg`: instances at RV1 and RV3; RV3 remapped to RL2 (`mov ebx, 2`) with INVLPG: RV3 runs RL2's code, RV1 RL's.
- `pic-write`: RL rewritten (`mov ebx, 3`) while both instances have live L1 entries: both run the new bytes.
- `pic-abs`: X absolute at RV1 linked into Y's instance there (an absolute block into shared code on its own page: checked);
  in table B at RV2, X shared too (a second process at another address): its link into Y is local.
- `pic-pge`: checked links live through two global TLB flushes (CR4.PGE off and on): every call runs its own code.
- `pic-gmap`: CR4.PGE on, RV3's PTE made global with INVLPG: the walk finds a global mapping for Y's instance, which goes;
  RV3 then runs an absolute block (the same values).
- `pic-ctx`: X (absolute) checked-linked into Y's instance under one MXCSR context, then four other contexts take every
  L1 table (the first one's given to another context: its dispatcher slot misses meanwhile), back under the first: X runs
  Y (values).
- `pic-twosrc`: the trampoline page at RVT and RVT2 (shared: two live instances of the source at different pages), each
  jumping to its own alias of Y (RV3, RV5): the one checked link (a dispatcher probe at each instance's x0) reaches each.
- `pic-cow`: Y shared in table A (RV1, RV3); table B maps RV1 to RL2 (a fork whose child wrote the page): B's RV1 runs
  RL2's code, A's both RL's after.
- `pic-twoframe`: as `pic-twosrc`, RV5 mapping RL2: the one checked link reaches RV3's instance and RV5's other frame.
- `pic-xm`: Z (`divss` by zero) shared, reached by an absolute block's and a shared trampoline's checked links under
  MXCSR A (masked); four other contexts take the L1 tables, one (0x1d80) unmasking ZE: there the same links raise #XM
  (the handler counts), back under A they run Z.
- `pic-flush`: `pic-twosrc`, a flush (a new instruction breakpoint, DR7), `pic-twosrc` again: the same values.
- `pic-write2`: RT linked into Y while Y is absolute at RV1, Y then shared through RV3 (the absolute block stays), RL
  rewritten: both the link's target and RV3 run the new bytes.
- `pic-pfault`: W (on RL) local-links to a block that page-faults (a zeroed PTE): the handler sees the alias's fault RIP
  and CR2, at RV3 (shared) and RV1.
- `pic-xwrite`: Y's instances live with L1 entries; CPU (i + 1) % N rewrites CPU i's RL (CPU i's own at N = 1) and the
  CPUs hand over (CPUID after): both aliases run the new bytes.
- `pic-rep` (review of stage 3, finding 2): R (on RL) copies 64 bytes with REP MOVSB to the CPU's own page (DST), placed
  at RV1 and shared at RV3: every run completes the string (RCX 0, RDI past it), under `run_pic.py`'s stops too.
- `pic-repexit` (the BAD_LINK the slices hit): RE (on RL) starts with REP MOVSB, its points the REP's self-exit and
  the block after it (N, `mov ebx, 13; jmp r13`). N placed at RV5 first (absolute there); RE at RV1, then at RV3 with
  RCX = 0 (shared: the point to N linked locally, N an instance there); then at RV5 with RCX = 1: the self-exit
  finishes the string and goes on to N, absolute at RV5, which the linker must not link the point to N for (the exit
  was not through it): values, no halt.
- `pic-again`: `pic-two` twice, its values from the second run, #GP and #PF resuming at the call's return (`run_pic.py`'s
  forge modes: forged only in the first entries, whose faults the handler skips; the second run exact).
- `pic-cross`: a block crossing into a second page (`reuse-cross`'s: `lea rdx, [rel]` then `mov eax, imm32` whose
  immediate ends on the next page) placed at RV1, shared at RV3; RV3's second page remapped to RLC (0x200) with INVLPG of
  that page only, then unmapped (INVLPG) and mapped back to RL2 (INVLPG): each run reads the second page's current frame.
- `pic-now`: Y placed at RV3 first (absolute there), X at RV1, then X at RV3 (shared): its link into Y at RV3, an absolute
  block on its own page and frame, shares Y at link time and is local; RL then rewritten: both aliases run the new bytes.
- `pic-user`: `pic-two` with `debug.translation.pic = "user"`: CPL-0 code is never shared (SHARES 0), the same values.
Split-check plan step A (a probing split stub's `adr` re-pointed at its block's hot copy; natemu only, values asserted): frame
RL holds PB (`mov ebx, 11; lea rax, [rel $$]`, then an 8-byte store of RAX across the CPU's pages d + 0x5000|0x6000 and a
16-byte MOVUPS of (RAX, RBX) across d + 0x7000|0x8000, then `jmp r13`), the stored bytes cleared before each call and read
back after it (r8, r9, r10; then r12, r14, r15):
- `probe-copy` (`debug.translation.pic = "off"`): PB placed at RV1 (split, its stubs' returns in its hot copy), then copied to RV2 of table
  B (the copy's code from the template's words as admitted, its own split, the reuse check) and run there three times.
- `probe-share`: PB placed at RV1, then shared at RV3 (the translation from the template's words as admitted, its proof)
  and its instance run three times (at least one instance).
Instance eviction has no case: instances are freed with the arena at a flush (stage 3), which the flush tests cover.
Cross-vCPU reuse (the host-published template pool, chunk 3 of its plan; natemu only, run with `--pool`, block sizes default
and 1, the reuse check on (`--code-shape`) and off; a DR7 write flushes the cache, so the next request finds no template of its
own and asks the pool; counts are per CPU, a peer may serve a first request too, so hits are least counts):
- `pool-peer`: a frame at RV1 (table A), the cache flushed, the alias RV2 (table B) served from the pool: RV2's values.
- `pool-frame`: the same bytes in another frame (RV1 -> RL, RV3 -> RLD): served by content, with RV3's values.
- `pool-smc`: a pool-served copy, then a peer rewrites its page (`pic-xwrite`'s handshake; the CPU's own at N = 1): the copy
  dies and the new bytes run; then a byte past the key's four lead bytes changed: the entry is found and refused for its bytes.
- `pool-ctx`: `divss` by zero compiled under a masked MXCSR, the cache flushed, run under an unmasked one: #XM is raised (the
  entry of another context is not served), then masked again: it runs; then under CR0.TS: #NM, and without it: it runs (the
  programs are CPL 0: no program here runs a pool block under another CPL, whose context bits are keyed alike).
- `pool-cross`: a block crossing into a second page: served where the second frame is the entry's, refused for its bytes where
  it differs.
- `pool-wrap`: a 64 KiB ring (`debug.pool.ring_kib`, a 4096-slot index) overwritten over and over by 1024 blocks, three passes over
  them with flushes between, every CPU running the same bytes at once: values exact, overwritten entries refused.
- `pool-race`: every CPU stores into its neighbour's frame and calls its own alias, many times, so lookups race the stores
  (`kept` must discard a block whose page lost its mark); then a final value is stored and the alias must run it, no flush.
- `pool-fence`: an instruction breakpoint armed in a block's bytes: not served, the #DB is taken (the stop RIP and host hook
  fences share the own-template path's code, `reuse_fenced`, which no program here arms).
Perf chunk 11 (natemu only):
- `regions` (shared-code plan chunk 2; natemu only, `debug.translation.pic = "off"`): a code area of two regions (`--code-cache` above one
  region's worth) with a test fill of REGION_CAP bytes a region (`debug.store.region_bytes`), and a chain of RG pages of 2048 `jz $+2`
  that fills region 0 and goes on in region 1, ending in a tail placed there: an 8-byte store across a page (its shared
  probe, reached through region 1's alias of the head) and `jmp r13` (the dispatcher through that alias: a miss, then L1
  hits); the tail's frame is mapped again at the next page and run there too, a copy placed in region 1 (its computed exit
  and probe pointed again, the reuse check comparing them). One store serves all CPUs, each running its own chain, and
  hands its code out in whole chunks of 256 KiB, one CPU's at a time: the test fill is 2n - 1 chunks a region for n CPUs
  (`region_cap`). Three passes: the count and the stored value exact, the store's fill ending in region 1 (the
  CPU with the last chunk has its last code there and a checked edge from region 1), links into the other region made
  checked (through the dispatcher) and counted (`k1.regions` = [regions, this CPU's last code's]; `unified.links_checked`),
  copies made, no flush but the driver's first.
- `store_test` (shared-code plan chunk 2; natemu only; case `k1/store`, with `regions`): the store (the code
  area all vCPUs map, `cache::store`) is STORE_REGIONS regions (`--shared-code`), and the resident's test hook
  (`debug.store.trampoline_test`) is on: each CPU writes its own tail slot (`movk x0, #(cpu + 1), lsl #48`; `b` to its dispatcher's
  miss), the first CPU at start writes one `b` to the tail slot at the first code word of the store's last region through
  the store's writable alias, and every other block entry of every CPU goes in there with the block's RIP in x0. Each
  CPU's `k1.store` = [regions, wrote, entries, foreign]: one CPU wrote it, every CPU counted misses from the last region's
  head alias with its own mark on the RIP (its own head ran: a word written by another CPU, executed, reached this CPU's
  dispatcher), and none from anywhere else.
- `counts`: `cr3-switch` at K and 2K rounds on 1 vCPU: the resident's translation requests and the host's compiles must
  not grow with the rounds (K1: a CR3 load keeps translations); with `--base-host/--base-runtime` the same counts for
  another build (before K1) are reported beside them.
Perf chunk 12 (natemu only):
- `hint-reset`: the linker's hint by code word after a flush renumbers the blocks at the same code addresses (four rounds
  of a new instruction breakpoint, never reached, then three linked calls to V; odd rounds also run CLI, a kept record that
  takes a number and no code): every call runs (r8 = 12).

The two-way L1 (docs/restructure/l1-two-way-plan.md, chunk 1; blocks A, B, C, D on the pages W, W + 64 KiB, W + 128 KiB,
W + 32 KiB, each `mov eax, k; jmp r13`: B at its page's start, A, C and D at the page offsets that put all four in B's L1
set under the hashed index (`P.l1_alias`; natemu_abi `l1_set_of`: RIP bits 14:0 folded with 29:15 and 44:30); W =
`L1W(i)`). Values are compared with QEMU unless noted; the natemu counts (dispatcher misses, a
difference of two runs of one program, from a `perf` resident: `--perf-runtime`, built here when not given) are judged
beside them:
- `l1-pair`: K rounds A, B then K rounds A, D: values; no dispatcher miss per round after the first (the pair fits).
- `l1-triple`: K rounds A, B, C, then A, B once after C: exactly 3 misses per round (fill-order replacement); that tail
  costs exactly 2 misses more than the same tail before the triples (A replaces the older of the set's two, B the other;
  the tail's own return labels are cold either way) and a longer tail adds none; the variants `l1-triple-t0` (the tail
  first) and `l1-triple-t3` (three tails) are only measured, never listed; `L1_NEW_CONFLICT` counts all 3 a round
  (replacements whose victim differs from the filled RIP in bits 14:0: conflicts of the hash, which the plain index did not
  have). `l1-triple-d`: A, B, D in turn: 3 misses a round, all 3 counted by `L1_NEW_CONFLICT`.
- `l1-pair-invlpg`: A in way 0, B in way 1; B's page remapped and INVLPG: the new frame's bytes; then A's, the roles swapped.
- `l1-pair-cr3`: A, B warm under table A; CR3 to table B, where B maps other bytes: B's own; back under A: A's.
- `l1-pair-write`: B's frame rewritten through its data alias, then A's (way 0); then C replaces A in way 0 (the set's
  next-victim bit now names way 1) and C's frame is rewritten: the new bytes each time.
- `l1-global` (+ `l1-global-x`, only measured): B (not global) fills way 0, A (G set, PGE) way 1; each round a CR3 reload
  empties way 0 and A runs again before B: no miss for A (the program against the one calling B twice: no difference).
- `l1-dup` (natemu only; + `l1-dup-x`): each round CR3 reload, A, B (way 1), then a CPUID at B - 2 whose next RIP is B: the
  resident fills L1 for B while B is in way 1 (a CPUID is never in L1: one miss a round of its own), then A: no miss for it
  (against B called again).
- `l1-pic` (natemu only): two instances of one shared translation at aliases in one L1 set, each with its own page base.
Page-currency chunk 0 (docs/restructure/page-currency-plan.md section 8; the record only observes, so every value is today's): a
`page-study` resident (`--page-runtime`) probes a per-vCPU record of fetch-walk results at every
fetch walk, makes the walk all the same and counts the disagreements. Run under it, EVERY program must show zero disagreements
(`PAGE_DISAGREE` lists the ones with expected counts: a PTE changed with no invalidation is a legal difference), and the
programs below also assert their own counters (`PAGE_COUNTS`):
- `page-share`: X and Y on one page V (A: V -> F1, B: V -> F2, other bytes). (a) A: X, Y; B: X, Y; A: X, Y: each space's bytes
  every time (r8 r9 / r10 r12 / r14 r15); (b) in a fresh epoch of A, X then Y (Y found on the recorded page), V's PTE -> F2 and
  INVLPG V: Y runs F2's bytes (rbx); (c) V made not present, a load faults, the handler maps F1 with no INVLPG: Y runs F1's bytes
  (rbp; rdi counts the #PF). Zero disagreements: an INVLPG or a #PF that left its record, or a record that outlived its epoch,
  would show. The record answers Y's revalidations on the recorded page (`hit_4k[0]` >= 2).
- `page-check-keep` (natemu only): X on V recorded (F1); V's PTE -> F2 with no invalidation; Y and then Z placed on V: both
  walks find F2 where the record says F1: `disagree` is exactly 2, and (the record only observes) they run F2's bytes.
- `page-large-edge` (natemu only): a 2 MiB leaf at guest-physical 0 covers the legacy hole (0xa0000-0xfffff): X (below it) runs;
  the fetch of Y (inside it) ends the run in the typed stop `no_code fetch_not_ram`. The record must not take the leaf (`split_2m`).
Fault-around plan chunk 1 (writable on a read when D = 1, docs/restructure/fault-around-plan.md 3.7; `fa_setup`, `fa-ro`): `fa-read-code`,
`fa-read-code-r`, `fa-read-smc` (a read of a page holding translations, or one translated right after), `fa-ad0` (D = 0 read then written), `fa-rw`
(D = 1: no upgrade abort), `fa-ro-wp` (R/W = 0 at CPL 0 with WP 1 and 0), `fa-wt` (a WT page is read-only at a read), all QEMU-compared at CPL 0 with
natemu's counters asserted (`STAT_EXACT`, `UC_STEPS`); `fa-ro` (natemu only, CPL 3: R/W = 0 read then written: #PF 7). With
`debug.memory.writable_on_read = false` the exact counts are skipped and the switch itself is checked (an upgrade abort must appear).
Fault-around chunk 2 (the fill, docs/restructure/fault-around-plan.md section 7 and review 9.1; `fa_fill_setup`, 1 vCPU, each at the default
window and with `debug.memory.fault_around = "off"`, the registers and faults the architecture fixes asserted in both): `fa-fill-ad` (A = 0 neighbours are
never installed; D = 0 ones read-only, their first write sets D), `fa-fill-rw` (R/W = 0 at CPL 3: #PF 7; D = 1 and R/W: writable, no
upgrade), `fa-fill-user` (U/S at CPL 3 and the space a CPL 0 fill goes to: #PF 5), `fa-fill-smc` (the writable bit, the reverse map and
`translated`: the SMC result), `fa-fill-wt` (WT read-only, UC never: `uncached_steps`), `fa-fill-mmio` (a device page beside RAM),
`fa-fill-none` (P = 0, reserved: #PF 0 and 9), `fa-fill-invlpg` (INVLPG and CR3 drop prefetched shadows; a stale one may serve),
`fa-fill-kept` (the kept half: global neighbours only), `fa-fill-large` (2 MiB leaves: D = 0 read-only, D = 1 writable), `fa-fill-counts` (the window sizes, by `retries`; also at 512).
Writes DIR/k1.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import launch, program_harness  # noqa: E402
import contextlib, json, pathlib, sys, types


def cross_links(k1):
    """U3: the links between pages the store made, guarded (guard A) or checked (`unified`'s counters)."""
    u = k1.get('unified', {})
    return u.get('links_guarded', 0) + u.get('links_checked', 0)

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import smp, programs as P, natemu_smp, vcpu_checks  # noqa: E402
from k1_programs import (ADV_EITHER, CODE, CODE_VA, DISPATCH, DISPATCH_BYTES, EITHER, F1, FARO, G, GS, GS2, GS3, GUARD,
                         HIGH, IDT, L1_VARIANTS, LF1, LOW_CR3, PAGE_PROGRAMS, PAGE_VALUES, PCN, PIC, POOL, PROBES,
                         PROBES_BYTES, PY, PZ, REGION4_CAP, REGIONS4_CODE, REGIONS4_SETS, REGION_BYTES, REUSE, RG_VALUE,
                         RV1, RV3, SIG_ACK, STUB, TO_R13, US, adv_idt, adv_program, adv_setup, bodies, call, l1_pages,
                         program, regions_filler_memory)

FIELDS = ('r8', 'r9', 'r10', 'r12', 'r14', 'r15', 'rbx', 'rsi', 'rdi', 'rbp')


# Least instances, checked links and local (same-page shared) links per CPU.
PIC_MIN = {'pic-two': (2, 1, 1), 'pic-fork': (1, 0, 1), 'pic-invlpg': (1, 0, 1), 'pic-write': (1, 0, 1), 'pic-abs': (2, 1, 1), 'pic-abs-alias': (2, 1, 0),
           'pic-pge': (2, 1, 1), 'pic-gmap': (1, 0, 1), 'pic-ctx': (1, 1, 1), 'pic-twosrc': (3, 1, 1),
           'pic-cow': (1, 0, 1), 'pic-twoframe': (2, 1, 1), 'pic-xm': (2, 2, 0), 'pic-flush': (6, 2, 2), 'pic-write2': (1, 0, 1),
           'pic-pfault': (1, 0, 1), 'pic-xwrite': (1, 0, 1), 'pic-user': (0, 0, 0),
           'pic-rep': (1, 0, 0), 'pic-repexit': (2, 0, 1), 'pic-again': (2, 1, 1), 'pic-cross': (1, 0, 0), 'pic-now': (1, 0, 1),
           'pic-global-nonpoison': (2, 1, 1), 'l1-pic': (1, 0, 1), 'miss-pic': (1, 0, 1), 'indirect-sites': (2, 2, 1)}
# Further `pic` counters per CPU: (counter, least, most): `pic-gmap` refuses the global instance (INSTANCE_REFUSED),
# `pic-user` shares nothing (SHARES).
PIC_COUNT = {'pic-gmap': [(27, 1, None)], 'pic-user': [(25, 0, 0)], 'pic-abs-alias': [(5, 1, None), (25, 1, 2)]}
# The resident's `debug.translation.pic` per program (else the program driver's `all`).
PIC_ENV = {'pic-user': 'user', 'probe-copy': 'off', 'regions': 'off', 'store-pic': 'all', 'regions-guard': 'off', 'alias-remap': 'off'}


POOL_SETS = {'pool-wrap': {'debug.pool.ring_kib': 64, 'debug.pool.index_slots': 4096}}
# Per CPU: the least blocks copied from the pool, and the least refusals by reason (resident `pool_refusal` names).
POOL_HITS = {'pool-peer': 1, 'pool-frame': 1, 'pool-smc': 1, 'pool-ctx': 0, 'pool-cross': 1, 'pool-wrap': 0, 'pool-fence': 0, 'pool-race': 1}
POOL_REFUSED = {'pool-smc': ('bytes', 1), 'pool-cross': ('bytes', 1), 'pool-wrap': ('overwritten', 100), 'pool-fence': ('fenced', 1)}


# Page-currency counters under a `page-study` resident. PAGE_DISAGREE: disagreements per vCPU (default 0) between the record's answer
# and the walk's (a legal difference only where a PTE changed with no invalidation: the record is a TLB entry); PAGE_COUNTS: further
# bounds, (low, high) of a counter given as 'field' or 'field[i]' (a Counts array's entry).
# (default, with `--max-block 1`: each instruction its own block, so a placement walks once per instruction.) Why not more of the
# programs that edit a PTE with no invalidation: `no-invlpg`, `global` and `place-global` run an already current block (or one
# kept by G) and `invlpg-page` a kept link: no fetch walk happens while the record is stale, so none can disagree.
#   `local-gpa`: T, a new block, is placed (walked) after V -> F2 with no INVLPG: the record says F1, the walk F2 (a frame).
#   `pf-fetch`: the PTE made not present, a block placed at V + 0x10: the record answers, the walk faults (a TLB entry outlives it).
#   `self-invlpg`, `self-pge`: code writes its own page's PTE and then runs system instructions (INVLPG; CR4 writes) on that same page,
#   each fetched (placed or revalidated) while the PTE is changed and the old translation not yet dropped: one frame disagreement per
#   such fetch (a TLB entry keeps serving until the INVLPG or the flush). `mixed-g1`: a global page mapped to other frames in A and B
#   is served from the global record across the CR3 load (SDM 4.10.4.1), the walk finds B's frame.
PAGE_DISAGREE = {'page-check-keep': (2, None), 'local-gpa': (1, 2), 'pf-fetch': (1, 1), 'self-invlpg': (2, 2), 'self-pge': (6, 6), 'mixed-g1': (2, 2)}
PAGE_COUNTS = {
    'page-share': {'hit_4k[0]': (2, None), 'records': (4, None)},
    'page-check-keep': {'disagree_frame': (2, 2), 'disagree_flags': (0, 0), 'disagree_fault': (0, 0)},
    'local-gpa': {'disagree_frame': (1, 1), 'disagree_fault': (0, 0)},
    'pf-fetch': {'disagree_fault': (1, 1), 'disagree_frame': (0, 0)},
    'page-large-edge': {'split_2m': (1, None), 'hit_2m[0]': (0, 0), 'hit_2m[1]': (0, 0), 'not_ram[1]': (1, None)},
}
# The programs also run under the study resident for their counters (`page_counts`), beside the standard runs.
PAGE_RUNS = ('no-invlpg', 'pf-fetch', 'place-global', 'invlpg-page', 'global', 'local-gpa', 'invlpg-large', 'pf-large', 'large-reval', 'self-invlpg', 'self-pge', 'mixed-g1') + PAGE_PROGRAMS
# A typed stop instead of the body's end: (stop, a word of its reason).
EXPECT_STOP = {'page-large-edge': ('no_code', 'fetch_not_ram'), 'page-user': ('guest_fault', ''), 'miss-ac': ('guest_fault', ''), 'fa-ro': ('guest_fault', ''),
               'guard-fast-unmapped': ('guest_fault', ''), 'guard-fast-nx': ('guest_fault', '')}


def page_study_problems(name, ps, block1=False):
    """The page-currency counters of one vCPU against what `name` expects (module docstring)."""
    problems = []
    want = PAGE_DISAGREE.get(name, (0, 0))[block1]
    if want is not None and sum(ps['disagree']) != want:
        problems.append(f"page record disagreed with the walk {ps['disagree']} times (frame {ps['disagree_frame']}, flags {ps['disagree_flags']}, "
                        f"walk faulted {ps['disagree_fault']}), want {want}")
    for field, (low, high) in ({} if block1 else PAGE_COUNTS.get(name, {})).items():
        base, _, index = field.rstrip(']').partition('[')
        got = ps[base][int(index)] if index else ps[base]
        if got < low or high is not None and got > high:
            problems.append(f'page counter {field} = {got}, want {low}..{high if high is not None else ""}')
    return problems




STORE_CHUNK = 256 << 10           # natemu_abi::execution::cache::store::CHUNK_BYTES
region_cap = lambda cpus: (2 * cpus - 1) * STORE_CHUNK
REGIONS_CODE = ['--code-cache', str(192 << 20)]
REGIONS_SETS = {'machine.shared_code_mib': 192}   # above one region's worth (128 MiB less the head): a row of two
STORE_REGIONS = 2                 # `store_test`: the store's regions (`--shared-code`, 126 MiB each); its last is odd
LATE_TRIES = 5                    # runs of `low-cr3` in which its timed end may come too late (`low_cr3_late`) before that fails
STUB_R3_PROGRAMS = ('regions-guard',)
DISPATCH_SLOT_BYTES = 128         # natemu_abi::execution::cache::DISPATCH_SLOT_BYTES
GUARD_MISS = DISPATCH + 64        # natemu_abi::execution::cache::GUARD_MISS
TRANSLATION_FLAG = 2048           # natemu_abi::execution::cache::TRANSLATION


# ---- Page-currency chunk 1 (the page record answering fetch walks) and the fast miss path (their plans, sections 8 and 5) -------
GUARD_FAST_ONLY = ('guard-fast', 'guard-fast-unmapped', 'guard-fast-nx', 'guard-fast-pic')
# Hold cases (the fast-miss plan's hook cases; an io-test-hooks host and resident, 1 vCPU, default block size): the guest stores 1 at
# SIG when its warm-up is done and spins on ACK; the driver (`--miss-hold`) arms the fast path's hold point, stores 1 at ACK, and at
# the point (the evicted A's miss, the checks not yet made) acts: `io` publishes an I/O window request, `pending` rewrites A's byte
# and posts its page (no doorbell), `event` posts an interrupt (no doorbell), `wait` lets the guest's LAPIC timer expire. Each case
# asserts the per-reason decline counter, so a skipped check shows even where the full path would recover.
HOLD = ('hold-io', 'hold-pending', 'hold-event', 'hold-lapic')


def hold_spec(name, i):
    sig, ack = SIG_ACK(i)
    base = f'{sig:x},{ack:x}'
    return {'hold-io': f'io,{base}', 'hold-pending': f'pending,{base},{l1_pages(i)["FA"] + 1:x},31', 'hold-event': f'event,{base},30',
            'hold-lapic': f'wait,{base}'}[name]


# The page-currency mode a program always runs under (`--page-currency`): `local-gpa` asserts a link rule the record, legally, would answer
# differently; the two check programs count differences. PAGE_FORCED_COUNTS: the disagreements they must show (k1.page.disagree).
PAGE_FORCED = {'local-gpa': 'off', 'pic-global-nonpoison': 'off', 'page-check-keep': 'check', 'page-size-check': 'check'}
PAGE_FORCED_COUNTS = {'page-check-keep': 2, 'page-size-check': 1}
# Under the default mode: least walks / hits / split_2m (k1.page) a program must show.
PAGE_ON_COUNTS = {'page-share': {'hits': 2}, 'page-global': {'hits': 1}, 'page-large-edge': {'split_2m': 1}, 'page-cross': {'hits': 1},
                  'page-mark': {'hits': 1}}
# Further runs under another mode: (program, mode, disagreements, whether it is an adversarial program).
PAGE_MODE_RUNS = (('local-gpa', 'check', 1), ('pf-fetch', 'check', 1), ('self-invlpg', 'check', 1), ('self-pge', 'check', 3), ('mixed-g1', 'check', 1))
# The fast miss path's counts (k1.fast_miss) in a default run: taken at least; declined by reason at least; taken exactly none.
FAST_TAKEN = {'miss-counts': 1, 'miss-pic': 2, 'miss-ac': 1, 'miss-inplace': 1}
FAST_DECLINED = {'hold-io': ('io', 1), 'hold-pending': ('pending', 1), 'hold-event': ('event', 1), 'hold-lapic': ('lapic', 1), 'miss-uc': ('uncached', 1), 'miss-event': ('event', 1), 'miss-system': ('system', 1), 'miss-step': ('debug', 1), 'miss-dr7': ('debug', 1), 'miss-inplace': ('unknown', 1)}
# Stats a program must show at least (default block size).
STAT_LEAST = {}
# `page-mark`'s placements from the record mark the frame again: each mark removes this vCPU's writable shadow of it, by a full
# reset or by a targeted drop (docs/writable-drop.md, k1.writers[0]): 3 removals; without the mark `kept` discards each block
# placed from the record and steps it: fewer removals, more requests.
MARK_REMOVALS_LEAST = {'page-mark': 3}
# Stats a program must show exactly (default block size; `fa_setup`): a read of a D = 1 page installs it writable (no upgrade abort),
# of a D = 0 page it does not (one), and a read of a page holding translations takes no code-write path.
STAT_EXACT = {'fa-read-code-r': {'invalidations': 0, 'steps': 0}, 'fa-rw': {'upgrades': 0}, 'fa-ad0': {'upgrades': 1}, 'fa-ro': {'upgrades': 0}}
UC_STEPS = {'miss-uc': 3, 'fa-wt': 1}   # k1.uncached.steps: the two stepped `jmp [rax]` and the ordinary block's access after them
FAST_NONE = ('miss-step', 'miss-dr7', 'miss-system')
# A run that ends in a fault the program provokes: the stop and the vector.
EXPECT_FAULT = {'page-user': 14, 'miss-ac': 17, 'fa-ro': 14, 'guard-fast-unmapped': 14, 'guard-fast-nx': 14}
# ... and, where the program says, the faulting address (fault[1], an offset from the CPU's d) and the error code (fault[2]).
EXPECT_FAULT_AT = {'fa-ro': (FARO, 7), 'guard-fast-unmapped': (PY, 0x14), 'guard-fast-nx': (PY, 0x15)}


# The two-way L1 counts (module docstring): per program, what the difference of its dispatcher misses over rounds must be.
COUNT_CHECKS = ('l1-pair', 'l1-triple', 'l1-triple-d', 'l1-global', 'l1-dup', 'l1-pic')


ARENA_CAPS = range(1, 49)   # `arena-full`: the L1 arena capacities swept (`debug.translation.l1_arena_cap`, items)


def arena_full(a):
    """U2 review S1 under the `link-check` resident: an L1 entry rewritten when its arena is full and cannot be compacted
    gets its frame items again. Page records off (every lookup walks, so the walk sees the new PTE). S (`jmp X`) and X (`mov eax, 1; jmp r13`) on page P; an instruction breakpoint armed
    elsewhere keeps S's exit unlinked, so every run of S looks X up through the linker. Three rounds of S; after the
    first, P's PTE gains G (PGE on, no INVLPG): the second round's lookup refills X's entry, there already, with only its
    leaf bits changed. Then a store to X's frame kills X: its drain must leave no L1 entry naming it (`check_drained`,
    else the run halts `link_check`), and S then returns X's new value. The arena's capacity is swept (ARENA_CAPS) so
    that one of the runs finds the arena full at that refill with more live items than it holds (the failed
    compaction: every table cleared, `l1_arena_resets`); without the fix, that run halts."""
    d = P.SYS_D(0)
    page = d + F1
    s_at, x_at = page, page + 0x40
    start = P.SYS_CODE(0)
    leaf = P.sys_leaf(0, 0, page)
    body = ('    mov rax, cr4\n    bts rax, 7\n    mov cr4, rax\n'
            f'    mov rax, {d + 0x7f00:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n'
            '    xor r8d, r8d\n    mov r14d, 3\n.l:\n' + call('s', f'{s_at:#x}') + '    add r8, rax\n'
            f'    mov rax, {page | P.LEAF | G:#x}\n    mov [{leaf:#x}], rax\n'
            '    dec r14d\n    jnz .l\n'
            f'    mov byte [{x_at + 1:#x}], 2\n' + call('t', f'{s_at:#x}') + '    mov r9, rax\n'
            '    xor eax, eax\n    mov dr7, rax\n')
    prog = {
        'format': 'natemu-smp-v1', 'name': 'arena-full', 'ncpu': 1, 'system': True, 'params': {},
        'bodies': [P.body(start, P.sys_text(0, body))],
        'cpus': [dict(P.cpu(0, start), cpl=0)],
        'memory': P.sys_tables(0, 0, 1, {}) + [
            P.zero(d, 0x1000), dict(P.zero(d + P.SAVE, 8), capture=False),
            {'addr': f'0x{s_at:x}', 'data': P.asm(f'org {s_at:#x}\njmp {x_at:#x}').hex(), 'capture': False},
            {'addr': f'0x{x_at:x}', 'data': CODE(1).hex(), 'capture': False},
        ],
    }
    report, problems, failed_compactions = [], [], 0
    for cap in ARENA_CAPS:
        sets = {'debug.translation.pic': 'off', 'debug.translation.l1_arena_cap': cap, 'debug.translation.page_currency': 'off'}
        rc, out, err = a.start('link-check-runtime', natemu_smp.smp_description(prog), str(cap), [], sets, False)
        probs = []
        if rc != 0 or not out:
            probs.append(f'driver exit {rc}: {err[-600:]}')
        else:
            got = out['cpus'][0]
            end = natemu_smp.body_end(prog, start)
            if got['stop'] != 'reached' or smp.num(got['rip']) != end:
                probs.append(f"stopped {got['stop']} {got['reason']} at {got['rip']} (end {end:#x})")
            for reg, want in (('r8', 3), ('r9', 2)):
                if (val := smp.num(got['gpr'][P.REGS.index(reg)])) != want:
                    probs.append(f'{reg} = {val:#x}, want {want:#x}')
            if got['stop'] == 'reached':
                failed_compactions += got['stats']['k1'].get('l1_arena_resets', 0) > 0   # (omitted when 0)
        report.append({'cap': cap, 'problems': probs})
        print(json.dumps(report[-1]), flush=True)
        problems += [f'cap {cap}: {p}' for p in probs]
    if not failed_compactions:
        problems.append('no run cleared its L1 tables for a full arena (l1_arena_resets 0 at every cap)')
    print(json.dumps({'name': 'arena-full', 'failed_compaction_runs': failed_compactions, 'problems': problems}), flush=True)
    return [('arena-full', problems)]


def pcid_study(a):
    """Verify `pcid_study` first-use vs genuine CR3 refill vs INVLPG/slot-reuse exclusion."""
    outcomes = []
    cr3_invlpg = program('cr3-switch', 1, 1)
    cr3_invlpg['name'] = 'k1-cr3-invlpg-excl@1'
    cr3_invlpg['bodies'] = [P.body(P.SYS_CODE(0), P.sys_text(
        0,
        call('0')
        + '    mov r8, rax\n'
        + '    mov rax, {tb:#x}\n    mov cr3, rax\n'
        + '    mov rax, {V:#x}\n    invlpg [rax]\n'
        + '    mov rax, {ta:#x}\n    mov cr3, rax\n'
        + call('1')
        + '    mov r9, rax\n',
    ))]
    # (name, prog, want_refill)
    cases = [
        ('cr3-link', program('cr3-link', 1, 10), True),
        ('invlpg-page', program('invlpg-page', 1, 10), False),
        ('cr3-invlpg-excl', cr3_invlpg, False),
        ('l1-triple', program('l1-triple', 1, 10), False),
    ]
    for name, prog, want_refill in cases:
        out, problems = run(a, prog, [], 'pcid-runtime', f'-pcid-{name}', check=False)
        for v, c in enumerate(out['cpus'] if out else []):
            ps = c['stats']['k1'].get('pcid_study')
            if not ps or len(ps) < 12:
                problems.append(f'cpu{v} missing pcid_study counters: {ps}')
                continue
            first, refill = ps[9], ps[10]
            if first < 1:
                problems.append(f'cpu{v} pcid_study CODE+FIRST={first}, want >= 1')
            if want_refill and refill < 1:
                problems.append(f'cpu{v} pcid_study CODE+REFILL={refill}, want >= 1 for {name}')
            if not want_refill and refill != 0:
                problems.append(f'cpu{v} pcid_study CODE+REFILL={refill}, want 0 (excluded) for {name}')
        outcomes.append((f'pcid-study/{name}', problems))
        print(json.dumps({'name': f'pcid-study/{name}', 'problems': problems}), flush=True)
    return outcomes


def page_counts(a, n, name, report):
    """`name` under the `page-study` resident: its page-currency counters (`page_study_problems`, run for every program under
    that resident) and, for the page programs, their values. Returns the failures."""
    adv = name in adv_setup(0)
    prog = adv_program(name, n) if adv else program(name, n, a.k)
    out, problems = run(a, prog, [], 'page-study-runtime', '-ps')
    if out and name in PAGE_VALUES:
        for v, c in enumerate(out['cpus']):
            got = {r: smp.num(c['gpr'][P.REGS.index(r)]) for r in PAGE_VALUES[name]}
            problems += [f'cpu{v} {r} = {got[r]:#x}, want {sorted(hex(x) for x in ok)}' for r, ok in PAGE_VALUES[name].items() if got[r] not in ok]
    ps = [c['stats']['k1'].get('page_study') for c in out['cpus']] if out else []
    if out and not all(ps):
        problems.append('no page_study counters (is the resident built with `page-study`?)')
    report.append({'name': f'k1-{name}@{n}-page', 'max_block': None, 'stats': ps, 'problems': problems})
    print(json.dumps(report[-1]), flush=True)
    return [f'page {name}@{n}: {p}' for p in problems]


def diff_counts(a, n, name, report):
    """`page-counts` and `miss-counts` at K and 2K rounds: what the extra K rounds add (a difference: the setup cancels)."""
    k, got, failures, seen = a.k, {}, [], {}
    assert 2 * k <= PCN
    for rounds in (k, 2 * k):
        out, problems = run(a, program(name, n, rounds), [], tag=f'-d{rounds}')
        failures += [f'{name}@{n} k={rounds}: {p}' for p in problems]
        got[rounds] = [c['stats']['k1'] for c in out['cpus']] if out else []
        u = lambda c: c['stats']['k1'].get('unified', {})
        seen[rounds] = [{'page': c['stats']['k1'].get('page'), 'link_trips': u(c).get('link_trips'),
                         'deferred': u(c).get('links_deferred_synced'), 'queue_made': u(c).get('links_queue_made'),
                         'sys_misses': u(c).get('sys_current_misses'), 'fast_miss': c['stats']['k1'].get('fast_miss'),
                         'dispatch_misses': c['stats']['k1'].get('dispatch_misses'), 'l1_emptied': u(c).get('l1_emptied'),
                         'revalidated': c['stats']['k1'].get('revalidated'), 'requests': c['stats'].get('requests'),
                         'kicks': {x: c.get('kicks', {}).get(x) for x in ('irqs', 'stops', 'stops_resident')}}
                        for c in (out['cpus'] if out else [])]
    for v, (x, y) in enumerate(zip(got[k], got[2 * k])):
        page = lambda f: y.get('page', {}).get(f, 0) - x.get('page', {}).get(f, 0)
        fast, dec = y.get('fast_miss', {}), x.get('fast_miss', {})
        # (Every lookup that finds a block already placed reads the record too, a hit: `revalidated` counts them. In a shared
        # store how many a run makes depends on timing: a link wanted while a peer is behind (`synced`) is deferred,
        # queued and made at the next linker trip, whose target is found so. U7: 49 or 51 hits for 50, exactly one such
        # lookup fewer or more. The hits less those lookups are the placements' own.)
        found = y.get('revalidated', 0) - x.get('revalidated', 0)
        trips = y.get('unified', {}).get('link_trips', 0) - x.get('unified', {}).get('link_trips', 0)
        if name == 'page-counts' and (page('hits') - found, page('walks')) != (k, 0):
            failures.append(f'{name}@{n} cpu{v}: {k} more blocks added (hits less lookups of placed blocks, walks) '
                            f'{(page("hits") - found, page("walks"))} (hits {page("hits")}, lookups {found}, linker trips {trips}), '
                            f'want {(k, 0)}')
        if name == 'miss-counts':
            more = fast.get('taken', 0) - dec.get('taken', 0)
            declined = sum(fast.get('declined', {}).values()) - sum(dec.get('declined', {}).values())
            if (more, declined) != (3 * k, 0):
                failures.append(f'{name}@{n} cpu{v}: {k} more rounds added (taken, declined) {(more, declined)}, want {(3 * k, 0)}')
    report.append({'name': f'k1-{name}@{n}-diff', 'max_block': None, 'stats': None, 'seen': seen, 'problems': failures})
    print(json.dumps(report[-1]), flush=True)
    return failures


def page_mode_run(a, n, name, mode, want, report):
    """`name` under another page-currency mode: it must end where it does and show `want` disagreements."""
    prog = adv_program(name, n) if name in adv_setup(0) else program(name, n, a.k)
    out, problems = run(a, prog, [], tag=f'-{mode}', page_mode=mode)
    for v, c in enumerate(out['cpus'] if out else []):
        got = c['stats']['k1'].get('page', {}).get('disagree', 0)
        if got != want:
            problems.append(f'cpu{v} page record disagreed {got} times under {mode}, want {want}')
    report.append({'name': f'k1-{name}@{n}-{mode}', 'max_block': None, 'stats': None, 'problems': problems})
    print(json.dumps(report[-1]), flush=True)
    return [f'page {name}@{n} {mode}: {p}' for p in problems]


def l1_counts(a, n, name, report):
    """`name`'s dispatcher misses on each vCPU, as differences of runs of the program (and its variants) at K and 2K rounds:
    the setup, the tails and the glue misses cancel. Returns the failures."""
    k, failures, seen = a.k, [], {}
    def m(prog, rounds, field=0):
        if (prog, rounds) not in seen:
            out, problems = run(a, program(prog, n, rounds), [], 'perf-runtime', f'-m{rounds}')
            failures.extend(f'{prog}@{n} k={rounds}: {p}' for p in problems)
            k1 = [c['stats']['k1'] for c in out['cpus']] if out else []
            seen[prog, rounds] = [(x['dispatch_misses'], x['l1_counts'][6], x['store'][0]) for x in k1] or [(None, None, 0)] * n
        return [x[field] for x in seen[prog, rounds]]
    def expect(label, got, want):
        if any(g is None for g in got) or not any(m(name, k)):
            failures.append(f'{name}@{n} {label}: no counts (is the resident built with `perf`?)')
        elif not all(want(g) for g in got):
            failures.append(f'{name}@{n} {label} = {got}')
    diff = lambda p, r1, p2, r2, f=0: [x - y if x is not None and y is not None else None for x, y in zip(m(p, r1, f), m(p2, r2, f))]
    if name in ('l1-pair', 'l1-pic'):
        expect(f'misses over {k} more rounds (want 0: the pair fits)', diff(name, 2 * k, name, k), lambda g: g == 0)
    if name == 'l1-triple':
        expect(f'misses over {k} more rounds of A, B, C (want {3 * k}: three a round)', diff(name, 2 * k, name, k), lambda g: g == 3 * k)
        expect('misses of the tail A, B after C against the same tail before the triples (want 2)', diff(name, k, 'l1-triple-t0', k), lambda g: g == 2)
        # (The longer tail's loop back edge stays on its page: U3 links it locally at its first trip, as private links
        # did before the store, so no dispatcher miss; D12's store made it a checked link through the dispatcher slot,
        # whose first entry missed once.)
        expect('misses of two more tails (want 0)', diff('l1-triple-t3', k, name, k), lambda g: g == 0)
        expect(f'L1_NEW_CONFLICT over more rounds (want {3 * k}: A, B, C differ in RIP bits 14:0)', diff(name, 2 * k, name, k, 1), lambda g: g == 3 * k)
    if name == 'l1-triple-d':
        expect(f'misses over {k} more rounds of A, B, D (want {3 * k})', diff(name, 2 * k, name, k), lambda g: g == 3 * k)
        expect(f'L1_NEW_CONFLICT over more rounds (want {3 * k}: A, B, D differ in RIP bits 14:0)', diff(name, 2 * k, name, k, 1), lambda g: g == 3 * k)
    if name in ('l1-global', 'l1-dup'):
        expect('misses of the call of A a round against a call of B (want 0: A hits)', diff(name, k, name + '-x', k), lambda g: g == 0)
    report.append({'name': f'k1-{name}@{n}', 'max_block': None, 'stats': None, 'counts': {f'{p}/{r}': v for (p, r), v in seen.items()}, 'problems': failures})
    print(json.dumps(report[-1]), flush=True)
    return [f'counts {f}' for f in failures]


def setting(a, key, default=None):
    """One of the case's launch settings."""
    return program_harness.setting(a, key, default)


def pic_test(a):
    """The PIC study test entry the case's launch selects (`debug.translation.pic_test`), None for none."""
    v = setting(a, 'debug.translation.pic_test')
    return None if v in (None, 'none') else v


def stop_test(a):
    """The forced stop test the case's launch selects (`debug.translation.stop_at`), None for none."""
    v = setting(a, 'debug.translation.stop_at')
    return None if v in (None, 'none') else v


def low_cr3_problems(k1, period):
    """The low-CR3 periods a vCPU began (`unified.low_cr3_entries`, always reported). `period` False: none, the program loads CR3
    fewer times than the rule's warm-up (natemu_abi LOW_CR3_WARMUP), so its guarded blocks were entered through their stubs.
    True (`low-cr3`): at least one, which its wait after the warm-up lets begin."""
    n = (k1.get('unified') or {}).get('low_cr3_entries')
    if n is None: return ['no unified.low_cr3_entries in the report']
    if period: return [] if n >= 1 else ['no low-CR3 period began']
    return [f'{n} low-CR3 periods, want none'] if n else []


def low_cr3_late(cpus):
    """The vCPUs whose `low-cr3` program found its end late (rbx = 0): its burst of CR3 loads and the calls after it took over
    50 ms, so they may have missed the rule's window (200 ms), and with it the end of the low-CR3 period."""
    return [v for v, c in enumerate(cpus) if smp.num(c['gpr'][P.REGS.index('rbx')]) != 1]


def run(a, prog, extra, build='natemu', tag='', check=True, page_mode=None, sets=None):
    pooled = prog['name'][3:].split('@')[0] in POOL
    work = f"{prog['name']}{tag}{'-1' if extra else ''}{'' if check else '-nocheck'}"
    regions = prog['name'].startswith('k1-regions@')
    r3 = prog['name'].startswith('k1-regions-guard@')
    options = REGIONS_CODE if regions else REGIONS4_CODE if r3 else []
    sets = dict(sets or {})
    if regions: sets.update(REGIONS_SETS)
    if r3:
        sets.update(REGIONS4_SETS)
        # Region-3 split-store probing_stubs proof exercises fexc split stubs (not Tier-0).
        sets['debug.translation.tier0'] = False
        sets['debug.translation.promotion'] = False
    if pooled:   # the template pool: the host publishes fexc templates, the residents look in it (one answer map for the CPUs)
        sets['debug.pool.enabled'] = True
        sets['debug.translation.tier0'] = False
        sets['debug.translation.promotion'] = False
    if prog['name'][3:].split('@')[0] == 'pic-repexit':
        # White-box test of fexc's REP self-exit link vs next-block link; Tier-0 inlines REP inside the block.
        sets['debug.translation.tier0'] = False
    mode = PIC_ENV.get(prog['name'][3:].split('@')[0])
    if mode:
        sets['debug.translation.pic'] = mode
    check_block_at = bool(setting(a, 'debug.translation.check_block_at'))
    if check_block_at:
        sets['debug.translation.check_block_at'] = True
    if prog.get('guards'):   # (frame-keyed plan 8.2: `guard-hits`' baseline run with no guarded block)
        sets['debug.translation.guards'] = prog['guards'] != 'off'
    if prog.get('low_cr3'):
        sets['debug.pcid.low_cr3'] = prog['low_cr3']
    if regions:   # (one store for all CPUs, whose chains are their own code: the fill per region grows with them)
        sets['debug.store.region_bytes'] = region_cap(len(prog['cpus']))
    elif r3:
        sets['debug.store.region_bytes'] = REGION4_CAP
    if prog['name'].startswith('k1-regions-guard@') or (prog['name'].startswith('k1-guard-hits@') and not check):
        if prog['name'].startswith('k1-regions-guard@'):
            sets['debug.translation.fast_miss'] = True
        if build == 'natemu': build = 'perf-runtime'
    if a.store_test:   # the store's test hook (module docstring, `store_test`)
        sets['debug.store.trampoline_test'] = True
        sets['machine.shared_code_mib'] = STORE_REGIONS * 126
        if prog['name'].startswith('k1-store-pic@'):
            sets['debug.store.trampoline_watch'] = [f'{RV1:#x}', f'{RV3:#x}']
    if pooled:
        sets.update(POOL_SETS.get(prog['name'][3:].split('@')[0], {}))
    short = prog['name'].split('@')[0].split('-', 1)[1]
    pmode = page_mode or PAGE_FORCED.get(short) or a.page_currency
    sets['debug.translation.page_currency'] = pmode
    if short in HOLD:
        build = 'hooks'
        options = options + ['--miss-hold', hold_spec(short, 0)]
    rc, out, err = a.start(build, natemu_smp.smp_description(prog), work, options + extra, sets, check)
    problems = [] if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
    stop = EXPECT_STOP.get(short)
    for v, c in enumerate(out['cpus'] if out else []):
        end = natemu_smp.body_end(prog, smp.num(prog['cpus'][v]['rip']))
        if stop:
            if c['stop'] != stop[0] or stop[1] not in c['reason']:
                problems.append(f"cpu{v} stopped {c['stop']} {c['reason']}, want {stop}")
        elif c['stop'] != 'reached' or smp.num(c['rip']) != end:
            problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {end:#x})")
        if stop and short in EXPECT_FAULT and c['stop'] == stop[0] and smp.num(c['fault'][0]) != EXPECT_FAULT[short]:
            problems.append(f"cpu{v} fault {c['fault']}, want vector {EXPECT_FAULT[short]}")
        if stop and short in EXPECT_FAULT_AT and c['stop'] == stop[0]:
            at, error = EXPECT_FAULT_AT[short]
            got = (smp.num(c['fault'][1]), smp.num(c['fault'][2]))
            if got != (P.SYS_D(v) + at, error):
                problems.append(f"cpu{v} fault (CR2, error code) {tuple(hex(x) for x in got)}, want {(hex(P.SYS_D(v) + at), error)}")
        problems += [f'cpu{v} ' + p for p in vcpu_checks.per_vcpu_checks(c)]
        # The page record's counters (k1.page) and the fast miss path's (k1.fast_miss), absent while zero.
        k1 = c['stats']['k1']
        if check_block_at:
            if k1.get('block_at_oracle_checks', 0) < 1:
                problems.append(f"cpu{v} block_at_oracle_checks={k1.get('block_at_oracle_checks', 0)}, want >= 1")
            if k1.get('block_at_oracle_mismatches', 0) != 0:
                problems.append(f"cpu{v} block_at_oracle_mismatches={k1.get('block_at_oracle_mismatches', 0)}, want 0")
        pg, fm = k1.get('page', {}), k1.get('fast_miss', {})
        if tag != '-ps' and short in PAGE_FORCED_COUNTS and (pg.get('disagree', 0) < PAGE_FORCED_COUNTS[short] if extra else pg.get('disagree', 0) != PAGE_FORCED_COUNTS[short]):
            problems.append(f"cpu{v} page record disagreed {pg.get('disagree', 0)} times, want {'at least ' if extra else ''}{PAGE_FORCED_COUNTS[short]}")
        if pmode == 'on' and not extra and tag != '-ps':
            problems += [f'cpu{v} page {f} = {pg.get(f, 0)}, want at least {m}' for f, m in PAGE_ON_COUNTS.get(short, {}).items() if pg.get(f, 0) < m]
        # (The stop tests, `debug.translation.stop_at`, kill blocks and run them by steps: the cost counters are not the programs'.)
        stopping = bool(stop_test(a))
        if not extra and setting(a, 'debug.memory.writable_on_read') is not False and not stopping:
            problems += [f"cpu{v} {f} = {c['stats'].get(f)}, want exactly {m}" for f, m in STAT_EXACT.get(short, {}).items() if c['stats'].get(f) != m]
        elif not extra and short in ('fa-rw', 'fa-ro') and not c['stats'].get('upgrades'):
            problems.append('cpu%d no upgrade abort with debug.memory.writable_on_read = false (the switch is ignored)' % v)
        if not extra and setting(a, 'debug.translation.fast_miss') is not False and not pic_test(a) and not stopping:
            taken, declined = fm.get('taken', 0), fm.get('declined', {})
            if taken < FAST_TAKEN.get(short, 0):
                problems.append(f'cpu{v} fast miss path took {taken}, want at least {FAST_TAKEN[short]}')
            problems += [f"cpu{v} {f} = {c['stats'].get(f)}, want at least {m}" for f, m in STAT_LEAST.get(short, {}).items() if (c['stats'].get(f) or 0) < m]
            if short in MARK_REMOVALS_LEAST:
                removals = (c['stats'].get('shadow_resets') or 0) + (k1.get('writers') or [0])[0]
                if removals < MARK_REMOVALS_LEAST[short]:
                    problems.append(f'cpu{v} writable-shadow removals (resets + targeted drops) {removals}, want at least {MARK_REMOVALS_LEAST[short]}')
            if short in UC_STEPS and k1['uncached']['steps'] != UC_STEPS[short]:
                problems.append(f"cpu{v} UC steps {k1['uncached']['steps']}, want {UC_STEPS[short]}")
            if short in FAST_NONE and taken:
                problems.append(f'cpu{v} fast miss path took {taken}, want none')
            if short in FAST_DECLINED and declined.get(FAST_DECLINED[short][0], 0) < FAST_DECLINED[short][1]:
                problems.append(f'cpu{v} fast miss declines {declined}, want {FAST_DECLINED[short]}')
        # Page-currency chunk 0: under a `page-study` resident every program's disagreements are counted (module docstring).
        ps = c['stats']['k1'].get('page_study')
        if ps:
            problems += [f'cpu{v} {p}' for p in page_study_problems(short, ps, bool(extra))]
    return out, problems


# ---- Fault-around chunk 2: the fill (docs/restructure/fault-around-plan.md section 7, review 9.1; natemu only, 1 vCPU) ----------
# Each program runs twice: at the default window (16 pages) and with `debug.memory.fault_around = "off"`. The fill writes no guest-visible
# bit, so both runs must end in exactly the registers (and the fault) the architecture fixes, written below; the counters show the
# fill ran (`k1.fault_around`, absent when off) and what it skipped. Windows are aligned runs of 16 pages whose PTEs the program
# writes itself (PT0 and PT1 entries no other K1 program uses): page j of window W is W + 0x1000 j, identity-mapped unless noted.
# CPL 3 code runs through the stub pages (`c3`: the user function at FA_UC + offset, ending `jmp r13`); a fault at CPL 3 ends the
# run (`guest_fault`), its vector, CR2 and error code checked. The mutations each program catches are in
# tests/system/run_fault_around_mutations.py.
FA_UC = 0xe000                     # the user code page (offset from d): one function per 0x200
FA_W = dict(ad=0x240000, rw=0x250000, user=0x260000, smc=0x270000, smc2=0x3f0000, wt=0x1c0000, mmio=0x1d0000, none=0x1e0000,
          inv=0x1f0000, counts=0x120000, adapt=0x290000)
FA_LARGE = (0x400000, 0x600000)    # `fa-fill-large`: two user 2 MiB leaves (PD entries 2 and 3) onto LF1, D = 0 and D = 1
FA_LARGE_AT = (0x1c0000, 0x1d0000)  # the windows used inside them (frames LF1 + these: free)
RWB, USB, AB, DB, PWT, PCD = P.RW, P.US, P.A, P.D, 0x8, 0x10
PRES = P.P


def fa_c3(d, tag, va):
    return (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
            f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')


def fa_pte(va):
    return P.sys_leaf(0, 0, va)


def fa_fill_setup():
    """name -> (CPL 0 body, user functions [text], {window base: {j: PTE}}, extra memory, expected {register: value} or None,
    expected fault (vector, CR2, error) or None)."""
    d = P.SYS_D(0)
    uf = lambda k: d + FA_UC + 0x200 * k
    pg = lambda w, j: FA_W[w] + 0x1000 * j
    ident = lambda w, j, bits: pg(w, j) | bits
    zero = lambda at, size=0x1000: dict(P.zero(at, size), capture=False)
    probe = lambda tag, insn: f'    lea r13, [rel .t{tag}]\n    {insn}\n.t{tag}:\n'
    sentinel = '    mov r14, -1\n    mov r15, -1\n'
    out = {}
    # fa-fill-ad (M1, M2): X (j 0) read at CPL 3 fills j 1-7 (A = 1, D = 0: read-only) and never j 8-15 (A = 0; odd ones D = 1).
    # The demand reads of j 8, 9 and 11 then set their A (a fill that ignored A would have prefetched them: A stays 0); the writes to
    # j 2 and 3 abort on their read-only shadows and set D once (a fill writable with D = 0 leaves D clear). PTEs read back.
    w = 'ad'
    ptes = {0: ident(w, 0, PRES | RWB | USB | AB | DB)}
    ptes.update({j: ident(w, j, PRES | RWB | USB | AB) for j in range(1, 8)})
    ptes.update({j: ident(w, j, PRES | RWB | USB | (DB if j % 2 else 0)) for j in range(8, 16)})
    fn = (f'mov rax, [{pg(w, 0):#x}]\nmov rax, [{pg(w, 9):#x}]\nmov rax, [{pg(w, 11):#x}]\nmov rax, [{pg(w, 8):#x}]\n'
          f'mov qword [{pg(w, 2):#x}], 0x22\nmov qword [{pg(w, 3):#x}], 0x33\n'
          f'mov r8, [{fa_pte(pg(w, 2)):#x}]\nmov r9, [{fa_pte(pg(w, 3)):#x}]\nmov r10, [{fa_pte(pg(w, 8)):#x}]\n'
          f'mov r14, [{fa_pte(pg(w, 9)):#x}]\nmov r15, [{fa_pte(pg(w, 11)):#x}]\nmov rsi, [{fa_pte(pg(w, 1)):#x}]\nmov rdi, [{fa_pte(pg(w, 10)):#x}]\njmp r13')
    out['fa-fill-ad'] = (fa_c3(d, 0, uf(0)), [fn], {FA_W[w]: ptes}, [zero(FA_W[w], 0x10000)],
                         {'r8': ptes[2] | DB, 'r9': ptes[3] | DB, 'r10': ptes[8] | AB, 'r14': ptes[9] | AB, 'r15': ptes[11] | AB,
                          'rsi': ptes[1], 'rdi': ptes[10]}, None)
    # fa-fill-rw (M8; writable needs D, and D = 1 gives it): at CPL 3 X read fills j 2 (R/W, D = 1) writable, so its store takes no
    # abort (`upgrades` 0), and j 1 (R/W = 0, A = D = 1) read-only: its store is #PF 7 at CR2 = j 1 (a fill ignoring R/W lets it through).
    w = 'rw'
    ptes = {0: ident(w, 0, PRES | RWB | USB | AB | DB), 1: ident(w, 1, PRES | USB | AB | DB), 2: ident(w, 2, PRES | RWB | USB | AB | DB)}
    fn = f'mov rax, [{pg(w, 0):#x}]\nmov qword [{pg(w, 2):#x}], 0x77\nmov r8, [{pg(w, 2):#x}]\nmov qword [{pg(w, 1):#x}], 0x55\njmp r13'
    out['fa-fill-rw'] = (fa_c3(d, 0, uf(0)), [fn], {FA_W[w]: ptes}, [zero(FA_W[w], 0x3000)], {'r8': 0x77}, (14, pg(w, 1), 7))
    # fa-fill-user (M7, M15): S (j 1) a supervisor page (U/S = 0, A = 1, D = 0). CPL 3 reads X first (the user space's leaf table
    # made; S not filled there: `supervisor_page`); CPL 0 reads X: S filled read-only in the supervisor space, T (j 2, supervisor, R/W,
    # D = 1) not at all (review 9.1 B2: `supervisor_read_only`). CPL 3 reads S: #PF 5 at CR2 = S (a fill ignoring U/S, or one that also
    # writes the user space's table, lets it through).
    w = 'user'
    ptes = {0: ident(w, 0, PRES | RWB | USB | AB | DB), 1: ident(w, 1, PRES | RWB | AB), 2: ident(w, 2, PRES | RWB | AB | DB)}
    fns = [f'mov rax, [{pg(w, 0):#x}]\njmp r13', f'mov r8, 1\nmov rax, [{pg(w, 1):#x}]\nmov r8, 2\njmp r13']
    out['fa-fill-user'] = (fa_c3(d, 0, uf(0)) + f'    mov rax, [{pg(w, 0):#x}]\n    mov qword [{pg(w, 2):#x}], 9\n' + fa_c3(d, 1, uf(1)), fns,
                           {FA_W[w]: ptes}, [zero(FA_W[w], 0x3000)], {'r8': 1}, (14, pg(w, 1), 5))
    # fa-fill-smc (M5, M6, B1): N holds `mov eax, 1; jmp r13`, user, R/W, A = D = 1. (a) X read at CPL 3 fills N writable (its writable
    # bit and reverse-map entry); N called at CPL 3 (the mark drops this vCPU's writable shadow of N); a store makes the code `mov eax, 2`
    # (it aborts: the code-write path kills the block); N called: 2. A fill that set no bit, or left no reverse-map entry, keeps the
    # writable shadow: the store goes unseen and the stale block returns 1. (b) The other order: N2 called first (marked), X2 read (N2
    # filled read-only: `translated`), the store aborts, N2 called: 2 (a fill skipping `translated` lets the store through: 1).
    ptes = {0: ident('smc', 0, PRES | RWB | USB | AB | DB), 1: ident('smc', 1, PRES | RWB | USB | AB | DB)}
    ptes2 = {0: ident('smc2', 0, PRES | RWB | USB | AB | DB), 1: ident('smc2', 1, PRES | RWB | USB | AB | DB)}
    n1, n2 = pg('smc', 1), pg('smc2', 1)
    fns = [f'mov rax, [{pg("smc", 0):#x}]\njmp r13', f'mov byte [{n1 + 1:#x}], 2\njmp r13',
           f'mov rax, [{pg("smc2", 0):#x}]\njmp r13', f'mov byte [{n2 + 1:#x}], 2\njmp r13']
    body = (fa_c3(d, 0, uf(0)) + fa_c3(d, 1, n1) + '    mov r8, rax\n' + fa_c3(d, 2, uf(1)) + fa_c3(d, 3, n1) + '    mov r9, rax\n'
            + fa_c3(d, 4, n2) + '    mov r10, rax\n' + fa_c3(d, 5, uf(2)) + fa_c3(d, 6, uf(3)) + fa_c3(d, 7, n2) + '    mov r14, rax\n')
    out['fa-fill-smc'] = (body, fns, {FA_W['smc']: ptes, FA_W['smc2']: ptes2},
                          [zero(FA_W['smc'], 0x2000), zero(FA_W['smc2'], 0x2000), {'addr': f'0x{n1:x}', 'data': CODE(1).hex(), 'capture': False},
                           {'addr': f'0x{n2:x}', 'data': CODE(1).hex(), 'capture': False}],
                          {'r8': 1, 'r9': 2, 'r10': 1, 'r14': 2}, None)
    # fa-fill-wt (M2's memory type, UC): N (j 1) PWT (PAT entry 1: WT), R/W, D = 1: X read at CPL 3 fills it read-only
    # (`not_writable_type`), its store runs alone; Q (j 2) PCD | PWT (PAT entry 3: UC): never filled (`uncached`), its read runs
    # alone. `uncached_steps` 2 (a fill ignoring the memory type lets either run natively).
    w = 'wt'
    ptes = {0: ident(w, 0, PRES | RWB | USB | AB | DB), 1: ident(w, 1, PRES | RWB | USB | AB | DB | PWT), 2: ident(w, 2, PRES | RWB | USB | AB | DB | PWT | PCD)}
    fn = f'mov rax, [{pg(w, 0):#x}]\nmov qword [{pg(w, 1) + 8:#x}], 0x1234\nmov r8, [{pg(w, 1) + 8:#x}]\nmov r9, [{pg(w, 2):#x}]\njmp r13'
    out['fa-fill-wt'] = (fa_c3(d, 0, uf(0)), [fn], {FA_W[w]: ptes}, [zero(FA_W[w], 0x1000), zero(pg(w, 1)), {'addr': f'0x{pg(w, 2):x}', 'data': (0x5a5a).to_bytes(8, 'little').hex(), 'capture': False}],
                         {'r8': 0x1234, 'r9': 0x5a5a}, None)
    # fa-fill-mmio (M4): j 1 maps the LAPIC page (0xfee00000), read-only so a CPL 0 fill would take it: X read at CPL 0, then the
    # LAPIC version register through j 1 (the device's answer, as with the fill off: `not_ram`).
    w = 'mmio'
    ptes = {0: ident(w, 0, PRES | RWB | AB | DB), 1: 0xfee00000 | PRES | AB}
    out['fa-fill-mmio'] = (f'    mov rax, [{pg(w, 0):#x}]\n    mov r8d, [{pg(w, 1) + 0x30:#x}]\n', [], {FA_W[w]: ptes}, [zero(FA_W[w])], None, None)
    # fa-fill-none (M14): at CPL 0, beside X: N (j 1) P = 0 with A, D and a frame (a PROT_NONE or NUMA-hint shape), R (j 2) present,
    # A = 1, reserved bit 51 set; both R/W = 0 (a CPL 0 fill would take them read-only). Their reads fault: #PF 0 at N, #PF 9 at R
    # (the handler records the error code and CR2; a fill ignoring P or the reserved bits lets the read through: the sentinels stay).
    w = 'none'
    ptes = {0: ident(w, 0, PRES | RWB | AB | DB), 1: ident(w, 1, AB | DB), 2: ident(w, 2, PRES | AB | DB) | 1 << 51}
    body = (adv_idt(d) + f'    mov rax, [{pg(w, 0):#x}]\n' + sentinel + probe(0, f'mov rax, [{pg(w, 1):#x}]') + '    mov r8, r14\n    mov r9, r15\n'
            + sentinel + probe(1, f'mov rax, [{pg(w, 2):#x}]') + '    mov r10, r14\n    mov rsi, r15\n    jmp .end\n' + TO_R13 + '.end:\n')
    out['fa-fill-none'] = (body, [], {FA_W[w]: ptes}, [zero(FA_W[w], 0x3000), zero(d + IDT)], {'r8': 0, 'r9': pg(w, 1), 'r10': 9, 'rsi': pg(w, 2)}, None)
    # fa-fill-invlpg (the TLB rule; QEMU's answers): N (j 1, R/W = 0, A = 1) onto F1 (j 14) is prefetched by X's read at CPL 0 and read
    # through (r8: F1's word, the translation now in the Arm TLB too). N -> F2 (j 15) and INVLPG N: F2's (r9; an INVLPG that left the
    # entry or its TLB entry, F1's). N -> F1, a CR3 reload, X read (N prefetched again): F1's (r10). N -> F2 with no invalidation:
    # either (rsi); INVLPG N: F2's (rdi).
    w = 'inv'
    f1, f2 = pg(w, 14), pg(w, 15)
    ptes = {0: ident(w, 0, PRES | RWB | AB | DB), 1: f1 | PRES | AB}
    put = lambda frame: f'    mov rax, {frame | PRES | AB:#x}\n    mov [{fa_pte(pg(w, 1)):#x}], rax\n'
    inv = f'    mov rax, {pg(w, 1):#x}\n    invlpg [rax]\n'
    body = (f'    mov rax, [{pg(w, 0):#x}]\n    mov r8, [{pg(w, 1):#x}]\n' + put(f2) + inv + f'    mov r9, [{pg(w, 1):#x}]\n' + put(f1)
            + '    mov rax, cr3\n    mov cr3, rax\n' + f'    mov rax, [{pg(w, 0):#x}]\n    mov r10, [{pg(w, 1):#x}]\n' + put(f2)
            + f'    mov rsi, [{pg(w, 1):#x}]\n' + inv + f'    mov rdi, [{pg(w, 1):#x}]\n')
    out['fa-fill-invlpg'] = (body, [], {FA_W[w]: ptes}, [zero(FA_W[w]), {'addr': f'0x{f1:x}', 'data': (0x1111).to_bytes(8, 'little').hex(), 'capture': False},
                                                       {'addr': f'0x{f2:x}', 'data': (0x2222).to_bytes(8, 'little').hex(), 'capture': False}],
                             {'r8': 0x1111, 'r9': 0x2222, 'r10': 0x1111, 'rdi': 0x2222}, None)
    # fa-fill-kept (M3): the kept half (supervisor, upper half: KV = 0xffff800000000000, tables of its own in A and B), CR4.PGE on.
    # X (global) read under A: G2 (global, read-only) is filled, N (non-global, read-only, F1 in A, F2 in B) is not (`kept`: a CR3
    # load keeps the kept half's shadows when it holds global ones only). CR3 B: N reads F2's word (a fill that put N in the kept
    # half leaves F1's there), G2 its own; the CR3 load kept the half (`kept_resets`).
    kv, kx, kf1, kf2 = 0xffff_8000_0000_0000, 0x3a0000, 0x3a1000, 0x3a2000
    kmem = []
    for t, nf in ((0, kf1), (1, kf2)):
        base = P.SYS_T(0, t)
        link = lambda to: (to | PRES | RWB | USB | AB).to_bytes(8, 'little').hex()
        kmem += [{'addr': f'0x{base + 256 * 8:x}', 'data': link(base + 0x5000), 'capture': False},
                 {'addr': f'0x{base + 0x5000:x}', 'data': link(base + 0x6000), 'capture': False},
                 {'addr': f'0x{base + 0x6000:x}', 'data': link(base + 0x7000), 'capture': False},
                 {'addr': f'0x{base + 0x7000:x}', 'data': b''.join(v.to_bytes(8, 'little') for v in (
                     kx | PRES | RWB | AB | DB | G, nf | PRES | AB, kx + 0x3000 | PRES | AB | G)).hex(), 'capture': False}]
    kmem += [zero(kx, 0x4000), {'addr': f'0x{kf1:x}', 'data': (0x1111).to_bytes(8, 'little').hex(), 'capture': False},
             {'addr': f'0x{kf2:x}', 'data': (0x2222).to_bytes(8, 'little').hex(), 'capture': False},
             {'addr': f'0x{kx + 0x3000:x}', 'data': (0x3333).to_bytes(8, 'little').hex(), 'capture': False}]
    body = ('    mov rax, cr4\n    bts rax, 7\n    mov cr4, rax\n' + f'    mov rax, {kv:#x}\n    mov rax, [rax]\n' + '    mov rax, {tb:#x}\n    mov cr3, rax\n'
            + f'    mov rax, {kv + 0x1000:#x}\n    mov r8, [rax]\n    mov rax, {kv + 0x2000:#x}\n    mov r9, [rax]\n')
    out['fa-fill-kept'] = (body, [], {}, kmem, {'r8': 0x2222, 'r9': 0x3333}, None)
    # fa-fill-large: two user 2 MiB leaves onto LF1. The first with D = 0: a read at CPL 3 fills its window read-only; a write to
    # another page aborts and sets the PDE's D once (r8: a fill writable with D = 0 leaves it clear). The second with D = 1: the
    # read fills writable; the write takes no abort and the PDE is unchanged (r9). One upgrade in all.
    (l0, l1), (a0, a1) = FA_LARGE, FA_LARGE_AT
    pd = P.SYS_T(0, 0) + 0x2000
    pde0, pde1 = LF1 | 0x80 | PRES | RWB | USB | AB, LF1 | 0x80 | PRES | RWB | USB | AB | DB
    fn = (f'mov rax, [{l0 + a0:#x}]\nmov qword [{l0 + a0 + 0x1000:#x}], 0x11\nmov r8, [{pd + 16:#x}]\n'
          f'mov rax, [{l1 + a1:#x}]\nmov qword [{l1 + a1 + 0x1000:#x}], 0x22\nmov r9, [{pd + 24:#x}]\nmov r10, [{l0 + a0 + 0x1000:#x}]\njmp r13')
    out['fa-fill-large'] = (fa_c3(d, 0, uf(0)), [fn], {}, [zero(LF1 + a0, 0x2000), zero(LF1 + a1, 0x2000),
                            {'addr': f'0x{pd + 16:x}', 'data': b''.join(v.to_bytes(8, 'little') for v in (pde0, pde1)).hex(), 'capture': False}],
                            {'r8': pde0 | DB, 'r9': pde1, 'r10': 0x11}, None)
    # fa-fill-counts (M9): 32 present, A = 1 user pages (two windows) read in order at CPL 3, against `-1`, which reads page 0 only:
    # the difference in `retries` is the windows the reads opened less one (W = 16: 1; W = 512: 0; off: 31).
    w = 'counts'
    ptes = {j: ident(w, j, PRES | RWB | USB | AB) for j in range(16)}
    ptes2 = {j: (FA_W[w] + 0x10000 + 0x1000 * j) | PRES | RWB | USB | AB for j in range(16)}
    loop = lambda pages: (f'mov rsi, {FA_W[w]:#x}\nmov ecx, {pages}\n.l:\nmov rax, [rsi]\nadd rsi, 0x1000\ndec ecx\njnz .l\njmp r13')
    for name, pages in (('fa-fill-counts', 32), ('fa-fill-counts-1', 1)):
        out[name] = (fa_c3(d, 0, uf(0)), [loop(pages)], {FA_W[w]: ptes, FA_W[w] + 0x10000: ptes2}, [zero(FA_W[w], 0x20000)], None, None)
    # fa-fill-reuse (shadow-cost fix, DC ZVA zeroing of new shadow table pages, docs/work/shadow-fault-cost.md): a CR3 load
    # returns the pool's bottom, so the next installs take the same table pages again, in order, and each must be zeroed. 20
    # user 2 MiB regions (PD entries 2-21 of table A, each its own leaf table PT_r in CPU 1's unused table area), every leaf
    # entry onto one frame: CPL 3 reads leaf indices 8, 40 and 511 of every region, CPL 0 clears those PTEs (no INVLPG) and
    # reloads CR3, CPL 3 reads index 0 of every region in the same order, then index 40 of region 10: #PF 4 at that address.
    # A table page reused without zeroing keeps its 8, 40 and 511 (some region's, whatever the order) and the last read
    # succeeds instead (mutations `zva-stride`, `zva-early-return` in tests/system/run_fault_around_mutations.py).
    regions, frame = 20, d + 0x1000
    va = lambda r, j=0: 0x400000 + 0x200000 * r + 0x1000 * j
    pt = lambda r: P.SYS_T(1, 0) + 0x1000 * r
    pd = P.SYS_T(0, 0) + 0x2000
    leaf = frame | PRES | RWB | USB | AB | DB
    rmem = [{'addr': f'0x{pd + 16:x}', 'data': b''.join((pt(r) | PRES | RWB | USB | AB).to_bytes(8, 'little') for r in range(regions)).hex(),
             'capture': False}]
    rmem += [{'addr': f'0x{pt(r):x}', 'data': b''.join((leaf if j in (0, 8, 40, 511) else 0).to_bytes(8, 'little') for j in range(512)).hex(),
              'capture': False} for r in range(regions)]
    first = ''.join(f'mov rax, [{va(r, j):#x}]\n' for r in range(regions) for j in (8, 40, 511)) + 'jmp r13'
    second = ''.join(f'mov rax, [{va(r):#x}]\n' for r in range(regions)) + f'mov rax, [{va(10, 40):#x}]\njmp r13'
    clear = ''.join(f'    mov qword [{pt(r) + 8 * j:#x}], 0\n' for r in range(regions) for j in (8, 40, 511))
    out['fa-fill-reuse'] = (fa_c3(d, 0, uf(0)) + clear + '    mov rax, cr3\n    mov cr3, rax\n' + fa_c3(d, 1, uf(1)), [first, second], {},
                            rmem, None, (14, va(10, 40), 4))
    # fa-fill-adaptive: 16 sparse windows (only j=0 present, j=1..15 = 0) drive adaptive shrink (4->4->1-in-8 probe) so
    # 7 of the sparse windows skip scanning; then dense window 16 (on the tick-16 probe) yields >=2 neighbours and restores
    # the full 16-page window for dense window 17.
    adapt_base = FA_W['adapt']
    adapt_wins = {adapt_base + 0x10000 * k: {0: (adapt_base + 0x10000 * k) | PRES | RWB | USB | AB | DB} for k in range(16)}
    for k in (16, 17):
        b = adapt_base + 0x10000 * k
        adapt_wins[b] = {j: (b + 0x1000 * j) | PRES | RWB | USB | AB | DB for j in range(16)}
    adapt_reads = ''.join(f'mov rax, [{adapt_base + 0x10000 * k:#x}]\nadd r8, 1\n' for k in range(16))
    adapt_reads += ''.join(f'mov rax, [{adapt_base + 0x10000 * 16 + 0x1000 * j:#x}]\nadd r8, 1\n' for j in range(4))
    adapt_reads += ''.join(f'mov rax, [{adapt_base + 0x10000 * 17 + 0x1000 * j:#x}]\nadd r8, 1\n' for j in range(16))
    adapt_fn = 'xor r8d, r8d\n' + adapt_reads + 'jmp r13'
    out['fa-fill-adaptive'] = (fa_c3(d, 0, uf(0)), [adapt_fn], adapt_wins, [zero(adapt_base, 0x120000)], {'r8': 36}, None)
    return out


FILL_COUNTS = {   # least `k1.fault_around` counters a program shows at the default window
    'fa-fill-ad': {'user': 7, 'not_accessed': 8}, 'fa-fill-rw': {'writable': 1}, 'fa-fill-user': {'supervisor': 1, 'supervisor_page': 1, 'supervisor_read_only': 1},
    'fa-fill-smc': {'writable': 1, 'translated': 1}, 'fa-fill-wt': {'not_writable_type': 1, 'uncached': 1}, 'fa-fill-mmio': {'not_ram': 1},
    'fa-fill-kept': {'kept': 1, 'supervisor': 1},
    # `fa-fill-invlpg`: surgical L1 repair retains unchanged `pg(w, 0)` across MOV CR3 while dropping changed `pg(w, 1)`
    # (verified by `r10 == 0x1111`), so `pg(w, 0)` does not fault a second time -> 1 supervisor fault-around fill.
    'fa-fill-none': {'not_present': 1, 'reserved': 1}, 'fa-fill-invlpg': {'supervisor': 1}, 'fa-fill-large': {'large': 30, 'writable': 15},
    'fa-fill-adaptive': {'user': 18, 'writable': 18},
}
FILL_MAX_COUNTS = {'fa-fill-adaptive': {'fills': 13}}
FILL_STATS = {'fa-fill-rw': {'upgrades': 0}, 'fa-fill-large': {'upgrades': 1}}            # exact, at the default window
FILL_UC_STEPS = {'fa-fill-wt': 2}
FILL_EITHER = {'fa-fill-invlpg': {'rsi': {0x1111, 0x2222}}}
FILL_COUNT_DIFF = {'16': 1, '512': 0, 'off': 31}                                           # `fa-fill-counts` - `-1` retries


def fill_program(name):
    i, n, d = 0, 1, P.SYS_D(0)
    text, fns, windows, extra, _, _ = fa_fill_setup()[name]
    a = {d + x: ((d + x) | P.LEAF) & ~US for x in (0x9000, STUB['back'], STUB['S'])}
    mem = lambda at, data: {'addr': f'0x{at:x}', 'data': data.hex(), 'capture': False}
    out = {'format': 'natemu-smp-v1', 'name': f'k1-{name}@{n}', 'ncpu': n, 'system': True, 'params': {},
           'bodies': [P.body(P.SYS_CODE(i), P.sys_text(i, text))],
           'cpus': [dict(P.cpu(i, P.SYS_CODE(i)), cpl=0, switches=[(d + STUB['enter'], 3), (d + STUB['exit'], 0)])]}
    out['memory'] = P.sys_tables(i, 0, n, a) + P.sys_tables(i, 1, n, {}) + [dict(P.zero(d + P.SAVE, 8), capture=False)] + extra + [
        mem(d + STUB['enter'], b'\x90'), mem(d + STUB['user'], b'\xff\xe3'), mem(d + STUB['exit'], b'\x90'), mem(d + STUB['back'], b'\x41\xff\xe4')]
    out['memory'] += [mem(d + FA_UC + 0x200 * k, P.asm(f)) for k, f in enumerate(fns)]
    for base, ptes in windows.items():
        out['memory'].append(mem(fa_pte(base), b''.join(ptes.get(j, 0).to_bytes(8, 'little') for j in range(16))))
    return out


def fill_names(programs):
    """The fill programs `--programs` selects (all when None): by name, by a name less its `-N`, or all as `fa-fill`."""
    return [x for x in fa_fill_setup() if not programs or 'fa-fill' in programs or x in programs or x.rsplit('-', 1)[0] in programs]


def fill_modes(name):
    return ('16', 'off') + (('512',) if name.startswith('fa-fill-counts') else ())


def fill_runs(a, programs, report):
    """Each fill program that `programs` selects at the default window and off (and `fa-fill-counts` at 512): the module's section above."""
    failures, retries = [], {}
    setup = fa_fill_setup()
    for name in fill_names(programs):
        _, _, _, _, regs, fault = setup[name]
        prog = fill_program(name)
        for mode in fill_modes(name):
            EXPECT_STOP.pop(name, None)
            if fault:
                EXPECT_STOP[name] = ('guest_fault', '')
            out, problems = run(a, prog, [], tag=f'-fa{mode}', sets={'debug.memory.fault_around': mode})
            c = out['cpus'][0] if out else None
            if c:
                got = lambda r: smp.num(c['gpr'][P.REGS.index(r)])
                want = dict(regs or {})
                if name == 'fa-fill-mmio':
                    retries.setdefault(name, got('r8'))
                    want = {'r8': retries[name]}
                problems += [f'{r} = {got(r):#x}, want {v:#x}' for r, v in want.items() if got(r) != v]
                problems += [f'{r} = {got(r):#x}, allowed {sorted(hex(x) for x in ok)}' for r, ok in FILL_EITHER.get(name, {}).items() if got(r) not in ok]
                if fault and c['stop'] == 'guest_fault':
                    f = tuple(smp.num(x) for x in c['fault'][:3])
                    if f != fault:
                        problems.append(f'fault (vector, CR2, error) {tuple(hex(x) for x in f)}, want {tuple(hex(x) for x in fault)}')
                fa = c['stats']['k1'].get('fault_around', {})
                if mode == 'off' and fa.get('fills'):
                    problems.append(f'fault-around off, yet fills {fa}')
                if mode == '16':
                    problems += [f'fault_around {k} = {fa.get(k, 0)}, want at least {m}' for k, m in FILL_COUNTS.get(name, {}).items() if fa.get(k, 0) < m]
                    problems += [f'fault_around {k} = {fa.get(k, 0)}, want at most {m}' for k, m in FILL_MAX_COUNTS.get(name, {}).items() if fa.get(k, 0) > m]
                if mode == '16':
                    problems += [f"{k} = {c['stats'].get(k)}, want exactly {m}" for k, m in FILL_STATS.get(name, {}).items() if c['stats'].get(k) != m]
                if name == 'fa-fill-kept':
                    kept = (c['stats']['k1'].get('kept_resets'), c['stats'].get('shadow_resets'))
                    retries.setdefault((name, 'kept'), kept)
                    if kept != retries[(name, 'kept')] or not kept[0] or kept[0] < 2:
                        problems.append(f"(kept_resets, shadow_resets) {kept}, want at least 2 kept CR3 loads and those of the first run {retries[(name, 'kept')]}")
                if name in FILL_UC_STEPS and c['stats']['k1']['uncached']['steps'] != FILL_UC_STEPS[name]:
                    problems.append(f"UC steps {c['stats']['k1']['uncached']['steps']}, want {FILL_UC_STEPS[name]}")
                if name.startswith('fa-fill-counts'):
                    retries[(name, mode)] = c['stats'].get('retries')
            entry = {'name': prog['name'] + f'-fa{mode}', 'max_block': None, 'problems': problems, 'stats': out and [x['stats'].get('k1') for x in out['cpus']]}
            report.append(entry)
            print(json.dumps(entry), flush=True)
            failures += [f"{prog['name']} (fault-around {mode}): {p}" for p in problems]
    for mode, want in FILL_COUNT_DIFF.items():
        r32, r1 = retries.get(('fa-fill-counts', mode)), retries.get(('fa-fill-counts-1', mode))
        if r32 is None or r1 is None:
            if 'fa-fill-counts' in fill_names(programs): failures.append(f'fa-fill-counts (fault-around {mode}): retries not compared: {r32}, {r1}')
        elif r32 - r1 != want:
            failures.append(f'fa-fill-counts (fault-around {mode}): retries {r32} - {r1} = {r32 - r1}, want {want}')
    return failures


def regions_irq(a):
    """Region-3 dispatcher IRQ test (`io-test-hooks`): arm BRK at live region-3 computed-exit dispatcher slot and loop."""
    d = P.SYS_D(0)
    owner = d + GS
    start = P.SYS_CODE(0)
    body = (f'    lea r13, [rel .filled]\n    mov rax, {HIGH:#x}\n    jmp rax\n.filled:\n'
            f'    xor r8d, r8d\n    mov ecx, 4\n.loop:\n'
            f'    lea r13, [rel .ret]\n    mov rax, {owner:#x}\n    jmp rax\n.ret:\n'
            f'    dec ecx\n    jnz .loop\n')
    text = P.sys_text(0, body)
    ret_rip = start + len(P.asm(f'org {start:#x}\n' + text.split('.ret:')[0] + '.ret:\n'))
    prog = {
        'format': 'natemu-smp-v1',
        'name': 'regions-irq',
        'ncpu': 1,
        'system': True,
        'params': {},
        'bodies': [P.body(start, text)],
        'cpus': [dict(P.cpu(0, start), cpl=0)],
        'memory': P.sys_tables(0, 0, 1, {}) + regions_filler_memory(0) + [
            P.zero(d, 0x1000), dict(P.zero(d + P.SAVE, 8), capture=False),
            {'addr': f'0x{owner:x}', 'data': P.asm('inc r8\njmp r13').hex(), 'capture': False},
        ],
    }
    sets = {'debug.translation.pic': 'off', 'debug.store.region_bytes': REGION4_CAP, **REGIONS4_SETS,
            'debug.translation.guard_stop': f'{owner:x},{owner:x},3,0', 'debug.translation.page_currency': a.page_currency}
    rc, out, err = a.start('hooks', natemu_smp.smp_description(prog), 'regions-irq', REGIONS4_CODE, sets, False)
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err}')
    else:
        got = out['cpus'][0]
        end = natemu_smp.body_end(prog, start)
        if got['stop'] != 'reached' or smp.num(got['rip']) != end:
            problems.append(f"stopped {got['stop']} {got['reason']} at {got['rip']} (end {end:#x})")
        if smp.num(got['gpr'][8]) != 4:
            problems.append(f"r8 = {got['gpr'][8]}, want 4 (clean re-traversal of restored dispatcher slot)")
        k1 = got['stats']['k1']
        if k1['regions'][:2] != [4, 3]:
            problems.append(f"regions = {k1['regions']}, want [4, 3, ...]")
        sample = k1.get('irq_dispatch_sample', [0, 0, 0])
        code_va = CODE_VA + (8 << 30) if k1['store'][0] >= 1 else CODE_VA
        slot_lo = code_va + 3 * REGION_BYTES + DISPATCH + DISPATCH_SLOT_BYTES
        slot_hi = code_va + 3 * REGION_BYTES + DISPATCH + DISPATCH_BYTES
        if not (slot_lo <= sample[0] < slot_hi) or sample[1] != ret_rip or sample[2] < 1:
            problems.append(f"irq_dispatch_sample = {[hex(x) for x in sample]}, want slot in [{slot_lo:#x}, {slot_hi:#x}), ret {ret_rip:#x}, stops >= 1")
        brk = k1.get('guard_stop_break', [0, 0, 0])
        if brk != [0, 0, 0]:
            problems.append(f"guard_stop_break = {brk}, want [0, 0, 0]")
        problems += vcpu_checks.per_vcpu_checks(got)
    print(json.dumps({'name': 'regions-irq', 'problems': problems}), flush=True)
    return [('regions-irq', problems)]


def cases(a):
    """The (CPU count, program, adversarial) that the options select."""
    listed = [x for x in bodies(a.k) if x not in L1_VARIANTS]
    return [(n, name, adv) for adv, names in ((0, listed), (1, adv_setup(0))) for n in a.cpus for name in names
             if (not a.programs or name in a.programs)
             and not (name in HOLD and n != 1)
             and not (name in STUB_R3_PROGRAMS and n != 1)
             and not (name == 'store-pic' and (n != 1 or not a.store_test))]


def selects_nothing(a):
    """The names in `a.programs` that select no program."""
    selected = {name for _, name, _ in cases(a)}
    return [x for x in a.programs or [] if x not in selected and not (1 in a.cpus and fill_names([x]))]


def parts(a):
    """[(function, its arguments between `a` and `report`)]: everything the options select, in order."""
    mine = set(cases(a))
    out = [(program_runs, (n, x)) for n in a.cpus for x in bodies(a.k) if (n, x, 0) in mine]
    # The two-way L1 programs' dispatcher-miss counts (differences of runs at different round counts, from a perf resident).
    # (Not under a PIC test mode: `svc` fills no L1 at all.)
    out += [(l1_counts, (n, x)) for n in a.cpus for x in COUNT_CHECKS if (n, x, 0) in mine and not pic_test(a)]
    # The page-currency record's counters (one run each, under the `page-study` resident; none under a PIC test mode: it fills no record).
    out += [(page_counts, (n, x)) for n in a.cpus for x in PAGE_RUNS if (n, x, int(x in adv_setup(0))) in mine and not pic_test(a)]
    for n in a.cpus:
        out += [(diff_counts, (n, x)) for x in ('page-counts', 'miss-counts') if (n, x, 0) in mine and not pic_test(a)]
        out += [(page_mode_run, (n, *m)) for m in PAGE_MODE_RUNS if (n, m[0], int(m[0] in adv_setup(0))) in mine and not pic_test(a)]
    out += [(adv_runs, (n, x)) for n in a.cpus for x in adv_setup(0) if (n, x, 1) in mine]
    # Fault-around chunk 2: the fill programs (1 vCPU). `fa-fill-counts` is judged with its `-1`.
    fill = fill_names(a.programs) if 1 in a.cpus else []
    out += [(fill_runs, ([x],)) for x in fill if x.rsplit('-', 1)[0] not in fill]
    return out + ([] if a.programs else [(round_counts, ())])


def variants_of(name):
    """(options, with the reuse check) of each run of a program."""
    # (The pool's programs also without the reuse check: production's, where a pool copy is not asked of the host.)
    # (Frame-keyed plan 8.2: the guard programs too: guarded blocks are placed only without the reuse check.)
    return (
        [([], False), ([1], False)] if name == 'store-pic' or name in GUARD_FAST_ONLY
        else [([], False)] if name in STUB_R3_PROGRAMS
        else [([], True), ([1], True)] + ([([], False), ([1], False)] if name in POOL or name in GUARD or name in LOW_CR3 else [])
    )


LINK_RUNS = 5   # at most, of one variant (program_runs)


def program_runs(a, n, name, report):
    """A program's runs, each judged by all it must show. Returns the failures.

    A run in which a CPU made too few local links, or took too few guard misses (guard-local), after it had put some links off, and
    nothing else is wrong, is repeated (LINK_RUNS): a direct link into new code waits until every other vCPU has been in its resident since
    (cache.rs `behind`), and on a busy Mac a vCPU's thread may get no core for as long as such a program runs. The last run counts in
    full: links that are never made still fail."""
    import k1_expected   # (the expected states: written from the programs, tests/system/k1_expected.py)
    failures = []
    prog = program(name, n, a.k)
    want = None if name in EITHER else k1_expected.expected(name, n, a.k, prog)
    variants = variants_of(name)
    for extra, check in variants:
        waited = []   # the problems that are links put off for another vCPU
        out, problems = run(a, prog, extra, check=check)
        if name in ('pic-ctx', 'pic-xm'):  # (as `contexts`: once per context)
            problems = [p for p in problems if 'host requests' not in p]
        if name == 'contexts':  # its blocks are translated once per context, not once per RIP (the check's count)
            problems = [p for p in problems if 'host requests' not in p]
            # The L1 tables of the A/C alternation are kept and switched between, not cleared at every change.
            for v, c in enumerate(out['cpus'] if out else []):
                k1 = c['stats']['k1']
                if not k1['l1_clears'] < k1['l1_switches'] - a.k:
                    problems.append(f"cpu{v} L1 tables cleared {k1['l1_clears']} times of {k1['l1_switches']} switches")
        if out and want:
            problems += smp.compare(prog, natemu_smp.vm_state(prog, out), want)
        # Perf chunk 10: the copies the reuse programs must make, and the refusals.
        for v, c in enumerate(out['cpus'] if out and name in REUSE else []):
            reuse = c['stats']['k1']['reuse']
            if reuse['copies'] < REUSE[name][0] or reuse['refused'][0] < REUSE[name][1]:
                problems.append(f"cpu{v} reuse {reuse}, at least {REUSE[name]} (copies, refused[0])")
        # Split-check plan step A: `probe-share` ran an instance of the shared translation (natemu_abi::pic::count INSTANCES).
        for v, c in enumerate(out['cpus'] if out and name == 'probe-share' else []):
            if c['stats']['k1']['pic'][26] < 1:
                problems.append(f"cpu{v} pic instances {c['stats']['k1']['pic'][26]}, want at least 1")
        # Guarded blocks run via CHECKED + DL1 -> guard_entry() (expected to fail until U3: guard A replaces the
        # checked form these counters describe).
        for v, c in enumerate(out['cpus'] if out and (name in GUARD or name == 'guard-fast-pic') and not check and not pic_test(a) else []):
            k1 = c['stats']['k1']
            f = k1.get('fkeys', {})
            if k1['store'][0] < 1:
                problems.append(f"cpu{v} store={k1['store']}, want at least one store region")
            if cross_links(k1) < 1 or f.get('ctlb_fills', 0) < 1:
                problems.append(f"cpu{v} guard fkeys={f}: want cross-page links>=1 ctlb_fills>=1")
            problems += [f'cpu{v} guard: {p}' for p in low_cr3_problems(k1, period=False)]
            gm = f.get('guard_misses', 0)
            if name in ('guard-cr3', 'guard-local') and gm < 2 or name == 'guard-hits' and gm > 4:
                problems.append(f'cpu{v} guard misses {gm}')
                # (Until GS->PY is linked, the dispatcher makes the call, and no guard stub can miss.)
                if name == 'guard-local' and k1['unified']['links_deferred_synced']:
                    waited.append(problems[-1])
            if name == 'guard-fast':
                fm_taken = k1.get('fast_miss', {}).get('taken', 0)
                dead = k1.get('unified', {}).get('guard_miss_dead', 0)
                if gm < 3 or fm_taken < 2 or dead < 1:
                    problems.append(f'cpu{v} guard-fast gm={gm} fast_taken={fm_taken} dead={dead}')
            if name == 'guard-fast-pic':
                fm_taken = k1.get('fast_miss', {}).get('taken', 0)
                gpic = k1.get('unified', {}).get('guard_misses_pic', 0)
                if gm < 1 or fm_taken < 1 or gpic < 1:
                    problems.append(f'cpu{v} guard-fast-pic gm={gm} fast_taken={fm_taken} gpic={gpic}')
            if name == 'guard-local':
                d0 = P.SYS_D(v)
                ev = k1.get('region_evidence') or {}
                edges = ev.get('checked_edges', [])
                local_edges = ev.get('local_edges', [])
                guarded_edges = ev.get('guarded_edges', [])
                # U3: user code's cross-page exit into a guarded block is a guarded link (guard A: `b` to the
                # target's stub), where the per-vCPU design made it checked; the same-page one stays local.
                if not any(e['source_rip'] == d0 + GS and e['target_rip'] == d0 + PY for e in guarded_edges):
                    problems.append(f'cpu{v} guard-local missing cross-page guarded edge GS->PY: {guarded_edges[-8:]}')
                if any(e['source_rip'] == d0 + PZ for e in edges + guarded_edges):
                    problems.append(f'cpu{v} guard-local unexpected cross-page link from same-page S_local: {edges + guarded_edges}')
                if not any(e['source_rip'] == d0 + PZ and e['target_rip'] == d0 + PY and e['enters_body'] is True for e in local_edges):
                    problems.append(f'cpu{v} guard-local missing same-page direct local edge PZ->PY (total={len(local_edges)}, tail={local_edges[-8:]})')
        if out and name == 'guard-hits' and not check and not pic_test(a):
            base, base_probs = run(a, dict(prog, guards='off'), extra, check=check, tag='-noguards')
            problems += [f'guard-hits baseline: {p}' for p in base_probs]
            for v, (c, b) in enumerate(zip(out['cpus'], base['cpus'] if base else [])):
                dm = c['stats']['k1'].get('dispatch_misses', 0)
                base_dm = b['stats']['k1'].get('dispatch_misses', 0)
                if dm < 1 or base_dm < 1 or dm > base_dm + 16:
                    problems.append(f'cpu{v} guard-hits dispatch_misses={dm}, baseline(guards=off)={base_dm}, want >=1 and <= baseline+16')
        # `low-cr3`: a low-CR3 period began (its L1 entries enter guarded blocks at their bodies).
        if out and name in LOW_CR3 and not check and not pic_test(a):
            for v, c in enumerate(out['cpus']):
                k1 = c['stats']['k1']
                fk = k1.get('fkeys', {})
                if k1['store'][0] < 1:
                    problems.append(f"cpu{v} store={k1['store']}, want at least one store region")
                if cross_links(k1) < 1 or fk.get('ctlb_fills', 0) < 1:
                    problems.append(f'cpu{v} low-cr3 store={k1["store"]} links={c["stats"]["links"]} fkeys={fk}')
                problems += [f'cpu{v} low-cr3: {p}' for p in low_cr3_problems(k1, period=True)]
        # Its timed end: a late run (a loaded Mac) is judged and kept like any other, and the program runs again.
        late = low_cr3_late(out['cpus']) if out and name in LOW_CR3 and not check and not pic_test(a) and not stop_test(a) else []
        if late:
            tries = variants.count((extra, check))
            if tries < LATE_TRIES:
                variants.append((extra, check))
            else:
                problems.append(f'the burst of CR3 loads came late on vCPUs {late}, as in each of {tries} runs')
        if out and name == 'link-two-forms' and not pic_test(a):
            for v, c in enumerate(out['cpus']):
                d_v = P.SYS_D(v)
                k1 = c['stats']['k1']
                fk = k1.get('fkeys', {})
                ev = k1.get('region_evidence') or {}
                edges = ev.get('checked_edges', [])
                gs_pre_rip = d_v + GS
                has_gs_pre = any(e['source_rip'] == gs_pre_rip and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges)
                has_gs2_post = any(e['source_rip'] == d_v + GS2 and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges)
                cross_ok = cross_links(k1) >= 2
                if (k1['store'][0] < 1 or False or not cross_ok
                        or not (has_gs_pre and has_gs2_post)):
                    problems.append(f'cpu{v} link-two-forms store={k1["store"]} links={c["stats"]["links"]} fkeys={fk} has_gs_pre={has_gs_pre} has_gs2_post={has_gs2_post} edges={edges}')
        if out and name == 'alias-remap' and not pic_test(a):
            for v, c in enumerate(out['cpus']):
                k1 = c['stats']['k1']
                fk = k1.get('fkeys', {})
                cross_ok = cross_links(k1) >= 1
                if k1['store'][0] < 1 or False or not cross_ok:
                    problems.append(f'cpu{v} alias-remap store={k1["store"]} links={c["stats"]["links"]} fkeys={fk}')
        # Cross-vCPU reuse: the blocks copied from the pool, and the refusals by reason, per CPU.
        for v, c in enumerate(out['cpus'] if out and name in POOL else []):
            pool = c['stats']['k1']['pool']
            if pool['hits'] < POOL_HITS[name]:
                problems.append(f"cpu{v} pool {pool}, at least {POOL_HITS[name]} blocks copied")
            # (A refusal for bytes is certain only at one CPU: a peer compiling the same other bytes publishes the entry.)
            exact = name not in ('pool-smc', 'pool-cross') or len(out['cpus']) == 1
            if name in POOL_REFUSED and exact and pool['refused'][POOL_REFUSED[name][0]] < POOL_REFUSED[name][1]:
                problems.append(f"cpu{v} pool {pool}, at least {POOL_REFUSED[name][1]} refusals for {POOL_REFUSED[name][0]}")
        # PIC study stage 3: instances, checked links and local links (expected to fail until U3, which makes the links).
        for v, c in enumerate(out['cpus'] if out and name in PIC else []):
            k1 = c['stats']['k1']
            pic = k1['pic']
            got = (pic[26], pic[28], pic[10])
            want_min = PIC_MIN[name]
            if name == 'pic-global-nonpoison' and pic_test(a) == 'svc':
                want_min = (want_min[0], 0, want_min[2])
            # Under `debug.translation.stop_at = "flush"`, every relocated PIC #PF triggers a VM-wide store flush
            # that can race between a peer's two calls to W before W->.b links locally; instances and RIP checks hold.
            if name == 'pic-pfault' and stop_test(a) == 'flush':
                want_min = (want_min[0], want_min[1], 0)
            if any(g < w for g, w in zip(got, want_min)):
                problems.append(f'cpu{v} (instances, checked links, local links) {got}, at least {want_min}')
                if got[0] >= want_min[0] and got[1] >= want_min[1] and k1['unified']['links_deferred_synced']:
                    waited.append(problems[-1])
            for k, least, most in PIC_COUNT.get(name, []):
                if pic[k] < least or most is not None and pic[k] > most:
                    problems.append(f'cpu{v} pic counter {k} = {pic[k]}, want {least}..{most}')
            if name == 'pic-abs-alias':
                ev = k1.get('region_evidence') or {}
                edges = ev.get('checked_edges', [])
                if k1['store'][0] < 1:
                    problems.append(f"cpu{v} pic-abs-alias store={k1['store']}")
                if not extra and pic[25] != 1:
                    problems.append(f'cpu{v} pic-abs-alias SHARES={pic[25]}, want 1 at max_block=0')
                if not any(e['source_translation'] and (e['source_rip'] & 0xfff) == (RV1 & 0xfff) and e['slot_active_for_source_ctx'] for e in edges):
                    problems.append(f'cpu{v} pic-abs-alias missing active checked edge on TRANSLATION link point: {edges}')
            if name == 'pic-global-nonpoison':
                ev = k1.get('region_evidence') or {}
                local_edges = ev.get('local_edges', [])
                # U3: the translation's `jmp 0` is linked locally only into a translation of its page; Y at
                # offset 0 was placed absolute (for `np4`), and nothing is shared at link time (the per-vCPU
                # linker's `need_share` is not built), so that exit is a checked link, in the translation's own
                # addresses (its page base), until Y is a translation. (debug.translation.pic_test = svc makes no checked
                # link, so there the exit stays unlinked.)
                checked = ev.get('checked_edges', [])
                if pic_test(a) != 'svc' and not (any(e['source_rip'] in (RV1 + 0x800, RV3 + 0x800, RV3 + 0x804) and e['target_rip'] == RV3 and e['enters_body'] is True for e in local_edges)
                        or any(e['source_rip'] in (RV1 + 0x800, RV3 + 0x800, RV3 + 0x804) and e['source_translation'] and e['target_rip'] == e['source_rip'] & ~0xfff for e in checked)):
                    high = [(hex(e['source_rip']), hex(e['target_rip'])) for e in local_edges + checked if e['source_rip'] >= RV1 or e['target_rip'] >= RV1]
                    problems.append(f'cpu{v} pic-global-nonpoison missing LOCAL or CHECKED edge from the translation\'s `jmp 0` (total={len(local_edges)}, high={high[:16]})')
            if name == 'pic-flush' and c['stats']['flushes'] < 2:
                problems.append(f"cpu{v} flushes {c['stats']['flushes']}, want the driver's and the program's")
        for v, c in enumerate(out['cpus'] if out and name == 'place-global' and not pic_test(a) else []):
            # One revalidation, `g6`'s after the CR3 reload with PGE off; `g1`'s global entry survives the reload with
            # PGE on. At max-block 1 the function's second block (`jmp r13`) is entered over the local link from its
            # first: U3 keeps links in shared code until a flush, where the per-vCPU design suspended them at the
            # reload and revalidated that block too (2).
            # U7: a peer whose direct link waits for this vCPU kicks it when it has stayed in generated code too long
            # (`synced_kicks`; a loaded Mac deschedules its thread there): it stops at its next block boundary and
            # the resident finds the next block in the store, one revalidation more (M2 at load 14-16: cpu1 2, cpu0
            # `synced_kicks` 1). Such stops are this vCPU's doorbell stops (the program sends no interrupts): a vCPU
            # with none must make exactly 1, one with some at most one more each.
            reval, kicked = c['stats']['k1']['revalidated'], c.get('kicks', {}).get('stops', 0)
            if not 1 <= reval <= 1 + kicked:
                problems.append(f'cpu{v} place-global revalidated = {reval}, want 1 (global L1 must survive CR3 switch without refill)'
                                + (f', at most 1 + {kicked} (its stops by peer kicks)' if kicked else ''))
            elif kicked:
                print(f'k1-place-global@{n}{" (max-block 1)" if extra else ""}: cpu{v} revalidated {reval} with {kicked} stops by peer kicks', flush=True)
            if extra and c['stats']['k1']['unified']['links_local'] < 1:
                problems.append(f"cpu{v} place-global local links {c['stats']['k1']['unified']['links_local']}, want at least 1 at max-block 1")
        for v, c in enumerate(out['cpus'] if out and name == 'pge-slot-ctx' and not pic_test(a) else []):
            d_v = P.SYS_D(v)
            ev = c['stats']['k1'].get('region_evidence') or {}
            edges = ev.get('checked_edges', [])
            if not any(e['source_rip'] == d_v + GS and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges):
                problems.append(f'cpu{v} pge-slot-ctx missing active CHECKED edge GS->PY across PGE flush: {edges}')
        # Regions: the row is two regions, the store's fill ended in the second, links into the other region were met
        # and made checked (with debug.translation.pic = off no other link is), the tail's alias was a copy, and nothing flushed (the
        # tail and the blocks after it were placed last: in region 1). One store serves every CPU (U2): the fill point
        # is the store's, so the CPU whose chunk is last has its last code in region 1 and a checked edge from region
        # 1 into region 1's alias of its slot; the others' last chunk may be in region 0. Each CPU's chain is its own
        # code (its own frames), so each made its own checked links and copies.
        if out and name == 'regions':
            ends, edges = [], []
            for v, c in enumerate(out['cpus']):
                k1 = c['stats']['k1']
                row, at = k1['regions']  # [store regions, region of this CPU's last code] (U1 dropped the far-link count)
                cross = k1.get('unified', {}).get('links_checked', 0)  # (U3: the store's checked links)
                ev = k1.get('region_evidence') or {}
                ends.append(at)
                edges.append(any(
                    e['source_region'] == 1 and e['slot_region'] == 1 and e['slot_active_for_source_ctx']
                    for e in ev.get('checked_edges', [])
                ))
                if row != 2 or cross < 1 or k1['reuse']['copies'] < 1 or c['stats']['flushes'] != 1:
                    problems.append(f"cpu{v} regions {[row, at]} cross={cross} links={c['stats']['links']} "
                                    f"copies {k1['reuse']['copies']}, flushes {c['stats']['flushes']}, code used {k1['used'][0]:#x}")
            if out['cpus'] and (max(ends) != 1 or not any(edges)):
                problems.append(f'regions: last code by CPU in regions {ends}, region-1 checked edge by CPU {edges} '
                                '(want the fill ended in region 1, an edge there)')
        # The store's test hook: a row of STORE_REGIONS regions; one CPU wrote the trampoline, and every CPU's entries
        # through it reached its own head's miss in the last region (so the others ran a word the writer wrote).
        if a.store_test:
            stores = [c['stats']['k1']['store'] for c in (out or {}).get('cpus', [])]
            writers = sorted(w for _, w, _, _ in stores)
            want_writers = ([0] * (n - 1) + [1]) if name == 'regions' else [1]
            if (name == 'regions' and n < 2) or writers != want_writers or any(r != STORE_REGIONS or e < 1 or f != 0 for r, _, e, f in stores):
                problems.append(f'store {stores} (want [regions, wrote, entries, foreign]: {STORE_REGIONS} regions, writers {want_writers}, '
                                'entries on every CPU, none foreign)')
            if out and name == 'store-pic':
                for v, c in enumerate(out['cpus']):
                    k1 = c['stats']['k1']
                    hits = k1.get('store_test_watch_hits', [0, 0])
                    shared = k1.get('store_test_shared', [0, 0, 0, 0])
                    if hits[0] < 1 or hits[1] < 1 or shared[0] != RV3 or shared[1] != RV1 or (shared[2] & TRANSLATION_FLAG) == 0 or shared[3] < 1:
                        problems.append(f'cpu{v} store-pic watch_hits={hits} shared={[hex(x) for x in shared]} (want RV1/RV3 hits >= 1 and shared TRANSLATION entry)')
        # D8 Region-3 runtime proof (`regions-guard`; expected to fail until U3, which replaces the checked links it counts).
        if out and name == 'regions-guard' and not check and not getattr(a, 'whole', False):
            d0 = P.SYS_D(0)
            c = out['cpus'][0]
            k1 = c['stats']['k1']
            f = k1.get('fkeys', {})
            ev = k1.get('region_evidence') or {}
            want_elr = CODE_VA + (8 << 30) + 3 * REGION_BYTES + GUARD_MISS + 4
            if k1['store'][0] < 1 or k1['regions'][:2] != [4, 3] or c['stats']['flushes'] != 1:
                problems.append(f"regions-guard store={k1['store']} regions={k1['regions']} flushes={c['stats']['flushes']} (want store>=1, [4, 3, ...] and 1 flush)")
            # (U3, guard A: a cross-page link is guarded where the target has a stub in reach, else checked; the
            # store's counters are `unified`'s.)
            u = k1.get('unified', {})
            if (u.get('links_guarded', 0) + u.get('links_checked', 0) < 1
                    or f.get('ctlb_fills', 0) < 1
                    or f.get('guard_misses', 0) < 1 or f.get('guard_miss_elr', 0) != want_elr):
                problems.append(f"regions-guard fkeys={f} links={c['stats']['links']} guard_miss_elr={f.get('guard_miss_elr', 0):#x} (want {want_elr:#x})")
            problems += [f'regions-guard: {p}' for p in low_cr3_problems(k1, period=False)]
            if k1.get('r3_linker_traps', 0) < 1 or k1.get('r3_split_completions', 0) != 0:
                problems.append(f"regions-guard r3_linker_traps={k1.get('r3_linker_traps', 0)} r3_split_completions={k1.get('r3_split_completions', 0)}")
            s3_edge = [e for e in ev.get('checked_edges', []) if e['source_rip'] == d0 + GS + 0x400 and e['target_rip'] == d0 + GS3]
            if not s3_edge or any(e['source_region'] != 3 or e['target_body_region'] >= 3 or e['slot_region'] != 3 or not e['slot_active_for_source_ctx'] for e in s3_edge):
                problems.append(f"regions-guard S3->T0 checked_edges={s3_edge}")
            p3_stubs = [p for p in ev.get('probing_stubs', []) if p['block_rip'] == d0 + GS + 0x600]
            if not p3_stubs or any(
                p['stub_region'] != 3
                or not p['in_hot_copy']
                or p['adr_return_pc'] != p['hot_continuation_offset']
                or p['probe_target_offset'] // REGION_BYTES != 3
                or not (PROBES <= p['probe_target_offset'] % REGION_BYTES < PROBES + PROBES_BYTES)
                for p in p3_stubs
            ):
                problems.append(f"regions-guard P3 probing_stubs={p3_stubs}")
            mem_map = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in c.get('memory', [])}
            got_bytes = mem_map.get(d0 + 0x5000, b'')[-4:] + mem_map.get(d0 + 0x6000, b'')[:4]
            if got_bytes != (RG_VALUE + 3).to_bytes(8, 'little'):
                problems.append(f"regions-guard memory[d+0x5ffc]={got_bytes.hex()}, want {(RG_VALUE + 3).to_bytes(8, 'little').hex()}")
            # Paired K=1 vs K=16 check with perf resident + debug.translation.fast_miss = true:
            out1, probs1 = run(a, program('regions-guard', 1, 1), extra, check=check, tag='-k1')
            out16, probs16 = run(a, program('regions-guard', 1, 16), extra, check=check, tag='-k16')
            problems += [f'K=1: {p}' for p in probs1] + [f'K=16: {p}' for p in probs16]
            if out1 and out16:
                c1, c16 = out1['cpus'][0], out16['cpus'][0]
                k1_1, k1_16 = c1['stats']['k1'], c16['stats']['k1']
                fm1, fm16 = k1_1.get('fast_miss', {}).get('taken', 0), k1_16.get('fast_miss', {}).get('taken', 0)
                dm1, dm16 = k1_1.get('dispatch_misses', 0), k1_16.get('dispatch_misses', 0)
                lt1, lt16 = k1_1.get('r3_linker_traps', 0), k1_16.get('r3_linker_traps', 0)
                r14_1 = smp.num(c1['gpr'][P.REGS.index('r14')])
                r14_16 = smp.num(c16['gpr'][P.REGS.index('r14')])
                if dm1 < 1 or fm1 < 1 or lt1 < 1:
                    problems.append(f"regions-guard K=1 warmup counts non-zero check failed: dispatch_misses={dm1}, fast_miss.taken={fm1}, r3_linker_traps={lt1}")
                if lt16 != lt1 or not (0 <= dm16 - dm1 <= 1) or not (0 <= fm16 - fm1 <= 1) or r14_16 - r14_1 != 15:
                    problems.append(f"regions-guard K=16 vs K=1: r3_linker_traps {lt1}->{lt16}, dispatch_misses {dm1}->{dm16}, fast_miss {fm1}->{fm16}, r14 {r14_1}->{r14_16}")
        link_runs = variants.count((extra, check))
        if problems and problems == waited and link_runs < LINK_RUNS:
            variants.append((extra, check))
            continue
        seen = {}
        if out and name in EITHER:
            for v, c in enumerate(out['cpus']):
                allowed = EITHER[name](v, a.k) if callable(EITHER[name]) else EITHER[name]
                got = {r: smp.num(c['gpr'][P.REGS.index(r)]) for r in allowed}
                seen[v] = got
                problems += [f'cpu{v} {r} = {got[r]:#x}, allowed {[hex(x) for x in sorted(ok)]}' for r, ok in allowed.items() if got[r] not in ok]
        stats = out and [{k: c['stats'].get(k) for k in ('requests', 'compiles', 'flushes', 'shadow_resets', 'links', 'k1')} for c in out['cpus']]
        entry = {'name': prog['name'], 'max_block': extra[0] if extra else None, 'check': check, 'problems': problems, 'seen': seen, 'stats': stats, **({'late': late} if late else {}),
                 **({'link_runs': link_runs} if (name in PIC or name == 'guard-local') and link_runs > 1 else {})}
        report.append(entry)
        print(json.dumps(entry), flush=True)
        failures += [f"{prog['name']}{' (max-block 1)' if extra else ''}{'' if check else ' (no check)'}: {p}" for p in problems]
    return failures


def adv_extras(name):
    """The options of each run of an adversarial program."""
    return [[]] if name in HOLD else [[], [1]]


def adv_runs(a, n, name, report):
    """An adversarial program's runs. Returns the failures."""
    import k1_expected
    failures = []
    prog = adv_program(name, n)
    want = None if name in ADV_EITHER else k1_expected.expected('adv-' + name, n, a.k, prog)
    for extra in adv_extras(name):
        out, problems = run(a, prog, extra)
        if out and want:
            problems += smp.compare(prog, natemu_smp.vm_state(prog, out), want)
        for v, c in enumerate(out['cpus'] if out and name in ADV_EITHER else []):
            got = tuple(smp.num(c['gpr'][P.REGS.index(r)]) for r in ('r8', 'r9', 'r10', 'r14'))
            if got not in ADV_EITHER[name]: problems.append(f'cpu{v} (r8, r9, r10, r14) = {got}')
        entry = {'name': prog['name'], 'max_block': extra[0] if extra else None, 'problems': problems,
                 'stats': out and [c['stats'].get('k1') for c in out['cpus']]}
        report.append(entry)
        print(json.dumps(entry), flush=True)
        failures += [f"{prog['name']}{' (max-block 1)' if extra else ''}: {p}" for p in problems]
    return failures


def round_counts(a, report):
    """Translation requests and compiles must not grow with the rounds. Returns the failures."""
    counts, failures = {}, []
    for k in (a.k, 2 * a.k):
        out, problems = run(a, program('cr3-switch', 1, k), [], tag=f'-k1-{k}')
        c = out and out['cpus'][0]
        counts[f'k1-{k}'] = c and {x: c['stats'].get(x) for x in ('requests', 'compiles', 'flushes', 'k1')}
        failures += [f'counts k={k}: {p}' for p in problems]
    print('counts', json.dumps(counts), flush=True)
    k1 = [counts.get(f'k1-{k}') for k in (a.k, 2 * a.k)]
    if not all(k1) or k1[0]['requests'] != k1[1]['requests'] or k1[0]['compiles'] != k1[1]['compiles']:
        failures.append(f'counts: requests or compiles grow with the rounds: {k1}')
    return failures


def whole(a):
    """Everything `a` selects (`parts`), for the tests that run these programs under a mode of their own (run_pic.py, run_stop.py, run_s4a.py,
    run_fault_around_mutations.py): {'report': an entry per run, 'failures': [text]}, also in OUT/k1.json; what the runs print is in
    OUT/k1.log. `a` has fexc, out, launch, cpus, programs (None: all) and `build(NAME)`, which gives a build's (natemu-host, resident)."""
    a = types.SimpleNamespace(**{'k': 50, 'page_currency': 'on', 'store_test': False, 'timeout': 300, 'whole': True, **vars(a)})
    a.out.mkdir(parents=True, exist_ok=True)

    def start(build, text, name, options, sets, shape):
        return program_harness.driver(*a.build(build), a.fexc, text, a.out / 'work' / name, options, timeout=a.timeout, sets=launch.sets(sets), shape=shape, launch=a.launch)
    a.start = start
    if nothing := selects_nothing(a): raise ValueError(f'{", ".join(nothing)}: no such program at {a.cpus} vCPUs')
    report, failures = [], []
    with open(a.out / 'k1.log', 'w') as log, contextlib.redirect_stdout(log):
        for part, args in parts(a): failures += part(a, *args, report)
    if not report: failures.append('no program ran')
    doc = {'report': report, 'failures': failures}
    (a.out / 'k1.json').write_text(json.dumps(doc, indent=1) + '\n')
    return doc
