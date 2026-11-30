#!/usr/bin/env python3
"""K1 checks: the code cache across CR3 loads, INVLPG and control changes (boot-features plan, K1).

    tests/system/run_k1.py --fexc FEXC --out DIR [--cpus 1 2 3 4] [--k 50]
        [--host HOST --runtime RUNTIME] [--base-host HOST --base-runtime RUNTIME] [--programs a,b]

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
  three calls run S's new bytes (rsi = 3) and T again. The dead block's link record goes with it (the host's check: no
  record names a dead block; the `link-check` resident's too), and with no pass over the link records (`k1.scanned` = 0).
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
- `pic-user`: `pic-two` with `NATEMU_PIC=user`: CPL-0 code is never shared (SHARES 0), the same values.
Split-check plan step A (a probing split stub's `adr` re-pointed at its block's hot copy; natemu only, values asserted): frame
RL holds PB (`mov ebx, 11; lea rax, [rel $$]`, then an 8-byte store of RAX across the CPU's pages d + 0x5000|0x6000 and a
16-byte MOVUPS of (RAX, RBX) across d + 0x7000|0x8000, then `jmp r13`), the stored bytes cleared before each call and read
back after it (r8, r9, r10; then r12, r14, r15):
- `probe-copy` (`NATEMU_PIC=off`): PB placed at RV1 (split, its stubs' returns in its hot copy), then copied to RV2 of table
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
- `pool-wrap`: a 64 KiB ring (NATEMU_POOL_RING_KB, a 4096-slot index) overwritten over and over by 1024 blocks, three passes over
  them with flushes between, every CPU running the same bytes at once: values exact, overwritten entries refused.
- `pool-race`: every CPU stores into its neighbour's frame and calls its own alias, many times, so lookups race the stores
  (`kept` must discard a block whose page lost its mark); then a final value is stored and the alias must run it, no flush.
- `pool-fence`: an instruction breakpoint armed in a block's bytes: not served, the #DB is taken (the stop RIP and host hook
  fences share the own-template path's code, `reuse_fenced`, which no program here arms).
Perf chunk 11 (natemu only):
- `link-full`: more links than the record area holds. By default a test capacity of 16 Ki records (NATEMU_LINK_CAP: a
  chain of 20,480 link points through 5 pages above 4 GiB); `--full-links`: the old production 512 Ki's chain, which the
  production area (4 Mi records, frame-keyed plan 8.1) holds with no reclaim (a chain of 688,128 link
  points through 168 pages above 4 GiB), about 30 of the K1 run's 35 minutes. Three passes per phase: as placed; after CPU (i - 1) % N rewrote one of its pages; after a page remapped with a CR3
  reload; back with INVLPG: every pass counts exactly, the area filled without a flush, and each fill cost at most two
  passes over it (`reclaims` at most 1 + 4 links / capacity).
- `regions` (shared-code plan chunk 2; natemu only, `NATEMU_PIC=off`): a code area of two regions (`--code-cache` above one
  region's worth) with a test fill of REGION_CAP bytes a region (NATEMU_REGION_CAP), and a chain of RG pages of 2048 `jz $+2`
  that fills region 0 and goes on in region 1, ending in a tail placed there: an 8-byte store across a page (its shared
  probe, reached through region 1's alias of the head) and `jmp r13` (the dispatcher through that alias: a miss, then L1
  hits); the tail's frame is mapped again at the next page and run there too, a copy placed in region 1 (its computed exit
  and probe pointed again, the reuse check comparing them). Three passes: the count and the stored value exact, the fill
  point in region 1, links into the other region made checked (through the dispatcher) and counted (`k1.regions` =
  [regions, the fill point's, far links]; `k1.pic[28]`, checked links), copies made, no flush but the driver's first.
- `--store-test` (shared-code plan chunk 2; natemu only; system case `k1-store`, with `regions`): the store (the code
  area all vCPUs map, `cache::store`) is STORE_REGIONS regions (`--shared-code`), and the resident's test hook
  (NATEMU_STORE_TEST=1) is on: each CPU writes its own tail slot (`movk x0, #(cpu + 1), lsl #48`; `b` to its dispatcher's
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

The two-way L1 (docs/restructure/l1-two-way-plan.md, chunk 1; blocks A, B, C, D at W, W + 64 KiB, W + 128 KiB, W + 32 KiB,
each `mov eax, k; jmp r13`: A, B, C share RIP bits 15:0, D differs in bit 15, so all four share an L1 set: RIP bits 14:0;
W = `L1W(i)`, set 0 of the index). Values are compared with QEMU unless noted; the natemu counts (dispatcher misses, a
difference of two runs of one program, from a `perf` resident: `--perf-runtime`, built here when not given) are judged
beside them:
- `l1-pair`: K rounds A, B then K rounds A, D: values; no dispatcher miss per round after the first (the pair fits).
- `l1-triple`: K rounds A, B, C, then A, B once after C: exactly 3 misses per round (fill-order replacement); that tail
  costs exactly 2 misses more than the same tail before the triples (A replaces the older of the set's two, B the other;
  the tail's own return labels are cold either way) and a longer tail adds none; the variants `l1-triple-t0` (the tail
  first) and `l1-triple-t3` (three tails) are only measured, never listed. `l1-triple-d`: A, B, D in
  turn: 3 misses a round, and `L1_NEW_CONFLICT` counts them (replacements whose victim differs in bit 15).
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
`page-study` resident (`--page-runtime`, built here when not given) probes a per-vCPU record of fetch-walk results at every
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
NATEMU_WRITABLE_ON_READ=off the exact counts are skipped and the switch itself is checked (an upgrade abort must appear).
Fault-around chunk 2 (the fill, docs/restructure/fault-around-plan.md section 7 and review 9.1; `fa_fill_setup`, 1 vCPU, each at the default
window and with NATEMU_FAULT_AROUND=off, the registers and faults the architecture fixes asserted in both): `fa-fill-ad` (A = 0 neighbours are
never installed; D = 0 ones read-only, their first write sets D), `fa-fill-rw` (R/W = 0 at CPL 3: #PF 7; D = 1 and R/W: writable, no
upgrade), `fa-fill-user` (U/S at CPL 3 and the space a CPL 0 fill goes to: #PF 5), `fa-fill-smc` (the writable bit, the reverse map and
`translated`: the SMC result), `fa-fill-wt` (WT read-only, UC never: `uncached_steps`), `fa-fill-mmio` (a device page beside RAM),
`fa-fill-none` (P = 0, reserved: #PF 0 and 9), `fa-fill-invlpg` (INVLPG and CR3 drop prefetched shadows; a stale one may serve),
`fa-fill-kept` (the kept half: global neighbours only), `fa-fill-large` (2 MiB leaves: D = 0 read-only, D = 1 writable), `fa-fill-counts` (the window sizes, by `retries`; also at 512).
Writes DIR/k1.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, fcntl, hashlib, json, os, pathlib, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import run_slice1_vm as vm, run_slice3_vm as s3, smp, shard, programs as P  # noqa: E402
import case_results  # noqa: E402

F1, F2 = 0x1000, 0x2000
CODE = lambda k: P.asm(f'mov eax, {k}\njmp r13') + b'\x90' * 8
FIELDS = ('r8', 'r9', 'r10', 'r12', 'r14', 'r15', 'rbx', 'rsi', 'rdi', 'rbp')


def call(tag, to='{V:#x}'):
    return f'    lea r13, [rel .c{tag}]\n    mov rax, {to}\n    jmp rax\n.c{tag}:\n'


def direct(tag):
    """A call through a direct jump (a literal exit, linked to V's block after its first run)."""
    # (The body is assembled at 0 and placed at SYS_CODE(i): `$$ + Vrel - 0x234` is V.)
    return f'    lea r13, [rel .c{tag}]\n    jmp $$+{{Vrel:#x}}-0x234\n.c{tag}:\n'


# Per CPU i (d = SYS_D(i)): `cross` runs `mov eax, imm32; jmp r13` from d + 0x3ffe, its last three immediate bytes and the
# jmp on linear d + 0x4000, which table A maps to frame XA (imm 0x100), XB (0x200) or XC (0x300); `straddle` the same at 0x1ffffe, its
# second page 0x200000 (another 2 MiB region) mapped to XA or XB; `walk` code on frame Q (linear d + 0x6000 in both
# tables) whose 8-byte immediate is table B's leaf PTE for that page (table B's page table for the region is Q itself).
XA, XB, XC, WQ = 0x5000, 0x6000, 0x8000, 0x6000
TAIL = lambda imm: bytes([imm, 0, 0]) + P.asm('jmp r13')
def walk_at(i):
    """(Q, offset of the PTE in Q, the code's linear address)."""
    q = P.SYS_D(i) + WQ
    pte = (q >> 12 & 511) * 8
    return q, pte, q + pte - 2


# The two-way L1 programs (module docstring). CPU i's blocks and frames lie in 0x2c0000 + 0x30000 i ..: above every page
# `sys_tables` gives PTEs (their PTEs are written here, into both tables), clear of the next CPU's.
L1W = lambda i: 0x2c0000 + 0x30000 * i
L1_VARIANTS = ('l1-triple-t0', 'l1-triple-t3', 'l1-global-x', 'l1-dup-x')   # measured, never run beside the others
L1_NAMES = ('l1-pair', 'l1-triple', 'l1-triple-d', 'l1-pair-invlpg', 'l1-pair-cr3', 'l1-pair-write', 'l1-global', 'l1-dup', 'l1-pic')
L1_ALL = L1_NAMES + L1_VARIANTS


def l1_pages(i):
    """CPU i's blocks A, D, B, C (linear), the frames FA.. they map (also mapped at their own addresses: the data aliases),
    second frames A2, B2 and PB (the page before B: a CPUID ends it, so its next RIP is B)."""
    w = L1W(i)
    return dict(A=w, D=w + 0x8000, B=w + 0x10000, C=w + 0x20000, PB=w + 0xf000, FA=w + 0x1000, FD=w + 0x9000, FB=w + 0x11000,
                FC=w + 0x21000, A2=w + 0x2000, B2=w + 0x12000)


def l1_memory(name, i):
    """CPU i's PTEs (both tables, by `sys_leaf`) and frames for an L1 program: A, D, B, C map FA, FD, FB, FC (table B maps B to
    B2); the frames and PB, A2, B2 are mapped at their own addresses (the data aliases). A is global in `l1-global`."""
    if name == 'l1-pic':
        return []
    pg = l1_pages(i)
    code = lambda at, v: {'addr': f'0x{at:x}', 'data': CODE(v).hex(), 'capture': False}
    pte = lambda t, va, frame, bits=0: {'addr': f'0x{P.sys_leaf(i, t, va):x}', 'data': (frame | P.LEAF | bits).to_bytes(8, 'little').hex(), 'capture': False}
    maps = {pg['A']: pg['FA'], pg['D']: pg['FD'], pg['B']: pg['FB'], pg['C']: pg['FC'], **{pg[x]: pg[x] for x in ('FA', 'FB', 'FC', 'FD', 'PB', 'A2', 'B2')}}
    out = []
    for t in (0, 1):
        m = {**maps, **({pg['B']: pg['B2']} if t else {})}
        out += [pte(t, va, frame, 0x100 if name.startswith('l1-global') and va == pg['A'] else 0) for va, frame in m.items()]
    return out + [code(pg['FA'], 1), code(pg['FB'], 2), code(pg['FC'], 3), code(pg['FD'], 4), code(pg['A2'], 0x11), code(pg['B2'], 0x22),
                  {'addr': f"0x{pg['PB'] + 0xffe:x}", 'data': '0fa2', 'capture': False}]   # (a CPUID ends PB: its next RIP is B)


def l1_bodies(k, i, n):
    pg = l1_pages(i)
    A, B, C, D, PB = (pg[x] for x in ('A', 'B', 'C', 'D', 'PB'))
    tag = iter(range(10_000))
    c = lambda va, reg=None: call(f'l{next(tag)}', f'{va:#x}') + (f'    mov {reg}, rax\n' if reg else '')
    add = lambda va, reg: call(f'l{next(tag)}', f'{va:#x}') + f'    add {reg}, rax\n'
    def rounds(count, body, counter='ecx'):
        label = f'.r{next(tag)}'
        return f'    mov {counter}, {count}\n{label}:\n{body}    dec {counter}\n    jnz {label}\n'
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    # (8 bytes of `mov eax, v; jmp r13`: one store rewrites a block's code.)
    rewrite = lambda frame, v: f'    mov rax, {int.from_bytes(CODE(v)[:8], "little"):#x}\n    mov [{frame:#x}], rax\n'
    def tail(m):
        return rounds(m, add(A, 'r12') + add(B, 'r14'), 'edx') if m else ''
    def triple_with_tail(m, first=False):
        # (`first`: the tail's code runs before the triples instead, so its own return labels are cold in both variants.)
        return (tail(m) if first else '') + rounds(k, add(A, 'r8') + add(B, 'r9') + add(C, 'r10')) + ('' if first else tail(m))
    def glob(with_a):
        # B (not global) into way 0, A (global) into way 1; each round a CR3 reload empties way 0 (and every return label's
        # entry: each call costs its label a miss), then A, then B. The variant calls B twice instead of A then B: the same
        # labels, and the same misses if A hits.
        return (pge(True) + c(B, 'r9') + c(A, 'r8')
                + rounds(k, cr3('ta') + (add(A, 'r10') if with_a else add(B, 'r10')) + add(B, 'r12')))
    def dup(with_a):
        # (CPUID clobbers ecx: the counter is r14d.) Each round A (way 0), B (way 1), then the CPUID at B - 2 enters B through
        # the resident, which fills its L1 entry again while B is in way 1; A runs again: it must still be in L1 (the variant
        # calls B again: a hit as well, with the same return label).
        return rounds(k, cr3('ta') + add(A, 'r8') + add(B, 'r9') + add(B - 2, 'r10') + add(A if with_a else B, 'r12'), 'r14d')
    pic = lambda: rounds(k, c(RV1) + '    mov r8, rax\n    mov r9, rsi\n' + c(RV6) + '    mov r10, rax\n    mov r12, rsi\n')
    return {
        'l1-pair': rounds(k, add(A, 'r8') + add(B, 'r9')) + rounds(k, add(A, 'r10') + add(D, 'r12')),
        'l1-triple': triple_with_tail(1),
        'l1-triple-t0': triple_with_tail(1, first=True),
        'l1-triple-t3': triple_with_tail(3),
        'l1-triple-d': rounds(k, add(A, 'r8') + add(B, 'r9') + add(D, 'r10')),
        # A in way 0, B in way 1: B remapped (INVLPG) and run; A run; then A remapped (the way-0 block) and run, B again.
        'l1-pair-invlpg': (c(A, 'r8') + c(B, 'r9') + put(B, pg['B2']) + inv(B) + c(B, 'r10') + c(A, 'r12')
                           + put(A, pg['A2']) + inv(A) + c(A, 'r14') + c(B, 'r15')),
        'l1-pair-cr3': (c(A, 'r8') + c(B, 'r9') + cr3('tb') + c(A, 'r10') + c(B, 'r12') + cr3('ta') + c(B, 'r14') + c(A, 'r15')),
        # B's frame rewritten (B in way 1), then A's (way 0); C then replaces A in way 0 and sets the set's next-victim bit
        # (the bit is in way 0's owner word): C's frame rewritten: its slot must go, whatever the word holds.
        'l1-pair-write': (c(A, 'r8') + c(B, 'r9') + rewrite(pg['FB'], 0x22) + c(B, 'r10') + rewrite(pg['FA'], 0x11) + c(A, 'r12')
                          + c(C, 'r14') + rewrite(pg['FC'], 0x33) + c(C, 'r15')),
        'l1-global': glob(True),
        'l1-global-x': glob(False),
        'l1-dup': dup(True),
        'l1-dup-x': dup(False),
        'l1-pic': pic(),
    }


def bodies(k, i=0, n=1):
    d = P.SYS_D(i)
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    q, _, wcode = walk_at(i)
    pte = lambda f: f'    mov rax, {{d:#x}}+{f:#x}|{P.LEAF:#x}\n    mov [{{la:#x}}], rax\n'
    pte_g = lambda f: f'    mov rax, {{d:#x}}+{f:#x}|{P.LEAF | 0x100:#x}\n    mov [{{la:#x}}], rax\n'
    invlpg = '    mov rax, {V:#x}\n    invlpg [rax]\n'
    # I10: INVLPG with 0x67: EAX's upper half garbage (a 64-bit address would be non-canonical and invalidate nothing)
    invlpg32 = '    mov rax, 0xdeadbeef00000000+{V:#x}\n    invlpg [eax]\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    code3 = int.from_bytes(CODE(3)[:8], 'little')
    return {
        'remap-invlpg': call(0) + '    mov r8, rax\n' + pte(F2) + invlpg + call(1) + '    mov r9, rax\n' + pte(F1) + invlpg + call(2) + '    mov r10, rax\n',
        'remap-invlpg-a32': call(0) + '    mov r8, rax\n' + pte(F2) + invlpg32 + call(1) + '    mov r9, rax\n' + pte(F1) + invlpg32 + call(2) + '    mov r10, rax\n',
        'remap-cr3': call(0) + '    mov r8, rax\n' + pte(F2) + cr3('ta') + call(1) + '    mov r9, rax\n' + pte(F1) + cr3('ta') + call(2) + '    mov r10, rax\n',
        'cr3-switch': f'    mov ecx, {k}\n.l:\n' + cr3('ta') + call(0) + '    add r8, rax\n' + cr3('tb') + call(1) + '    add r9, rax\n    dec ecx\n    jnz .l\n',
        'dormant-write': (call(0) + '    mov r8, rax\n' + cr3('tb') + call(1) + '    mov r9, rax\n' + cr3('ta')
                          + f'    mov rax, {code3:#x}\n    mov [{{F2:#x}}], rax\n' + cr3('tb') + call(2) + '    mov r10, rax\n'
                          + cr3('ta') + call(3) + '    mov r12, rax\n'),
        # The same through linked direct jumps (three rounds each side, so the link exists before the change).
        'remap-link': (f'    mov ecx, 3\n.a:\n' + direct(0) + '    add r8, rax\n    dec ecx\n    jnz .a\n' + pte(F2) + invlpg
                       + f'    mov ecx, 3\n.b:\n' + direct(1) + '    add r9, rax\n    dec ecx\n    jnz .b\n'),
        'cr3-link': (f'    mov ecx, {k}\n.l:\n' + cr3('ta') + direct(0) + '    add r8, rax\n' + cr3('tb') + direct(1)
                     + '    add r9, rax\n    dec ecx\n    jnz .l\n'),
        # An instruction crossing into a remapped page: INVLPG of its second page alone; then a third frame and a CR3
        # reload (both blocks have the right first page: only the second page's walk tells them apart).
        'cross': (call(0, f'{d + 0x3ffe:#x}') + '    mov r8, rax\n' + put(d + 0x4000, d + XB) + inv(d + 0x4000) + call(1, f'{d + 0x3ffe:#x}')
                  + '    mov r9, rax\n' + put(d + 0x4000, d + XC) + cr3('ta') + call(2, f'{d + 0x3ffe:#x}') + '    mov r10, rax\n'),
        # The same across a 2 MiB boundary: an INVLPG in the second region must find the block that starts in the first.
        'straddle': call(0, '0x1ffffe') + '    mov r8, rax\n' + put(0x200000, d + XB) + inv(0x200000) + call(1, '0x1ffffe') + '    mov r9, rax\n',
        'no-invlpg': call(0) + '    mov r8, rax\n' + pte(F2) + call(1) + '    mov r9, rax\n' + invlpg + call(2) + '    mov r10, rax\n',
        'global': (pge(True) + call(0) + '    mov r8, rax\n' + cr3('ta') + call(1) + '    mov rbx, rax\n' + cr3('tb') + call(2) + '    mov r9, rax\n'
                   + cr3('tb') + call(3) + '    mov r10, rax\n' + pge(False) + pge(True) + call(4) + '    mov r12, rax\n'
                   + cr3('ta') + call(5) + '    mov rsi, rax\n' + pte_g(F2) + cr3('ta') + call(6) + '    mov rdi, rax\n'
                   + invlpg + call(7) + '    mov rbp, rax\n'),
        # The revalidation walk under table B writes the A bit of a PTE on the block's own frame: the block dies in its
        # own lookup, and the bytes run are the new ones (the walk precedes the fetch).
        'walk': (call(0, f'{wcode:#x}') + '    mov r8, rax\n' + cr3('tb') + call(1, f'{wcode:#x}') + '    mov r9, rax\n'
                 + cr3('ta') + call(2, f'{wcode:#x}') + '    mov r10, rax\n'),
        # V made not present without INVLPG; a load from it faults (no data shadow: V was only fetched), the handler maps
        # it to F2 (no INVLPG) and returns: the #PF invalidated V's translations (SDM Vol.3 4.10.4.1), so V runs F2's bytes.
        'pf-remap': (f'    lea rax, [rel .h]\n    mov [{d + IDT + 0xe0:#x}], ax\n    mov word [{d + IDT + 0xe2:#x}], 8\n'
                     f'    mov word [{d + IDT + 0xe4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 0xe6:#x}], ax\n    shr rax, 16\n'
                     f'    mov [{d + IDT + 0xe8:#x}], eax\n    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n'
                     f'    mov [{d + IDT + 0x802:#x}], rax\n    lidt [{d + IDT + 0x800:#x}]\n    xor r14d, r14d\n'
                     + call(0) + '    mov r8, rax\n' + f'    mov rax, {(d + F1) | P.LEAF & ~1:#x}\n    mov [{leaf(d):#x}], rax\n'
                     + f'    mov rbx, [{d:#x}]\n' + call(1) + '    mov r9, rax\n    jmp .end\n'
                     + f'.h:\n    mov rax, {(d + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n    inc r14\n    add rsp, 8\n    iretq\n.end:\n'),
        # Code contexts (perf chunk 5): one block at linear d + CX (`addss` of an inexact sum, then `mov eax, 1`) called
        # through the dispatcher under six contexts, K rounds of A, C, A, C (two tables kept, switched between), B, then D,
        # E, F (more contexts than L1 tables: tables evicted and reused). A (MXCSR 0x1f80) runs; C (PM clear) #XM; B (CR0.TS)
        # #NM; D, E, F (UM, ZM, DM clear: nothing raised) run. A block entered under another context than its own shows as
        # a wrong count (r8 runs, r14 #NM, r15 #XM). Then V's block, kept in A's table, is made stale under C (`ctx_kept`).
        'contexts': (ctx_idt(d) + f'    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n    xor r8d, r8d\n    xor r14d, r14d\n    xor r15d, r15d\n'
                     f'    xor r11d, r11d\n    mov eax, 0x3f800000\n    movd xmm0, eax\n    mov eax, 0x0da24260\n    movd xmm1, eax\n    mov ecx, {k}\n.l:\n'
                     + ''.join(ctx_call(j, d, m) for j, m in enumerate((0, 1, 0, 1)))
                     + '    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n' + ctx_call(4, d, None) + '    clts\n'
                     + ''.join(ctx_call(5 + j, d, j + 2) for j in range(3)) + '    dec ecx\n    jnz .l\n'
                     + ctx_call(8, d, 0) + ctx_kept(i) + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        **links_bodies(k, i, n),
        **reuse_bodies(i, n),
        **l1_bodies(k, i, n),
        **page_bodies(i),
        **pool_bodies(i, n),
        **chunk_bodies(k, i, n),
        **relink_bodies(k, i, n),
        'link-full': full_body(i, n),
        'regions': regions_body(i),
        'store-pic': store_pic_body(i),
        'regions-guard': regions_guard_body(k, i),
        'regions-low-cr3': regions_low_cr3_body(i),
        # Perf chunk 12: four rounds, each arming a new instruction breakpoint at an address never run (the DR7 write
        # flushes the cache: blocks are numbered from 0 again) and then making three linked calls to V; odd rounds first
        # run CLI, a kept record with a number and no code, so every block after it has the same code address as in the
        # round before but another number: the linker's hint by code word ([`block_at`]) then names a block that no longer
        # holds that word and must not be used.
        'hint-reset': ('    mov ecx, 4\n.l:\n    mov rax, {d:#x}+0x7f00\n    add rax, rcx\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n'
                       '    test ecx, 1\n    jz .e\n    cli\n.e:\n    mov edx, 3\n.a:\n' + direct(0) + '    add r8, rax\n    dec edx\n    jnz .a\n'
                       '    dec ecx\n    jnz .l\n    xor eax, eax\n    mov dr7, rax\n'),
    }


def links_bodies(k, i, n):
    """Perf chunk 8's programs (module docstring)."""
    d = P.SYS_D(i)
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    put_g = lambda va, frame: f'    mov rax, {frame | P.LEAF | G:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = '    mov rax, {ta:#x}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    to = lambda off: f'    lea r13, [rel .c{{tag}}]\n    jmp $$+{{{{Vrel:#x}}}}-0x234+{off:#x}\n.c{{tag}}:\n'
    jump = lambda tag, off: to(off).format(tag=tag)
    rounds = lambda tag, off, reg: ''.join(jump(f'{tag}{r}', off) + f'    add {reg}, rax\n' for r in range(3))
    loop = lambda tag, reg: f'    mov ecx, 3\n.{tag}:\n    call .sub\n    add {reg}, rax\n    dec ecx\n    jnz .{tag}\n'
    pde = lambda frame, j=0, present=1: f'    mov rax, {frame | 0x80 | P.LEAF & ~(1 - present):#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * ((LP >> 21) + j):#x}], rax\n'
    put_raw = lambda va, pte: f'    mov rax, {pte:#x}\n    mov [{leaf(va):#x}], rax\n'
    def relist(at, stale, invlpg, np, load, fix, mid, pre=''):
        # (r8: the first run; r12: the run revalidating it while it is still on its chains (no second push); r10: the run after the
        # INVLPG (relisted); r9: after the #PF; r14: the #PFs.)
        c = lambda tag: call(tag, f'{at:#x}')
        return (pre + adv_idt(d) + c('q0') + '    mov r8, rax\n' + stale + c('qa') + '    mov r12, rax\n' + stale + invlpg + c('q1') + '    mov r10, rax\n'
                + mid + np + f'    mov rbx, [{load:#x}]\n' + c('q2') + '    mov r9, rax\n    jmp .end\n'
                + '.h:\n' + fix + '    inc r14\n    add rsp, 8\n    iretq\n.end:\n')
    j = (i + 1) % n
    hand = lambda at: (f'    mov qword [{FLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{FLAGS + 8 * j:#x}], 1\n    jne .h1\n'
            f'    mov byte [{P.SYS_D(j) + F1 + at:#x}], 3\n    mov qword [{FLAGS + 0x40 + 8 * j:#x}], 1\n'
            f'.h2:\n    pause\n    cmp qword [{FLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
            '    xor ebx, ebx\n    xor ecx, ecx\n    xor edx, edx\n')
    return {
        'place-global': (pge(True) + call('g0') + '    mov r8, rax\n' + put_g(d, d + F2) + cr3 + call('g1') + '    mov r9, rax\n'
                         + inv(d) + call('g2') + '    mov r10, rax\n'
                         + call('g3', f'{d + 0x3ffe:#x}') + '    mov r12, rax\n' + put(d + 0x4000, d + XB) + cr3
                         + call('g4', f'{d + 0x3ffe:#x}') + '    mov rsi, rax\n'
                         + pge(False) + put_g(d, d + F3) + inv(d) + call('g5') + '    mov rdi, rax\n' + put_g(d, d + F1) + cr3
                         + call('g6') + '    mov rbp, rax\n'),
        # One jump site (`.sub`), so the second loop takes the link kept from the first.
        'invlpg-page': ('    jmp .over\n.sub:\n' + to(NP).format(tag='s') + '    ret\n.over:\n' + loop('p0', 'r8') + put(d + NP, d + NP2) + inv(d)
                        + loop('p1', 'r9') + inv(d + NP) + call('p2', f'{d + NP:#x}') + '    mov r10, rax\n'),
        'invlpg-large': (call('l0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2) + inv(LP + 0x5000) + f'    mov rbx, [{LP + LX + 0x800:#x}]\n' + call('l1', f'{LP + LX:#x}')
                         + '    mov r9, rax\n' + pde(LF1) + inv(LP + 0x1ff000) + call('l2', f'{LP + LX:#x}') + '    mov r10, rax\n'),
        # Perf chunk 19 (the large-region test made exact). A load from another 4 KiB page of the 2 MiB code page, its PDE
        # made not present with no INVLPG, faults; the handler maps LF2 (no INVLPG): the #PF took the large page's entries.
        'pf-large': (adv_idt(d) + call('f0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2, present=0)
                     + f'    mov rbx, [{LP + 0x5000:#x}]\n' + call('f1', f'{LP + LX:#x}') + '    mov r9, rax\n    jmp .end\n'
                     + '.h:\n' + pde(LF2) + '    inc r14\n    add rsp, 8\n    iretq\n.end:\n'),
        # LP's region shares its bit with LP + 2 GiB (1024 regions apart), whose large block is placed first: LP's own
        # large block must still be found by an INVLPG of another page of LP.
        'large-alias': (call('a0', f'{LA + LX:#x}') + '    mov r10, rax\n' + call('a1', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2)
                        + inv(LP + 0x5000) + call('a2', f'{LP + LX:#x}') + '    mov r9, rax\n'),
        # LP first mapped by 4 KiB pages (a block not large), then by the large page of the same frames with a CR3 reload:
        # the block, revalidated, is large now, and an INVLPG of another page of LP must cut it.
        'large-reval': (call('r0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF1) + cr3 + call('r1', f'{LP + LX:#x}') + '    mov r10, rax\n'
                        + pde(LF2) + inv(LP + 0x5000) + call('r2', f'{LP + LX:#x}') + '    mov r9, rax\n'),
        # Large blocks in m regions, exactly as many as the exact list holds and one more: an INVLPG of another page of
        # the last region cuts its block (the list's last slot, then the first region it cannot hold).
        **{f'large-{m}': (f'    xor edx, edx\n.m:\n    mov rsi, rdx\n    shl rsi, 21\n    lea rax, [rsi + {LP + LX:#x}]\n'
                          '    lea r13, [rel .cm]\n    jmp rax\n.cm:\n    add r8, rax\n    inc edx\n'
                          f'    cmp edx, {m}\n    jb .m\n' + pde(LF2, m - 1) + inv(LP + (m - 1 << 21) + 0x5000)
                          + call('m1', f'{LP + (m - 1 << 21) + LX:#x}') + '    mov r9, rax\n') for m in LM},
        'cross-link': rounds('x0', 0x3f00, 'r8') + put(d + 0x4000, d + XB) + inv(d + 0x4000) + rounds('x1', 0x3f00, 'r9'),
        # Linear chains hold only current blocks (module docstring): run, made stale, dropped by an INVLPG, relisted by a call,
        # then a #PF whose walk must find it.
        **{name: relist(at, stale, inv(page), np, page, fix, mid, pge(True) if name == 'pf-relist-global' else '')
           for name, at, stale, page, np, fix, mid in (
               ('pf-relist', d, cr3, d, put_raw(d, (d + F1) | P.LEAF & ~1), put(d, d + F2), ''),
               ('pf-relist-cross', d + 0x3ffe, cr3, d + 0x4000, put_raw(d + 0x4000, (d + XA) | P.LEAF & ~1), put(d + 0x4000, d + XB), ''),
               ('pf-relist-straddle', 0x1ffffe, cr3, 0x200000, put_raw(0x200000, (d + XA) | P.LEAF & ~1), put(0x200000, d + XB), ''),
               ('pf-relist-global', d, cr3 + pge(False) + pge(True), d, put_raw(d, (d + F1) | (P.LEAF | G) & ~1), put_g(d, d + F2), cr3),
               ('pf-relist-large', LP + LX, cr3, LP + 0x5000, pde(LF2, present=0), pde(LF2), ''))},
        'local-gpa': ('    xor r14d, r14d\n' + call('a0', f'{d + LS:#x}') + put(d, d + F2) + '    mov r14d, 1\n' + call('a1', f'{d + LS:#x}')
                      + '    mov r9, rax\n' + put(d, d + F1) + cr3 + call('a2', f'{d + LS:#x}') + '    mov r10, rax\n'),
        # One jump site (`.sub`) in every phase, so a link kept into a dead block would be taken.
        'local-write': (pge(True) + '    jmp .over\n.sub:\n' + to(LW).format(tag='s') + '    ret\n.over:\n' + loop('w0', 'r8') + inv(d)
                        + loop('w1', 'r9') + cr3 + hand(LW + 0x41) + loop('w2', 'r10')),
        # Drain fix: S (V + LW: `mov esi, 1; jmp T`) on V's page links to T on another page (three calls from one jump site);
        # the peer (the CPU's own at N = 1) rewrites S's immediate: S dies with a link out to T, which stays. The calls after
        # run S's new bytes and T again (r8 = r9 = 3, r11 = 1, r12 = 3). The block's death undoes its link out by its
        # outbound list, with no pass over the link records (`k1.scanned` stays 0, `NO_SWEEP`) and leaves no record of it.
        'kill-out': ('    jmp .over\n.sub:\n' + to(LW).format(tag='s') + '    ret\n.over:\n' + loop('o0', 'r8') + '    mov r11, rsi\n'
                     + hand(LW + 1) + loop('o1', 'r9') + '    mov r12, rsi\n'),
    }

G = 0x100
F3 = 0xf000                      # `place-global`: V's third frame (`mov eax, 3`)
NP, NP2 = 0xd000, 0xe000         # `invlpg-page`: N (another page of V's 2 MiB region) and its second frame
# `invlpg-large`: linear 2 MiB page LP (table A's PDE 2) maps frame LF1 or LF2 (the images end at 4 MiB); code at LP + LX
LP, LF1, LF2, LX = 0x400000, 0x200000, 0x0, 0x1f1000
LA, LM = LP + (1 << 31), (64, 65)  # perf chunk 19: `large-alias`'s second region (LP's bit); `large-64`/`-65`'s regions
                                   # from LP (64: Control::large_list's length)
LS = 0x100                       # `local-gpa`: S at V + LS (`test r14, r14; jnz T; jmp r13`), T at V + LS + 0x40
LW = 0x200                       # `local-write`: S at V + LW (`jmp T`), T at V + LW + 0x40 (`mov eax, 1; jmp r13`)
FLAGS = P.SYS_D(0) + 0xe000      # `local-write`, `kill-out`: per CPU a ready word, then (+ 0x40) a written word
NO_SWEEP = ('kill-out',)         # programs that kill blocks and must make no pass over the link records (`k1.scanned` = 0)
RELIST = ('pf-relist', 'pf-relist-cross', 'pf-relist-straddle', 'pf-relist-global', 'pf-relist-large')
LINEAR_BUCKETS = 1 << 16          # natemu_abi::execution::cache::LINEAR_BUCKETS
lbucket = lambda page: (page * 0x9e37_79b9_7f4a_7c15 & (1 << 64) - 1) >> 64 - LINEAR_BUCKETS.bit_length() + 1   # cache.rs `lbucket`
# (`-cross` and `-straddle` test a block's second chain only if its two pages' buckets differ.)
assert all(lbucket(P.SYS_D(i) + 0x3000 >> 12) != lbucket(P.SYS_D(i) + 0x4000 >> 12) for i in range(4)) and lbucket(0x1ff) != lbucket(0x200)


def links_memory(name, i, n):
    """The memory perf chunk 8's programs add for CPU i (code shared by every CPU only from CPU 0)."""
    d = P.SYS_D(i)
    code = lambda va, text: {'addr': f'0x{va:x}', 'data': P.asm(text).hex()}
    if name == 'place-global':
        return [{'addr': f'0x{d + F3:x}', 'data': CODE(3).hex()}]
    if name == 'invlpg-page':
        return [code(d + NP, 'mov eax, 1\njmp r13'), code(d + NP2, 'mov eax, 2\njmp r13')]
    if name == 'invlpg-large':
        return ([{'addr': f'0x{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):x}', 'data': (LF1 | 0x80 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
                + ([code(LF1 + LX, 'mov eax, 1\njmp r13\ntimes 0x800-($-$$) nop\ndq 0x11'),
                    code(LF2 + LX, 'mov eax, 2\njmp r13\ntimes 0x800-($-$$) nop\ndq 0x22')] if i == 0 else []))
    q = lambda at, values: {'addr': f'0x{at:x}', 'data': b''.join(v.to_bytes(8, 'little') for v in values).hex(), 'capture': False}
    pd, large = P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21), LF1 | 0x80 | P.LEAF
    if name in ('pf-large', 'pf-relist-large'):
        return links_memory('invlpg-large', i, n) + [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name == 'large-alias':
        # LA's GiB (PDPT entry 2) through a page directory of its own at table A + 0x5000.
        t = P.SYS_T(i, 0)
        return links_memory('invlpg-large', i, n) + [q(t + 0x1000 + 8 * (LA >> 30), [(t + 0x5000) | 0x27]), q(t + 0x5000 + 8 * (LA >> 21 & 511), [large])]
    if name == 'large-reval':
        # LP's page table at table A + 0x6000: LP + o -> LF1 + o.
        t = P.SYS_T(i, 0)
        return links_memory('invlpg-large', i, n)[1:] + [q(pd, [(t + 0x6000) | 0x27]), q(t + 0x6000, [(LF1 + (o << 12)) | P.LEAF for o in range(512)])]
    if name in (f'large-{m}' for m in LM):
        return links_memory('invlpg-large', i, n) + [q(pd, [large] * int(name[6:]))]
    if name == 'cross-link':
        return [{'addr': f'0x{d + 0x3f00:x}', 'data': b'\xe9\xf9\x00\x00\x00'.hex()}]
    if name == 'local-gpa':
        s = lambda k: P.asm(f'test r14, r14\njnz $$+0x40\njmp r13\ntimes 0x40-($-$$) nop\nmov eax, {k}\njmp r13')
        return [{'addr': f'0x{d + f + LS:x}', 'data': s(k).hex()} for k, f in ((1, F1), (2, F2))]
    if name == 'local-write':
        s = P.asm('jmp $$+0x40\ntimes 0x40-($-$$) nop\nmov eax, 1\njmp r13')
        return [{'addr': f'0x{d + F1 + LW:x}', 'data': s.hex()}] + ([dict(P.zero(FLAGS, 0x100), capture=False)] if i == 0 else [])
    if name == 'kill-out':
        return ([{'addr': f'0x{d + F1 + LW:x}', 'data': P.asm(f'mov esi, 1\njmp $$+{NP - LW:#x}').hex()}, code(d + NP, 'mov eax, 1\njmp r13')]
                + ([dict(P.zero(FLAGS, 0x100), capture=False)] if i == 0 else []))
    return []

# Perf chunk 10 (reuse inside the resident, natemu only): per CPU, frames RL (and RL2, RLC) and linear aliases RV1 and RV3
# in table A, RV2 in table B, all of the same page offset: a block placed at one alias is copied to another of the same
# frame, rewritten for its RIP (`lea [rel]` and `call` values), never across another frame.
RL, RL2, RLC = 0x9000, 0xa000, 0xc000
# The aliases lie above 4 GiB (below it FEX's guest-RIP moves are the 32-bit form, which reuse refuses), in a 2 MiB region
# HIGH each table maps through three more table pages of its own (its PML4 entry, PDPT and PD at +0x5000, +0x6000, +0x7000).
HIGH = 0x7f12_3440_0000
RV1, RV2, RV3 = HIGH + 0xb000, HIGH + 0xd000, HIGH + 0xf000
RV7 = RV1 + 0x10000              # `miss-pic`: a third alias of the set
RV6 = RV1 + 0x8000                # `l1-pic`: RV1's partner in the two-way L1 (the same RIP bits 14:0, bit 15 differs)
RX = 0xff7                       # `reuse-cross`: `lea rdx, [rel 0]` at RX, then `mov eax, imm32` across the page end
LIB = lambda k: P.asm(f'mov ebx, {k}\nlea rax, [rel $$]\ncall .n\n.n:\npop rsi\njmp r13')   # rsi = alias + 17
# PIC study stage 3 (module docstring): Y (rsi = alias + YN), X at XO, the trampoline page at RVT.
Y = lambda k: P.asm(f'mov ebx, {k}\nlea rax, [rel $$]\njmp .b\n.b:\ncall .n\n.n:\npop rsi\njmp r13')
YN = len(Y(1)) - len(P.asm('pop rsi\njmp r13'))
XO, RT, RVT = 0x800, 0xe000, HIGH + 0x11000
RVT2, RV5 = RVT + 0x4000, RV3 + 0x4000
# Z (`pic-xm`) at ZO, X2 (`jmp` Z) at X2O, W (`pic-pfault`) at WO of RL; RT + 0x200 `jmp` Z at RV1; PF_VA's PTE zero.
ZO, X2O, WO, PF_VA = 0x400, 0xc00, 0x600, HIGH + 0x1ff000
Z = P.asm('movaps xmm2, xmm0\ndivss xmm2, xmm1\nmov ebx, 5\nlea rax, [rel $$]\njmp r13')
W_HEAD = f'mov ebx, 7\nlea rax, [rel $$]\njmp .b\n.b:\nmov ecx, 1\nmov rdx, {PF_VA:#x}\n'
W = P.asm(W_HEAD + 'mov rdx, [rdx]\njmp r13')
W_FAULT = WO + len(P.asm(W_HEAD))
REPO, DST = 0x700, 0x7c00         # `pic-rep`: R at REPO of RL, its destination at d + DST
R = lambda d: P.asm(f'mov ecx, 0x40\nlea rsi, [rel $$]\nmov rdi, {d + DST:#x}\nrep movsb\nmov ebx, 9\njmp r13')
REO = 0xb00                       # `pic-repexit`: RE at REO of RL, its destination at d + 0x7d00
RE = P.asm('rep movsb\nmov ebx, 13\njmp r13')
XFLAGS = P.SYS_D(0) + 0x7800     # `pic-xwrite`: per CPU a ready word, then (+ 0x40) a written word
JMP = lambda at, to: b'\xe9' + (to - at - 5).to_bytes(4, 'little', signed=True)
PIC = ('pic-two', 'pic-fork', 'pic-invlpg', 'pic-write', 'pic-abs', 'pic-abs-alias', 'pic-pge', 'pic-gmap', 'pic-ctx', 'pic-twosrc', 'pic-cow',
       'pic-twoframe', 'pic-xm', 'pic-flush', 'pic-write2', 'pic-pfault', 'pic-xwrite', 'pic-user', 'pic-rep', 'pic-repexit', 'pic-again', 'pic-cross', 'pic-now',
       'pic-global-nonpoison', 'l1-pic', 'miss-pic', 'indirect-sites')
# Indirect sites (`indirect-sites`; it was indirect plan step 1's test, kept for its values): a library page IL (RL's frame) at RV1, RV3 and RV5 of table A and RV2 of table B,
# the trampoline page RT at RVT and RVT2. IL: a loop of 256 rounds through three jump sites (`jmp rax`) of 1, 4 and 64
# targets and three call sites (`call rax`) of as many, a position-independent table each (`movsxd; add`); each target adds
# its number + 1 to a sum and sets its bit (jumps: `jmp r11` back), then rbx = the jump sum | the call sum << 32, rdi = the
# AND of the two masks, rax = the alias; IFO: `lea rax, [rel $$]; ret`. RT + 0x300: `call` the alias's IFO (a direct call
# out of the page: from shared code a checked link that is a call), then `jmp r13`.
IFO = 0xf00
IL_SUM = 256 + 64 * 10 + 4 * (64 * 65 // 2)


def il_page():
    jt = ''.join(f'\n.t{k}:\n    add rbx, {k + 1}\n    bts rdi, {k}\n    jmp r11' for k in range(64))
    ct = ''.join(f'\n.f{k}:\n    add rsi, {k + 1}\n    bts rbp, {k}\n    ret' for k in range(64))
    site = lambda idx, table, tail: (f'    {idx}\n    movsxd rax, dword [rdx + rax * 4 + {table} - .tabs]\n    add rax, rdx\n'
                                     f'    lea rdx, [rel .tabs]\n{tail}')
    jump = lambda idx, k: site(idx, '.jt', f'    lea r11, [rel .j{k}]\n    jmp rax\n.j{k}:\n    lea rdx, [rel .tabs]\n')
    callsite = lambda idx: site(idx, '.ct', '    call rax\n    lea rdx, [rel .tabs]\n')
    idx = ('xor eax, eax', 'mov eax, ecx\n    and eax, 3', 'mov eax, ecx\n    and eax, 63')
    code = ('    xor ebx, ebx\n    xor esi, esi\n    xor edi, edi\n    xor ebp, ebp\n    xor ecx, ecx\n    lea rdx, [rel .tabs]\n.loop:\n'
            + ''.join(jump(x, k) for k, x in enumerate(idx)) + ''.join(callsite(x) for x in idx)
            + '    inc ecx\n    cmp ecx, 256\n    jne .loop\n    shl rsi, 32\n    or rbx, rsi\n    and rdi, rbp\n    lea rax, [rel $$]\n'
            '    jmp r13\n    align 4\n.tabs:\n.jt:\n' + ''.join(f'    dd .t{k} - .tabs\n' for k in range(64))
            + '.ct:\n' + ''.join(f'    dd .f{k} - .tabs\n' for k in range(64)) + jt + ct + '\n')
    page = bytearray(0x1000)
    lib = P.asm(code)
    assert len(lib) <= IFO, len(lib)
    page[:len(lib)] = lib
    f = P.asm('lea rax, [rel $$]\nret')
    page[IFO:IFO + len(f)] = f
    return page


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
# The resident's NATEMU_PIC per program (else the program driver's `all`).
PIC_ENV = {'link-full': 'off', 'pic-user': 'user', 'probe-copy': 'off', 'regions': 'off', 'store-pic': 'all', 'regions-guard': 'off', 'regions-low-cr3': 'off', 'alias-remap': 'off'}
# Split-check plan step A (module docstring): PB at offset 0 of RL; the bytes it stores (8 at d + PB_8, 16 at d + PB_16).
PROBE = ('probe-copy', 'probe-share')
PB_8, PB_16 = 0x5ffc, 0x7ff8
PB = lambda d: P.asm(f'mov ebx, 11\nlea rax, [rel $$]\nmov rdi, {d + PB_8:#x}\nmov [rdi], rax\nmovq xmm0, rax\nmovq xmm1, rbx\n'
                     f'punpcklqdq xmm0, xmm1\nmov rdi, {d + PB_16:#x}\nmovups [rdi], xmm0\njmp r13')


# Cross-vCPU reuse programs (module docstring). RLD: a frame of RL's bytes; PW, PWE: `pool-wrap`'s chain page and its end page.
POOL = ('pool-peer', 'pool-frame', 'pool-smc', 'pool-ctx', 'pool-cross', 'pool-wrap', 'pool-fence', 'pool-race')
RACE = 20000                      # `pool-race`: rounds of a write to the neighbour's page and a call of the own alias
RLD, PW, PWE = 0xd000, 0xd000, 0xe000
POOL_X = 0xffa                   # `pool-cross`: `mov rax, imm64` at POOL_X of RL (not PX: the page programs' constants), its immediate's last four bytes on RL2's (or RLC's) first
PW_BLOCKS = 1024                  # `inc ebx; jz $+2` (four bytes, two instructions, one block) per entry of the chain page
POOL_ENV = {'pool-wrap': {'NATEMU_POOL_RING_KB': '64', 'NATEMU_POOL_INDEX_SLOTS': '4096'}}
# Per CPU: the least blocks copied from the pool, and the least refusals by reason (resident `pool_refusal` names).
POOL_HITS = {'pool-peer': 1, 'pool-frame': 1, 'pool-smc': 1, 'pool-ctx': 0, 'pool-cross': 1, 'pool-wrap': 0, 'pool-fence': 0, 'pool-race': 1}
POOL_REFUSED = {'pool-smc': ('bytes', 1), 'pool-cross': ('bytes', 1), 'pool-wrap': ('overwritten', 100), 'pool-fence': ('fenced', 1)}
PFLAGS = P.SYS_D(0) + 0x7800     # `pool-smc`: per CPU a ready word, then (+ 0x40) a written word (as `pic-xwrite`)


def flush_text(d):
    """A DR7 write with an instruction breakpoint at an address never run, then cleared: the cache is flushed."""
    return f'    mov rax, {d + 0x7f00:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n    xor eax, eax\n    mov dr7, rax\n'


def pool_bodies(i, n=1):
    d, j = P.SYS_D(i), (i + 1) % n
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    flush = flush_text(d)
    mx = lambda m: f'    ldmxcsr [{d + RL + 0x800 + 4 * m:#x}]\n'
    out = {
        # RV1 compiled (and published), flushed: RV2 (table B, the same offset and bytes) comes from the pool.
        'pool-peer': (call('p0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + flush + cr3('tb') + call('p1', f'{RV2:#x}')
                      + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        # Another frame of the same bytes (the own hint is by frame): by content.
        'pool-frame': (call('f0', f'{RV1:#x}') + save(('r8', 'rax')) + call('f1', f'{RV3:#x}') + save(('r10', 'rax'), ('r12', 'rsi'))),
        # RV1, flush, RV3 from the pool (rbx 1); a peer rewrites the page (`mov ebx, 3`): the copy dies, the new bytes run; then
        # byte 4 (past the key's lead) changed on the own page, flush, RV1: found, refused for its bytes, compiled (0x1000003).
        'pool-smc': (call('s0', f'{RV1:#x}') + save(('r8', 'rbx')) + flush + call('s1', f'{RV3:#x}') + save(('r9', 'rbx'))
                     + f'    mov qword [{PFLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{PFLAGS + 8 * j:#x}], 1\n    jne .h1\n'
                     f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 3\n    mov qword [{PFLAGS + 0x40 + 8 * j:#x}], 1\n'
                     f'.h2:\n    pause\n    cmp qword [{PFLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
                     + call('s2', f'{RV3:#x}') + save(('r10', 'rbx')) + flush + f'    mov byte [{d + RL + 4:#x}], 1\n'
                     + call('s3', f'{RV1:#x}') + save(('r12', 'rbx'))),
        # `divss` by zero compiled masked, flushed, run unmasked: #XM (not the other context's entry), then masked again.
        'pool-ctx': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + ctx_idt(d) + '    xor r14d, r14d\n    xor r15d, r15d\n'
                     '    mov eax, 0x3f800000\n    movd xmm0, eax\n    xorps xmm1, xmm1\n' + mx(0) + call('z0', f'{RV1 + ZO:#x}')
                     + save(('r8', 'rbx')) + flush + mx(3) + '    xor ebx, ebx\n' + call('z1', f'{RV3 + ZO:#x}')
                     + save(('r9', 'r15'), ('r10', 'rbx')) + mx(0) + call('z2', f'{RV3 + ZO:#x}') + save(('r12', 'rbx'))
                     # CR0.TS: the same bytes under another context again (SSE gated: #NM, the handler counts it in r14).
                     + '    xor r14d, r14d\n    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n' + call('z3', f'{RV3 + ZO:#x}')
                     + save(('rdi', 'r14')) + '    clts\n' + call('z4', f'{RV3 + ZO:#x}') + save(('rbp', 'rbx'))
                     + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        # A block crossing into a second page (`mov rax, imm64` at POOL_X: its last four immediate bytes and the `jmp r13` on the next
        # page; it starts more than four bytes before the page's end, so its key's lead bytes are on the first page). RV1's
        # block, flush, RV2 in table A (the second frame the same): from the pool; RV2 in table B (its second frame RLC):
        # refused for its bytes, compiled.
        'pool-cross': (call('x0', f'{RV1 + POOL_X:#x}') + save(('r8', 'rax')) + flush + call('x1', f'{RV2 + POOL_X:#x}')
                       + save(('r10', 'rax')) + cr3('tb') + call('x2', f'{RV2 + POOL_X:#x}') + save(('r14', 'rax')) + cr3('ta')),
        # A chain of PW_BLOCKS blocks run three times with a flush between: a tiny ring wraps (a pool of 64 KiB against some
        # 300 KiB of entries), every CPU running the same bytes meanwhile.
        'pool-wrap': ('    jmp .over\n.run:\n    xor ebx, ebx\n    lea r13, [rel .back]\n' + f'    mov rax, {HIGH:#x}\n    jmp rax\n.back:\n    ret\n.over:\n'
                      + '    call .run\n    mov r8, rbx\n' + flush + '    call .run\n    mov r9, rbx\n' + flush + '    call .run\n    mov r10, rbx\n'),
        # RV1 compiled, flush, an instruction breakpoint on `pop rsi` (LIB + 17) of RV3 armed: not served from the pool (the
        # cache would have it as one block), the block is cut there and the #DB taken once (r14).
        'pool-fence': (ctx_idt(d, (1,)) + '    xor r14d, r14d\n' + call('b0', f'{RV1:#x}') + save(('r8', 'rax')) + flush
                       + f'    mov rax, {RV3 + 17:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n' + call('b1', f'{RV3:#x}')
                       + save(('r9', 'rax'), ('r10', 'rsi'), ('r12', 'r14')) + '    xor eax, eax\n    mov dr7, rax\n'
                       + '    jmp .end\n.h1:\n    inc r14\n    or dword [rsp+16], 0x10000\n    iretq\n.end:\n'),
        # Every CPU stores 1 or 3 into byte 1 of its neighbour's frame (`mov ebx, k`) and calls its own alias, RACE times: the
        # stores kill the block, so each call asks the pool (its entries for both values), and a store lands now and then between
        # the mark of a lookup and the block's placement, which `kept` must catch (the CPUID before each call enters the resident, which takes the posted invalidations). Then the neighbour's final value 7 is stored
        # (after both are done, so the last store is not before a placement) and the own alias, with no flush, must run it.
        'pool-race': (f'    mov qword [{PFLAGS + 8 * i:#x}], 1\n' + ''.join(f'.b{k}:\n    pause\n    cmp qword [{PFLAGS + 8 * k:#x}], 1\n    jne .b{k}\n' for k in range(n))
                      + f'    mov r9d, {RACE}\n.l:\n    mov eax, r9d\n    and eax, 1\n    lea eax, [rax*2+1]\n    mov [{P.SYS_D(j) + RL + 1:#x}], al\n'
                      + '    xor eax, eax\n    cpuid\n' + call('w0', f'{RV1:#x}') + '    dec r9d\n    jnz .l\n'
                      + f'    mov qword [{PFLAGS + 0x80 + 8 * i:#x}], 1\n.r1:\n    pause\n    cmp qword [{PFLAGS + 0x80 + 8 * j:#x}], 1\n    jne .r1\n'
                      f'.r1b:\n    pause\n    cmp qword [{PFLAGS + 0x80 + 8 * ((i - 1) % n):#x}], 1\n    jne .r1b\n'
                      f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 7\n    mov qword [{PFLAGS + 0xc0 + 8 * j:#x}], 1\n'
                      f'.r2:\n    pause\n    cmp qword [{PFLAGS + 0xc0 + 8 * i:#x}], 1\n    jne .r2\n    xor eax, eax\n    cpuid\n'
                      + call('w1', f'{RV1:#x}') + save(('r8', 'rbx'))),
    }
    return out


def reuse_bodies(i, n=1):
    d = P.SYS_D(i)
    put_b = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{high_leaf(i, 1, va):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    return {
        # A library frame at RV1 (A) and RV2 (B): RV2's blocks are copies of RV1's, with their own RIP's values.
        'reuse-alias': (call('r0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + cr3('tb') + call('r1', f'{RV2:#x}')
                        + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        # The frame written after a copy (through its identity address): the copy dies with its template, and a third
        # alias placed after the write is not copied from either.
        'reuse-write': (call('w0', f'{RV1:#x}') + save(('r8', 'rbx')) + cr3('tb') + call('w1', f'{RV2:#x}') + save(('r9', 'rbx'))
                        + cr3('ta') + f'    mov byte [{d + RL + 1:#x}], 2\n' + call('w2', f'{RV3:#x}') + save(('r10', 'rbx'), ('r12', 'rax'))
                        + cr3('tb') + call('w3', f'{RV2:#x}') + save(('r14', 'rbx')) + cr3('ta')),
        # One alias remapped (B's RV2 to frame RL2, `mov ebx, 2`, with INVLPG): its block is not copied from RL's.
        'reuse-remap': (call('m0', f'{RV1:#x}') + save(('r8', 'rbx')) + cr3('tb') + call('m1', f'{RV2:#x}') + save(('r9', 'rbx'))
                        + put_b(RV2, d + RL2) + f'    mov rax, {RV2:#x}\n    invlpg [rax]\n' + call('m2', f'{RV2:#x}')
                        + save(('r10', 'rbx'), ('r12', 'rax')) + cr3('ta')),
        # A block crossing into a second page: RV1 and RV2 in A map RL then RL2 (`imm32` 0x100), RV2 in B RL then RLC
        # (0x200): A's RV2 block is a copy of RV1's, B's is not (its second frame differs).
        'reuse-cross': (call('x0', f'{RV1 + RX:#x}') + save(('r8', 'rax'), ('r9', 'rdx')) + call('x1', f'{RV2 + RX:#x}')
                        + save(('r10', 'rax'), ('r12', 'rdx')) + cr3('tb') + call('x2', f'{RV2 + RX:#x}') + save(('r14', 'rax'), ('r15', 'rdx'))
                        + cr3('ta')),
        'pic-abs-alias': (call('p5', f'{RV5:#x}') + call('p1a', f'{RV1:#x}') + call('p1b', f'{RV1:#x}') + save(('r8', 'rax'))
                          + call('p3', f'{RV3:#x}') + save(('r9', 'rax')) + call('p7', f'{RV7:#x}')),
        **pic_bodies(i, n),
        **probe_bodies(i),
    }


def probe_bodies(i):
    """Split-check plan step A's programs (module docstring)."""
    d = P.SYS_D(i)
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    clear = f'    xor eax, eax\n    mov [{d + PB_8:#x}], rax\n    mov [{d + PB_16:#x}], rax\n    mov [{d + PB_16 + 8:#x}], rax\n'
    read = lambda a, b, c: f'    mov {a}, [{d + PB_8:#x}]\n    mov {b}, [{d + PB_16:#x}]\n    mov {c}, [{d + PB_16 + 8:#x}]\n'
    sse = '    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n'
    calls = lambda tag, to: ''.join(clear + call(f'{tag}{r}', f'{to:#x}') for r in range(3))
    return {
        'probe-copy': sse + clear + call('b0', f'{RV1:#x}') + read('r8', 'r9', 'r10') + cr3('tb') + calls('b1', RV2) + read('r12', 'r14', 'r15') + cr3('ta'),
        'probe-share': sse + clear + call('s0', f'{RV1:#x}') + read('r8', 'r9', 'r10') + calls('s1', RV3) + read('r12', 'r14', 'r15'),
    }


def pic_bodies(i, n=1):
    """PIC study stage 3's programs (module docstring)."""
    d, j = P.SYS_D(i), (i + 1) % n
    put_a = lambda va, frame, g=0: f'    mov rax, {frame | P.LEAF | g:#x}\n    mov [{high_leaf(i, 0, va):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    calls = lambda tag, to, k=3: ''.join(call(f'{tag}{r}', f'{to:#x}') for r in range(k))
    mx = lambda m: f'    ldmxcsr [{d + RT + 0x800 + 4 * m:#x}]\n'
    two = lambda t: (call(f'{t}0', f'{RV1:#x}') + calls(f'{t}1', RV3) + save(('r8', 'rax'), ('r9', 'rsi')) + calls(f'{t}2', RVT)
                     + save(('r10', 'rax')) + calls(f'{t}3', RVT + 0x100) + save(('r12', 'rax'), ('r14', 'rsi')) + calls(f'{t}4', RV1)
                     + save(('r15', 'rbx')))
    twosrc = lambda t, ra, rb: (call(f'{t}0', f'{RV3:#x}') + call(f'{t}1', f'{RV1:#x}') + call(f'{t}2', f'{RVT:#x}')
                                + ''.join(call(f'{t}3{r}', f'{RVT:#x}') + save((ra, 'rax')) + call(f'{t}4{r}', f'{RVT2:#x}') + save((rb, 'rax'))
                                          for r in range(3)))
    out = {
        'pic-two': two('t'),
        # (#GP and #PF resume at the call's return label: a forged slot's addresses fault.)
        'pic-again': (again_idt(d) + two('a') + two('t') + '    jmp .end\n.h13:\n.h14:\n    add rsp, 8\n    mov [rsp], r13\n    iretq\n'
                      '.end:\n'),
        'pic-fork': (call('f0', f'{RV3:#x}') + calls('f1', RV1) + save(('r8', 'rax')) + cr3('tb') + calls('f2', RV1)
                     + save(('r9', 'rax'), ('r10', 'rsi')) + cr3('ta')),
        'pic-invlpg': (call('i0', f'{RV1:#x}') + calls('i1', RV3) + save(('r8', 'rbx')) + put_a(RV3, d + RL2)
                       + f'    mov rax, {RV3:#x}\n    invlpg [rax]\n' + calls('i2', RV3) + save(('r9', 'rbx'), ('r12', 'rax'))
                       + calls('i3', RV1) + save(('r10', 'rbx'))),
        'pic-write': (call('w0', f'{RV1:#x}') + calls('w1', RV3) + calls('w2', RV1) + save(('r8', 'rbx'))
                      + f'    mov byte [{d + RL + 1:#x}], 3\n' + calls('w3', RV3) + save(('r9', 'rbx')) + calls('w4', RV1)
                      + save(('r10', 'rbx'))),
        'pic-abs': (call('a0', f'{RV3:#x}') + call('a1', f'{RV1:#x}') + calls('a2', RV1 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))
                    + cr3('tb') + calls('a3', RV2 + XO) + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        'pic-pge': (call('p0', f'{RV1:#x}') + calls('p1', RV3) + calls('p2', RVT) + pge(False) + pge(True) + calls('p3', RVT)
                    + save(('r8', 'rax'), ('r9', 'rsi')) + pge(False) + calls('p4', RVT + 0x100) + save(('r10', 'rax'))),
        'pic-gmap': (pge(True) + call('g0', f'{RV1:#x}') + calls('g1', RV3) + save(('r8', 'rax')) + put_a(RV3, d + RL, 0x100)
                     + f'    mov rax, {RV3:#x}\n    invlpg [rax]\n' + calls('g2', RV3) + save(('r9', 'rax'), ('r10', 'rsi'))
                     + pge(False)),
        'pic-ctx': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + mx(0) + call('c0', f'{RV3:#x}') + call('c1', f'{RV1:#x}')
                    + calls('c2', RV1 + XO) + ''.join(mx(m) + call(f'c3{m}', f'{RV1:#x}') for m in range(1, 5)) + mx(0)
                    + calls('c4', RV1 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))),
        'pic-twosrc': (call('s0', f'{RV3:#x}') + call('s1', f'{RV1:#x}') + call('s2', f'{RVT:#x}')
                       + ''.join(call(f's3{r}', f'{RVT:#x}') + save(('r8', 'rax')) + call(f's4{r}', f'{RVT2:#x}') + save(('r9', 'rax'))
                                 for r in range(3))),
        'pic-cow': (call('o0', f'{RV1:#x}') + calls('o1', RV3) + cr3('tb') + calls('o2', RV1) + save(('r8', 'rbx'), ('r9', 'rax'))
                    + cr3('ta') + call('o3', f'{RV1:#x}') + save(('r10', 'rbx')) + call('o4', f'{RV3:#x}') + save(('r12', 'rbx'))),
        'pic-twoframe': (call('s0', f'{RV3:#x}') + call('s1', f'{RV1:#x}') + call('s2', f'{RVT:#x}')
                         + ''.join(call(f's3{r}', f'{RVT:#x}') + save(('r8', 'rax'), ('r10', 'rbx')) + call(f's4{r}', f'{RVT2:#x}')
                                   + save(('r9', 'rax'), ('r12', 'rbx')) for r in range(3))),
        'pic-xm': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + ctx_idt(d) + '    xor r14d, r14d\n    xor r15d, r15d\n'
                   '    mov eax, 0x3f800000\n    movd xmm0, eax\n    xorps xmm1, xmm1\n' + mx(0) + call('z0', f'{RV3 + ZO:#x}')
                   + call('z1', f'{RV1 + ZO:#x}') + calls('z2', RV1 + X2O) + call('z3', f'{RVT + 0x200:#x}') + calls('z4', RVT2 + 0x200)
                   + calls('z5', RVT + 0x200, 2) + save(('r8', 'rbx')) + ''.join(mx(m) + call(f'z6{m}', f'{RV1 + ZO:#x}') for m in range(1, 5))
                   + mx(3) + '    xor ebx, ebx\n' + call('z7', f'{RV1 + X2O:#x}') + call('z8', f'{RVT2 + 0x200:#x}') + call('z9', f'{RVT + 0x200:#x}')
                   + save(('r9', 'r15'), ('r10', 'rbx')) + mx(0) + call('za', f'{RV1 + X2O:#x}') + save(('r12', 'rbx'))
                   + call('zb', f'{RVT2 + 0x200:#x}') + save(('rdi', 'rax')) + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        'pic-flush': (twosrc('s', 'r10', 'r12') + f'    mov rax, {d + 0x7f00:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n'
                      '    xor eax, eax\n    mov dr7, rax\n' + twosrc('u', 'r8', 'r9')),
        'pic-write2': (calls('v0', RVT + 0x100, 2) + call('v1', f'{RV3:#x}') + call('v2', f'{RVT + 0x100:#x}') + save(('r8', 'rbx'))
                       + f'    mov byte [{d + RL + 1:#x}], 3\n' + call('v3', f'{RVT + 0x100:#x}') + save(('r9', 'rbx'))
                       + call('v4', f'{RV3:#x}') + save(('r10', 'rbx'))),
        'pic-pfault': (adv_idt(d) + call('q0', f'{RV1 + WO:#x}') + calls('q1', RV3 + WO) + save(('r8', 'rdi'), ('r9', 'r15'), ('r10', 'r14'))
                       + calls('q2', RV1 + WO, 2) + save(('r12', 'rdi')) + '    jmp .end\n'
                       + '.h:\n    pop r14\n    mov r15, cr2\n    mov rdi, [rsp]\n    mov [rsp], r13\n    iretq\n.end:\n'),
        'pic-xwrite': (call('x0', f'{RV1:#x}') + calls('x1', RV3) + calls('x2', RV1, 2) + save(('r8', 'rbx'))
                       + f'    mov qword [{XFLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{XFLAGS + 8 * j:#x}], 1\n    jne .h1\n'
                       f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 3\n    mov qword [{XFLAGS + 0x40 + 8 * j:#x}], 1\n'
                       f'.h2:\n    pause\n    cmp qword [{XFLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
                       + calls('x3', RV3) + save(('r9', 'rbx')) + calls('x4', RV1, 2) + save(('r10', 'rbx'))),
    }
    out['pic-rep'] = (call('e0', f'{RV1 + REPO:#x}') + calls('e1', RV3 + REPO) + save(('r8', 'rcx'), ('r9', 'rdi'), ('r10', 'rbx'))
                      + calls('e2', RV1 + REPO, 2) + save(('r12', 'rdi')))
    rep = lambda tag, va, n: (f'    mov ecx, {n}\n    mov rsi, {RV1:#x}\n    mov rdi, {d + 0x7d00:#x}\n' + call(tag, f'{va:#x}'))
    out['pic-repexit'] = (call('n0', f'{RV5 + REO + 2:#x}') + rep('n1', RV1 + REO, 0) + rep('n2', RV3 + REO, 0) + rep('n3', RV3 + REO, 0)
                          + rep('n4', RV5 + REO, 1) + save(('r8', 'rbx'), ('r9', 'rcx'), ('r10', 'rdi')) + rep('n5', RV5 + REO, 1)
                          + save(('r12', 'rdi')))
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    leaf0 = lambda va: f'    xor eax, eax\n    mov [{high_leaf(i, 0, va):#x}], rax\n'
    out['pic-cross'] = (call('k0', f'{RV1 + RX:#x}') + save(('r8', 'rax')) + calls('k1', RV3 + RX) + save(('r9', 'rax'), ('r10', 'rdx'))
                        + put_a(RV3 + 0x1000, d + RLC) + inv(RV3 + 0x1000) + calls('k2', RV3 + RX, 2) + save(('r12', 'rax'), ('r14', 'rdx'))
                        + leaf0(RV3 + 0x1000) + inv(RV3 + 0x1000) + put_a(RV3 + 0x1000, d + RL2) + inv(RV3 + 0x1000)
                        + calls('k3', RV3 + RX, 2) + save(('r15', 'rax')) + call('k4', f'{RV1 + RX:#x}') + save(('rbx', 'rax')))
    out['pic-now'] = (call('h0', f'{RV3:#x}') + call('h1', f'{RV1 + XO:#x}') + calls('h2', RV3 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))
                      + f'    mov byte [{d + RL + 1:#x}], 3\n' + call('h3', f'{RV3 + XO:#x}') + save(('r10', 'rbx'))
                      + call('h4', f'{RV1 + XO:#x}') + save(('r12', 'rbx')))
    out['pic-user'] = out['pic-two']
    out['indirect-sites'] = (call('n0', f'{RV1:#x}') + calls('n1', RV3) + save(('r8', 'rbx'), ('r9', 'rdi')) + calls('n2', RVT)
                             + calls('n3', RVT2) + save(('r10', 'rax')) + calls('n4', RVT + 0x300) + save(('r12', 'rax'))
                             + calls('n5', RVT2 + 0x300) + save(('r14', 'rax')) + cr3('tb') + calls('n6', RV2)
                             + save(('r15', 'rbx')) + '    and r9, rdi\n' + cr3('ta'))
    out['miss-pic'] = (call('p0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + call('p1', f'{RV6:#x}') + save(('r10', 'rax')) + call('p2', f'{RV7:#x}') + save(('r12', 'rax'))
                       + call('p3', f'{RV1:#x}') + call('p4', f'{RV6:#x}') + save(('r14', 'rax'), ('r15', 'rsi')))
    out['pic-global-nonpoison'] = (pge(True)
                                   + '    xor ecx, ecx\n' + call('np0', f'{RV1 + 0x400:#x}') + call('np1', f'{RV3 + 0x400:#x}')
                                   + '    xor ecx, ecx\n' + call('np2', f'{RV1 + 0x800:#x}') + call('np3', f'{RV3 + 0x800:#x}')
                                   + put_a(RV3, d + RL, 0x100)
                                   + '    mov ecx, 1\n' + call('np4', f'{RV3 + 0x400:#x}') + save(('r8', 'rax'), ('r10', 'rbx'))
                                   + put_a(RV3, d + RL, 0) + inv(RV3)
                                   + '    mov ecx, 1\n' + call('np5', f'{RV3 + 0x800:#x}') + save(('r9', 'rax'), ('r12', 'rbx'))
                                   + pge(False))
    return out


# Page-currency chunk 0 (module docstring): X, Y, Z at V + 0, 0x100, 0x200 (every frame holds `mov eax, k; jmp r13` at each: F1's
# 1, 0x11, 0x21, F2's 2, 0x12, 0x22). `page-large-edge`: linear 2 MiB page LP over guest-physical 0, X at gpa 0x30000, Y in the legacy hole.
PAGE_PROGRAMS = ('page-share', 'page-check-keep', 'page-large-edge')
PGX, PY, PZ = 0, 0x100, 0x200
PEDGE_X, PEDGE_Y = 0x30000, 0xa1000


def page_bodies(i):
    d = P.SYS_D(i)
    leaf = P.sys_leaf(i, 0, d)
    put = lambda frame, bits=P.LEAF: f'    mov rax, {frame | bits:#x}\n    mov [{leaf:#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    inv = '    mov rax, {V:#x}\n    invlpg [rax]\n'
    at = lambda off: f'{{V:#x}}+{off:#x}'
    save = lambda reg: f'    mov {reg}, rax\n'
    pde = P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21)
    return {
        'page-share': (adv_idt(d) + '    xor edi, edi\n'
                       # (a) three epochs: A, B, A
                       + call('a0', at(PGX)) + save('r8') + call('a1', at(PY)) + save('r9')
                       + cr3('tb') + call('b0', at(PGX)) + save('r10') + call('b1', at(PY)) + save('r12')
                       + cr3('ta') + call('c0', at(PGX)) + save('r14') + call('c1', at(PY)) + save('r15')
                       # (b) a fresh epoch of A: X, then Y on the page X recorded; V -> F2 and INVLPG V: Y runs F2's bytes
                       + cr3('ta') + call('d0', at(PGX)) + call('d1', at(PY)) + put(d + F2) + inv + call('d2', at(PY)) + save('rbx')
                       # (c) V not present, a load faults, the handler maps F1 again with no INVLPG: Y runs F1's bytes
                       + cr3('ta') + call('e0', at(PY)) + put(d + F1, P.LEAF & ~1) + f'    mov rsi, [{d:#x}]\n' + call('e1', at(PY)) + save('rbp')
                       + '    jmp .end\n.h:\n' + put(d + F1) + '    inc rdi\n    add rsp, 8\n    iretq\n.end:\n'),
        # X recorded under F1, V -> F2 with no INVLPG, Y and Z placed on V (new blocks, so each walks V).
        'page-check-keep': call('k0', at(PGX)) + save('r8') + put(d + F2) + call('k1', at(PY)) + save('r9') + call('k2', at(PZ)) + save('r10'),
        # The 2 MiB leaf over gpa 0 (the legacy hole inside it), X below the hole runs, Y in the hole is not RAM.
        'page-large-edge': (f'    mov rax, {0x80 | P.LEAF:#x}\n    mov [{pde:#x}], rax\n'
                            + call('x0', f'{LP + PEDGE_X:#x}') + save('r8') + call('x1', f'{LP + PEDGE_Y:#x}') + save('r9')),
    }


def page_memory(name, i):
    """The code of `page_bodies`' programs beyond what `program` gives every CPU (the frames' code at 0 is there already)."""
    d = P.SYS_D(i)
    code = lambda at, k: {'addr': f'0x{at:x}', 'data': CODE(k).hex(), 'capture': False}
    if name == 'page-large-edge':
        return [code(PEDGE_X, 1)] if i == 0 else []
    out = [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12), code(d + F1 + PZ, 0x21), code(d + F2 + PZ, 0x22)]
    return out + ([dict(P.zero(d + IDT, 0x1000), capture=False)] if name == 'page-share' else [])


# The registers (natemu only: after a #PF QEMU keeps V's TLB entry, so its Y in phase (c) runs F2's bytes: `pf-remap`'s reason).
PAGE_VALUES = {
    'page-share': {'r8': {1}, 'r9': {0x11}, 'r10': {2}, 'r12': {0x12}, 'r14': {1}, 'r15': {0x11}, 'rbx': {0x12}, 'rbp': {0x11}, 'rdi': {1}},
    'page-check-keep': {'r8': {1}, 'r9': {0x12}, 'r10': {0x22}},
    'page-large-edge': {'r8': {1}, 'r9': {0}},
}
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
EXPECT_STOP = {'page-large-edge': ('no_code', 'fetch_not_ram'), 'page-user': ('guest_fault', ''), 'miss-ac': ('guest_fault', ''), 'fa-ro': ('guest_fault', '')}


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


# Perf chunk 11 (`link-full`, natemu only): more links than the record area holds. FM linear pages from HIGH (table A)
# map frame FC of 2048 `jz $+2` (two link points each, both to the next RIP: 2 * 2048 * FM records > MAX_LINKS; the
# pages but one are copies of the first's blocks), page FW its copy FWC, then page FE (`inc ebx; jmp r13`). A pass adds
# 1 to ebx, and 1 per `inc ebx` in the chain. Phases of three passes: (r8) as placed; (r9) FWC + 0x800 rewritten to
# `inc ebx` by CPU (i - 1) % N, so the links into its blocks die on CPU i; (r10) page FH remapped to FC2 (`inc ebx` at
# 0x400 and 0x404) with a CR3 reload; (r12) back to FC with INVLPG. Each pass runs every link point through links kept,
# dropped and remade; the record area fills in every pass, and each fill costs at most two passes over it (`reclaims`
# bounded by the links made).
MAX_LINKS = 512 * 1024                    # the record area's size before frame-keyed plan 8.1 (the chain's geometry is sized for it)
# `link-full` overflows a test-only capacity by default (the host's NATEMU_LINK_CAP -> `cache::Control::link_cap`): the
# same linker paths (full area, local prune, unlink-all, reclaim bookkeeping), at a chain 28 times shorter. `--full-links`
# runs the production size (cap MAX_LINKS, no env). Each of the FM pages holds 4096 link points. At MAX_LINKS FM = cap/4096
# + 40: the first fill leaves a 40-page tail (17 with extended blocks, the default, which make a page yield only about 0.85 of
# its 4096 links: the 12 pages of an earlier calibration left that chain at 484,653 links, under the capacity) and FW lies in
# it, so its links are live when it is written. At a small cap
# FM = cap/4096 + 1 (5 at 16 Ki: the chain is 1.25 x the cap, 1.31 x at full size). A link-by-link model of the linker's
# fill (clear everything when links + 4 > cap; three passes) that tolerates 0-60 further links from other blocks leaves
# pages FM-3 .. FM-1 live at the end of a phase, so FW = FM-2 is live then, as at full size (FM-10 is not, at a small cap).
LINK_CAP = 16 * 1024
FM = FW = FH = CAP = 0


def set_link_cap(cap):
    """Sizes the `link-full` chain for a record capacity `cap` (MAX_LINKS, or a multiple of 4096 of at least 16 Ki: FM >= 5; at 8 or 12 Ki FW == FH == FM // 2 and the r10 remap breaks the geometry)."""
    global CAP, FM, FW, FH
    assert cap == MAX_LINKS or (cap % 4096 == 0 and 16 * 1024 <= cap < MAX_LINKS), cap
    CAP = cap
    assert 2 * 2048 * (cap // 4096 + 1) > cap
    FM = cap // 4096 + (40 if cap == MAX_LINKS else 1)   # 168 at 512 Ki (76 at 256 Ki): 2 * 2048 * FM records > cap
    FW, FH = (FM - 10 if cap == MAX_LINKS else FM - 2), FM // 2   # FW late in the chain: a fill keeps the chain's tail
set_link_cap(LINK_CAP)
FC, FWC, FC2, FE = 0x9000, 0xa000, 0xb000, 0xc000
FULL_CODE = ['--code-cache', str(96 << 20)]  # 2 * 2048 * FM + blocks of FEX code: more than the default 16 MiB


# Regions (`regions`, natemu only; module docstring). The program's blocks (the 4096 of RG = 2 pages, the tail and the glue)
# take 462 KiB of code with their hot copies, 272 KiB at block size 1 (system case `k1-regions`, M3, November 26: `k1.used[0]`
# less the head with everything in region 0): more than one region's test fill and less than two, so the fill ends in
# region 1, the row's last region, where a head branch that left for a region above would fault. A change of the
# translation's size by a third either way needs these again (the case then fails on `k1.regions` or on a flush).
RG = 2
REGION_CAP = {False: 320 << 10, True: 192 << 10}   # by block size 1
REGIONS_CODE = ['--code-cache', str(192 << 20), '--shared-code', '192']   # above one region's worth (128 MiB less the head): a row of two
REGIONS4_CODE = ['--code-cache', str(400 << 20), '--shared-code', '400']  # four regions (regions 0..3)
REGION4_CAP = str(128 << 10)
RG_STORE = 0x5ffc                 # the tail's 8-byte store, across the CPU's pages d + 0x5000 | 0x6000
RG_VALUE = 0x1122334455667700
STORE_REGIONS = 2                 # `--store-test`: the store's regions (`--shared-code`, 126 MiB each); its last is odd
LOW_CR3 = ('low-cr3',)
STUB_R3_PROGRAMS = ('regions-guard', 'regions-low-cr3')
CODE_VA = 0x0000_8010_4000_0000   # natemu_abi::execution::cache::CODE_VA
REGION_BYTES = 128 << 20          # natemu_abi::execution::cache::REGION_BYTES
DISPATCH = 0x10000                # natemu_abi::execution::cache::DISPATCH
DISPATCH_BYTES = 0x4000           # natemu_abi::execution::cache::DISPATCH_BYTES
DISPATCH_SLOT_BYTES = 128         # natemu_abi::execution::cache::DISPATCH_SLOT_BYTES
GUARD_MISS = DISPATCH + 64        # natemu_abi::execution::cache::GUARD_MISS
PROBES = DISPATCH + DISPATCH_BYTES
PROBES_BYTES = 0x5000             # natemu_abi::execution::cache::PROBES_BYTES
TRANSLATION_FLAG = 2048           # natemu_abi::execution::cache::TRANSLATION


def regions_body(i):
    d = P.SYS_D(i)
    return (f'    jmp .over\n.run:\n    lea r13, [rel .back]\n    mov rax, {HIGH:#x}\n    jmp rax\n.back:\n    ret\n'
            f'.again:\n    lea r13, [rel .back]\n    mov rax, {HIGH + (RG + 1) * 0x1000:#x}\n    jmp rax\n.over:\n'
            f'    xor ebx, ebx\n    mov ecx, 3\n.g0:\n    call .run\n    call .again\n    dec ecx\n    jnz .g0\n    mov r8, rbx\n    mov r9, [{d + RG_STORE:#x}]\n')


def regions_memory(i):
    d = P.SYS_D(i)
    base = P.SYS_T(i, 0)
    q = lambda at, value: {'addr': f'0x{at:x}', 'data': value.to_bytes(8, 'little').hex(), 'capture': False}
    tables = [q(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27), q(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
              q(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
    ptes = ((d + FC) | P.LEAF).to_bytes(8, 'little') * RG + ((d + FE) | P.LEAF).to_bytes(8, 'little') * 2   # (the tail, and again)
    tail = P.asm(f'inc ebx\nmov rax, {RG_VALUE:#x}\nadd rax, rbx\nmov rdi, {d + RG_STORE:#x}\nmov [rdi], rax\njmp r13')
    return tables + [{'addr': f'0x{high_leaf(i, 0, HIGH):x}', 'data': ptes.hex(), 'capture': False},
                     {'addr': f'0x{d + FC:x}', 'data': (b'\x74\x00' * 2048).hex()}, {'addr': f'0x{d + FE:x}', 'data': tail.hex()}]


def store_pic_body(i):
    return (f'    lea r13, [rel .p1_rv1_ret]\n    mov rax, {RVT:#x}\n    jmp rax\n.p1_rv1_ret:\n'
            f'    add rsp, 8\n    mov r8, rax\n    lea r13, [rel .p2_rv1_ret]\n    mov rax, {RVT + 0x100:#x}\n    jmp rax\n.p2_rv1_ret:\n'
            f'    add rsp, 8\n    lea r13, [rel .p3_rv1_ret]\n    mov rax, {RVT + 0x180:#x}\n    nop\n    jmp rax\n.p3_rv1_ret:\n'
            f'    add rsp, 8\n    lea r13, [rel .p1_rv3_ret]\n    mov rax, {RVT + 0x200:#x}\n    nop\n    jmp rax\n.p1_rv3_ret:\n'
            f'    mov r12, rax\n    nop\n    lea r13, [rel .p2_rv3_ret]\n    mov rax, {RVT + 0x300:#x}\n    jmp rax\n.p2_rv3_ret:\n')


RG_FILL = 6
RG_FILL_PERF = 2


def regions_filler_memory(i, pages=RG_FILL):
    d = P.SYS_D(i)
    base = P.SYS_T(i, 0)
    fill_fc, fill_fe = 0x12000, 0x13000
    q = lambda at, value: {'addr': f'0x{at:x}', 'data': value.to_bytes(8, 'little').hex(), 'capture': False}
    tables = [q(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27),
              q(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
              q(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
    ptes = ((d + fill_fc) | P.LEAF).to_bytes(8, 'little') * pages + ((d + fill_fe) | P.LEAF).to_bytes(8, 'little')
    return tables + [{'addr': f'0x{high_leaf(i, 0, HIGH):x}', 'data': ptes.hex(), 'capture': False},
                     {'addr': f'0x{d + fill_fc:x}', 'data': (b'\x74\x00' * 2048).hex(), 'capture': False},
                     {'addr': f'0x{d + fill_fe:x}', 'data': P.asm('jmp r13').hex(), 'capture': False}]


def regions_guard_body(k, i):
    d = P.SYS_D(i)
    c3 = lambda tag, va: (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
                          f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')
    c0 = lambda tag, va: f'    lea r13, [rel .k{tag}]\n    mov rax, {va:#x}\n    jmp rax\n.k{tag}:\n'
    # 1. Warmup in region 0: warm T0 once, cycle 3 colliding L1 blocks (d+0x10000/+0x20000/+0x30000 -> +0x10000) for fast_miss.taken >= 1, and pre-train `.loop`.
    warm = (c3('w0', d + GS3 + 0x200)
            + c0('wa0', d + 0x10000) + c0('wb0', d + 0x20000) + c0('wc0', d + 0x30000) + c0('wa1', d + 0x10000)
            + f'    mov ecx, 2\n    mov rbp, {d + GS3 + 0x100:#x}\n'
            + c3('w2', d + GS2))
    # 2. Fill regions 0..2 at CPL 0 so subsequent blocks land in region 3.
    fill = f'    lea r13, [rel .rg_filled]\n    mov rax, {HIGH:#x}\n    jmp rax\n.rg_filled:\n'
    # 3. Region 3: link G -> F1 under ta, switch to tb, run S3 -> T0 and P3 under tb (warming STUB user/exit ctlb under tb),
    #    then run g1 last so the final guard miss is G -> F1 (or G's stub) in region 3 (`guard_miss_elr` in region 3).
    guard_r3_pre = c3('g0', d + GS) + f'    mov rax, {{tb:#x}}\n    mov cr3, rax\n'
    far_edge = (f'    xor r14d, r14d\n    mov ecx, {k}\n    mov rbp, {d + GS + 0x400:#x}\n'
                + c3('s3', d + GS2))
    probe_r3 = (c3('pwarm', d + GS + 0x800)
                + '    xor ebp, ebp\n'
                + c3('p0', d + GS + 0x600) + c3('p1', d + GS + 0x600) + c3('p2', d + GS + 0x600)
                + f'    mov r9, [{d + RG_STORE:#x}]\n')
    guard_r3_miss = c3('g1', d + GS) + '    mov r10, rax\n'
    return warm + fill + guard_r3_pre + far_edge + probe_r3 + guard_r3_miss


def regions_guard_memory(i):
    d = P.SYS_D(i)
    mem = lambda at, data, **kw: dict({'addr': f'0x{at:x}', 'data': data.hex()}, **kw)
    gs_page = bytearray(0x1000)
    g_caller = P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}')
    s3 = P.asm(f'org {d + GS + 0x400:#x}\ncall {d + GS3:#x}\nret')
    p3 = P.asm(f'org {d + GS + 0x600:#x}\ninc ebp\nmov rax, {RG_VALUE:#x}\nadd rax, rbp\nmov rdi, {d + RG_STORE:#x}\nmov [rdi], rax\njmp r13')
    pwarm = P.asm(f'org {d + GS + 0x800:#x}\nmov qword [{d + 0x5000:#x}], 0\nmov qword [{d + 0x6000:#x}], 0\njmp r13')
    gs_page[0:len(g_caller)] = g_caller
    gs_page[0x400:0x400 + len(s3)] = s3
    gs_page[0x600:0x600 + len(p3)] = p3
    gs_page[0x800:0x800 + len(pwarm)] = pwarm
    gs2_page = P.asm(f'org {d + GS2:#x}\n.loop:\ncall rbp\ndec ecx\njnz .loop\njmp r13')
    gs3_page = bytearray(0x1000)
    t0 = P.asm('inc r14\nret')
    t_dummy = P.asm('ret')
    t0_warm = P.asm(f'org {d + GS3 + 0x200:#x}\ncall {d + GS3:#x}\njmp r13')
    gs3_page[0:len(t0)] = t0
    gs3_page[0x100:0x100 + len(t_dummy)] = t_dummy
    gs3_page[0x200:0x200 + len(t0_warm)] = t0_warm
    w_leaf = P.asm('jmp r13')
    return regions_filler_memory(i, pages=RG_FILL_PERF) + [
        mem(d + GS, gs_page, capture=False),
        mem(d + GS2, gs2_page, capture=False),
        mem(d + GS3, gs3_page, capture=False),
        mem(d + 0x10000, w_leaf, capture=False),
        mem(d + 0x20000, w_leaf, capture=False),
        mem(d + 0x30000, w_leaf, capture=False),
        mem(d + F1 + PY, CODE(0x11), capture=False),
        mem(d + F2 + PY, CODE(0x12), capture=False),
        P.zero(d + 0x5000, 0x1000),
        P.zero(d + 0x6000, 0x1000),
    ]


def regions_low_cr3_body(i):
    d = P.SYS_D(i)
    c3 = lambda tag, va: (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
                          f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    return (c3('w0', d + GS3) + '    mov r8, rax\n'
            + f'    lea r13, [rel .lc_filled]\n    mov rax, {HIGH:#x}\n    jmp rax\n.lc_filled:\n'
            + c3('p1a', d + GS) + '    mov r9, rax\n' + c3('p1b', d + GS)
            + '    mov ecx, 8\n.wu:\n' + cr3('ta') + '    dec ecx\n    jnz .wu\n'
            + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov rcx, rax\n    add rcx, 420000000\n'
            + '.lw:\n    pause\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, rcx\n    jb .lw\n'
            + cr3('ta')
            + c3('p3a', d + GS) + '    mov r10, rax\n' + c3('p3b', d + GS) + '    mov rbp, rax\n'
            + '    xor r14d, r14d\n'
            + c3('p4a', d + GS2) + '    mov r15, rax\n' + c3('p4b', d + GS2))


def regions_low_cr3_memory(i):
    d = P.SYS_D(i)
    mem = lambda at, data: {'addr': f'0x{at:x}', 'data': data.hex(), 'capture': False}
    return regions_filler_memory(i) + [
        mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}')),
        mem(d + GS2, P.asm(f'org {d + GS2:#x}\ninc r14\njmp {d + GS3:#x}')),
        mem(d + GS3, CODE(0x33)),
        mem(d + F1 + PY, CODE(0x11)),
    ]


def full_body(i, n):
    d, j = P.SYS_D(i), (i + 1) % n
    leaf = lambda frame: f'    mov rax, {(d + frame) | P.LEAF:#x}\n    mov [{high_leaf(i, 0, HIGH + FH * 0x1000):#x}], rax\n'
    phase = lambda tag, reg: (f'    xor ebx, ebx\n    mov ecx, 3\n.{tag}:\n    call .run\n    dec ecx\n    jnz .{tag}\n    mov {reg}, rbx\n')
    hand = (f'    mov qword [{FLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{FLAGS + 8 * j:#x}], 1\n    jne .h1\n'
            f'    mov word [{P.SYS_D(j) + FWC + 0x800:#x}], 0xc3ff\n    mov qword [{FLAGS + 0x40 + 8 * j:#x}], 1\n'
            f'.h2:\n    pause\n    cmp qword [{FLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n')
    return (f'    jmp .over\n.run:\n    lea r13, [rel .back]\n    mov rax, {HIGH:#x}\n    jmp rax\n.back:\n    ret\n.over:\n'
            + phase('f0', 'r8') + hand + phase('f1', 'r9') + leaf(FC2) + '    mov rax, {ta:#x}\n    mov cr3, rax\n' + phase('f2', 'r10')
            + leaf(FC) + f'    mov rax, {HIGH + FH * 0x1000:#x}\n    invlpg [rax]\n' + phase('f3', 'r12'))


def full_memory(i):
    d = P.SYS_D(i)
    base = P.SYS_T(i, 0)
    q = lambda at, value: {'addr': f'0x{at:x}', 'data': value.to_bytes(8, 'little').hex(), 'capture': False}
    tables = [q(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27), q(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
              q(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
    ptes = b''.join(((d + (FWC if k == FW else FC)) | P.LEAF).to_bytes(8, 'little') for k in range(FM)) + ((d + FE) | P.LEAF).to_bytes(8, 'little')
    chain = bytearray(b'\x74\x00' * 2048)
    chain2 = bytearray(chain)
    chain2[0x400:0x402] = chain2[0x404:0x406] = b'\xff\xc3'
    return tables + [{'addr': f'0x{high_leaf(i, 0, HIGH):x}', 'data': ptes.hex(), 'capture': False},
                     {'addr': f'0x{d + FC:x}', 'data': chain.hex()}, {'addr': f'0x{d + FWC:x}', 'data': chain.hex()},
                     {'addr': f'0x{d + FC2:x}', 'data': chain2.hex()},
                     {'addr': f'0x{d + FE:x}', 'data': P.asm('inc ebx\njmp r13').hex()}] + ([dict(P.zero(FLAGS, 0x100), capture=False)] if i == 0 else [])


def high_leaf(i, k, va):
    """Address of the PTE of `va` (in HIGH's 2 MiB) in CPU i's table k."""
    return P.SYS_T(i, k) + 0x7000 + (va >> 12 & 511) * 8


def reuse_tables(name, i):
    """Per table (A, B): the linear page -> frame offset of the reuse programs' aliases."""
    if name == 'reuse-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV2: RL, RV2 + 0x1000: RL2}, {RV2: RL, RV2 + 0x1000: RLC}
    if name == 'pool-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV2: RL, RV2 + 0x1000: RL2}, {RV2: RL, RV2 + 0x1000: RLC}
    if name == 'pool-frame':
        return {RV1: RL, RV3: RLD}, {}
    if name == 'pool-wrap':
        return {HIGH: PW, HIGH + 0x1000: PWE}, {}
    if name == 'pic-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV3: RL, RV3 + 0x1000: RL2}, {}
    if name == 'dual-smc':
        return {RV1: F3, RV1 + 0x1000: XA, RV3: F3, RV3 + 0x1000: XA}, {}
    if name == 'pic-fork':
        return {RV1: RL, RV3: RL}, {RV1: RL}
    if name == 'l1-pic':
        return {RV1: RL, RV6: RL}, {}
    if name == 'miss-pic':
        return {RV1: RL, RV6: RL, RV7: RL}, {}
    if name in ('pic-two', 'pic-pge', 'pic-write2', 'pic-user', 'pic-again', 'store-pic'):
        return {RV1: RL, RV3: RL, RVT: RT}, {}
    if name in ('pic-twosrc', 'pic-flush', 'pic-xm', 'pic-repexit'):
        return {RV1: RL, RV3: RL, RV5: RL, RVT: RT, RVT2: RT}, {}
    if name == 'pic-abs-alias':
        return {RV1: RL, RV3: RL, RV5: RL, RV7: RL, RVT: RT, RVT2: RT}, {}
    if name == 'indirect-sites':
        return {RV1: RL, RV3: RL, RV5: RL, RVT: RT, RVT2: RT}, {RV2: RL}
    if name == 'pic-twoframe':
        return {RV1: RL, RV3: RL, RV5: RL2, RVT: RT, RVT2: RT}, {}
    if name == 'pic-cow':
        return {RV1: RL, RV3: RL}, {RV1: RL2}
    return {RV1: RL, RV3: RL}, {RV2: RL}


def reuse_memory(name, i):
    d = P.SYS_D(i)
    q = lambda x: x.to_bytes(8, 'little').hex()
    entry = lambda at, value: {'addr': f'0x{at:x}', 'data': q(value), 'capture': False}
    tables = []
    for k, aliases in enumerate(reuse_tables(name, i)):
        base = P.SYS_T(i, k)
        tables += [entry(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27), entry(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
                   entry(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
        tables += [entry(high_leaf(i, k, va), (d + f) | P.LEAF) for va, f in aliases.items()]
    if name == 'pool-wrap':
        return tables + [{'addr': f'0x{d + PW:x}', 'data': (b'\xff\xc3\x74\x00' * PW_BLOCKS).hex()},
                         {'addr': f'0x{d + PWE:x}', 'data': P.asm('jmp r13').hex()}]
    if name == 'pool-ctx':
        page = bytearray(0x1000)
        page[ZO:ZO + len(Z)] = Z
        page[0x800:0x800 + 4 * len(CTX_MXCSR)] = b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR)
        return tables + [dict(P.zero(d + IDT, 0x1000), capture=False), {'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name == 'pool-fence':
        tables += [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name in ('pool-smc', 'pool-race') and i == 0:
        tables += [dict(P.zero(PFLAGS, 0x100), capture=False)]
    if name == 'pool-frame':
        tables += [{'addr': f'0x{d + RLD:x}', 'data': LIB(1).hex()}]
    if name == 'pool-cross':
        first = bytearray(0x1000)
        first[POOL_X:] = b'\x48\xb8\x00\x00\x00\x00'
        tail = lambda k: bytes([k, 0, 0, 0]) + P.asm('jmp r13')
        return tables + [{'addr': f'0x{d + RL:x}', 'data': first.hex()}, {'addr': f'0x{d + RL2:x}', 'data': tail(1).hex()},
                         {'addr': f'0x{d + RLC:x}', 'data': tail(2).hex()}]
    if name in ('reuse-cross', 'pic-cross'):
        first = bytearray(0x1000)
        first[RX:] = P.asm('lea rdx, [rel $+7]') + b'\xb8\x00'
        return tables + [{'addr': f'0x{d + RL:x}', 'data': first.hex()}, {'addr': f'0x{d + RL2:x}', 'data': TAIL(1).hex()},
                         {'addr': f'0x{d + RLC:x}', 'data': TAIL(2).hex()}]
    if name == 'dual-smc':
        first = bytearray(0x1000)
        first[RX:] = P.asm('lea rdx, [rel $+7]') + b'\xb8\x00'
        return tables + [{'addr': f'0x{d + F3:x}', 'data': first.hex()}]
    if name == 'pic-global-nonpoison':
        page = bytearray(0x1000)
        y = Y(1)
        x1 = P.asm('org 0x400\ntest ecx, ecx\njz .r\njmp 0\n.r:\nmov ebx, 9\njmp r13')
        x2 = P.asm('org 0x800\ntest ecx, ecx\njz .r\njmp 0\n.r:\nmov ebx, 10\njmp r13')
        page[:len(y)] = y
        page[0x400:0x400 + len(x1)] = x1
        page[0x800:0x800 + len(x2)] = x2
        return tables + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name == 'indirect-sites':
        tramp = bytearray(0x1000)
        tramp[:5] = JMP(RVT, RV3)
        tramp[0x300:0x305] = b'\xe8' + (RV3 + IFO - (RVT + 0x305)).to_bytes(4, 'little', signed=True)
        tramp[0x305:0x308] = P.asm('jmp r13')
        return tables + [{'addr': f'0x{d + RL:x}', 'data': il_page().hex()}, {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    if name == 'store-pic':
        tramp = bytearray(0x1000)
        rel_jmp = lambda op, at, to: op + (to - (RVT + at + len(op) + 4)).to_bytes(4, 'little', signed=True)
        cpuid = b'\x0f\xa2'
        tramp[0x000:0x007] = rel_jmp(cpuid + b'\xe8', 0x000, RV1)
        tramp[0x100:0x109] = rel_jmp(cpuid + cpuid + b'\xe8', 0x100, RV1)
        tramp[0x180:0x189] = rel_jmp(cpuid + cpuid + b'\xe8', 0x180, RV1)
        tramp[0x200:0x207] = rel_jmp(cpuid + b'\xe9', 0x200, RV3)
        tramp[0x300:0x309] = rel_jmp(cpuid + cpuid + b'\xe9', 0x300, RV3)
        return tables + [{'addr': f'0x{d + RL:x}', 'data': LIB(1).hex()}, {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    if name == 'pic-abs-alias':
        page = bytearray(0x1000)
        page[:5] = JMP(0, 0x400)
        t_bytes = b'\x48\x8d\x05\x00\x00\x00\x02' + P.asm('jmp r13')
        page[0x400:0x400 + len(t_bytes)] = t_bytes
        return tables + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name in PROBE:
        return tables + [{'addr': f'0x{d + RL:x}', 'data': PB(d).hex()}]
    if name in PIC:
        page = bytearray(0x1000)
        page[:len(Y(1))] = Y(1)
        page[XO:XO + 5] = JMP(XO, 0)
        page[ZO:ZO + len(Z)], page[X2O:X2O + 5], page[WO:WO + len(W)] = Z, JMP(X2O, ZO), W
        page[REPO:REPO + len(R(d))] = R(d)
        page[REO:REO + len(RE)] = RE
        tramp = bytearray(0x1000)
        tramp[:5], tramp[0x100:0x105], tramp[0x200:0x205] = JMP(RVT, RV3), JMP(RVT + 0x100, RV1), JMP(RVT + 0x200, RV1 + ZO)
        tramp[0x800:0x800 + 4 * len(CTX_MXCSR)] = b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR)
        extra = [entry(high_leaf(i, 0, PF_VA), 0)] if name == 'pic-pfault' else []
        extra += [dict(P.zero(d + IDT, 0x1000), capture=False)] if name in ('pic-pfault', 'pic-xm', 'pic-again') else []
        extra += [dict(P.zero(XFLAGS, 0x100), capture=False)] if name == 'pic-xwrite' and i == 0 else []
        return tables + extra + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}, {'addr': f'0x{d + RL2:x}', 'data': Y(2).hex()},
                                 {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    return tables + [{'addr': f'0x{d + RL:x}', 'data': LIB(1).hex()}, {'addr': f'0x{d + RL2:x}', 'data': LIB(2).hex()}]


# Each reuse program's values and its least resident copies and refusals (a fence, another second frame, a dead template:
# `refused[0]`) per CPU.
def reuse_either(name):
    def judge(i, k):
        d = P.SYS_D(i)
        return {
            'reuse-alias': {'r8': {RV1}, 'r9': {RV1 + 17}, 'r10': {RV2}, 'r12': {RV2 + 17}},
            'reuse-write': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {RV3}, 'r14': {2}},
            'reuse-remap': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {RV2}},
            'reuse-cross': {'r8': {0x100}, 'r9': {RV1 + 0xffe}, 'r10': {0x100}, 'r12': {RV2 + 0xffe}, 'r14': {0x200}, 'r15': {RV2 + 0xffe}},
            'pic-two': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            'pic-fork': {'r8': {RV1}, 'r9': {RV1}, 'r10': {RV1 + YN}},
            'pic-invlpg': {'r8': {1}, 'r9': {2}, 'r12': {RV3}, 'r10': {1}},
            'pic-write': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-abs': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV2}, 'r12': {RV2 + YN}},
            'pic-pge': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV1}},
            'pic-gmap': {'r8': {RV3}, 'r9': {RV3}, 'r10': {RV3 + YN}},
            'pic-ctx': {'r8': {RV1}, 'r9': {RV1 + YN}},
            'pic-twosrc': {'r8': {RV3}, 'r9': {RV5}},
            'pic-cow': {'r8': {2}, 'r9': {RV1}, 'r10': {1}, 'r12': {1}},
            'pic-twoframe': {'r8': {RV3}, 'r9': {RV5}, 'r10': {1}, 'r12': {2}},
            'pic-xm': {'r8': {5}, 'r9': {4}, 'r10': {0}, 'r12': {5}, 'rdi': {RV3 + ZO}},
            'pic-flush': {'r8': {RV3}, 'r9': {RV5}, 'r10': {RV3}, 'r12': {RV5}},
            'pic-write2': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-pfault': {'r8': {RV3 + W_FAULT}, 'r9': {PF_VA}, 'r10': {0}, 'r12': {RV1 + W_FAULT}},
            'pic-xwrite': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-rep': {'r8': {0}, 'r9': {d + DST + 0x40}, 'r10': {9}, 'r12': {d + DST + 0x40}},
            'pic-repexit': {'r8': {13}, 'r9': {0}, 'r10': {d + 0x7d01}, 'r12': {d + 0x7d01}},
            'pic-again': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            'pic-now': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {3}, 'r12': {3}},
            'pic-cross': {'r8': {0x100}, 'r9': {0x100}, 'r10': {RV3 + 0xffe}, 'r12': {0x200}, 'r14': {RV3 + 0xffe}, 'r15': {0x100},
                          'rbx': {0x100}},
            'pic-user': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            # Two instances of one translation in one L1 set: each with its own page base (rax) and return address (rsi).
            'l1-pic': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV6}, 'r12': {RV6 + YN}},
            # Every target of every site reached (the masks), each as often as its site's pattern says (the sums), in both
            # address spaces; the trampoline's jump and call reach their own aliases (RV3 from RVT, RV5 from RVT2).
            'indirect-sites': {'r8': {IL_SUM | IL_SUM << 32}, 'r9': {2 ** 64 - 1}, 'r10': {RV5}, 'r12': {RV3 + IFO}, 'r14': {RV5 + IFO},
                               'r15': {IL_SUM | IL_SUM << 32}},
            'probe-copy': {'r8': {RV1}, 'r9': {RV1}, 'r10': {11}, 'r12': {RV2}, 'r14': {RV2}, 'r15': {11}},
            'probe-share': {'r8': {RV1}, 'r9': {RV1}, 'r10': {11}, 'r12': {RV3}, 'r14': {RV3}, 'r15': {11}},
            'pool-peer': {'r8': {RV1}, 'r9': {RV1 + 17}, 'r10': {RV2}, 'r12': {RV2 + 17}},
            'pool-frame': {'r8': {RV1}, 'r10': {RV3}, 'r12': {RV3 + 17}},
            'pool-smc': {'r8': {1}, 'r9': {1}, 'r10': {3}, 'r12': {0x1000003}},
            'pool-ctx': {'r8': {5}, 'r9': {1}, 'r10': {0}, 'r12': {5}, 'rdi': {1}, 'rbp': {5}},
            'pool-cross': {'r8': {1 << 32}, 'r10': {1 << 32}, 'r14': {2 << 32}},
            'pool-wrap': {'r8': {PW_BLOCKS}, 'r9': {PW_BLOCKS}, 'r10': {PW_BLOCKS}},
            'pool-fence': {'r8': {RV1}, 'r9': {RV3}, 'r10': {RV3 + 17}, 'r12': {1}},
            'pool-race': {'r8': {7}},
            # Three aliases in one L1 set (RV1 is the absolute block, RV6 and RV7 instances of the shared translation): RV1 evicts RV6 from the
            # two ways, then RV6 is called again (a fast miss into an instance, entered at its full entry: its own page base).
            'miss-pic': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV6}, 'r12': {RV7}, 'r14': {RV6}, 'r15': {RV6 + YN}},
            'pic-global-nonpoison': {'r8': {RV3}, 'r9': {RV3}, 'r10': {1}, 'r12': {1}},
        }[name]
    return judge
# (`l1-pic` shares one translation across two aliases; it asserts no copies: it is not a reuse program.)
REUSE = {'reuse-alias': (1, 0), 'reuse-write': (1, 0), 'reuse-remap': (1, 0), 'reuse-cross': (1, 1), 'probe-copy': (1, 0), **{n: (1, 0) for n in PIC if n not in ('l1-pic', 'miss-pic', 'indirect-sites', 'pic-global-nonpoison')}}

IDT = 0x3000
CX, CD = 0x9000, 0xa000                       # `contexts`: its code page and its MXCSR values (A, C, D, E, F)
CTX_MXCSR = (0x1f80, 0x0f80, 0x1780, 0x1d80, 0x1e80)


def again_idt(d):
    """`pic-again`: an IDT at d + IDT with #GP (13, handler .h13) and #PF (14, .h14)."""
    return ctx_idt(d, (13, 14))


def ctx_idt(d, vectors=(7, 19)):
    """`contexts`: an IDT at d + IDT with #NM (7, handler .h7) and #XM (19, .h19)."""
    gate = lambda v: (f'    lea rax, [rel .h{v}]\n    mov [{d + IDT + 16 * v:#x}], ax\n    mov word [{d + IDT + 16 * v + 2:#x}], 8\n'
                      f'    mov word [{d + IDT + 16 * v + 4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 16 * v + 6:#x}], ax\n'
                      f'    shr rax, 16\n    mov [{d + IDT + 16 * v + 8:#x}], eax\n')
    return (''.join(gate(v) for v in vectors) + f'    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n    mov [{d + IDT + 0x802:#x}], rax\n'
            f'    lidt [{d + IDT + 0x800:#x}]\n')


def ctx_call(tag, d, mxcsr):
    """`contexts`: LDMXCSR of value `mxcsr` (an index into CTX_MXCSR; None: none), then the call; r8 += 1 if it ran."""
    load = '' if mxcsr is None else f'    ldmxcsr [{d + CD + 4 * mxcsr:#x}]\n'
    return load + f'    xor eax, eax\n' + call(f'x{tag}', f'{d + CX:#x}') + '    add r8, rax\n' + ctx_triple(tag)


def ctx_triple(tag):
    """`contexts` (two-way L1): Q1, Q2, Q3 (CQ1, CQ2, CQ3: one L1 set, three RIPs, so they evict each other) called in turn
    under the context just loaded: each runs its own code (r11 += 0x1 + 0x10 + 0x300 a time)."""
    return ''.join(call(f'y{tag}{j}', f'{LP + at:#x}') + '    add r11, rax\n' for j, at in enumerate((CQ1, CQ2, CQ3)))

def ctx_kept(i):
    """`contexts`, after the rounds: under C (another L1 table), V is remapped to frame W1 with INVLPG, then W1's bytes are
    rewritten, then V is remapped to W2 with a CR3 reload (no INVLPG); after each, V is called under A, whose table still
    held V's entry: it must run the new bytes (r9 = 2, r10 = 3, r12 = 4)."""
    d = P.SYS_D(i)
    V, W1, W2 = d + CX, d + CW1, d + CW2
    load = lambda m: f'    ldmxcsr [{d + CD + 4 * m:#x}]\n'
    put = lambda frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{P.sys_leaf(i, 0, V):#x}], rax\n'
    run = lambda tag, reg: load(0) + '    xor eax, eax\n' + call(f'k{tag}', f'{V:#x}') + f'    mov {reg}, rax\n'
    # Perf chunk 19 (L1 indexed by 16 RIP bits): Q1 and Q2 (LP + 0x1f1000 and + 0x1d1000, one entry of every table) called
    # in turn under A three times: each runs its own code (rbx = 3, rsi = 0x30); under C, LP's large page remapped to
    # LF2 with a CR3 reload (no INVLPG); Q2 called under A must run LF2's code (rdi = 0x20): the reload reaches A's entry.
    q = lambda tag, at, reg: call(f'q{tag}', f'{LP + at:#x}') + f'    add {reg}, rax\n'
    pde = f'    mov rax, {LF2 | 0x80 | P.LEAF:#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):#x}], rax\n'
    return (load(1) + put(W1) + f'    mov rax, {V:#x}\n    invlpg [rax]\n' + run(0, 'r9')
            + load(1) + f'    mov byte [{W1 + 1:#x}], 3\n' + run(1, 'r10')
            + load(1) + put(W2) + '    mov rax, cr3\n    mov cr3, rax\n' + run(2, 'r12')
            + load(0) + '    xor ebx, ebx\n    xor esi, esi\n    xor edi, edi\n    xor ebp, ebp\n'
            + ''.join(q(f'{r}a', CQ1, 'rbx') + q(f'{r}b', CQ2, 'rsi') + q(f'{r}c', CQ3, 'rbp') for r in range(3))
            + load(1) + pde + '    mov rax, cr3\n    mov cr3, rax\n' + load(0) + q('c', CQ2, 'rdi') + q('d', CQ3, 'rbp'))

CW1, CW2 = 0xb000, 0xc000                     # `contexts`: V's other frames (`mov eax, 2` and `mov eax, 4`)
CQ1, CQ2, CQ3 = 0x1f1000, 0x1d1000, 0x1b1000  # `contexts`: Q1, Q2 and Q3 in LP (the same low 16 bits: one L1 set of the two-way table, three RIPs)

# #NM and #XM: counted, and the call returns (r13) with RAX 0 (its `mov eax, 1` not run).
CTX_HANDLERS = '.h7:\n    inc r14\n    xor eax, eax\n    mov [rsp], r13\n    iretq\n.h19:\n    inc r15\n    xor eax, eax\n    mov [rsp], r13\n    iretq\n'
# ---- Page-currency chunk 1 (the page record answering fetch walks) and the fast miss path (their plans, sections 8 and 5) -------
# Natemu-only programs, except `page-cross`, `miss-counts`, `miss-step` and `miss-dr7`. CPL switches by the driver's hooked nop
# (`switch ADDR CPL`): a one-byte nop at the last byte of a page changes CPL, and the next instruction, on the following page, is
# fetched at the new one. So CPU i's stub pages (d + ...): ENTER (supervisor) ends in the nop to CPL 3 and is followed by USER (user:
# `jmp rbx`); EXIT (user) ends in the nop to CPL 0 and is followed by BACK (supervisor: `jmp r12`); S is a supervisor code page. A
# CPL-3 call sets r12 = the return label, rbx = the target and r13 = EXIT's nop (the code ends `jmp r13`).
STUB = dict(enter=0x9fff, user=0xa000, exit=0xbfff, back=0xc000, S=0xd000)
STUB_PROGRAMS = ('page-user', 'page-user-invlpg', 'miss-ac', 'fa-ro', 'guard-local', 'guard-cr3', 'guard-invlpg', 'guard-flags', 'guard-hits', 'guard-kill', 'low-cr3', 'regions-guard', 'regions-low-cr3', 'dual-smc')
# Frame-keyed plan 8.2, guarded blocks (natemu only: CPL 3). GS (CPU i's page d + GS, mapped at its own address) holds CPL-3 code
# that jumps straight to V + PY, a link from another page into an absolute user block: its guard stub. Table A maps V -> F1,
# table B V -> F2 (each frame's code at PY: `mov eax, 0x11|0x12; jmp r13`, or for `guard-flags` RFLAGS' OF|SF|ZF|CF).
# - `guard-cr3`: twice under A (the link made, then a guard hit); twice under B with no INVLPG (the CR3 load emptied the code TLB:
#   the stub misses, F2's block runs; then F2's entry is in the slot and F1's stub still misses); twice under A again (F1).
# - `guard-invlpg`: under A, V remapped to F2 with INVLPG and back: the slot goes with the INVLPG, each frame's code runs.
# - `guard-flags`: `cmp ecx, edx` in GS before the jump, the flags read at the target: through the linker (CF|SF), a guard hit, a
#   guard miss after a CR3 load (B), then under B (GS still linked to F1's stub: a miss, then F2's block) ZF, and OF: the stub
#   keeps NZCV (guest flags) on both paths.
# - `guard-hits`: K calls under A: after the first, every transfer is a guard hit, so the fast and full misses stay far below K
#   (a guard that always missed would cost one each).
# - `guard-kill`: the guarded link live, F1's code rewritten (its block dies, the link into its stub is undone), then the cache
#   flushed (every link undone): each later call runs the bytes now there.
GUARD = ('guard-local', 'guard-cr3', 'guard-invlpg', 'guard-flags', 'guard-hits', 'guard-kill')
LOW_CR3 = ('low-cr3',)
GS, GS2, GS3 = 0x8000, 0xe000, 0xf000
GUARD_FLAGS = b'\x9c\x58\x25\xc1\x08\x00\x00\x41\xff\xe5'   # pushfq; pop rax; and eax, 0x8c1; jmp r13
# `fa-ro` (fault-around plan chunk 1, natemu only: QEMU cannot switch CPL): at CPL 3 (the user code on FAUC) a page NRW (R/W = 1, D = 1) read and
# written (the read installs it writable: no upgrade abort), then NRO (R/W = 0, A = 1, D = 1) read and written: #PF error 7 (present, write,
# user) at CR2 = NRO, the run's stop. A rule that ignored R/W would install NRO writable at the read and the write would succeed.
FAUC, FARW, FARO = 0xe000, 0xf000, 0x6000
CHUNK_PAGE = ('page-cross', 'page-global', 'page-user', 'page-user-invlpg', 'page-mark', 'page-size-check', 'page-counts')
CHUNK_MISS = ('miss-counts', 'miss-system', 'miss-step', 'miss-dr7', 'miss-ac', 'miss-event', 'miss-uc', 'miss-boundary',
              'hold-io', 'hold-pending', 'hold-event', 'hold-lapic')
# Hold cases (the fast-miss plan's hook cases; an io-test-hooks host and resident, 1 vCPU, default block size): the guest stores 1 at
# SIG when its warm-up is done and spins on ACK; the driver (`--miss-hold`) arms the fast path's hold point, stores 1 at ACK, and at
# the point (the evicted A's miss, the checks not yet made) acts: `io` publishes an I/O window request, `pending` rewrites A's byte
# and posts its page (no doorbell), `event` posts an interrupt (no doorbell), `wait` lets the guest's LAPIC timer expire. Each case
# asserts the per-reason decline counter, so a skipped check shows even where the full path would recover.
HOLD = ('hold-io', 'hold-pending', 'hold-event', 'hold-lapic')
SIG_ACK = lambda i: (P.SYS_D(i) + 0x7040, P.SYS_D(i) + 0x7048)
UCP = 0xa000                       # `miss-uc`: the UC data page (PWT | PCD: PAT entry 3), holding A's address; UCX: `jmp [rax]`
UCX, UCX2 = 0xb000, 0xc000      # (UCX2: `mov rbx, [rax]; jmp r13`, an ordinary block's UC access after the fast misses: stepped again)


def hold_spec(name, i):
    sig, ack = SIG_ACK(i)
    base = f'{sig:x},{ack:x}'
    return {'hold-io': f'io,{base}', 'hold-pending': f'pending,{base},{l1_pages(i)["FA"] + 1:x},31', 'hold-event': f'event,{base},30',
            'hold-lapic': f'wait,{base}'}[name]
PN = 0xf000                        # `miss-event`: the stub `nop; jmp r12` whose nop posts the event (`post PN VEC`)
EVENT = 0x30
PCX = 0x8000                       # `page-cross`: P1's third frame
MIDT = 0xe000                     # the #DB programs' IDT page (QEMU-compared, so clear of every other page)
SIDT, LOGP = 0x7010, 0x7e00        # `page-user`: the logging IDT saved here; the #DB handlers' log of RIPs
PCN = 100                          # `page-counts`' most blocks (2 K at the default 50 rounds), 0x20 apart on V
LOG_END = lambda d: d + LOGP + 8 * 5


def chunk_bodies(k, i, n):
    d = P.SYS_D(i)
    leaf = lambda va, t=0: P.sys_leaf(i, t, va)
    put = lambda frame, bits=P.LEAF, t=0: f'    mov rax, {frame | bits:#x}\n    mov [{leaf(d, t):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    cr4 = lambda op, bit: f'    mov rax, cr4\n    {op} rax, {bit}\n    mov cr4, rax\n'
    save = lambda reg: f'    mov {reg}, rax\n'
    c = lambda tag, va: call(tag, f'{va:#x}')
    c3 = lambda tag, va: (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
                          f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')
    pde = lambda value: f'    mov rax, {value:#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):#x}], rax\n'
    pg = l1_pages(i)
    A, B, C = pg['A'], pg['B'], pg['C']
    add = lambda tag, va, reg: c(tag, va) + f'    add {reg}, rax\n'
    # Vector 1's gate (#DB) at the handler `.hdb`; the log of RIPs at d + LOGP (rdi).
    db_idt = (f'    lea rax, [rel .hdb]\n    mov [{d + MIDT + 0x10:#x}], ax\n    mov word [{d + MIDT + 0x12:#x}], 8\n'
              f'    mov word [{d + MIDT + 0x14:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + MIDT + 0x16:#x}], ax\n    shr rax, 16\n'
              f'    mov [{d + MIDT + 0x18:#x}], eax\n    mov word [{d + MIDT + 0x800:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n'
              f'    mov [{d + MIDT + 0x802:#x}], rax\n    lidt [{d + MIDT + 0x800:#x}]\n    mov rdi, {d + LOGP:#x}\n')
    vec_idt = lambda v, label: (f'    lea rax, [rel {label}]\n    mov [{d + MIDT + 16 * v:#x}], ax\n    mov word [{d + MIDT + 16 * v + 2:#x}], 8\n'
                                f'    mov word [{d + MIDT + 16 * v + 4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + MIDT + 16 * v + 6:#x}], ax\n    shr rax, 16\n'
                                f'    mov [{d + MIDT + 16 * v + 8:#x}], eax\n    mov word [{d + MIDT + 0x800:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n'
                                f'    mov [{d + MIDT + 0x802:#x}], rax\n    lidt [{d + MIDT + 0x800:#x}]\n')
    hdb = lambda tail: ('    jmp .end\n.hdb:\n    push rbx\n    mov rbx, [rsp+8]\n    mov [rdi], rbx\n    add rdi, 8\n' + tail
                        + '    pop rbx\n    iretq\n.end:\n')
    sig, ack = SIG_ACK(i)
    hold_zero = f'    mov qword [{sig:#x}], 0\n    mov qword [{ack:#x}], 0\n'
    hold_signal = f'    mov qword [{sig:#x}], 1\n.w:\n    cmp qword [{ack:#x}], 1\n    jne .w\n'
    hold_jump = f'    lea r13, [rel .m]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.m:\n    cli\n    jmp .end\n' + HOLD_HANDLER + '.end:\n'
    hold_apic = ('    lea rdx, [rel .h30]\n' + f'    mov rdi, {d + MIDT:#x}\n' + '    mov ecx, 256\n.f:\n    mov [rdi], dx\n    mov word [rdi+2], 8\n'
                 '    mov word [rdi+4], 0x8e00\n    mov rax, rdx\n    shr rax, 16\n    mov [rdi+6], ax\n    shr rax, 16\n    mov [rdi+8], eax\n'
                 '    mov dword [rdi+12], 0\n    add rdi, 16\n    dec ecx\n    jnz .f\n'
                 f'    mov word [{d + 0x7020:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n    mov [{d + 0x7022:#x}], rax\n    lidt [{d + 0x7020:#x}]\n'
                 '    xor r14d, r14d\n    mov ecx, 0x1b\n    mov eax, ' + hex(0xfee00d00 if i == 0 else 0xfee00c00) + '\n    xor edx, edx\n    wrmsr\n'
                 '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n')
    sidt = lambda op: f'    {op} [{d + SIDT:#x}]\n'
    return {
        # W (d + 0x3ffe: `mov eax, imm32`, its last three bytes on d + 0x4000) in A and B: A maps P1 as is and P2 to XA (imm 0x100), B
        # maps P1 to PCX (its byte 0xffe is 7) and P2 to XA too. B: X on P2 (recorded), then W: P1 is not recorded and differs.
        'page-cross': (c('x0', d + 0x3ffe) + save('r8') + cr3('tb') + c('x1', d + 0x4100) + save('r9') + c('x2', d + 0x3ffe) + save('r10')
                       + cr3('ta') + c('x3', d + 0x3ffe) + save('r12')),
        # PGE on, V global and one frame in A and B: Y found on the global record across the CR3 load; V -> F2 in B with no INVLPG and a
        # global flush: Y runs F2's bytes. PGE off, V with G set: A: Z; B (V -> F2): Z runs F2's bytes.
        'page-global': (pge(True) + cr3('ta') + c('g0', d) + save('r8') + cr3('tb') + c('g1', d + PY) + save('r9')
                        + put(d + F2, P.LEAF | G, 1) + pge(False) + pge(True) + c('g2', d + PY) + save('r10')
                        + pge(False) + cr3('ta') + c('g3', d + PZ) + save('r12') + cr3('tb') + c('g4', d + PZ) + save('r14')),
        # SMEP on throughout, one epoch. X on V runs at CPL 3 (user record); at CPL 0 a fetch of V + PY must #PF (r14 = 0x11); Z on S runs at
        # CPL 0 (supervisor record); then the logging IDT is back and a CPL-3 fetch of S must #PF: the run stops (`guest_fault`).
        'page-user': (sidt('sidt') + adv_idt(d) + cr4('bts', 20) + c3('u0', d + PGX) + save('r8') + '    xor eax, eax\n' + c('u1', d + PY)
                      + save('r9') + c('u2', d + STUB['S']) + save('r10') + '    jmp .skip\n' + TO_R13 + '.skip:\n' + sidt('lidt')
                      + c3('u3', d + STUB['S'] + PY)),
        # CPL 3: X on V runs; at CPL 0 V -> F2 and INVLPG: Y on V runs F2's bytes at CPL 3. Then V not present, a supervisor load faults, the
        # handler maps F1 again (no INVLPG): Z on V runs F1's bytes at CPL 3 (the #PF cleared the user record).
        'page-user-invlpg': (adv_idt(d) + '    xor edi, edi\n' + c3('i0', d + PGX) + save('r8') + put(d + F2) + inv(d) + c3('i1', d + PY) + save('r9')
                             + put(d + F1, P.LEAF & ~1) + f'    mov rsi, [{d:#x}]\n' + c3('i2', d + PZ) + save('r10') + '    jmp .end\n.h:\n'
                             + put(d + F1) + '    inc rdi\n    add rsp, 8\n    iretq\n.end:\n'),
        # One epoch: X on V runs (the frame marked); the frame written (X dies); Y placed on V (from the record: the mark again); written again.
        'page-mark': (c('m0', d + PGX) + save('r8') + f'    mov byte [{d + F1 + 1:#x}], 0x31\n' + c('m1', d + PY) + save('r9')
                      + f'    mov byte [{d + F1 + PY + 1:#x}], 0x41\n' + c('m2', d + PY) + save('r10')),
        # Under `--page-currency check`: LP a 2 MiB page, X runs (2 MiB record); the PDE replaced by a page table of 4 KiB pages of the same
        # frames with no INVLPG; Y placed on LP: the record (a large leaf) and the walk (a 4 KiB leaf) differ in flags: one disagreement.
        'page-size-check': (c('s0', LP + LX) + save('r8') + pde((P.SYS_T(i, 0) + 0x6000) | 0x27) + c('s1', LP + LX + 0x100) + save('r9')),
        # K blocks on V in a fresh epoch, 0x20 apart: one walk and K - 1 record hits (run at K and 2K rounds: the counts' difference).
        'page-counts': (cr3('tb') + f'    xor r8d, r8d\n    xor ecx, ecx\n.l:\n    mov rax, {d:#x}\n    mov rdx, rcx\n    shl rdx, 5\n    add rax, rdx\n'
                        f'    lea r13, [rel .cl]\n    jmp rax\n.cl:\n    add r8, rax\n    inc ecx\n    cmp ecx, {k}\n    jb .l\n' + cr3('ta')),
        'guard-local': (c3('l0', d + PY) + save('r8') + c3('l1', d + PZ) + save('r9') + c3('l2', d + GS) + save('r10')
                        + cr3('tb') + c3('l3', d + GS) + save('r14') + cr3('ta') + c3('l4', d + GS) + save('r15')),
        'guard-cr3': (c3('a0', d + GS) + save('r8') + c3('a1', d + GS) + save('r9') + cr3('tb') + c3('a2', d + GS) + save('r10')
                      + c3('a3', d + GS) + save('r14') + cr3('ta') + c3('a4', d + GS) + save('r15') + c3('a5', d + GS) + save('rsi')),
        'guard-invlpg': (c3('b0', d + GS) + save('r8') + c3('b1', d + GS) + save('r9') + put(d + F2) + inv(d) + c3('b2', d + GS)
                         + save('r10') + c3('b3', d + GS) + save('r14') + put(d + F1) + inv(d) + c3('b4', d + GS) + save('r15')),
        'guard-flags': ('    mov ecx, 1\n    mov edx, 2\n' + c3('f0', d + GS) + save('r8') + c3('f1', d + GS) + save('r9') + cr3('tb')
                        + c3('f2', d + GS) + save('r10') + '    mov ecx, 2\n' + c3('f3', d + GS) + save('r14')
                        + '    mov ecx, 0x80000000\n    mov edx, 1\n' + c3('f4', d + GS) + save('r15') + cr3('ta')),
        # Step 1d / D3: pre-PGE source `GS` (never revisited after `pge(True)`) and post-PGE source `GS2` into global `V + PY`.
        'link-two-forms': (c('t0', d + GS) + save('r8') + pge(True) + c('t1', d + GS2) + save('r9')
                           + c('t2', d + GS2) + save('r10') + pge(False)),
        'alias-remap': (cr3('ta') + c('ar0', d + GS) + c('ar1', d + GS) + save('r8')
                        + put(d + F2) + inv(d) + c('ar2', d + GS) + save('r9')
                        + put(d + F1) + inv(d) + c('ar3', d + GS) + c('ar4', d + GS) + save('r10')
                        + cr3('tb') + c('ar5', d + GS) + save('r12') + cr3('ta')),
        'guard-hits': (f'    mov r14d, {k}\n    xor r8d, r8d\n.gl:\n' + c3('h0', d + GS) + '    add r8, rax\n    dec r14\n    jnz .gl\n'),
        'guard-kill': (c3('k0', d + GS) + save('r8') + c3('k1', d + GS) + save('r9') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x13\n'
                       + c3('k2', d + GS) + save('r10') + flush_text(d) + c3('k3', d + GS) + save('r14')),
        'low-cr3': (adv_idt(d) + c3('lc_pre', d + GS3)
                    + f'    mov ecx, 8\n.wu:\n    mov rax, {{ta:#x}}\n    mov cr3, rax\n    dec ecx\n    jnz .wu\n'
                    + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov rcx, rax\n    add rcx, 420000000\n'
                    '.lw:\n    pause\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, rcx\n    jb .lw\n'
                    + c3('lc0', d + GS) + save('r8') + c3('lc1', d + GS) + save('r9')
                    + c3('lc1b', d + PY)
                    + cr3('tb') + c3('lc2', d + PY) + save('r10') + c3('lc2b', d + GS) + '    add r10, rax\n'
                    + cr3('ta') + c3('lc3', d + GS) + save('rbp')
                    + c3('lc3b', d + PY) + c3('lc3c', d + PY)
                    + put(d + F2) + inv(d) + c3('lc4', d + PY) + save('r14') + c3('lc4b', d + GS) + '    add r14, rax\n'
                    + put(d + F1) + inv(d) + c3('lc5', d + GS) + save('r15')
                    + c3('lc5b', d + PY)
                    + put(d + F1, P.LEAF & ~1) + f'    mov rax, [{d:#x}]\n'
                    + c3('lcpf1', d + PY) + '    add r15, rax\n' + c3('lcpf2', d + GS) + '    add r15, rax\n'
                    + put(d + F1) + inv(d)
                    + c3('lc6', d + GS2) + save('rsi')
                    + f'    mov byte [{d + F1 + PZ + 1:#x}], 0x23\n'
                    + c3('lc7', d + GS2) + save('rdi')
                    + c3('lc7b', d + GS)
                    + f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov [{d + P.SAVE + 8:#x}], rax\n'
                    + f'    mov ecx, 48\n.bu:\n    mov rax, {{ta:#x}}\n    mov cr3, rax\n    dec ecx\n    jnz .bu\n'
                    + c3('lc8', d + GS) + '    add r8, rax\n' + c3('lc9', d + GS) + '    add r9, rax\n'
                    + c3('lc10', d + GS2) + '    add rdi, rax\n' + c3('lc11', d + GS2)
                    + f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, [{d + P.SAVE + 8:#x}]\n'
                    + '    xor ebx, ebx\n    cmp rax, 50000000\n    jae .late\n    mov ebx, 1\n.late:\n'
                    + f'    jmp .end\n.h:\n    mov rax, {(d + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n    add rsp, 8\n    iretq\n.end:\n'),
        # The fast miss path: K rounds of A, B, C (one L1 set of three RIPs: each call misses into a current block).
        'miss-counts': f'    mov ecx, {k}\n.r:\n' + add('a', A, 'r8') + add('b', B, 'r9') + add('c', C, 'r10') + '    dec ecx\n    jnz .r\n',
        # A CPUID decode (kept, never in L1) reached by a computed jump each round: always a miss, always declined (`system`).
        'miss-system': f'    mov r14d, {k}\n.r:\n    xor eax, eax\n' + add('s', B - 2, 'r8') + '    dec r14d\n    jnz .r\n',
        # TF set by POPF after the warm-up: the stepped jump to the evicted A traps at A, after A's first instruction and at the return label.
        'miss-step': (db_idt + c('w0', A) + c('w1', B) + c('w2', C) + '    pushfq\n    or qword [rsp], 0x100\n    popfq\n    lea r13, [rel .m1]\n'
                      f'    mov rax, {A:#x}\n    jmp rax\n.m1:\n'
                      + hdb(f'    cmp rdi, {LOG_END(d):#x}\n    jb .k\n    and qword [rsp+24], -0x101\n.k:\n')),
        # DR0 an instruction breakpoint at A, armed throughout: each of two runs of A takes the #DB before its first instruction.
        'miss-dr7': (db_idt + f'    mov rax, {A:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n' + c('d0', A) + save('r8') + c('d1', A)
                     + save('r9') + '    xor eax, eax\n    mov dr7, rax\n' + hdb('    or qword [rsp+24], 0x10000\n')),
        # An event posted with IF clear (the hooked nop), then `sti; jmp` to the evicted A: the boundary after the jump is at the miss, where
        # the interrupt is taken before A's first instruction (r14 = the handler's saved RIP = A). Declined (`event`); a fast path that
        # misses the event (or reads IF from the stale record) enters A and delivers it later.
        'miss-event': (f'    lea rdx, [rel .h30]\n    mov rdi, {d + MIDT:#x}\n    mov ecx, 256\n.f:\n    mov [rdi], dx\n    mov word [rdi+2], 8\n    mov word [rdi+4], 0x8e00\n'
                       '    mov rax, rdx\n    shr rax, 16\n    mov [rdi+6], ax\n    shr rax, 16\n    mov [rdi+8], eax\n    mov dword [rdi+12], 0\n    add rdi, 16\n'
                       f'    dec ecx\n    jnz .f\n    mov word [{d + 0x7020:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n    mov [{d + 0x7022:#x}], rax\n'
                       f'    lidt [{d + 0x7020:#x}]\n' + '    xor r14d, r14d\n    mov ecx, 0x1b\n    mov eax, ' + hex(0xfee00d00 if i == 0 else 0xfee00c00) + '\n    xor edx, edx\n    wrmsr\n    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n' + c('e0', A) + c('e1', B) + c('e2', C) + '    cli\n    lea r12, [rel .p]\n'
                       f'    mov rax, {d + PN:#x}\n    jmp rax\n.p:\n    lea r13, [rel .m]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.m:\n    cli\n'
                       + '    jmp .end\n.h30:\n    push rax\n    push rcx\n    push rdx\n    mov r14, [rsp+24]\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.end:\n'),
        'hold-io': hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + hold_signal + c('h3', A) + save('r8'),
        'hold-pending': hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + hold_signal + c('h3', A) + save('r8'),
        # IF clear and the record's IF 0 (a fresh block after CLI is entered by the resident), then an inline STI (the page's IF 1) and the
        # jump to the evicted A: the event posted at the point is taken before A's first instruction (r14 = the handler's frame RIP).
        'hold-event': hold_apic + hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + '    cli\n' + c('h3', pg['D']) + hold_signal + hold_jump,
        'hold-lapic': (hold_apic + hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + '    cli\n' + c('h3', pg['D'])
                       + '    mov ecx, 0x83e\n    mov eax, 0xb\n    xor edx, edx\n    wrmsr\n    mov ecx, 0x832\n    mov eax, 0x31\n    wrmsr\n'
                       '    mov ecx, 0x838\n    mov eax, 480000\n    wrmsr\n' + hold_signal + hold_jump),
        # `jmp [rax]` through a UC page (PWT | PCD) runs as a step, whose computed exit is the miss at the evicted A with the UC shadow
        # still mapped (declined: `uncached`; a fast path that took it would skip `uncached_end`'s barrier).
        'miss-uc': (c('u0', A) + c('u1', B) + c('u2', C) + f'    lea r13, [rel .uc]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX:#x}\n    jmp rdx\n.uc:\n    mov r8, rax\n'
                    + c('u3', B) + c('u4', C) + f'    lea r13, [rel .uc2]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX:#x}\n    jmp rdx\n.uc2:\n    mov r9, rax\n'
                    + f'    lea r13, [rel .uc3]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX2:#x}\n    jmp rdx\n.uc3:\n'),
        # MOV SS then STI, each immediately before the computed exit into the evicted A.
        'miss-boundary': (c('b0', A) + c('b1', B) + c('b2', C) + f'    lea r13, [rel .b3]\n    mov rax, {A:#x}\n    mov bx, ss\n    mov ss, bx\n    jmp rax\n.b3:\n    mov r8, rax\n'
                          + c('b4', B) + c('b5', C) + f'    lea r13, [rel .b6]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.b6:\n    cli\n    mov r9, rax\n'),
        # CPL 3 with CR0.AM and RFLAGS.AC: A, B, C warm (A evicted), then A, whose first instruction is a misaligned load: #AC (the stop).
        'fa-ro': c3('r0', d + FAUC),
        'miss-ac': ('    mov rax, cr0\n    bts rax, 18\n    mov cr0, rax\n    pushfq\n    or qword [rsp], 0x40000\n    popfq\n'
                    f'    mov r15, {d + 0x7100:#x}\n' + c3('a0', A) + c3('a1', B) + c3('a2', C) + f'    mov r15, {d + 0x7101:#x}\n' + c3('a3', A)),
        'pf-global-remap': (adv_idt(d) + pge(True) + c('pg0', d) + save('r8')
                            + f'    mov rax, {(d + F1) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                            + f'    mov rax, [{d:#x}]\n' + c('pg1', d) + save('r9')
                            + c('pg2', d + 0x3ffe) + save('r10')
                            + f'    mov rax, {(d + XA) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d + 0x4000):#x}], rax\n'
                            + f'    mov rax, [{d + 0x4000:#x}]\n' + c('pg3', d + 0x3ffe) + save('r12')
                            + pge(False) + '    jmp .end\n.h:\n    push rax\n    push rcx\n    mov rax, cr2\n'
                            + f'    mov rcx, {d:#x}\n    cmp rax, rcx\n    jne .second\n'
                            + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n    jmp .done\n.second:\n'
                            + f'    mov rax, {(d + XB) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x4000):#x}], rax\n.done:\n'
                            + '    inc r14\n    pop rcx\n    pop rax\n    add rsp, 8\n    iretq\n.end:\n'),
        'pge-slot-ctx': ('    xor edx, edx\n' + c('ps0', d + GS) + save('r8')
                         + pge(True) + c('ps1', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + pge(False) + c('ps2', d + 0x6000) + save('r14')
                         + f'    mov rax, {(d + F1) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n' + inv(d + 0x6000)
                         + c('ps3', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + cr3('ta') + c('ps4', d + 0x6000) + save('r10')
                         + '    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n    xor edx, edx\n' + c('ps5', d + PY) + '    clts\n'
                         + '    mov edx, 1\n' + c('ps6', d + GS) + save('r9')
                         + pge(True)
                         + f'    mov rax, {(d + F1) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n' + inv(d + 0x6000)
                         + c('ps7', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + cr3('ta') + c('ps8', d + 0x6000) + save('r12') + pge(False)),
        'dual-smc': (c('ds0', RV1 + RX) + save('r8') + c('ds1', RV3 + RX) + save('r9')
                     + f'    mov byte [{d + XA:#x}], 2\n' + c('ds2', RV3 + RX) + save('r10') + c('ds3', RV1 + RX) + save('rbp')
                     + f'    mov byte [{d + F3 + 0xfff:#x}], 5\n' + c('ds4', RV3 + RX) + save('r14') + c('ds5', RV1 + RX) + save('r15')
                     + c3('ds6', d + GS) + save('rsi') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x15\n' + c3('ds7', d + GS) + save('rdi')),
        'smp-l1': {
            0: (pge(True) + c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + cr3('ta') + c('sl1', d) + save('r9') + inv(d) + c('sl2', d) + save('r10') + pge(False)),
            1: (c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n'
                + cr3('ta') + c('sl1', d) + save('r9')
                + f'    mov rax, {(P.SYS_D(0) + F1) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n'
                + inv(d) + c('sl2', d) + save('r10')),
            2: (c('sl0', LP + LX) + save('r8') + pde(LF2 | 0x80 | P.LEAF) + inv(LP + 0x5000)
                + c('sl1', LP + LX) + save('r9') + '    mov r10, r9\n'),
            3: (adv_idt(d) + '    xor r10d, r10d\n' + pge(True) + c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F1) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + f'    mov rax, [{d:#x}]\n' + c('sl1', d) + save('r9') + pge(False)
                + f'    jmp .end\n.h:\n    mov rax, {(P.SYS_D(0) + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + '    inc r10\n    add rsp, 8\n    iretq\n.end:\n'),
        }[i % 4],
    }


HOLD_HANDLER = ('.h30:\n    push rax\n    push rcx\n    push rdx\n    mov r14, [rsp+24]\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
                '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n')


def chunk_memory(name, i, n):
    """The pages the chunk-1 programs add for CPU i (beyond `program`'s and `l1_memory`'s)."""
    d = P.SYS_D(i)
    mem = lambda at, data, **kw: dict({'addr': f'0x{at:x}', 'data': data.hex()}, **kw)
    code = lambda at, k: mem(at, CODE(k), capture=False)
    out = []
    if name in ('page-global', 'page-user', 'page-user-invlpg', 'page-mark', 'low-cr3'):
        out += [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12), code(d + F1 + PZ, 0x21), code(d + F2 + PZ, 0x22)]
    if name == 'page-cross':
        out += [mem(d + PCX + 0xffe, b'\xb8\x07', capture=False), code(d + XA + 0x100, 0x11)]
    if name == 'page-size-check':
        t = P.SYS_T(i, 0)
        out += links_memory('invlpg-large', i, n) + ([code(LF1 + LX + 0x100, 0x11)] if i == 0 else [])
        out += [mem(t + 0x6000, b''.join(((LF1 + (o << 12)) | P.LEAF).to_bytes(8, 'little') for o in range(512)), capture=False)]
    if name == 'page-counts':
        out += [mem(d + F2 + 0x20 * j, P.asm(f'mov eax, {j}\njmp r13'), capture=False) for j in range(PCN)]
    if name == 'link-two-forms':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + GS2, P.asm(f'org {d + GS2:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11)]
    if name in GUARD:
        jump = P.asm(f'org {d + GS:#x}\n' + ('cmp ecx, edx\n' if name == 'guard-flags' else '') + f'jmp {d + PY:#x}')
        out += [mem(d + GS, jump, capture=False)]
        out += ([mem(d + f + PY, GUARD_FLAGS, capture=False) for f in (F1, F2)] if name == 'guard-flags'
                else [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12)])
        if name == 'guard-local':
            out += [mem(d + F1 + PZ, P.asm(f'org {d + PZ:#x}\njmp {d + PY:#x}'), capture=False),
                    code(d + F2 + PZ, 0x12)]
    if name == 'alias-remap':
        out += [mem(d + F1, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12)]
    if name in LOW_CR3:
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + GS2, P.asm(f'org {d + GS2:#x}\njmp {d + PZ:#x}'), capture=False),
                mem(d + GS3, P.asm(f'org {d + GS3:#x}\njmp {d + PY:#x}'), capture=False),
                dict(P.zero(d + P.SAVE + 8, 8), capture=False)]
    if name in STUB_PROGRAMS:
        out += [mem(d + STUB['enter'], b'\x90', capture=False), mem(d + STUB['user'], b'\xff\xe3', capture=False), mem(d + STUB['exit'], b'\x90', capture=False),
                mem(d + STUB['back'], b'\x41\xff\xe4', capture=False), mem(d + STUB['S'], CODE(0x21), capture=False), mem(d + STUB['S'] + PY, CODE(0x22), capture=False)]
    if name in ('page-user', 'page-user-invlpg', 'low-cr3', 'smp-l1'):
        out += [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name == 'pf-global-remap':
        out += [dict(P.zero(d + IDT, 0xffe), capture=False)]
    if name == 'pge-slot-ctx':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + F1 + PY, P.asm(f'org {d + PY:#x}\ntest edx, edx\njz .done\njmp {d + 0x5000:#x}\n.done:\nmov eax, 0x11\njmp r13'), capture=False),
                code(d + 0x5000, 0x22)]
    if name == 'dual-smc':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11)]
    if name == 'smp-l1':
        out += links_memory('invlpg-large', i, n)
    if name in ('miss-step', 'miss-dr7', 'miss-event', 'hold-event', 'hold-lapic'):
        out += [dict(P.zero(d + MIDT, 0x1000), capture=False)]
    if name == 'miss-event':
        out += [mem(d + PN, b'\x90\x41\xff\xe4', capture=False)]
    if name in ('miss-step', 'miss-dr7'):
        out += [P.zero(d + LOGP, 0x40)]
    if name == 'miss-uc':
        out += [mem(d + UCX, b'\xff\x20', capture=False), mem(d + UCX2, b'\x48\x8b\x18\x41\xff\xe5', capture=False), mem(d + UCP, l1_pages(i)['A'].to_bytes(8, 'little'), capture=False)]
    if name == 'miss-ac':
        out += [mem(l1_pages(i)['FA'], P.asm('mov eax, [r15]\nmov eax, 1\njmp r13'), capture=False)]
    if name == 'fa-ro':
        out += [mem(d + FAUC, P.asm(f'mov rbx, {d + FARW:#x}\nmov rax, [rbx]\nmov [rbx], rax\nmov rbx, {d + FARO:#x}\nmov rax, [rbx]\nmov [rbx], rax\njmp r13'),
                    capture=False), dict(P.zero(d + FARW, 0x1000), capture=False), dict(P.zero(d + FARO, 0x1000), capture=False)]
    return out


def chunk_tables(name, i):
    """(table A overrides, table B overrides) of the chunk-1 programs for CPU i."""
    d = P.SYS_D(i)
    a, b = {}, {}
    if name == 'page-global':
        a[d] = b[d] = (d + F1) | P.LEAF | G
    if name == 'page-cross':
        b[d + 0x3000], b[d + 0x4000] = (d + PCX) | P.LEAF, (d + XA) | P.LEAF
    if name == 'miss-uc':
        a[d + UCP] = ((d + UCP) | P.LEAF) | 0x18
    if name in STUB_PROGRAMS:
        a.update({d + x: ((d + x) | P.LEAF) & ~US for x in (0x9000, STUB['back'], STUB['S'])})
    if name == 'alias-remap':
        a[d], a[d + GS] = (d + F1) | P.LEAF, (d + F1) | P.LEAF
        b[d], b[d + GS] = (d + F2) | P.LEAF, (d + F1) | P.LEAF
    if name == 'fa-ro':
        a[d + FARO] = ((d + FARO) | P.LEAF) & ~2
    if name == 'pf-global-remap':
        a[d] = (d + F1) | P.LEAF | G
        a[d + 0x4000] = (d + XA) | P.LEAF | G
    if name == 'pge-slot-ctx':
        a[d + 0x6000] = (d + F1) | P.LEAF | G
    if name == 'smp-l1':
        if i % 4 == 0:
            a[d] = (P.SYS_D(0) + F1) | P.LEAF | G
        elif i % 4 in (1, 3):
            a[d] = (P.SYS_D(0) + F1) | P.LEAF | (G if i % 4 == 3 else 0)
    return a, b


# Natemu-only values (QEMU cannot switch CPL, and the record's answers are natemu's): the registers each program ends with.
CHUNK_VALUES = {
    'page-global': {'r8': {1}, 'r9': {0x11}, 'r10': {0x12}, 'r12': {0x21}, 'r14': {0x22}},
    'page-user': lambda i, k: {'r8': {1}, 'r9': {P.SYS_D(i) + PY}, 'r10': {0x21}, 'r14': {0x11}},   # (r9: the faulted call leaves its target in rax)
    'page-user-invlpg': {'r8': {1}, 'r9': {0x12}, 'r10': {0x21}, 'rdi': {1}},
    'link-two-forms': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x11}},
    'alias-remap': {'r8': {0x11}, 'r9': {0x12}, 'r10': {0x11}, 'r12': {0x12}},
    'guard-local': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x11}, 'r14': {0x12}, 'r15': {0x11}},
    'guard-cr3': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x12}, 'r14': {0x12}, 'r15': {0x11}, 'rsi': {0x11}},
    'guard-invlpg': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x12}, 'r14': {0x12}, 'r15': {0x11}},
    'guard-flags': {'r8': {0x81}, 'r9': {0x81}, 'r10': {0x81}, 'r14': {0x40}, 'r15': {0x800}},
    'guard-hits': lambda i, k: {'r8': {0x11 * k}},
    'guard-kill': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x13}, 'r14': {0x13}},
    'low-cr3': {'r8': {0x22}, 'r9': {0x22}, 'r10': {0x24}, 'rbp': {0x11}, 'r14': {0x24}, 'r15': {0x35}, 'rsi': {0x21}, 'rdi': {0x46}},
    'page-mark': {'r8': {1}, 'r9': {0x11}, 'r10': {0x41}},
    'page-size-check': {'r8': {1}, 'r9': {0x11}},
    'page-counts': lambda i, k: {'r8': {sum(range(k))}},
    'miss-system': lambda i, k: {'r8': {2 * k}},
    'miss-ac': {},
    'fa-ro': {},
    'hold-io': {'r8': {1}},
    'hold-pending': {'r8': {0x31}},
    'hold-event': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'hold-lapic': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'miss-uc': {'r8': {1}, 'r9': {1}},
    'miss-event': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'pf-global-remap': {'r8': {1}, 'r9': {2}, 'r10': {0x100}, 'r12': {0x200}, 'r14': {2}},
    'pge-slot-ctx': {'r8': {0x11}, 'r9': {0x22}, 'r10': {2}, 'r12': {1}, 'r14': {2}},
    'dual-smc': {'r8': {0x100}, 'r9': {0x100}, 'r10': {0x200}, 'rbp': {0x200}, 'r14': {0x205}, 'r15': {0x205}, 'rsi': {0x11}, 'rdi': {0x15}},
    'smp-l1': lambda i, k: {0: {'r8': {1}, 'r9': {1}, 'r10': {2}}, 1: {'r8': {1}, 'r9': {2}, 'r10': {1}}, 2: {'r8': {1}, 'r9': {2}, 'r10': {2}}, 3: {'r8': {1}, 'r9': {2}, 'r10': {1}}}[i % 4],
}
# `page-check-keep` under the record: Y and Z are placed from F1's record. (`PAGE_VALUES` are the study resident's, where the walk answers.)
PAGE_VALUES_ON = {'page-check-keep': {'r8': {1}, 'r9': {0x11}, 'r10': {0x21}}}
# The page-currency mode a program always runs under (`--page-currency`): `local-gpa` asserts a link rule the record, legally, would answer
# differently; the two check programs count differences. PAGE_FORCED_COUNTS: the disagreements they must show (k1.page.disagree).
PAGE_FORCED = {'local-gpa': 'off', 'relink-stale': 'off', 'pic-global-nonpoison': 'off', 'page-check-keep': 'check', 'page-size-check': 'check'}
PAGE_FORCED_COUNTS = {'page-check-keep': 2, 'page-size-check': 1}
# Under the default mode: least walks / hits / split_2m (k1.page) a program must show.
PAGE_ON_COUNTS = {'page-share': {'hits': 2}, 'page-global': {'hits': 1}, 'page-large-edge': {'split_2m': 1}, 'page-cross': {'hits': 1},
                  'page-mark': {'hits': 1}}
# Further runs under another mode: (program, mode, disagreements, whether it is an adversarial program).
PAGE_MODE_RUNS = (('local-gpa', 'check', 1), ('pf-fetch', 'check', 1), ('self-invlpg', 'check', 1), ('self-pge', 'check', 3), ('mixed-g1', 'check', 1))
# The fast miss path's counts (k1.fast_miss) in a default run: taken at least; declined by reason at least; taken exactly none.
FAST_TAKEN = {'miss-counts': 1, 'miss-pic': 2, 'miss-ac': 1}
FAST_DECLINED = {'hold-io': ('io', 1), 'hold-pending': ('pending', 1), 'hold-event': ('event', 1), 'hold-lapic': ('lapic', 1), 'miss-uc': ('uncached', 1), 'miss-event': ('event', 1), 'miss-system': ('system', 1), 'miss-step': ('debug', 1), 'miss-dr7': ('debug', 1)}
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
EXPECT_FAULT = {'page-user': 14, 'miss-ac': 17, 'fa-ro': 14}
# ... and, where the program says, the faulting address (fault[1], an offset from the CPU's d) and the error code (fault[2]).
EXPECT_FAULT_AT = {'fa-ro': (FARO, 7)}
# ---- Relink on revalidation (docs/restructure/relink-plan.md section 5; natemu only) ------------------------------------------
# V (d) maps F1 (`mov eax, 1; jmp r13`) in table A and F2 (`mov eax, 2`) in B. Jump sites are blocks of one `jmp V` each on pages
# above the other programs' (d + 0x9000, 0xa000 ...; the default pages 0x5000, 0x6000 and 0x8000 hold TAIL code): every link from a
# site into V's block is non-local (V's page is not the site's), so a CR3 load suspends it and the next revalidation of V's block
# relinks it. Each program ends in a guest #PF (a load from a page no table maps) before the body's restore, so its last state
# (records still suspended, or live) is what the host's link check sees; `cr3-relink` ends normally after a flush.
# `relink-rot0` ... `relink-rot3` (the local segment's rotation): `relink-many` with one local site S, after RROT one-shot links from other pages
# into a non-global block Z, each of which rotates the local segment by one (an insert moves its first record to its end). Round 2's walk then
# meets S, with a suspended record before it on V's list, as the first, the last ... record of the local segment in turn. S at the local
# segment's last place is where a record move that goes through `remove` then `insert` leaves the cursor on a slot another target's record
# takes (the TLB segment is not empty: G1 -> W).
RELINK_ROT = ('relink-rot0', 'relink-rot1', 'relink-rot2', 'relink-rot3')
RELINK_PROGRAMS = ('cr3-relink', 'relink-smc', 'relink-dead-source', 'relink-stale', 'relink-held', 'relink-global', 'relink-many', 'relink-reclaim', 'relink-invlpg', 'relink-global-many', *RELINK_ROT)
RJ1, RJ2, RW, RG1, RS = 0x9000, 0xa000, 0xb000, 0xc000, 0x100   # site pages, W (global target), G1's page; S on V's page
RZ, RZS = 0xd000, 0xe000                                      # `relink-global-many`: Z (non-global, `mov eax, 7`) and its two sites
RNS, RSEP = 6, 2                                              # `relink-many`: local jump sites S, one after every RSEP sites
RM = 15                                                         # `relink-many`'s sites: RM / 2 on each of RJ1's and RJ2's pages
RSITE = lambda d, k: d + (RJ1 if k % 2 == 0 else RJ2) + 0x100 * (k // 2)
# `relink-reclaim` (test link capacity 4096, as `link-full`'s smaller one): RR sites, 8 bytes apart from d + RJ1 (`jmp V`), in A and in B:
# more links than fit while the first space's are suspended, so a reclaim drops suspended records (and their outbound entries).
RR, RR_CAP = 2500, 4096
RFAULT = 0x7fff0000                                              # no table maps it: the end's #PF
RELINK_END = f'    mov rax, [{RFAULT:#x}]\n'


def relink_bodies(k, i, n):
    d = P.SYS_D(i)
    cr3 = lambda t: f'    mov rax, {P.SYS_T(i, t):#x}\n    mov cr3, rax\n'
    put = lambda frame, bits=P.LEAF: f'    mov rax, {frame | bits:#x}\n    mov [{P.sys_leaf(i, 0, d):#x}], rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    tag = iter(range(10_000))
    run = lambda at, reg: call(f'q{next(tag)}', f'{at:#x}') + f'    add {reg}, rax\n'
    set_ = lambda at, reg: call(f'q{next(tag)}', f'{at:#x}') + f'    mov {reg}, rax\n'
    both = lambda reg: run(d + RJ1, reg) + run(d + RJ2, reg)
    # RM sites, with RNS S (local jumps on V's page) between them in A only: their records are the first walk's live records in the middle of V's
    # inbound list, and some are first of the local segment when the cursor is on them (a cursor on such a record must survive the move of the
    # record before it: a record move that shifts the first record of a later segment would leave it stale).
    sites_and_s = lambda reg, s_reg, ns=RNS, sep=RSEP: ''.join(
        run(RSITE(d, j), reg) + (run(d + RS + 0x40 * (j // sep), s_reg) if s_reg and j % sep == sep - 1 and j // sep < ns else '') for j in range(RM))
    # `relink-rotF`: round 1, F one-shot links into Z from other pages (in B: Z is the same frame in both spaces), then the rounds 2 .. K.
    def rot(f):
        a_round = lambda: cr3(0) + sites_and_s('r8', 'r12', 1, 8) + cr3(1) + sites_and_s('r9', None) + run(d + RG1, 'r10')   # (fresh call labels each time)
        return (pge(True) + set_(d + RG1, 'r11') + '    xor r10d, r10d\n' + a_round() + ''.join(run(d + RZS + 0x100 * q, 'rsi') for q in range(f))
                + f'    mov ecx, {k - 1}\n.l:\n' + a_round() + '    dec ecx\n    jnz .l\n' + RELINK_END)
    rr_loop = lambda reg: (f'    mov rbx, {d + RJ1:#x}\n    mov ecx, {RR}\n.r{reg}:\n    lea r13, [rel .e{reg}]\n    jmp rbx\n.e{reg}:\n    add {reg}, rax\n'
                           '    add rbx, 8\n    dec ecx\n    jnz .r' + reg + '\n')
    rounds = lambda body: f'    mov ecx, {k}\n.l:\n' + body + '    dec ecx\n    jnz .l\n'
    upto_y2 = cr3(0) + set_(d + RJ1, 'r8') + cr3(1) + set_(d + RJ1, 'r9') + cr3(0) + put(d + F2) + set_(d + RJ1, 'r10')
    return {
        # K rounds of A (both sites), B (both sites): the first site's trap in each space revalidates V's block and relinks the other's
        # record, so a round costs two linker entries, not four; then a flush (DR7) with records suspended.
        'cr3-relink': rounds(cr3(0) + both('r8') + cr3(1) + both('r9')) + flush_text(d),
        # F1 (A's V) written while B is loaded: its block dies with its suspended records; back in A both sites run the new bytes.
        'relink-smc': (cr3(0) + both('r8') + cr3(1) + both('r9') + f'    mov byte [{d + F1 + 1:#x}], 3\n' + cr3(0) + set_(d + RJ1, 'r10')
                       + set_(d + RJ2, 'r12') + cr3(1) + RELINK_END),
        # J1's page rewritten (`mov ebp, 2`) while B is loaded: its block, with its records, dies; in A J2 reaches V's block (relink) and
        # J1's new block runs; the program ends in B with records suspended.
        'relink-dead-source': (cr3(0) + both('r8') + cr3(1) + both('r9') + f'    mov byte [{d + RJ1 + 1:#x}], 2\n' + cr3(0) + set_(d + RJ2, 'r10')
                               + set_(d + RJ1, 'r12') + cr3(1) + RELINK_END),
        # Y1 (A, F1, global) linked from J and K (`TLB`); global flush (`pge(False)`) suspends both.
        # In B (`F2`, non-global, checked link), J links to Y2 (`!unlinked(J)`). Back in A (`pge(True)`),
        # Y2 is non-current while J -> Y2 stays checked; K reaches V, revalidates Y1 (relinking K -> Y1),
        # and J's suspended record for Y1 is dropped (`relink_dropped >= 1`), not patched over J -> Y2.
        'relink-stale': (pge(True) + cr3(0) + set_(d + RJ1, 'r8') + set_(d + RJ2, 'r12')
                         + pge(False) + cr3(1) + set_(d + RJ1, 'r9')
                         + cr3(0) + pge(True) + set_(d + RJ2, 'r12') + set_(d + RJ1, 'r10') + RELINK_END),
        # The same up to J -> Y2: the end state holds J's suspended record for Y1 and the live one for Y2 (one word).
        'relink-held': upto_y2 + RELINK_END,
        # PGE off: J -> Y (non-global); V's PTE gets G and PGE goes on (a global flush: the link suspended); J again: Y is revalidated global, its
        # record relinked into the TLB segment; a CR3 reload keeps it (a global block stays current).
        'relink-global': (cr3(0) + set_(d + RJ1, 'r8') + put(d + F1, P.LEAF | G) + pge(True) + set_(d + RJ1, 'r9') + cr3(0) + set_(d + RJ1, 'r10') + RELINK_END),
        # A: RR sites link into V's block; B: RR more (A's are suspended: the area fills in B, and the reclaim drops the suspended records first);
        # then every site page written (a byte past each site's `jmp`): the sites die, each undoing its links out by its outbound list, which must
        # name no record the reclaim dropped; the sites run again (new blocks) in B.
        'relink-reclaim': (cr3(0) + rr_loop('r8')
                           + '    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n' + cr3(1) + rr_loop('r9')
                           + ''.join(f'    mov byte [{d + RJ1 + 0x1000 * q + 7:#x}], 0x90\n' for q in range(RR * 8 // 0x1000 + 1))
                           + rr_loop('r10') + '    clts\n' + RELINK_END),
        # An INVLPG of V while B is loaded cuts A's block, which has suspended records: they go with it (no record below the TLB segment stays
        # on a block's list after a cut); back in A the sites link again.
        'relink-invlpg': (cr3(0) + both('r8') + cr3(1) + f'    mov rax, {d:#x}\n    invlpg [rax]\n' + both('r9') + cr3(0) + set_(d + RJ1, 'r10')
                          + set_(d + RJ2, 'r12') + cr3(1) + RELINK_END),
        # V global (G in table A, PGE on), RM sites into it, and two sites into Z (not global). Each round PGE off and on (two global flushes
        # suspend every record), then Z's sites (Z revalidated: its records are live in the CR3 segment), then V's: the walk moves V's
        # suspended records into the TLB segment with the CR3 segment non-empty (the second boundary swap moves a CR3 record).
        'relink-global-many': (pge(True) + rounds(pge(False) + pge(True) + run(d + RZS, 'r9') + run(d + RZS + 0x100, 'r9')
                                                  + ''.join(run(RSITE(d, j), 'r8') for j in range(RM))) + RELINK_END),
        # `cr3-relink` with RM sites into V, while the TLB segment (G1 -> W, W global) and the local one (S -> V, S on V's page, its
        # record in the middle of V's inbound list, first of the local segment) hold records that must not move. Each round: A (half
        # the sites, S, the rest), B (the same), G1.
        'relink-many': (pge(True) + set_(d + RG1, 'r11') + '    xor r10d, r10d\n'
                        + rounds(cr3(0) + sites_and_s('r8', 'r12') + cr3(1) + sites_and_s('r9', None) + run(d + RG1, 'r10'))
                        + RELINK_END),
        **{f'relink-rot{f}': rot(f) for f in range(len(RELINK_ROT))},
    }


def relink_memory(name, i):
    if name not in RELINK_PROGRAMS:
        return []
    d = P.SYS_D(i)
    mem = lambda at, data: {'addr': f'0x{at:x}', 'data': data.hex(), 'capture': False}
    to_v = lambda at: JMP(at, d)
    first = bytes.fromhex('bd01000000') + JMP(d + RJ1 + 5, d) if name == 'relink-dead-source' else to_v(d + RJ1)
    out = [mem(d + RJ1, first), mem(d + RJ2, to_v(d + RJ2))]
    if name == 'relink-reclaim':
        out = [mem(d + RJ1, b''.join(JMP(d + RJ1 + 8 * j, d) + b'\x90\x90\x90' for j in range(RR)))]
    if name == 'relink-global-many':
        out = [mem(RSITE(d, j), to_v(RSITE(d, j))) for j in range(RM)]
        out += [mem(d + RZ, CODE(7))] + [mem(d + RZS + 0x100 * q, JMP(d + RZS + 0x100 * q, d + RZ)) for q in range(2)]
    if name == 'relink-many' or name in RELINK_ROT:
        out = [mem(RSITE(d, j), to_v(RSITE(d, j))) for j in range(RM)]
        # S on V's page in both frames (a local link into V's block); W (global) and G1 (`jmp W`, not global).
        out += [mem(d + F1 + RS + 0x40 * q, JMP(d + RS + 0x40 * q, d)) for q in range(RNS if name == 'relink-many' else 1)]
        out += [mem(d + RW, CODE(9)), mem(d + RG1, JMP(d + RG1, d + RW))]
    if name in RELINK_ROT:
        out += [mem(d + RZ, CODE(7))] + [mem(d + RZS + 0x100 * q, JMP(d + RZS + 0x100 * q, d + RZ)) for q in range(len(RELINK_ROT))]
    return out


def relink_tables(name, i):
    d = P.SYS_D(i)
    if name == 'relink-global-many':
        return {d: (d + F1) | P.LEAF | G}, {}
    if name == 'relink-stale':
        return {d: (d + F1) | P.LEAF | G}, {}
    if name != 'relink-many' and name not in RELINK_ROT:
        return {}, {}
    g = (d + RW) | P.LEAF | G
    return {d + RW: g}, {d + RW: g}


# Per program: (register, allowed values) per CPU, and the resident counters (k1.relink) it must show (least).
RELINK_VALUES = {
    'cr3-relink': lambda i, k: {'r8': {2 * k}, 'r9': {4 * k}},
    'relink-smc': {'r8': {2}, 'r9': {4}, 'r10': {3}, 'r12': {3}},
    'relink-dead-source': {'r8': {2}, 'r9': {4}, 'r10': {1}, 'r12': {1}, 'rbp': {2}},
    'relink-stale': {'r8': {1}, 'r9': {2}, 'r10': {1}, 'r12': {1}},
    'relink-held': {'r8': {1}, 'r9': {2}, 'r10': {2}},
    'relink-global': {'r8': {1}, 'r9': {1}, 'r10': {1}},
    'relink-invlpg': {'r8': {2}, 'r9': {4}, 'r10': {1}, 'r12': {1}},
    'relink-global-many': lambda i, k: {'r8': {RM * k}, 'r9': {14 * k}},
    'relink-reclaim': {'r8': {RR}, 'r9': {2 * RR}, 'r10': {2 * RR}},
    'relink-many': lambda i, k: {'r8': {RM * k}, 'r9': {2 * RM * k}, 'r10': {9 * k}, 'r12': {RNS * k}},
    **{f'relink-rot{f}': (lambda i, k, f=f: {'r8': {RM * k}, 'r9': {2 * RM * k}, 'r10': {9 * k}, 'r12': {k}, 'rsi': {7 * f}}) for f in range(len(RELINK_ROT))},
}
# Step S3 (unconditional D3): suspend/relink are retired, so every relink program runs with zeroed relink/susp counts.
RELINK_LEAST = {
    n: {'relinked': 0, 'suspended': 0, 'links_susp': 0}
    for n in RELINK_PROGRAMS
}
EXPECT_STOP.update({n: ('guest_fault', '') for n in RELINK_PROGRAMS if n != 'cr3-relink'})
EXPECT_FAULT.update({n: 14 for n in RELINK_PROGRAMS if n != 'cr3-relink'})
# Natemu-only programs: (register, allowed values) per CPU; a function of the CPU for `walk`. In `global` the architecture
# allows either frame for r9 and r10 (a kept global entry, or a miss); natemu keeps the block found global (K1), so 1.
EITHER = {
    'no-invlpg': {'r8': {1}, 'r9': {1, 2}, 'r10': {2}},
    'global': {'r8': {1}, 'rbx': {1}, 'r9': {1}, 'r10': {1}, 'r12': {2}, 'rsi': {1}, 'rdi': {1, 2}, 'rbp': {2}},
    'walk': lambda i, k: {'r8': {walk_at(i)[0] | 7}, 'r9': {walk_at(i)[0] | 0x27}, 'r10': {walk_at(i)[0] | 0x27}},
    'pf-remap': {'r8': {1}, 'r14': {1}, 'r9': {2}},
    # K rounds of five runs, one #NM and two #XM, then a last run under A.
    # (Two-way L1: rbp = Q3's three runs (0x300) and its run after the remap (0x400); r11 = Q1 + Q2 + Q3 (0x311) after each of the
    # 8 K + 1 calls under a context.)
    'contexts': lambda i, k: {'r8': {5 * k + 1}, 'r14': {k}, 'r15': {2 * k}, 'r9': {2}, 'r10': {3}, 'r12': {4}, 'rbx': {3}, 'rsi': {0x30}, 'rdi': {0x20},
                              'rbp': {0xd00}, 'r11': {(8 * k + 1) * 0x311}},
    # Perf chunk 8: natemu's choice where the architecture allows either (r9 of `place-global`, `invlpg-page`, `local-gpa`).
    'place-global': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {0x100}, 'rsi': {0x200}, 'rdi': {3}, 'rbp': {1}},
    'invlpg-page': {'r8': {3}, 'r9': {3}, 'r10': {2}},
    'local-gpa': {'r9': {2}, 'r10': {1}},
    'invlpg-large': {'r8': {1}, 'rbx': {0x22}, 'r9': {2}, 'r10': {1}},
    'pf-large': {'r8': {1}, 'r14': {1}, 'r9': {2}},
    **{n: {'r8': {v}, 'r12': {v}, 'r10': {v}, 'r14': {1}, 'r9': {2 * v}} for n in RELIST for v in [0x100 if n in ('pf-relist-cross', 'pf-relist-straddle') else 1]},
    'large-alias': {'r10': {1}, 'r8': {1}, 'r9': {2}},
    'large-reval': {'r8': {1}, 'r10': {1}, 'r9': {2}},
    **{f'large-{m}': {'r8': {m}, 'r9': {2}} for m in LM},
    **{name: reuse_either(name) for name in (*REUSE, 'l1-pic', 'miss-pic', 'indirect-sites', 'pic-global-nonpoison', *POOL, 'probe-share')},
    # CPUID leaves differ from QEMU's: natemu only. Per round (K rounds): A once (and again at the end unless -x), B, and the
    # CPUID's way into B (eax = 2 from B's own code).
    'l1-dup': lambda i, k: {'r8': {k}, 'r9': {2 * k}, 'r10': {2 * k}, 'r12': {k}},
    'l1-dup-x': lambda i, k: {'r8': {k}, 'r9': {2 * k}, 'r10': {2 * k}, 'r12': {2 * k}},
    'link-full': {'r8': {3}, 'r9': {6}, 'r10': {12}, 'r12': {6}},
    'regions': {'r8': {6}, 'r9': {RG_VALUE + 6}},
    'store-pic': {'r8': {RV1}, 'r12': {RV3}},
    'pic-abs-alias': {'r8': {RV1 + 0x2000407}, 'r9': {RV3 + 0x2000407}},
    'regions-guard': lambda i, k: {'r10': {0x12}, 'r14': {k}, 'r9': {RG_VALUE + 3}},
    'regions-low-cr3': {'r8': {0x33}, 'r9': {0x11}, 'r10': {0x11}, 'rbp': {0x11}, 'r14': {2}, 'r15': {0x33}},
    'hint-reset': {'r8': {12}},
    **{n: PAGE_VALUES_ON.get(n, PAGE_VALUES[n]) for n in PAGE_PROGRAMS},
    **{n: CHUNK_VALUES[n] for n in CHUNK_VALUES},
    **RELINK_VALUES,
}


def program(name, n, k):
    out = {'format': 'natemu-smp-v1', 'name': f'k1-{name}@{n}', 'ncpu': n, 'system': True, 'bodies': [], 'cpus': [], 'memory': [], 'params': {}}
    for i in range(n):
        d = P.SYS_D(i)
        a = {d: (d + F1) | P.LEAF | (0x100 if name in ('global', 'place-global', 'local-write', 'page-global', 'pf-relist-global', 'link-two-forms') else 0), d + 0x4000: (d + XA) | P.LEAF}
        if name == 'place-global':
            a[d + 0x3000] = (d + 0x3000) | P.LEAF | G
        if name in ('straddle', 'pf-relist-straddle'):
            a[0x200000] = (d + XA) | P.LEAF
        b = {d: (d + F2) | P.LEAF}
        ca, cb = chunk_tables(name, i)
        ra, rb = relink_tables(name, i)
        a, b = {**a, **ca, **ra}, {**b, **cb, **rb}
        out['bodies'].append(P.body(P.SYS_CODE(i), P.sys_text(i, bodies(k, i, n)[name])))
        out['cpus'].append(dict(P.cpu(i, P.SYS_CODE(i)), cpl=0, **({'switches': [(d + STUB['enter'], 3), (d + STUB['exit'], 0)]} if name in STUB_PROGRAMS else {}),
                                                       **({'posts': [(d + PN, EVENT)], 'quiet': True} if name == 'miss-event' else {})))
        tb = P.sys_tables(i, 1, n, b)
        extra = []
        if name == 'walk':
            # Table B's page directory: region 0 as before, region 1 (0x200000-0x3fffff) through Q (A set: only the leaf's
            # A is clear); Q holds `mov rax, imm64` (imm64 = Q's own leaf PTE, A clear) and `jmp r13`.
            q, pte, _ = walk_at(i)
            base = P.SYS_T(i, 1)
            tb = [r for r in tb if r['addr'] != f'0x{base + 0x2000:x}']
            extra.append({'addr': f'0x{base + 0x2000:x}', 'data': b''.join((t | 0x27).to_bytes(8, 'little') for t in (base + 0x3000, q)).hex()})
            page = bytearray(0x1000)
            page[pte - 2:pte + 11] = b'\x48\xb8' + (q | 7).to_bytes(8, 'little') + P.asm('jmp r13')
            extra.append({'addr': f'0x{q:x}', 'data': page.hex()})
        else:
            extra += [{'addr': f'0x{d + x:x}', 'data': TAIL(k).hex()} for k, x in ((1, XA), (2, XB), (3, XC))]
        if name in ('straddle', 'pf-relist-straddle'):
            extra += [{'addr': f'0x{P.sys_leaf(i, 0, 0x1ff000):x}', 'data': (0x1ff000 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
            extra += [{'addr': '0x1ffffe', 'data': 'b800', 'capture': False}] if i == 0 else []   # shared by every CPU
        if name == 'pf-remap':
            extra += [dict(P.zero(d + IDT, 0x1000), capture=False)]
        if name in RELIST and name != 'pf-relist-large':   # (not over `cross`'s first instruction bytes at d + 0x3ffe)
            extra += [dict(P.zero(d + IDT, 0xffe), capture=False)]
        if name == 'contexts':
            extra += [dict(P.zero(d + IDT, 0x1000), capture=False), {'addr': f'0x{d + CX:x}', 'data': P.asm('addss xmm0, xmm1\nmov eax, 1\njmp r13').hex()},
                      {'addr': f'0x{d + CD:x}', 'data': b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR).hex(), 'capture': False},
                      {'addr': f'0x{d + CW1:x}', 'data': P.asm('mov eax, 2\njmp r13').hex()}, {'addr': f'0x{d + CW2:x}', 'data': P.asm('mov eax, 4\njmp r13').hex()},
                      {'addr': f'0x{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):x}', 'data': (LF1 | 0x80 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
            extra += [{'addr': f'0x{f + at:x}', 'data': P.asm(f'mov eax, {k}\njmp r13').hex()}
                      for f, at, k in ((LF1, CQ1, 1), (LF1, CQ2, 0x10), (LF2, CQ2, 0x20), (LF1, CQ3, 0x300), (LF2, CQ3, 0x400))] if i == 0 else []
        out['memory'] += P.sys_tables(i, 0, n, a) + tb + [
            P.zero(d, 0x1000), {'addr': f'0x{d + F1:x}', 'data': CODE(1).hex()}, {'addr': f'0x{d + F2:x}', 'data': CODE(2).hex()},
            {'addr': f'0x{d + 0x3ffe:x}', 'data': 'b800'}, dict(P.zero(d + P.SAVE, 8), capture=False)] + (extra + links_memory(name, i, n) + (reuse_memory(name, i) if name in REUSE or name in POOL or name in ('l1-pic', 'miss-pic', 'indirect-sites', 'probe-share', 'store-pic', 'pic-abs-alias', 'pic-global-nonpoison', 'dual-smc') else [])
            + (full_memory(i) if name == 'link-full' else []) + (regions_memory(i) if name == 'regions' else []) + (regions_guard_memory(i) if name == 'regions-guard' else []) + (regions_low_cr3_memory(i) if name == 'regions-low-cr3' else []) + (l1_memory(name, i) if name in L1_ALL or name in CHUNK_MISS else []) + chunk_memory(name, i, n) + relink_memory(name, i)
            + (page_memory(name, i) if name in PAGE_PROGRAMS else []))
    return out


# ---- The independent review's adversarial programs (QEMU-compared unless in ADV_EITHER) ----------------------------------
# nx-invlpg/nx-cr3: NX set by a PTE change + INVLPG / + CR3 reload: the next fetch faults (#PF 0x11, CR2 = V); smep: SMEP set
# (a global flush): a supervisor fetch from the user page faults; us-invlpg: V made user + INVLPG under SMEP faults;
# self-invlpg/self-cr3/self-pge: code that remaps its own page then invalidates (INVLPG, CR3 reload, PGE toggle): the next
# round runs from the new frame; xmc-shared: one frame at V in A and V2 in B, rewritten: both run the new bytes;
# mixed-g0/mixed-g1: an instruction crossing between a global and a non-global page: after a CR3 load, the new bytes;
# pf-fetch: a fetch #PF elsewhere on V's page, the handler remaps V without INVLPG: V then runs F2's bytes.
XD, G, US = 1 << 63, 0x100, 4


def adv_idt(d):
    return (f'    lea rax, [rel .h]\n    mov [{d + IDT + 0xe0:#x}], ax\n    mov word [{d + IDT + 0xe2:#x}], 8\n'
            f'    mov word [{d + IDT + 0xe4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 0xe6:#x}], ax\n    shr rax, 16\n'
            f'    mov [{d + IDT + 0xe8:#x}], eax\n    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n'
            f'    mov [{d + IDT + 0x802:#x}], rax\n    lidt [{d + IDT + 0x800:#x}]\n    xor r14d, r14d\n    xor r15d, r15d\n')

# #PF handler that records the error code (r14) and CR2 (r15) and resumes at r13 (the call's return label).
TO_R13 = '.h:\n    pop r14\n    mov r15, cr2\n    mov [rsp], r13\n    iretq\n'


def adv_call(tag, to):
    return f'    lea r13, [rel .c{tag}]\n    mov rax, {to:#x}\n    jmp rax\n.c{tag}:\n'


def adv_setup(i):
    """(body text, A overrides, B overrides, extra memory) per program for CPU i."""
    d = P.SYS_D(i)
    V, F1, F2 = d, d + 0x1000, d + 0x2000
    la = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, val: f'    mov rax, {val:#x}\n    mov [{la(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = lambda t: f'    mov rax, {P.SYS_T(i, t):#x}\n    mov cr3, rax\n'
    cr4 = lambda op, bit: f'    mov rax, cr4\n    {op} rax, {bit}\n    mov cr4, rax\n'
    end = '    jmp .end\n'
    code_mem = lambda va, data: {'addr': f'0x{va:x}', 'data': data.hex()}
    p = {}
    # NX applied by PTE change + INVLPG / + CR3 reload: the next fetch faults (#PF 0x11, CR2 = V).
    for name, flush in (('nx-invlpg', inv(V)), ('nx-cr3', cr3(0))):
        p[name] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF | XD) + flush + adv_call(1, V) + '    mov r9, rax\n'
                   + put(V, F1 | P.LEAF) + inv(V) + adv_call(2, V) + '    mov r10, rax\n' + end + TO_R13 + '.end:\n',
                   {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1))])
    # SMEP on (global flush): a supervisor fetch from the user page V faults; off again: runs.
    p['smep'] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + cr4('bts', 20) + adv_call(1, V) + '    mov r9, rax\n' + cr4('btr', 20)
                 + adv_call(2, V) + '    mov r10, rax\n' + end + TO_R13 + '.end:\n', {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1))])
    # SMEP on, V supervisor: runs; V made user + INVLPG: faults; supervisor again + INVLPG: runs.
    p['us-invlpg'] = (adv_idt(d) + cr4('bts', 20) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF) + inv(V) + adv_call(1, V)
                      + '    mov r9, rax\n' + put(V, F1 | P.LEAF & ~US) + inv(V) + adv_call(2, V) + '    mov r10, rax\n' + cr4('btr', 20)
                      + end + TO_R13 + '.end:\n', {V: F1 | P.LEAF & ~US}, {}, [code_mem(F1, CODE(1))])
    # Code that remaps its own page then INVLPGs it (or reloads CR3, or toggles PGE): the instruction after runs from the
    # new frame, round 2, after round 1 cached it from the old one.
    L, G1, G2 = d + 0x8000, d + 0x9000, d + 0xa000
    def selfcode(k, tail):
        return P.asm(f'bits 64\n{tail}\n    mov eax, {k}\n    jmp r13\n')
    inv_tail = f'    mov [{la(L):#x}], rbx\n    mov rax, {L:#x}\n    invlpg [rax]'
    p['self-invlpg'] = ('    mov rbx, %#x\n' % (G1 | P.LEAF) + adv_call(0, L) + '    mov r8, rax\n' + '    mov rbx, %#x\n' % (G2 | P.LEAF) + adv_call(1, L)
                        + '    mov r9, rax\n', {L: G1 | P.LEAF}, {}, [code_mem(G1, selfcode(1, inv_tail)), code_mem(G2, selfcode(2, inv_tail))])
    cr3_tail = '    mov rax, rbx\n    mov cr3, rax'
    p['self-cr3'] = (f'    mov rbx, {P.SYS_T(i, 0):#x}\n' + adv_call(0, L) + '    mov r8, rax\n' + f'    mov rbx, {P.SYS_T(i, 1):#x}\n' + adv_call(1, L)
                     + '    mov r9, rax\n' + f'    mov rbx, {P.SYS_T(i, 0):#x}\n' + adv_call(2, L) + '    mov r10, rax\n',
                     {L: G1 | P.LEAF}, {L: G2 | P.LEAF}, [code_mem(G1, selfcode(1, cr3_tail)), code_mem(G2, selfcode(2, cr3_tail))])
    pge_tail = f'    mov [{la(L):#x}], rbx\n    mov rax, cr4\n    btc rax, 7\n    mov cr4, rax\n    btc rax, 7\n    mov cr4, rax'
    p['self-pge'] = (cr4('bts', 7) + '    mov rbx, %#x\n' % (G1 | P.LEAF | G) + adv_call(0, L) + '    mov r8, rax\n' + cr3(0) + adv_call(1, L) + '    mov r9, rax\n'
                     + '    mov rbx, %#x\n' % (G2 | P.LEAF | G) + adv_call(2, L) + '    mov r10, rax\n' + cr4('btr', 7),
                     {L: G1 | P.LEAF | G}, {}, [code_mem(G1, selfcode(1, pge_tail)), code_mem(G2, selfcode(2, pge_tail))])
    # One frame at V in A and at V2 in B: both blocks cached, the frame rewritten through its identity alias under A, both
    # linear addresses run the new bytes.
    V2 = d + 0x8000
    code3 = int.from_bytes(CODE(3)[:8], 'little')
    p['xmc-shared'] = (adv_call(0, V) + '    mov r8, rax\n' + cr3(1) + adv_call(1, V2) + '    mov r9, rax\n' + cr3(0) + adv_call(2, V) + '    add r8, rax\n'
                       + f'    mov rax, {code3:#x}\n    mov [{F1:#x}], rax\n' + adv_call(3, V) + '    mov r10, rax\n' + cr3(1) + adv_call(4, V2)
                       + '    mov r12, rax\n' + cr3(0),
                       {V: F1 | P.LEAF}, {V2: F1 | P.LEAF}, [code_mem(F1, CODE(1))])
    # An instruction crossing from a global page into a non-global one (and the reverse): after a CR3 load to B, which maps
    # the second page elsewhere, the new bytes (the block is not global).
    S0, S1, XA, XB = d + 0xb000, d + 0xc000, d + 0xd000, d + 0xe000
    tail = lambda k: bytes([k, 0, 0]) + P.asm('jmp r13')
    for name, g0, g1 in (('mixed-g0', G, 0), ('mixed-g1', 0, G)):
        p[name] = (cr4('bts', 7) + adv_call(0, S1 - 2) + '    mov r8, rax\n' + cr3(0) + adv_call(1, S1 - 2) + '    mov r9, rax\n' + cr3(1) + adv_call(2, S1 - 2)
                   + '    mov r10, rax\n' + cr3(0) + cr4('btr', 7),
                   {S0: S0 | P.LEAF | g0, S1: XA | P.LEAF | g1}, {S0: S0 | P.LEAF | g0, S1: XB | P.LEAF | g1},
                   [code_mem(S1 - 2, b'\xb8\x00'), code_mem(XA, tail(1)), code_mem(XB, tail(2))])
    # A fetch #PF at another RIP of V's page (V's block current): the handler maps V to F2 without INVLPG and resumes; the
    # #PF invalidated V's translations, so V then runs F2's bytes.
    resume = '.h:\n    mov rax, %#x\n    mov [%#x], rax\n    inc r14\n    add rsp, 8\n    iretq\n' % (F2 | P.LEAF, la(V))
    p['pf-fetch'] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF & ~1) + adv_call(1, V + 0x10) + '    mov r9, rax\n'
                     + adv_call(2, V) + '    mov r10, rax\n' + end + resume + '.end:\n',
                     {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1) * 2), code_mem(F2, CODE(2) * 2)])
    p.update(fa_setup(i))
    return p


def fa_setup(i):
    """Fault-around plan chunk 1 (writable on a read when D = 1; docs/restructure/fault-around-plan.md 3.7, section 7), CPL 0, compared with QEMU
    (the natemu counters they assert are in `STAT_EXACT` and `UC_STEPS`). N (linear d + 0x8000) maps the frame G1 or itself:
    - `fa-read-code`: N (D = 1, holding `mov eax, 1; jmp r13`) called (the frame marked), read as data (the frame holds translations: read-only,
      no writable bit, no `code_written`), a store changes the code to `mov eax, 2`, called again: 2 (QEMU's). `fa-read-code-r` stops after the
      read: the read takes no code-write path (`invalidations` and `steps` 0).
    - `fa-read-smc`: the other order. N read first (not yet translated: writable, the bit set), called (the mark resets this vCPU's shadows),
      stored into, called: 2. A read that set no bit would leave the writable shadow and call 1.
    - `fa-ad0`: N with A = D = 0 read (the walk sets A only, PTE read back), then written (a second abort: the walk sets D once; read back),
      written again (PTE unchanged): a writable read install ignoring D would leave D clear. One upgrade abort (`upgrades` 1).
    - `fa-rw`: a D = 1 page read, written, read back; and a page-crossing read and store over two D = 1 pages: no upgrade abort (`upgrades` 0).
    - `fa-ro-wp`: R (R/W = 0, A = 1, D = 1): with CR0.WP = 1 a read then a write: #PF error 3 (r8) at CR2 = R (r9); WP = 0: the read installs
      writable and the write succeeds; WP = 1 again: #PF 3 (r10). A rule that ignored R/W or WP lets the first write through.
    - `fa-wt`: N PWT (PAT entry 1 = WT), D = 1: INVLPG N, a read (read-only: not WB or WC), a store (runs alone: `uncached_steps` 1), a read back.
      A rule that ignored the memory type lets the store run natively (0)."""
    d = P.SYS_D(i)
    N, G1, M = d + 0x8000, d + 0x9000, d + 0xa000
    la = lambda va: P.sys_leaf(i, 0, va)
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    mem = lambda at, size=0x1000: dict(P.zero(at, size))
    n1, code1 = {N: G1 | P.LEAF}, [{'addr': f'0x{G1:x}', 'data': CODE(1).hex()}]
    read_n = f'    mov r10, [{N:#x}]\n'
    smc = f'    mov byte [{N + 1:#x}], 2\n'
    probe = lambda tag, insn: f'    lea r13, [rel .t{tag}]\n    {insn}\n.t{tag}:\n'
    p = {}
    p['fa-read-code-r'] = (adv_call(0, N) + '    mov r8, rax\n' + read_n + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-read-code'] = (adv_call(0, N) + '    mov r8, rax\n' + read_n + smc + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-read-smc'] = (read_n + adv_call(0, N) + '    mov r8, rax\n' + smc + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-ad0'] = (f'    mov rbx, [{N:#x}]\n    mov r8, [{la(N):#x}]\n    mov qword [{N + 8:#x}], 0x55\n    mov r9, [{la(N):#x}]\n'
                   f'    mov qword [{N + 16:#x}], 0x66\n    mov r10, [{la(N):#x}]\n    mov r12, [{N + 8:#x}]\n',
                   {N: (G1 | P.LEAF) & ~0x60}, {}, [mem(G1)])
    p['fa-rw'] = (f'    mov rbx, [{N:#x}]\n    mov qword [{N + 8:#x}], 0x1122\n    mov r8, [{N + 8:#x}]\n    mov rax, [{N + 0xffc:#x}]\n    mov r9, rax\n'
                  f'    mov rax, 0x0123456789abcdef\n    mov [{N + 0xffc:#x}], rax\n    mov r10, [{N + 0xffc:#x}]\n    mov r12, [{N + 0x1000:#x}]\n'
                  f'    mov rbx, [{M:#x}]\n    mov [{M:#x}], rbx\n',
                  {}, {}, [mem(N, 0x3000)])
    wp = lambda on: f'    mov rax, cr0\n    {"bts" if on else "btr"} rax, 16\n    mov cr0, rax\n'
    p['fa-ro-wp'] = (adv_idt(d) + f'    mov rbx, [{N:#x}]\n' + probe(0, f'mov qword [{N + 8:#x}], 0x77') + '    mov r8, r14\n    mov r9, r15\n'
                     + '    xor r14d, r14d\n' + wp(False) + f'    mov rbx, [{N:#x}]\n' + probe(1, f'mov qword [{N + 8:#x}], 0x77') + wp(True)
                     + probe(2, f'mov qword [{N + 16:#x}], 0x88') + '    mov r10, r14\n    jmp .end\n' + TO_R13 + '.end:\n',
                     {N: (N | P.LEAF) & ~2}, {}, [mem(N)])
    p['fa-wt'] = (inv(N) + f'    mov rbx, [{N:#x}]\n    mov qword [{N + 8:#x}], 0x1234\n    mov r8, [{N + 8:#x}]\n    mov r9, rbx\n',
                  {N: (G1 | P.LEAF) | 8}, {}, [mem(G1)])
    return p

# natemu-only: allowed (r8, r9, r10, r14) tuples per CPU (a fetch #PF may or may not be taken: QEMU's TLB holds V)
# `mixed-g1` (page record, SDM Vol.3 4.10.4.1): S1 is global, so its translation survives the CR3 load to B, where it is mapped elsewhere:
# the block crossing from S0 into S1 may run the old frame (0x100, from the global record) or the new one (0x200, QEMU's).
ADV_EITHER = {'pf-fetch': {(1, 1, 1, 0), (1, 2, 2, 1)}, 'mixed-g1': {(0x100, 0x100, 0x100, 0), (0x100, 0x100, 0x200, 0)}}


def adv_program(name, n):
    out = {'format': 'natemu-smp-v1', 'name': f'adv-{name}@{n}', 'ncpu': n, 'system': True, 'bodies': [], 'cpus': [], 'memory': [], 'params': {}}
    for i in range(n):
        d = P.SYS_D(i)
        text, a, b, extra = adv_setup(i)[name]
        out['bodies'].append(P.body(P.SYS_CODE(i), P.sys_text(i, text)))
        out['cpus'].append(dict(P.cpu(i, P.SYS_CODE(i)), cpl=0))
        out['memory'] += P.sys_tables(i, 0, n, a) + P.sys_tables(i, 1, n, b) + [dict(P.zero(d + IDT, 0x1000), capture=False),
                                                                               dict(P.zero(d + P.SAVE, 8), capture=False)] + extra
    return out


# The two-way L1 counts (module docstring): per program, what the difference of its dispatcher misses over rounds must be.
COUNT_CHECKS = ('l1-pair', 'l1-triple', 'l1-triple-d', 'l1-global', 'l1-dup', 'l1-pic')


def perf_runtime(a):
    """The resident with its `perf` feature (the dispatcher-miss count), built into its own target directory."""
    if a.perf_runtime:
        return a.perf_runtime
    target = ROOT / 'target' / 'perf'
    out = target / 'aarch64-unknown-none/release/natemu-runtime'
    # (A prebuilt one is reused only if it is newer than every source the resident is made from: a stale one would count another
    # build's misses.)
    sources = [f for d in ('crates/runtime', 'crates/abi') for f in (ROOT / d).rglob('*') if f.is_file()] + [ROOT / 'Cargo.lock', ROOT / '.cargo/config.toml']
    fresh = out.exists() and out.stat().st_mtime >= max(f.stat().st_mtime for f in sources if f.exists())
    if not (os.environ.get('NATEMU_PREBUILT') == '1' and fresh):
        subprocess.run(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none',
                        '--features', 'perf'], cwd=ROOT, env=dict(os.environ, CARGO_TARGET_DIR=str(target)), check=True)
    a.perf_runtime = out
    return out


HOOKS_SOURCES = ('crates', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', '.cargo')   # (testkit's NATEMU_SOURCES)


def sources_key(commands):
    """The identity of a build: its commands and the bytes of every file under HOOKS_SOURCES."""
    h = hashlib.sha256(repr(commands).encode())
    for rel in HOOKS_SOURCES:
        p = ROOT / rel
        for f in sorted(p.rglob('*')) if p.is_dir() else [p]:
            if f.is_file():
                b = f.read_bytes()
                h.update(f'{f.relative_to(ROOT)} {len(b)}\n'.encode() + b)
    return h.hexdigest()


def hooks_build(a):
    """The io-test-hooks host and resident (`--hooks-host`/`--hooks-runtime`, else built here into target/hooks): the hold cases' (the host is
    signed like `run_slice1_vm.build`'s). Under the framework (NATEMU_PREBUILT=1) a build there is reused only if it was made from the
    sources as they are now (the key file written after its signing): one left by an older checkout gave the hold cases another build's
    admission (it refused fexc's probing split stubs: "check stub at native offset 0x2c"). The runners that need it at once (k1-c1 and
    the pic-* modes) take turns under a lock in its folder: a build links the host afresh, and a runner signing it meanwhile found none."""
    if a.hooks_host and a.hooks_runtime:
        return a.hooks_host, a.hooks_runtime
    target = ROOT / 'target' / 'hooks'
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    cargo = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release']
    builds = [cargo + ['-p', 'natemu-host', '--features', 'io-test-hooks'],
              cargo + ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none', '--features', 'io-test-hooks']]
    host, runtime = target / 'release/natemu-host', target / 'aarch64-unknown-none/release/natemu-runtime'
    stamp = target / 'natemu-hooks.key'
    target.mkdir(parents=True, exist_ok=True)
    with open(target / 'natemu-hooks.lock', 'a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        key = sources_key(builds)
        made = stamp.read_text() if stamp.exists() else None
        if not (os.environ.get('NATEMU_PREBUILT') == '1' and host.exists() and runtime.exists() and made == key):
            stamp.unlink(missing_ok=True)
            for command in builds:
                subprocess.run(command, cwd=ROOT, env=env, check=True)
            subprocess.run(['codesign', '--force', '--sign', '-', '--entitlements', ROOT / 'crates/host/entitlements.plist', host], check=True)
            if sources_key(builds) == key:   # (sources changed while it built: the next runner builds again)
                stamp.write_text(key)
    a.hooks_host, a.hooks_runtime = host, runtime
    return host, runtime


def study_runtime(a):
    """The resident with its `page-study` feature (the page-currency record's counters), built into its own target directory."""
    if a.page_runtime:
        return a.page_runtime
    target = ROOT / 'target' / 'study'
    out = target / 'aarch64-unknown-none/release/natemu-runtime'
    sources = [f for d in ('crates/runtime', 'crates/abi') for f in (ROOT / d).rglob('*') if f.is_file()] + [ROOT / 'Cargo.lock', ROOT / '.cargo/config.toml']
    fresh = out.exists() and out.stat().st_mtime >= max(f.stat().st_mtime for f in sources if f.exists())
    if not (os.environ.get('NATEMU_PREBUILT') == '1' and fresh):
        subprocess.run(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none',
                        '--features', 'page-study'], cwd=ROOT, env=dict(os.environ, CARGO_TARGET_DIR=str(target)), check=True)
    a.page_runtime = out
    return out


def pcid_runtime(a):
    """The resident with its `pcid-study` feature, built into its own target directory."""
    if getattr(a, 'pcid_runtime', None):
        return a.pcid_runtime
    target = ROOT / 'target' / 'pcid'
    out = target / 'aarch64-unknown-none/release/natemu-runtime'
    sources = [f for d in ('crates/runtime', 'crates/abi') for f in (ROOT / d).rglob('*') if f.is_file()] + [ROOT / 'Cargo.lock', ROOT / '.cargo/config.toml']
    fresh = out.exists() and out.stat().st_mtime >= max(f.stat().st_mtime for f in sources if f.exists())
    if not (os.environ.get('NATEMU_PREBUILT') == '1' and fresh):
        subprocess.run(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime', '--target', 'aarch64-unknown-none',
                        '--features', 'pcid-study'], cwd=ROOT, env=dict(os.environ, CARGO_TARGET_DIR=str(target)), check=True)
    a.pcid_runtime = out
    return out


def pcid_study_checks(a):
    """Verify `pcid_study` first-use vs genuine CR3 refill vs INVLPG/slot-reuse exclusion."""
    a.out.mkdir(parents=True, exist_ok=True)
    if not a.host:
        a.host, _ = vm.build()
    rt = pcid_runtime(a)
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
        out, problems = run(a, prog, [], a.host, rt, f'-pcid-{name}', check=False)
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
    s3.write_results(a.out, outcomes)
    return int(any(p for _, p in outcomes))


def page_counts(a, n, name, report):
    """`name` under the `page-study` resident: its page-currency counters (`page_study_problems`, run for every program under
    that resident) and, for the page programs, their values. Returns the failures."""
    adv = name in adv_setup(0)
    prog = adv_program(name, n) if adv else program(name, n, a.k)
    out, problems = run(a, prog, [], None, study_runtime(a), '-ps')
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
    k, got, failures = a.k, {}, []
    assert 2 * k <= PCN
    for rounds in (k, 2 * k):
        out, problems = run(a, program(name, n, rounds), [], None, None, f'-d{rounds}')
        failures += [f'{name}@{n} k={rounds}: {p}' for p in problems]
        got[rounds] = [c['stats']['k1'] for c in out['cpus']] if out else []
    for v, (x, y) in enumerate(zip(got[k], got[2 * k])):
        page = lambda f: y.get('page', {}).get(f, 0) - x.get('page', {}).get(f, 0)
        fast, dec = y.get('fast_miss', {}), x.get('fast_miss', {})
        if name == 'page-counts' and (page('hits'), page('walks')) != (k, 0):
            failures.append(f'{name}@{n} cpu{v}: {k} more blocks added (hits, walks) {(page("hits"), page("walks"))}, want {(k, 0)}')
        if name == 'miss-counts':
            more = fast.get('taken', 0) - dec.get('taken', 0)
            declined = sum(fast.get('declined', {}).values()) - sum(dec.get('declined', {}).values())
            if (more, declined) != (3 * k, 0):
                failures.append(f'{name}@{n} cpu{v}: {k} more rounds added (taken, declined) {(more, declined)}, want {(3 * k, 0)}')
    report.append({'name': f'k1-{name}@{n}-diff', 'max_block': None, 'stats': None, 'problems': failures})
    print(json.dumps(report[-1]), flush=True)
    return failures


# Step S3 (unconditional D3): extra rounds of CR3/PGE switches reuse persistent CHECKED links with 0 relinked
# (remaining per-round `linker` increments come from `sys_fast` literal exits into SYSTEM blocks like CR3/CR4).
RELINK_COUNTS = {'cr3-relink': (2, 0), 'relink-many': (2, 0), 'relink-global-many': (3, 0)}


def relink_counts(a, n, name, report):
    k, got, store_regs, failures = a.k, {}, {}, []
    for rounds in (k, 2 * k):
        out, problems = run(a, program(name, n, rounds), [], None, None, f'-r{rounds}')
        failures += [f'{name}@{n} k={rounds}: {p}' for p in problems]
        got[rounds] = [(c['stats']['linker'], c['stats']['k1'].get('relink', {}).get('relinked', 0)) for c in out['cpus']] if out else []
        store_regs[rounds] = [c['stats']['k1']['store'][0] for c in out['cpus']] if out else []
    want = tuple(k * x for x in RELINK_COUNTS[name])
    for v, (x, y) in enumerate(zip(got[k], got[2 * k])):
        sr = store_regs[k][v] if v < len(store_regs[k]) else 0
        if sr >= 1:
            # Store mode (D12) makes no link: each run on its own must have relinked nothing. Its `linker` totals are not
            # compared across the two VMs: they include warm-up and teardown entries (each CPU's DR7 arming flushes the
            # VM, and a peer's outstanding translation may then take the step slot's literal exit), which differ by an
            # entry from one VM to the other without any per-round cost.
            for rounds, (_, relinked) in ((k, x), (2 * k, y)):
                if relinked:
                    failures.append(f'{name}@{n} cpu{v} k={rounds}: relinked {relinked}, want 0 (store mode)')
            continue
        more = (y[0] - x[0], y[1] - x[1])
        if more != want:
            failures.append(f'{name}@{n} cpu{v}: {k} more rounds added (linker entries, relinked) {more}, want {want}')
    # S4a D12 / S3 D3: in `default`, `checked`, and zero-store (`store_off`), store mode uses D12 (`links_checked_cross==0`, `links==0`); zero-store uses D3 checked links.
    if name == 'relink-many':
        forms = (('-checked', 'checked', True),) if a.store_off else (('-default', None, False), ('-checked', 'checked', False), ('-zstore', None, True))
        for form_tag, form_val, zoff in forms:
            prog = program(name, n, k)
            prog['link_form'] = form_val
            if zoff:
                prog['store_off'] = True
            out, problems = run(a, prog, [], None, None, form_tag)
            failures += [f'{name}@{n}{form_tag}: {p}' for p in problems]
            for v, c in enumerate(out['cpus'] if out else []):
                k1 = c['stats']['k1']
                r = k1.get('relink', {})
                fk = k1.get('fkeys', {})
                if zoff and k1['store'][0] != 0:
                    failures.append(f"{name}@{n}{form_tag} cpu{v}: store={k1['store']}, want store_regions == 0")
                if not zoff and k1['store'][0] < 1:
                    failures.append(f"{name}@{n}{form_tag} cpu{v}: store={k1['store']}, want store_regions >= 1")
                if r.get('suspended', 0) or r.get('relinked', 0) or fk.get('links_guarded', 0):
                    failures.append(f"{name}@{n}{form_tag} cpu{v}: suspended {r.get('suspended', 0)}, relinked {r.get('relinked', 0)}, guarded {fk.get('links_guarded', 0)}, want 0")
                cross = fk.get('links_checked_cross', 0)
                if k1['store'][0] >= 1:
                    if cross != 0 or c['stats']['links'] != 0:
                        failures.append(f"{name}@{n}{form_tag} cpu{v}: D12 store links={c['stats']['links']} checked_cross={cross}, want 0")
                elif cross < RM:
                    failures.append(f'{name}@{n}{form_tag} cpu{v}: {cross} links checked for being cross-page, want at least {RM}')
                allowed = EITHER[name](v, k) if callable(EITHER[name]) else EITHER[name]
                for reg, ok in allowed.items():
                    got_v = smp.num(c['gpr'][P.REGS.index(reg)])
                    if got_v not in ok:
                        failures.append(f'{name}@{n}{form_tag} cpu{v}: {reg} = {got_v:#x}, allowed {[hex(x) for x in sorted(ok)]}')
            if not out:
                failures.append(f'{name}@{n}{form_tag}: no output')
    # S4a D12 / S3 D3: global links have 0 suspended/relinked/guarded/low-CR3; store mode uses D12 (`links==0`), zero-store uses D3 CHECKED links.
    if name == 'relink-global-many':
        modes = (('-zstore', True),) if a.store_off else (('-default', False), ('-zstore', True))
        for mode_tag, zoff in modes:
            prog = program(name, n, k)
            prog['link_form'] = None
            if zoff:
                prog['store_off'] = True
            out, problems = run(a, prog, [], None, None, mode_tag)
            failures += [f'{name}@{n}{mode_tag}: {p}' for p in problems]
            for v, c in enumerate(out['cpus'] if out else []):
                k1 = c['stats']['k1']
                r = k1.get('relink', {})
                fk = k1.get('fkeys', {})
                if zoff and k1['store'][0] != 0:
                    failures.append(f"{name}@{n}{mode_tag} cpu{v}: store={k1['store']}, want store_regions == 0")
                if not zoff and k1['store'][0] < 1:
                    failures.append(f"{name}@{n}{mode_tag} cpu{v}: store={k1['store']}, want store_regions >= 1")
                cross_ok = (fk.get('links_checked_cross', 0) == 0 and c['stats']['links'] == 0) if k1['store'][0] >= 1 else fk.get('links_checked_cross', 0) >= RM + 2
                if (r.get('relinked', 0) != 0 or r.get('suspended', 0) != 0
                        or fk.get('links_guarded', 0) != 0 or fk.get('links_plain_low_cr3', 0) != 0
                        or not cross_ok):
                    failures.append(f"{name}@{n}{mode_tag} cpu{v}: store={k1['store']} links={c['stats']['links']} relink={r} fkeys={fk}")
                allowed = EITHER[name](v, k) if callable(EITHER[name]) else EITHER[name]
                for reg, ok in allowed.items():
                    got_v = smp.num(c['gpr'][P.REGS.index(reg)])
                    if got_v not in ok:
                        failures.append(f'{name}@{n}{mode_tag} cpu{v}: {reg} = {got_v:#x}, allowed {[hex(x) for x in sorted(ok)]}')
            if not out:
                failures.append(f'{name}@{n}{mode_tag}: no output')
    report.append({'name': f'k1-{name}@{n}-relink-counts', 'max_block': None, 'stats': got, 'problems': failures})
    print(json.dumps(report[-1]), flush=True)
    return failures


def page_mode_run(a, n, name, mode, want, report):
    """`name` under another page-currency mode: it must end where it does and show `want` disagreements."""
    prog = adv_program(name, n) if name in adv_setup(0) else program(name, n, a.k)
    out, problems = run(a, prog, [], None, None, f'-{mode}', page_mode=mode)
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
            out, problems = run(a, program(prog, n, rounds), [], None, perf_runtime(a), f'-m{rounds}')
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
        t3_want = 1 if m(name, k, 2)[0] >= 1 else 0
        expect(f'misses of two more tails (want {t3_want})', diff('l1-triple-t3', k, name, k), lambda g: g == t3_want)
        expect('L1_NEW_CONFLICT over more rounds (want 0: A, B, C agree in bit 15)', diff(name, 2 * k, name, k, 1), lambda g: g == 0)
    if name == 'l1-triple-d':
        expect(f'misses over {k} more rounds of A, B, D (want {3 * k})', diff(name, 2 * k, name, k), lambda g: g == 3 * k)
        expect('L1_NEW_CONFLICT over more rounds (want some: D differs in bit 15)', diff(name, 2 * k, name, k, 1), lambda g: g > 0)
    if name in ('l1-global', 'l1-dup'):
        expect('misses of the call of A a round against a call of B (want 0: A hits)', diff(name, k, name + '-x', k), lambda g: g == 0)
    report.append({'name': f'k1-{name}@{n}', 'max_block': None, 'stats': None, 'counts': {f'{p}/{r}': v for (p, r), v in seen.items()}, 'problems': failures})
    print(json.dumps(report[-1]), flush=True)
    return [f'counts {f}' for f in failures]


def run(a, prog, extra, host=None, runtime=None, tag='', check=True, page_mode=None):
    pooled = prog['name'][3:].split('@')[0] in POOL
    work = a.out / 'work' / f"{prog['name']}{tag}{'-1' if extra else ''}{'' if check else '-nocheck'}"
    full = prog['name'].startswith('k1-link-full@')
    regions = prog['name'].startswith('k1-regions@')
    r3 = prog['name'].startswith('k1-regions-guard@') or prog['name'].startswith('k1-regions-low-cr3@')
    options = FULL_CODE if full else REGIONS_CODE if regions else REGIONS4_CODE if r3 else []
    if pooled:   # the template pool: the host publishes, the residents look in it (one answer map for the CPUs)
        options = options + ['--pool']
    # PIC study stage 3: link-full's one frame at FM addresses would be one shared translation linked once; the record
    # area's capacity is tested on absolute code (each address its own blocks and links).
    mode = PIC_ENV.get(prog['name'][3:].split('@')[0])
    env = dict(os.environ, **({'NATEMU_PIC': mode} if mode else {}))
    env.pop('NATEMU_LINK_CAP', None)   # (an inherited export must not shrink the full size, or any other program)
    # Frame-keyed plan step 1c: links that are not local are checked by default (no TLB event undoes one); the relink programs
    # test the plain form's suspension and relinking, behind the host's debug key `NATEMU_LINK_FORM=plain` (a program may name
    # its own form, `link_form`: the default's check of `relink-many`).
    env.pop('NATEMU_LINK_FORM', None)
    env.pop('NATEMU_GUARDS', None)
    env.pop('NATEMU_LOW_CR3', None)
    env.pop('NATEMU_STORE_OFF', None)
    env.pop('NATEMU_CHECK_BLOCK_AT', None)
    if getattr(a, 'check_block_at', False):
        env['NATEMU_CHECK_BLOCK_AT'] = '1'
    if prog.get('guards'):   # (frame-keyed plan 8.2: `guard-hits`' baseline run with no guarded block)
        env['NATEMU_GUARDS'] = prog['guards']
    if prog.get('low_cr3'):
        env['NATEMU_LOW_CR3'] = prog['low_cr3']
    form = prog.get('link_form')
    if form:
        env['NATEMU_LINK_FORM'] = form
    if a.store_off or prog.get('store_off'):
        env['NATEMU_STORE_OFF'] = '1'
    env.pop('NATEMU_REGION_CAP', None)
    if regions:
        env['NATEMU_REGION_CAP'] = str(REGION_CAP[bool(extra)])
    elif r3:
        env['NATEMU_REGION_CAP'] = REGION4_CAP
    if prog['name'].startswith('k1-regions-guard@') or (prog['name'].startswith('k1-guard-hits@') and not check):
        if prog['name'].startswith('k1-regions-guard@'):
            env['NATEMU_MISS_FAST'] = 'on'
        if runtime is None:
            runtime = perf_runtime(a)
    env.pop('NATEMU_STORE_TEST', None)
    env.pop('NATEMU_STORE_TEST_WATCH', None)
    if a.store_test:   # the store's test hook (module docstring, `--store-test`)
        env['NATEMU_STORE_TEST'] = '1'
        options = options + ['--shared-code', str(STORE_REGIONS * 126)]
        if prog['name'].startswith('k1-store-pic@'):
            env['NATEMU_STORE_TEST_WATCH'] = f'{RV1:#x},{RV3:#x}'
    for var in ('NATEMU_POOL_RING_KB', 'NATEMU_POOL_INDEX_SLOTS', 'NATEMU_POOL_LOOKUP'):
        env.pop(var, None)
    if pooled:
        env.update(POOL_ENV.get(prog['name'][3:].split('@')[0], {}))
    if full and CAP < MAX_LINKS:   # (the host's NATEMU_LINK_CAP: unset = production capacity)
        env['NATEMU_LINK_CAP'] = str(CAP)
    if prog['name'].startswith('k1-relink-reclaim@'):
        env['NATEMU_LINK_CAP'] = str(RR_CAP)
    short = prog['name'].split('@')[0].split('-', 1)[1]
    pmode = page_mode or PAGE_FORCED.get(short) or a.page_currency
    options = options + ['--page-currency', pmode]
    if short in HOLD:
        host, runtime = hooks_build(a)
        options = options + ['--miss-hold', hold_spec(short, 0)]
    rc, out, err = s3.driver(host or a.host, runtime or a.runtime, a.fexc, s3.smp_description(prog), work, options + extra, timeout=a.timeout, env=env,
                             shape=check)
    problems = [] if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
    stop = EXPECT_STOP.get(short)
    for v, c in enumerate(out['cpus'] if out else []):
        end = s3.body_end(prog, smp.num(prog['cpus'][v]['rip']))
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
        problems += [f'cpu{v} ' + p for p in s3.per_vcpu_checks(c)]
        # The page record's counters (k1.page) and the fast miss path's (k1.fast_miss), absent while zero.
        k1 = c['stats']['k1']
        if env.get('NATEMU_STORE_OFF') == '1' and k1['store'][0] != 0:
            problems.append(f"cpu{v} store={k1['store']}, want store_regions == 0 under NATEMU_STORE_OFF=1")
        if env.get('NATEMU_CHECK_BLOCK_AT') == '1':
            if k1.get('block_at_oracle_checks', 0) < 1:
                problems.append(f"cpu{v} block_at_oracle_checks={k1.get('block_at_oracle_checks', 0)}, want >= 1")
            if k1.get('block_at_oracle_mismatches', 0) != 0:
                problems.append(f"cpu{v} block_at_oracle_mismatches={k1.get('block_at_oracle_mismatches', 0)}, want 0")
        pg, fm = k1.get('page', {}), k1.get('fast_miss', {})
        if tag != '-ps' and short in PAGE_FORCED_COUNTS and (pg.get('disagree', 0) < PAGE_FORCED_COUNTS[short] if extra else pg.get('disagree', 0) != PAGE_FORCED_COUNTS[short]):
            problems.append(f"cpu{v} page record disagreed {pg.get('disagree', 0)} times, want {'at least ' if extra else ''}{PAGE_FORCED_COUNTS[short]}")
        if pmode == 'on' and not extra and tag != '-ps':
            problems += [f'cpu{v} page {f} = {pg.get(f, 0)}, want at least {m}' for f, m in PAGE_ON_COUNTS.get(short, {}).items() if pg.get(f, 0) < m]
        # (The stop tests, NATEMU_STOP_TEST, kill blocks and run them by steps: the cost counters are not the programs'.)
        stop_test = bool(os.environ.get('NATEMU_STOP_TEST'))
        if not extra and os.environ.get('NATEMU_WRITABLE_ON_READ') != 'off' and not stop_test:
            problems += [f"cpu{v} {f} = {c['stats'].get(f)}, want exactly {m}" for f, m in STAT_EXACT.get(short, {}).items() if c['stats'].get(f) != m]
        elif not extra and short in ('fa-rw', 'fa-ro') and not c['stats'].get('upgrades'):
            problems.append('cpu%d no upgrade abort with NATEMU_WRITABLE_ON_READ=off (the switch is ignored)' % v)
        if not extra and os.environ.get('NATEMU_MISS_FAST') != 'off' and not os.environ.get('NATEMU_PIC_TEST') and not stop_test:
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
# Each program runs twice: at the default window (16 pages) and with NATEMU_FAULT_AROUND=off. The fill writes no guest-visible
# bit, so both runs must end in exactly the registers (and the fault) the architecture fixes, written below; the counters show the
# fill ran (`k1.fault_around`, absent when off) and what it skipped. Windows are aligned runs of 16 pages whose PTEs the program
# writes itself (PT0 and PT1 entries no other K1 program uses): page j of window W is W + 0x1000 j, identity-mapped unless noted.
# CPL 3 code runs through the stub pages (`c3`: the user function at FA_UC + offset, ending `jmp r13`); a fault at CPL 3 ends the
# run (`guest_fault`), its vector, CR2 and error code checked. The mutations each program catches are in
# tests/system/run_fault_around_mutations.py.
FA_UC = 0xe000                     # the user code page (offset from d): one function per 0x200
FA_W = dict(ad=0x240000, rw=0x250000, user=0x260000, smc=0x270000, smc2=0x3f0000, wt=0x1c0000, mmio=0x1d0000, none=0x1e0000,
          inv=0x1f0000, counts=0x120000)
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
    return out


FILL_COUNTS = {   # least `k1.fault_around` counters a program shows at the default window
    'fa-fill-ad': {'user': 7, 'not_accessed': 8}, 'fa-fill-rw': {'writable': 1}, 'fa-fill-user': {'supervisor': 1, 'supervisor_page': 1, 'supervisor_read_only': 1},
    'fa-fill-smc': {'writable': 1, 'translated': 1}, 'fa-fill-wt': {'not_writable_type': 1, 'uncached': 1}, 'fa-fill-mmio': {'not_ram': 1},
    'fa-fill-kept': {'kept': 1, 'supervisor': 1},
    'fa-fill-none': {'not_present': 1, 'reserved': 1}, 'fa-fill-invlpg': {'supervisor': 2}, 'fa-fill-large': {'large': 30, 'writable': 15},
}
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


def fill_runs(a, report):
    """Every fill program at the default window and off (and `fa-fill-counts` at 512): the module's section above."""
    failures, retries = [], {}
    setup = fa_fill_setup()
    for name in [x for x in setup if not a.programs or 'fa-fill' in a.programs or x in a.programs or x.rsplit('-', 1)[0] in a.programs]:
        _, _, _, _, regs, fault = setup[name]
        prog = fill_program(name)
        for mode in ('16', 'off') + (('512',) if name.startswith('fa-fill-counts') else ()):
            saved = os.environ.get('NATEMU_FAULT_AROUND')
            os.environ['NATEMU_FAULT_AROUND'] = mode
            EXPECT_STOP.pop(name, None)
            if fault:
                EXPECT_STOP[name] = ('guest_fault', '')
            try:
                out, problems = run(a, prog, [], tag=f'-fa{mode}')
            finally:
                os.environ.pop('NATEMU_FAULT_AROUND') if saved is None else os.environ.__setitem__('NATEMU_FAULT_AROUND', saved)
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
        if r32 is not None and r1 is not None and r32 - r1 != want:
            failures.append(f'fa-fill-counts (fault-around {mode}): retries {r32} - {r1} = {r32 - r1}, want {want}')
    return failures


def guard_stub_records(a):
    """A short guarded block followed in INDEX by CPUID and either another CPUID or an unguarded block."""
    host, runtime = hooks_build(a)
    d = P.SYS_D(0)
    owner, second_page, switch = d + 0x5108, d + 0x6000, d + STUB['enter']
    start = P.SYS_CODE(0)
    outcomes = []
    for layout, name in ((1, 'two-system'), (2, 'system-then-code')):
        system = owner - 4 if layout == 1 else second_page - 2
        trigger = owner if layout == 1 else second_page
        bootstrap = P.body(start, f"""
    mov rax, {P.SYS_T(0, 0):#x}
    mov cr3, rax
    mov rax, cr4
    or eax, 0x80
    mov cr4, rax
    mov rbx, {owner:#x}
    mov r13, {system:#x}
    mov rax, {switch:#x}
    jmp rax
""")
        memory = P.sys_tables(0, 0, 1, {second_page: second_page | P.LEAF | G})
        for at, data in ((owner, P.asm('jmp r13')), (switch, P.asm('nop\njmp rbx')),
                         (system, bytes.fromhex('0fa2') * (2 if layout == 1 else 1)),
                         (second_page, CODE(0x12))):
            memory.append({'addr': hex(at), 'data': data.hex()})
        cpu = P.cpu(0, start, r8=0x123456789abcdef0, r9=0x76543210fedcba98)
        cpu.update(cpl=0, rflags=0xa97, switches=[(switch, 3)])
        text = s3.smp_description(dict(system=True, cpus=[cpu], bodies=[bootstrap], memory=memory))
        env = dict(os.environ, NATEMU_GUARDS='on', NATEMU_PIC='off', NATEMU_MISS_FAST='off')
        env.pop('NATEMU_PIC_TEST', None)

        # Both paths execute words 0–6. A hit executes 7 and branches to the body. A miss skips 7 and takes 8–11.
        variants = [('body', 12)] + [(f'hit-{i}', i) for i in range(8)] + [(f'miss-{i}', 16 + i) for i in (*range(7), *range(8, 12))]
        baseline, guard_entry = None, None
        for at, word in variants:
            label = f'guard-stub-records/{name}/{at}'
            env['NATEMU_GUARD_STOP_TEST'] = f'{owner:x},{trigger:x},{layout:x},{word:x}'
            rc, out, err = s3.driver(host, runtime, a.fexc, text, a.out / name / at, timeout=a.timeout, env=env, shape=False)
            problems = []
            if rc != 0 or not out:
                problems.append(f'driver exit {rc}: {err}')
            else:
                got = out['cpus'][0]
                intid, wanted, elr = map(smp.num, got['native'])
                if got['stop'] != 'resident' or not got['reason'].startswith('guard_test '):
                    problems.append(f"{got['stop']} {got['reason']}, native {got['native']}")
                else:
                    if intid != 1 or wanted == 0 or elr != wanted or got['kicks']['stops_entry'] != 1:
                        problems.append(f"exact entry SGI not observed: {got['native']}, {got['kicks']}")
                    if smp.num(got['rip']) != owner or got['gpr'][8:10] != cpu['gpr'][8:10]:
                        problems.append(f"wrong RIP or sentinels: {got['rip']} {got['gpr'][8:10]}")
                    if smp.num(got['gpr'][10]) != 0x1122334455667788:
                        problems.append(f"r10 = {got['gpr'][10]}, want 0x1122334455667788 (banked from live entry frame)")
                    state = tuple(got[k] for k in ('gpr', 'rflags', 'xmm', 'ymmh', 'mxcsr', 'x87'))
                    if at == 'body':
                        baseline = state
                    elif state != baseline:
                        problems.append(f'banked state {state} differs from body entry {baseline}')
                    if word == 0:
                        guard_entry = elr
                    if guard_entry is not None and elr != guard_entry + (word % 16) * 4:
                        problems.append(f'ELR {elr:#x} is not guard word {word % 16} from {guard_entry:#x}')
                    problems += s3.per_vcpu_checks(got)
            outcomes.append((label, problems))
            print(json.dumps({'name': label, 'problems': problems}), flush=True)
    s3.write_results(a.out, outcomes)
    return int(any(problems for _, problems in outcomes))


def regions_irq(a):
    """Region-3 dispatcher IRQ test (`io-test-hooks`): arm BRK at live region-3 computed-exit dispatcher slot and loop."""
    host, runtime = hooks_build(a)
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
    env = dict(os.environ, NATEMU_PIC='off', NATEMU_REGION_CAP=REGION4_CAP,
               NATEMU_GUARD_STOP_TEST=f'{owner:x},{owner:x},3,0')
    env.pop('NATEMU_PIC_TEST', None)
    rc, out, err = s3.driver(host, runtime, a.fexc, s3.smp_description(prog), a.out / 'regions-irq',
                             [*REGIONS4_CODE, '--page-currency', a.page_currency], timeout=a.timeout, env=env, shape=False)
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err}')
    else:
        got = out['cpus'][0]
        end = s3.body_end(prog, start)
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
        problems += s3.per_vcpu_checks(got)
    print(json.dumps({'name': 'regions-irq', 'problems': problems}), flush=True)
    s3.write_results(a.out, [('regions-irq', problems)])
    return int(bool(problems))


def link_check_runtime(a):
    """The resident with its `link-check` feature, built into its own target directory."""
    if a.runtime:
        return a.runtime
    target = ROOT / 'target' / 'link-check'
    out = target / 'aarch64-unknown-none/release/natemu-runtime'
    cargo = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-runtime',
             '--target', 'aarch64-unknown-none', '--features', 'link-check']
    stamp = target / 'natemu-link-check.key'
    target.mkdir(parents=True, exist_ok=True)
    with open(target / 'natemu-link-check.lock', 'a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        key = sources_key([cargo])
        made = stamp.read_text() if stamp.exists() else None
        if not (os.environ.get('NATEMU_PREBUILT') == '1' and out.exists() and made == key):
            stamp.unlink(missing_ok=True)
            subprocess.run(cargo, cwd=ROOT, env=dict(os.environ, CARGO_TARGET_DIR=str(target)), check=True)
            if sources_key([cargo]) == key:
                stamp.write_text(key)
    return out


def link_check_rollover(a):
    """Bounded `PAGE_GENS` u32 rollover regression under `--features link-check`: page A seeded at u32::MAX while page B holds live
    LOCAL and CHECKED links; SMC invalidation on page A must latch `gen_wrapped` -> `flush(s)` without `LINK_CHECK` halt."""
    host = a.host or vm.build()[0]
    runtime = link_check_runtime(a)
    d = P.SYS_D(0)
    page_a = d + GS2
    page_b = d + F1
    cross_src = d + GS
    start = P.SYS_CODE(0)
    c = lambda tag, va: call(tag, f'{va:#x}')
    body = (c('b0', page_b + PY) + '    mov r8, rax\n'
            + c('b1', page_b + PZ)
            + c('c0', cross_src)
            + c('a0', page_a) + '    mov r9, rax\n'
            + f'    mov byte [{page_a + 1:#x}], 2\n'
            + c('a1', page_a) + '    mov r10, rax\n')
    text = P.sys_text(0, body)
    prog = {
        'format': 'natemu-smp-v1',
        'name': 'link-check-rollover',
        'ncpu': 1,
        'system': True,
        'params': {},
        'bodies': [P.body(start, text)],
        'cpus': [dict(P.cpu(0, start), cpl=0)],
        'memory': P.sys_tables(0, 0, 1, {}) + [
            P.zero(d, 0x1000), dict(P.zero(d + P.SAVE, 8), capture=False),
            {'addr': f'0x{page_a:x}', 'data': CODE(1).hex(), 'capture': False},
            {'addr': f'0x{page_b + PY:x}', 'data': CODE(0x11).hex(), 'capture': False},
            {'addr': f'0x{page_b + PZ:x}', 'data': P.asm(f'org {page_b + PZ:#x}\njmp {page_b + PY:#x}').hex(), 'capture': False},
            {'addr': f'0x{cross_src:x}', 'data': P.asm(f'org {cross_src:#x}\njmp {page_b + PY:#x}').hex(), 'capture': False},
        ],
    }
    env = dict(os.environ, NATEMU_PIC='off', NATEMU_PAGE_GEN_SEED=f'{page_a:x}=ffffffff')
    env.pop('NATEMU_PIC_TEST', None)
    if os.environ.get('NATEMU_STORE_OFF') != '1':
        env.pop('NATEMU_STORE_OFF', None)
    rc, out, err = s3.driver(host, runtime, a.fexc, s3.smp_description(prog), a.out / 'link-check-rollover',
                             ['--page-currency', a.page_currency], timeout=a.timeout, env=env, shape=False)
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err}')
    else:
        got = out['cpus'][0]
        end = s3.body_end(prog, start)
        if got['stop'] != 'reached' or smp.num(got['rip']) != end:
            problems.append(f"stopped {got['stop']} {got['reason']} at {got['rip']} (end {end:#x})")
        for reg, want in (('r8', 0x11), ('r9', 1), ('r10', 2)):
            val = smp.num(got['gpr'][P.REGS.index(reg)])
            if val != want:
                problems.append(f'{reg} = {val:#x}, want {want:#x}')
        if got['stats']['flushes'] < 2:
            problems.append(f"flushes = {got['stats']['flushes']}, want >= 2 (initial flush + rollover flush)")
        problems += s3.per_vcpu_checks(got)
    print(json.dumps({'name': 'link-check-rollover', 'problems': problems}), flush=True)
    s3.write_results(a.out, [('link-check-rollover', problems)])
    return int(bool(problems))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--cpus', type=int, nargs='+', default=[1, 2, 3, 4])
    ap.add_argument('--k', type=int, default=50)
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    ap.add_argument('--base-host', type=pathlib.Path)
    ap.add_argument('--base-runtime', type=pathlib.Path)
    ap.add_argument('--programs', type=lambda s: s.split(','), help='only these programs (and no counts)')
    ap.add_argument('--perf-runtime', type=pathlib.Path, help="a resident built with `--features perf` for the two-way L1 programs' dispatcher-miss counts (default: built into target/perf here)")
    ap.add_argument('--page-runtime', type=pathlib.Path, help="a resident built with `--features page-study` for the page-currency counters (default: built into target/study here)")
    shard.add(ap)
    ap.add_argument('--full-links', action='store_true', help=f'link-full at the production link capacity ({MAX_LINKS} records: ~6 min at 1 vCPU, ~20 at 4) instead of the test capacity {LINK_CAP} (the end-of-round suite runs this once)')
    ap.add_argument('--page-currency', default='on', choices=('on', 'off', 'check', 'check-halt'), help='the page record mode of every run (local-gpa and the check programs keep their own)')
    ap.add_argument('--hooks-host', type=pathlib.Path, help='an io-test-hooks host for the hold cases (default: built into target/hooks)')
    ap.add_argument('--hooks-runtime', type=pathlib.Path, help='its resident')
    ap.add_argument('--guard-stub-records', action='store_true', help='run the exact guard-stop regression')
    ap.add_argument('--regions-irq', action='store_true', help='run the region-3 dispatcher IRQ test')
    ap.add_argument('--link-check-rollover', action='store_true', help='run the link-check PAGE_GENS u32 rollover regression')
    ap.add_argument('--pcid-study', action='store_true', help='run the pcid-study resident refill vs INVLPG/slot-reuse checks')
    ap.add_argument('--store-off', action='store_true', help='force NATEMU_STORE_OFF=1 on every run and verify store_regions == 0')
    ap.add_argument('--check-block-at', action='store_true', help='force NATEMU_CHECK_BLOCK_AT=1 on every run and assert oracle checks')
    ap.add_argument('--store-test', action='store_true', help='the store\'s test hook (NATEMU_STORE_TEST=1) with a store of '
                    'STORE_REGIONS regions: every other block entry through a word one CPU wrote in its last region')
    ap.add_argument('--timeout', type=int, default=300, help='seconds a run may take before it is killed as hung (the suite gives parallel shards more: link-full is slow under load)')
    a = ap.parse_args()
    if os.environ.get('NATEMU_STORE_OFF') == '1':
        a.store_off = True
    if os.environ.get('NATEMU_CHECK_BLOCK_AT') == '1':
        a.check_block_at = True
    if a.guard_stub_records:
        return guard_stub_records(a)
    if a.regions_irq:
        return regions_irq(a)
    if a.link_check_rollover:
        return link_check_rollover(a)
    if a.pcid_study:
        return pcid_study_checks(a)
    set_link_cap(MAX_LINKS if a.full_links else LINK_CAP)
    a.out.mkdir(parents=True, exist_ok=True)
    if not (a.host and a.runtime): a.host, a.runtime = vm.build()
    import k1_expected   # (the expected states: written from the programs, tests/system/k1_expected.py)
    report, failures = [], []
    listed = [x for x in bodies(a.k) if x not in L1_VARIANTS]
    cases = [(n, name, adv) for adv, names in ((0, listed), (1, adv_setup(0))) for n in a.cpus for name in names
             if (not a.programs or name in a.programs)
             and not (name in HOLD and n != 1)
             and not (name in STUB_R3_PROGRAMS and n != 1)
             and not (name == 'store-pic' and (n != 1 or not a.store_test))]
    mine = set(shard.take(cases, a.shard))   # (CPU count, program) cases are independent; the counts below run on shard 1
    for n in a.cpus:
        for name in [x for x in bodies(a.k) if (n, x, 0) in mine]:
            prog = program(name, n, a.k)
            want = None if name in EITHER else k1_expected.expected(name, n, a.k, prog)
            # (The pool's programs also without the reuse check: production's, where a pool copy is not asked of the host.)
            # (Frame-keyed plan 8.2: the guard programs too: guarded blocks are placed only without the reuse check.)
            variants = (
                [([], False), ([1], False)] if name == 'store-pic'
                else [([], False)] if name in STUB_R3_PROGRAMS
                else [([], True), ([1], True)] + ([([], False), ([1], False)] if name in POOL or name in GUARD or name in LOW_CR3 else [])
            )
            for extra, check in variants:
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
                    problems += s3.smp.compare(prog, s3.vm_state(prog, out), want)
                # Perf chunk 10: the copies the reuse programs must make, and the refusals.
                for v, c in enumerate(out['cpus'] if out and name in REUSE else []):
                    reuse = c['stats']['k1']['reuse']
                    if reuse['copies'] < REUSE[name][0] or reuse['refused'][0] < REUSE[name][1]:
                        problems.append(f"cpu{v} reuse {reuse}, at least {REUSE[name]} (copies, refused[0])")
                # Split-check plan step A: `probe-share` ran an instance of the shared translation (natemu_abi::pic::count INSTANCES).
                for v, c in enumerate(out['cpus'] if out and name == 'probe-share' else []):
                    if c['stats']['k1']['pic'][26] < 1:
                        problems.append(f"cpu{v} pic instances {c['stats']['k1']['pic'][26]}, want at least 1")
                # S4a D12 (store) / S2 D3 (zero-store): guarded blocks run via CHECKED + DL1 -> guard_entry().
                for v, c in enumerate(out['cpus'] if out and name in GUARD and not check and not os.environ.get('NATEMU_PIC_TEST') else []):
                    k1 = c['stats']['k1']
                    f = k1.get('fkeys', {})
                    is_store = k1['store'][0] >= 1
                    if not a.store_off and not is_store:
                        problems.append(f"cpu{v} store={k1['store']}, want store_regions >= 1")
                    if is_store:
                        if (f.get('links_guarded', 0) != 0
                                or c['stats']['links'] != 0
                                or f.get('links_checked_cross', 0) != 0
                                or f.get('links_plain_low_cr3', 0) != 0
                                or f.get('low_cr3_entries', 0) != 0
                                or f.get('guarded_demoted', 0) != 0
                                or f.get('relink_upgraded', 0) != 0
                                or f.get('low_cr3_active', 0) != 0
                                or f.get('ctlb_fills', 0) < 1):
                            problems.append(f"cpu{v} D12 guard links={c['stats']['links']} fkeys={f}: want D12 links=0 ctlb_fills>=1")
                    elif (f.get('links_guarded', 0) != 0
                            or f.get('links_checked_cross', 0) < 1
                            or f.get('links_plain_low_cr3', 0) != 0
                            or f.get('low_cr3_entries', 0) != 0
                            or f.get('guarded_demoted', 0) != 0
                            or f.get('relink_upgraded', 0) != 0
                            or f.get('low_cr3_active', 0) != 0
                            or f.get('ctlb_fills', 0) < 1):
                        problems.append(f"cpu{v} D3 guard fkeys={f}: want guarded=0 checked_cross>=1 ctlb_fills>=1 and no low-CR3")
                    gm = f.get('guard_misses', 0)
                    if name in ('guard-cr3', 'guard-local') and gm < 2 or name == 'guard-hits' and gm > 4:
                        problems.append(f'cpu{v} guard misses {gm}')
                    if name == 'guard-local':
                        d0 = P.SYS_D(v)
                        ev = k1.get('region_evidence') or {}
                        edges = ev.get('checked_edges', [])
                        local_edges = ev.get('local_edges', [])
                        if not any(e['source_rip'] == d0 + GS and e['target_rip'] == d0 + PY and e['slot_active_for_source_ctx'] for e in edges):
                            problems.append(f'cpu{v} guard-local missing cross-page checked edge GS->PY: {edges}')
                        if is_store:
                            if local_edges or not any(e['source_rip'] == d0 + PZ and e['target_rip'] == d0 + PY and e['slot_active_for_source_ctx'] for e in edges):
                                problems.append(f'cpu{v} guard-local D12 missing checked edge PZ->PY or unexpected local_edges={local_edges}')
                        else:
                            if any(e['source_rip'] == d0 + PZ for e in edges):
                                problems.append(f'cpu{v} guard-local unexpected checked edge from same-page S_local: {edges}')
                            if not any(e['source_rip'] == d0 + PZ and e['target_rip'] == d0 + PY and e['target_local_inbound'] is True and e['enters_body'] is True for e in local_edges):
                                problems.append(f'cpu{v} guard-local missing same-page direct local edge PZ->PY (total={len(local_edges)}, tail={local_edges[-8:]})')
                if out and name == 'guard-hits' and not check and not os.environ.get('NATEMU_PIC_TEST'):
                    base, base_probs = run(a, dict(prog, guards='off'), extra, check=check, tag='-noguards')
                    problems += [f'guard-hits baseline: {p}' for p in base_probs]
                    for v, (c, b) in enumerate(zip(out['cpus'], base['cpus'] if base else [])):
                        dm = c['stats']['k1'].get('dispatch_misses', 0)
                        base_dm = b['stats']['k1'].get('dispatch_misses', 0)
                        if dm < 1 or base_dm < 1 or dm > base_dm + 16:
                            problems.append(f'cpu{v} guard-hits dispatch_misses={dm}, baseline(guards=off)={base_dm}, want >=1 and <= baseline+16')
                # Step S3 unconditional D3 zero-store + `NATEMU_LINK_FORM=plain` rejection matrix (`guard-cr3`, 1 vCPU).
                if out and name == 'guard-cr3' and n == 1 and not extra and not check and not os.environ.get('NATEMU_PIC_TEST') and not os.environ.get('NATEMU_K1_SUBRUN'):
                    z_out, z_probs = run(a, dict(prog, store_off=True), extra, check=check, tag='-zstore')
                    problems += [f'zero-store guard-cr3: {p}' for p in z_probs]
                    for v, c in enumerate(z_out['cpus'] if z_out else []):
                        fk = c['stats']['k1'].get('fkeys', {})
                        rl = c['stats']['k1'].get('relink', {})
                        if (c['stats']['k1']['store'][0] != 0
                                or rl.get('relinked', 0) != 0 or rl.get('suspended', 0) != 0
                                or fk.get('links_guarded', 0) != 0 or fk.get('links_checked_cross', 0) < 1
                                or fk.get('ctlb_fills', 0) < 1 or fk.get('guard_misses', 0) < 2):
                            problems.append(f"zero-store guard-cr3 cpu{v} store={c['stats']['k1']['store']} relink={rl} fkeys={fk}")
                    for gmode in ('on', 'off'):
                        zc_out, zc_probs = run(a, dict(prog, store_off=True, link_form='checked', guards=gmode), extra, check=check, tag=f'-zchecked-{gmode}')
                        problems += [f'zero-store checked guards={gmode}: {p}' for p in zc_probs]
                        for v, c in enumerate(zc_out['cpus'] if zc_out else []):
                            fk = c['stats']['k1'].get('fkeys', {})
                            if c['stats']['k1']['store'][0] != 0 or fk.get('links_guarded', 0) != 0 or fk.get('links_checked_cross', 0) < 1:
                                problems.append(f"zero-store checked guards={gmode} cpu{v} store={c['stats']['k1']['store']} fkeys={fk}")
                    for rej_tag, rej_store_off in (('pos-store', None), ('zero-store', '1')):
                        rej_env = dict(os.environ, NATEMU_LINK_FORM='plain', NATEMU_GUARDS='on', NATEMU_PIC='off')
                        if rej_store_off:
                            rej_env['NATEMU_STORE_OFF'] = rej_store_off
                        else:
                            rej_env.pop('NATEMU_STORE_OFF', None)
                        rej_rc, _, rej_err = s3.driver(a.host, a.runtime, a.fexc, s3.smp_description(prog), a.out / 'work' / f"{prog['name']}-plain-rej-{rej_tag}", ['--page-currency', a.page_currency], timeout=a.timeout, env=rej_env, shape=False)
                        if rej_rc == 0 or 'NATEMU_LINK_FORM=plain was retired in S3' not in rej_err:
                            problems.append(f'{rej_tag} NATEMU_LINK_FORM=plain rejection failed: rc={rej_rc} err={rej_err[-300:]!r}')
                # S4a D12 / S3 D3: `low-cr3` uses D12 (`links==0`) in store mode, D3 checked links in zero-store.
                if out and name in LOW_CR3 and not check and not os.environ.get('NATEMU_PIC_TEST'):
                    for v, c in enumerate(out['cpus']):
                        k1 = c['stats']['k1']
                        fk = k1.get('fkeys', {})
                        if not a.store_off and k1['store'][0] < 1:
                            problems.append(f"cpu{v} store={k1['store']}, want store_regions >= 1")
                        cross_bad = (fk.get('links_checked_cross', 0) != 0 or c['stats']['links'] != 0) if k1['store'][0] >= 1 else fk.get('links_checked_cross', 0) < 1
                        if (fk.get('links_guarded', 0) != 0
                                or cross_bad
                                or fk.get('links_plain_low_cr3', 0) != 0
                                or fk.get('low_cr3_entries', 0) != 0
                                or fk.get('guarded_demoted', 0) != 0
                                or fk.get('relink_upgraded', 0) != 0
                                or fk.get('low_cr3_active', 0) != 0
                                or fk.get('ctlb_fills', 0) < 1):
                            problems.append(f'cpu{v} low-cr3 store={k1["store"]} links={c["stats"]["links"]} fkeys={fk}')
                    if n == 1 and not extra and not os.environ.get('NATEMU_K1_SUBRUN'):
                        guards_expected = a.page_currency == 'on' and prog.get('guards') != 'off'
                        zprog = dict(prog, store_off=True)
                        for sub_tag, sub_prog, expect_ctlb in (
                                ('-zstore', zprog, guards_expected),
                                ('-zstore-noguards', dict(zprog, guards='off'), False),
                                ('-zstore-lowcr3off', dict(zprog, low_cr3='off'), guards_expected),
                        ):
                            sub_out, sub_probs = run(a, sub_prog, extra, check=check, tag=sub_tag)
                            problems += [f'zero-store low-cr3 {sub_tag}: {p}' for p in sub_probs]
                            for v, c in enumerate(sub_out['cpus'] if sub_out else []):
                                f = c['stats']['k1'].get('fkeys', {})
                                r = c['stats']['k1'].get('relink', {})
                                if (c['stats']['k1']['store'][0] != 0
                                        or f.get('links_guarded', 0) != 0 or f.get('links_checked_cross', 0) < 1
                                        or f.get('links_plain_low_cr3', 0) != 0 or f.get('low_cr3_entries', 0) != 0
                                        or f.get('guarded_demoted', 0) != 0 or f.get('relink_upgraded', 0) != 0
                                        or f.get('low_cr3_active', 0) != 0
                                        or r.get('relinked', 0) != 0 or r.get('suspended', 0) != 0
                                        or (expect_ctlb and f.get('ctlb_fills', 0) < 1)):
                                    problems.append(f'cpu{v} zero-store low-cr3 {sub_tag} store={c["stats"]["k1"]["store"]} relink={r} fkeys={f}')
                                if want:
                                    problems += [f'zero-store low-cr3 {sub_tag} {p}' for p in s3.smp.compare(prog, s3.vm_state(prog, sub_out), want)]
                                allowed = EITHER[name](v, a.k) if callable(EITHER[name]) else EITHER[name]
                                for reg, ok in allowed.items():
                                    got = smp.num(c['gpr'][P.REGS.index(reg)])
                                    if got not in ok:
                                        problems.append(f'zero-store low-cr3 {sub_tag} cpu{v} {reg} = {got:#x}, allowed {[hex(x) for x in sorted(ok)]}')
                if out and name == 'link-two-forms' and not os.environ.get('NATEMU_PIC_TEST'):
                    for v, c in enumerate(out['cpus']):
                        d_v = P.SYS_D(v)
                        k1 = c['stats']['k1']
                        fk = k1.get('fkeys', {})
                        rl = k1.get('relink', {})
                        ev = k1.get('region_evidence') or {}
                        edges = ev.get('checked_edges', [])
                        gs_pre_rip = d_v + GS
                        has_gs_pre = any(e['source_rip'] == gs_pre_rip and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges)
                        has_gs2_post = any(e['source_rip'] == d_v + GS2 and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges)
                        cross_ok = (fk.get('links_checked_cross', 0) == 0 and c['stats']['links'] == 0) if k1['store'][0] >= 1 else fk.get('links_checked_cross', 0) >= 2
                        if ((not a.store_off and k1['store'][0] < 1) or rl.get('relinked', 0) != 0 or rl.get('suspended', 0) != 0
                                or fk.get('links_guarded', 0) != 0 or not cross_ok
                                or not (has_gs_pre and has_gs2_post)):
                            problems.append(f'cpu{v} link-two-forms store={k1["store"]} links={c["stats"]["links"]} relink={rl} fkeys={fk} has_gs_pre={has_gs_pre} has_gs2_post={has_gs2_post} edges={edges}')
                if out and name == 'alias-remap' and not os.environ.get('NATEMU_PIC_TEST'):
                    for v, c in enumerate(out['cpus']):
                        k1 = c['stats']['k1']
                        fk = k1.get('fkeys', {})
                        cross_ok = (fk.get('links_checked_cross', 0) == 0 and c['stats']['links'] == 0) if k1['store'][0] >= 1 else fk.get('links_checked_cross', 0) >= 1
                        if (not a.store_off and k1['store'][0] < 1) or fk.get('links_guarded', 0) != 0 or not cross_ok:
                            problems.append(f'cpu{v} alias-remap store={k1["store"]} links={c["stats"]["links"]} fkeys={fk}')
                # A block's death undoes its links out by its outbound list: no pass over the records (the pass's records count as scanned).
                for v, c in enumerate(out['cpus'] if out and name in NO_SWEEP else []):
                    if c['stats']['k1']['scanned']:
                        problems.append(f"cpu{v} scanned {c['stats']['k1']['scanned']} records or blocks, want none (no pass over the link records)")
                # Cross-vCPU reuse: the blocks copied from the pool, and the refusals by reason, per CPU.
                for v, c in enumerate(out['cpus'] if out and name in POOL else []):
                    pool = c['stats']['k1']['pool']
                    if pool['hits'] < POOL_HITS[name]:
                        problems.append(f"cpu{v} pool {pool}, at least {POOL_HITS[name]} blocks copied")
                    # (A refusal for bytes is certain only at one CPU: a peer compiling the same other bytes publishes the entry.)
                    exact = name not in ('pool-smc', 'pool-cross') or len(out['cpus']) == 1
                    if name in POOL_REFUSED and exact and pool['refused'][POOL_REFUSED[name][0]] < POOL_REFUSED[name][1]:
                        problems.append(f"cpu{v} pool {pool}, at least {POOL_REFUSED[name][1]} refusals for {POOL_REFUSED[name][0]}")
                # PIC study stage 3: instances, checked links and local (zero-store D3) or D12 store (`links == 0`).
                for v, c in enumerate(out['cpus'] if out and name in PIC else []):
                    k1 = c['stats']['k1']
                    pic = k1['pic']
                    got = (pic[26], pic[28], pic[10])
                    want_min = PIC_MIN[name]
                    is_store = k1['store'][0] >= 1
                    if is_store:
                        if pic[26] < want_min[0] or pic[28] != 0 or pic[10] != 0 or c['stats']['links'] != 0:
                            problems.append(f'cpu{v} D12 (instances, checked, local, links) {(pic[26], pic[28], pic[10], c["stats"]["links"])}, want instances>={want_min[0]} and 0 links')
                    else:
                        if name == 'pic-global-nonpoison' and os.environ.get('NATEMU_PIC_TEST') == 'svc':
                            want_min = (want_min[0], 0, want_min[2])
                        if any(g < w for g, w in zip(got, want_min)):
                            problems.append(f'cpu{v} (instances, checked links, local links) {got}, at least {want_min}')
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
                        if is_store:
                            edges = ev.get('checked_edges', [])
                            if ev.get('local_edges') or not any(e['source_rip'] in (RV1 + 0x800, RV3 + 0x800, RV3 + 0x804) and e['target_rip'] in (RV1, RV3) and e['slot_active_for_source_ctx'] for e in edges):
                                problems.append(f'cpu{v} pic-global-nonpoison D12 missing checked edge ->RV1/RV3 or unexpected local_edges: checked={edges[:8]} local={ev.get("local_edges")}')
                        else:
                            local_edges = ev.get('local_edges', [])
                            if not any(e['source_rip'] in (RV1 + 0x800, RV3 + 0x800, RV3 + 0x804) and e['target_rip'] == RV3 and e['target_local_inbound'] is True and e['enters_body'] is True for e in local_edges):
                                high = [(hex(e['source_rip']), hex(e['target_rip'])) for e in local_edges if e['source_rip'] >= RV1 or e['target_rip'] >= RV1]
                                problems.append(f'cpu{v} pic-global-nonpoison missing LOCAL edge ->RV3 (total={len(local_edges)}, high={high[:16]})')
                    if name == 'pic-flush' and c['stats']['flushes'] < 2:
                        problems.append(f"cpu{v} flushes {c['stats']['flushes']}, want the driver's and the program's")
                for v, c in enumerate(out['cpus'] if out and name == 'place-global' and not os.environ.get('NATEMU_PIC_TEST') else []):
                    reval = c['stats']['k1']['revalidated']
                    want_reval = 2 if (c['stats']['k1']['store'][0] >= 1 and extra) else 1
                    if reval != want_reval:
                        problems.append(f'cpu{v} place-global revalidated = {reval}, want {want_reval} (global L1 must survive CR3 switch without refill)')
                for v, c in enumerate(out['cpus'] if out and name == 'pge-slot-ctx' and not os.environ.get('NATEMU_PIC_TEST') else []):
                    d_v = P.SYS_D(v)
                    ev = c['stats']['k1'].get('region_evidence') or {}
                    edges = ev.get('checked_edges', [])
                    if not any(e['source_rip'] == d_v + GS and e['target_rip'] == d_v + PY and e['slot_active_for_source_ctx'] for e in edges):
                        problems.append(f'cpu{v} pge-slot-ctx missing active CHECKED edge GS->PY across PGE flush: {edges}')
                # Perf chunk 11: the record area filled (more links made than it holds, no flush but the driver's first)
                # and each fill cost at most two passes over it, each followed by at least a quarter of the area's links.
                # Frame-keyed plan 8.1: at the production size (`--full-links`, no NATEMU_LINK_CAP) the area holds every live
                # block's link points, so the same chain of more than the old 512 Ki links fills it never.
                for v, c in enumerate(out['cpus'] if out and name == 'link-full' else []):
                    count, flushes = c['stats']['k1']['reclaims'][0], c['stats']['flushes']
                    links = c['stats']['links'] + c['stats']['k1'].get('relink', {}).get('relinked', 0)   # (a relink makes a link too)
                    if c['stats']['k1']['store'][0] >= 1:
                        if links != 0 or count != 0 or flushes != 1:
                            problems.append(f'cpu{v} D12 link-full links={links} count={count} flushes={flushes}, want 0, 0, 1')
                    elif CAP == MAX_LINKS:
                        if not (links > CAP and count == 0 and flushes == 1):
                            problems.append(f'cpu{v} links {links}, full {count} times (want none: the production area holds more than {CAP}), flushes {flushes}')
                    elif not (links > CAP and count >= 1 and count <= 1 + 4 * links // CAP and flushes == 1):
                        problems.append(f'cpu{v} links {links}, full {count} times (at most {1 + 4 * links // CAP}; capacity {CAP}), flushes {flushes}')
                # Regions: the row is two regions, the fill ended in the second, links into the other region were met and made
                # checked (natemu_abi::pic::count CHECKED_LINKS: with NATEMU_PIC=off no other link is), the tail's alias was a
                # copy, and nothing flushed (the tail and the blocks after it were placed last: in region 1).
                if out and name == 'regions':
                    is_store = out['cpus'][0]['stats']['k1']['store'][0] >= 1
                    if is_store and n > 1:
                        rows = [c['stats']['k1']['regions'][0] for c in out['cpus']]
                        ats = [c['stats']['k1']['regions'][1] for c in out['cpus']]
                        copies = sum(c['stats']['k1']['reuse']['copies'] for c in out['cpus'])
                        r1_edge = any(
                            e['source_region'] == 1 and e['slot_region'] == 1 and e['slot_active_for_source_ctx']
                            for c in out['cpus']
                            for e in (c['stats']['k1'].get('region_evidence') or {}).get('checked_edges', [])
                        )
                        if any(r != 2 for r in rows) or 1 not in ats or copies < 1 or not r1_edge or any(c['stats']['links'] != 0 for c in out['cpus']):
                            problems.append(f"SMP D12 regions rows={rows} ats={ats} copies={copies} r1_edge={r1_edge}")
                    else:
                        for v, c in enumerate(out['cpus']):
                            k1 = c['stats']['k1']
                            row, at, far = k1['regions']
                            cross = k1.get('fkeys', {}).get('links_checked_cross', 0)
                            ev = k1.get('region_evidence') or {}
                            r1_edge = any(
                                e['source_region'] == 1 and e['slot_region'] == 1 and e['slot_active_for_source_ctx']
                                for e in ev.get('checked_edges', [])
                            )
                            d3_bad = (far < 1 or cross < 1) if not is_store else (far != 0 or cross != 0 or c['stats']['links'] != 0)
                            if (row, at) != (2, 1) or d3_bad or k1['reuse']['copies'] < 1 or c['stats']['flushes'] != 1 or not r1_edge:
                                problems.append(f"cpu{v} regions {[row, at, far]} cross={cross} r1_edge={r1_edge} links={c['stats']['links']} "
                                                f"checked links {k1['pic'][28]}, copies {k1['reuse']['copies']}, flushes {c['stats']['flushes']}, code used {k1['used'][0]:#x}")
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
                # D8 / D12 (store) / D3 (zero-store) Region-3 runtime proof (`regions-guard`).
                if out and name == 'regions-guard' and not check and not os.environ.get('NATEMU_K1_SUBRUN'):
                    d0 = P.SYS_D(0)
                    c = out['cpus'][0]
                    k1 = c['stats']['k1']
                    f = k1.get('fkeys', {})
                    ev = k1.get('region_evidence') or {}
                    is_store = k1['store'][0] >= 1
                    want_elr = (CODE_VA + (8 << 30) if is_store else CODE_VA) + 3 * REGION_BYTES + GUARD_MISS + 4
                    if k1['store'][0] < 1 or k1['regions'][:2] != [4, 3] or c['stats']['flushes'] != 1:
                        problems.append(f"regions-guard store={k1['store']} regions={k1['regions']} flushes={c['stats']['flushes']} (want store>=1, [4, 3, ...] and 1 flush)")
                    cross_bad = (f.get('links_checked_cross', 0) != 0 or c['stats']['links'] != 0) if is_store else f.get('links_checked_cross', 0) < 1
                    if (f.get('links_guarded', 0) != 0 or cross_bad
                            or f.get('links_plain_low_cr3', 0) != 0 or f.get('low_cr3_entries', 0) != 0
                            or f.get('guarded_demoted', 0) != 0 or f.get('relink_upgraded', 0) != 0
                            or f.get('low_cr3_active', 0) != 0 or f.get('ctlb_fills', 0) < 1
                            or f.get('guard_misses', 0) < 1 or f.get('guard_miss_elr', 0) != want_elr):
                        problems.append(f"regions-guard fkeys={f} links={c['stats']['links']} guard_miss_elr={f.get('guard_miss_elr', 0):#x} (want {want_elr:#x})")
                    if (not is_store and k1.get('r3_linker_traps', 0) < 1) or k1.get('r3_split_completions', 0) != 0:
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
                    # Paired K=1 vs K=16 check with perf resident + NATEMU_MISS_FAST=on:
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
                        if dm1 < 1 or fm1 < 1 or (not is_store and lt1 < 1):
                            problems.append(f"regions-guard K=1 warmup counts non-zero check failed: dispatch_misses={dm1}, fast_miss.taken={fm1}, r3_linker_traps={lt1}")
                        if lt16 != lt1 or not (0 <= dm16 - dm1 <= 1) or not (0 <= fm16 - fm1 <= 1) or r14_16 - r14_1 != 15:
                            problems.append(f"regions-guard K=16 vs K=1: r3_linker_traps {lt1}->{lt16}, dispatch_misses {dm1}->{dm16}, fast_miss {fm1}->{fm16}, r14 {r14_1}->{r14_16}")
                # Multi-region D3 (`regions-low-cr3`): no low-CR3 demotion, cross-page/far edges checked in region 3.
                if out and name == 'regions-low-cr3' and not check and not os.environ.get('NATEMU_K1_SUBRUN'):
                    d0 = P.SYS_D(0)
                    c = out['cpus'][0]
                    k1 = c['stats']['k1']
                    f = k1.get('fkeys', {})
                    ev = k1.get('region_evidence') or {}
                    is_store = k1['store'][0] >= 1
                    if (not a.store_off and not is_store) or k1['regions'][:2] != [4, 3] or c['stats']['flushes'] != 1:
                        problems.append(f"regions-low-cr3 store={k1['store']} regions={k1['regions']} flushes={c['stats']['flushes']}")
                    cross_bad = (f.get('links_checked_cross', 0) != 0 or c['stats']['links'] != 0) if is_store else f.get('links_checked_cross', 0) < 2
                    if (f.get('links_guarded', 0) != 0 or cross_bad
                            or f.get('links_plain_low_cr3', 0) != 0 or f.get('low_cr3_entries', 0) != 0
                            or f.get('guarded_demoted', 0) != 0 or f.get('relink_upgraded', 0) != 0
                            or f.get('low_cr3_active', 0) != 0 or f.get('ctlb_fills', 0) < 1):
                        problems.append(f"regions-low-cr3 links={c['stats']['links']} fkeys={f}")
                    gs_edge = [e for e in ev.get('checked_edges', []) if e['source_rip'] == d0 + GS and e['target_rip'] == d0 + PY]
                    far_edge = [e for e in ev.get('checked_edges', []) if e['source_rip'] == d0 + GS2 and e['target_rip'] == d0 + GS3]
                    if not gs_edge or any(e['source_region'] != 3 or e['slot_region'] != 3 or not e['slot_active_for_source_ctx'] for e in gs_edge):
                        problems.append(f"regions-low-cr3 GS->PY checked_edges={gs_edge}")
                    if not far_edge or any(e['source_region'] != 3 or e['target_body_region'] >= 3 or e['slot_region'] != 3 or not e['slot_active_for_source_ctx'] for e in far_edge):
                        problems.append(f"regions-low-cr3 checked_edges={far_edge}")
                    # NATEMU_LOW_CR3=off control:
                    off, off_probs = run(a, dict(prog, low_cr3='off'), extra, check=check, tag='-lowcr3off')
                    problems += [f'low-cr3=off: {p}' for p in off_probs]
                    for oc in (off['cpus'] if off else []):
                        ok1 = oc['stats']['k1']
                        of = ok1.get('fkeys', {})
                        o_store = ok1['store'][0] >= 1
                        ocross_bad = (of.get('links_checked_cross', 0) != 0 or oc['stats']['links'] != 0) if o_store else of.get('links_checked_cross', 0) < 2
                        if ((not a.store_off and not o_store) or of.get('links_plain_low_cr3', 0) != 0 or of.get('low_cr3_entries', 0) != 0
                                or of.get('guarded_demoted', 0) != 0 or of.get('low_cr3_active', 0) != 0
                                or of.get('links_guarded', 0) != 0 or ocross_bad):
                            problems.append(f'regions-low-cr3 low-cr3=off unexpected fkeys={of}')
                        for reg, ok in EITHER[name].items():
                            got = smp.num(oc['gpr'][P.REGS.index(reg)])
                            if got not in ok:
                                problems.append(f'regions-low-cr3 low-cr3=off {reg}={got:#x}, allowed {ok}')
                seen = {}
                if out and name in EITHER:
                    for v, c in enumerate(out['cpus']):
                        allowed = EITHER[name](v, a.k) if callable(EITHER[name]) else EITHER[name]
                        got = {r: smp.num(c['gpr'][P.REGS.index(r)]) for r in allowed}
                        seen[v] = got
                        problems += [f'cpu{v} {r} = {got[r]:#x}, allowed {[hex(x) for x in sorted(ok)]}' for r, ok in allowed.items() if got[r] not in ok]
                # Step S3 (unconditional D3): zeroed relink/susp fields + cross-page checked links on relink programs.
                for v, c in enumerate(out['cpus'] if out and name in RELINK_LEAST and not os.environ.get('NATEMU_PIC_TEST') else []):
                    k1 = c['stats']['k1']
                    got = k1.get('relink', {})
                    fk = k1.get('fkeys', {})
                    want_relink = {f: m(a.k) if callable(m) else m for f, m in RELINK_LEAST[name].items()}
                    problems += [f'cpu{v} relink {f} = {got.get(f, 0)}, want {m}' for f, m in want_relink.items() if got.get(f, 0) != m]
                    cross_bad = (fk.get('links_checked_cross', 0) != 0 or c['stats']['links'] != 0) if k1['store'][0] >= 1 else fk.get('links_checked_cross', 0) < 1
                    if fk.get('links_guarded', 0) != 0 or fk.get('links_plain_low_cr3', 0) != 0 or cross_bad:
                        problems.append(f'cpu{v} relink store={k1["store"]} links={c["stats"]["links"]} fkeys={fk}')
                    if name == 'relink-reclaim' and k1['store'][0] == 0 and k1['reclaims'][0] < 1:
                        problems.append(f"cpu{v} no reclaim at capacity {RR_CAP}")
                stats = out and [{k: c['stats'].get(k) for k in ('requests', 'compiles', 'flushes', 'shadow_resets', 'links', 'unlinks', 'k1')} for c in out['cpus']]
                entry = {'name': prog['name'], 'max_block': extra[0] if extra else None, 'check': check, 'problems': problems, 'seen': seen, 'stats': stats}
                report.append(entry)
                print(json.dumps(entry), flush=True)
                failures += [f"{prog['name']}{' (max-block 1)' if extra else ''}{'' if check else ' (no check)'}: {p}" for p in problems]
    # The two-way L1 programs' dispatcher-miss counts (differences of runs at different round counts, from a perf resident).
    # (Not under a PIC test mode: `svc` fills no L1 at all.)
    for n in a.cpus:
        for name in [x for x in COUNT_CHECKS if (n, x, 0) in mine and not os.environ.get('NATEMU_PIC_TEST')]:
            failures += l1_counts(a, n, name, report)
    # The page-currency record's counters (one run each, under the `page-study` resident; none under a PIC test mode: it fills no record).
    for n in a.cpus:
        for name in [x for x in PAGE_RUNS if (n, x, int(x in adv_setup(0))) in mine and not os.environ.get('NATEMU_PIC_TEST')]:
            failures += page_counts(a, n, name, report)
    for n in a.cpus:
        for name in [x for x in ('page-counts', 'miss-counts') if (n, x, 0) in mine and not os.environ.get('NATEMU_PIC_TEST')]:
            failures += diff_counts(a, n, name, report)
        for name in [x for x in RELINK_COUNTS if (n, x, 0) in mine and not os.environ.get('NATEMU_PIC_TEST')]:
            failures += relink_counts(a, n, name, report)
        for name, mode, want in [m for m in PAGE_MODE_RUNS if (n, m[0], int(m[0] in adv_setup(0))) in mine and not os.environ.get('NATEMU_PIC_TEST')]:
            failures += page_mode_run(a, n, name, mode, want, report)
    for n in a.cpus:
        for name in [x for x in adv_setup(0) if (n, x, 1) in mine]:
            prog = adv_program(name, n)
            want = None if name in ADV_EITHER else k1_expected.expected('adv-' + name, n, a.k, prog)
            for extra in ([[]] if name in HOLD else [[], [1]]):
                out, problems = run(a, prog, extra)
                if out and want:
                    problems += s3.smp.compare(prog, s3.vm_state(prog, out), want)
                for v, c in enumerate(out['cpus'] if out and name in ADV_EITHER else []):
                    got = tuple(smp.num(c['gpr'][P.REGS.index(r)]) for r in ('r8', 'r9', 'r10', 'r14'))
                    if got not in ADV_EITHER[name]: problems.append(f'cpu{v} (r8, r9, r10, r14) = {got}')
                entry = {'name': prog['name'], 'max_block': extra[0] if extra else None, 'problems': problems,
                         'stats': out and [c['stats'].get('k1') for c in out['cpus']]}
                report.append(entry)
                print(json.dumps(entry), flush=True)
                failures += [f"{prog['name']}{' (max-block 1)' if extra else ''}: {p}" for p in problems]
    # Fault-around chunk 2: the fill programs (1 vCPU; on the first shard).
    if 1 in a.cpus and a.shard[0] == 1:
        failures += fill_runs(a, report)
    # Counts: translation requests and compiles must not grow with the rounds.
    counts = {}
    if a.programs or a.shard[0] != 1: a.host = a.base_host = None
    for label, host, runtime in (('k1', a.host, a.runtime), ('base', a.base_host, a.base_runtime)):
        if not host: continue
        for k in (a.k, 2 * a.k):
            out, problems = run(a, program('cr3-switch', 1, k), [], host, runtime, f'-{label}-{k}')
            c = out and out['cpus'][0]
            counts[f'{label}-{k}'] = c and {x: c['stats'].get(x) for x in ('requests', 'compiles', 'flushes', 'k1')}
            if label == 'k1': failures += [f'counts k={k}: {p}' for p in problems]
    print('counts', json.dumps(counts), flush=True)
    k1 = [counts.get(f'k1-{k}') for k in (a.k, 2 * a.k)]
    if not a.programs and a.shard[0] == 1 and (not all(k1) or k1[0]['requests'] != k1[1]['requests'] or k1[0]['compiles'] != k1[1]['compiles']):
        failures.append(f'counts: requests or compiles grow with the rounds: {k1}')
    (a.out / 'k1.json').write_text(json.dumps({'report': report, 'counts': counts, 'failures': failures}, indent=1) + '\n')
    case_results.write_report(a.out, report, failures)
    for f in failures: print('FAIL', f)
    sys.exit(1 if failures else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
