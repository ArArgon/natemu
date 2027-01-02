//! General block execution (slices 1 and 2): the vCPU's x86 architectural state bank,
//! the record the resident and the host exchange per translation, the private layout
//! of the execution mode (code cache included), and the resident entries generated code makes.
//!
//! Flow: blocks stay in the vCPU's resident code cache ([`cache`]). At a block
//! exit the resident's dispatcher looks up the next RIP (L1, then L2); only a
//! miss asks the host for code (`hvc #TRANSLATE_HVC`): the resident walks the fetch
//! and marks the pages as code, the host copies the bytes from those guest-physical
//! pages, compiles and admits one block into the staging area
//! and replies; the resident places it in the cache and enters it. A literal exit
//! (a [`LinkPoint`]) goes through the resident's linker instead, which finds the
//! target the same way and then patches the exit into a direct branch to it, so a
//! linked edge never leaves generated code. Shadow misses are served in the resident.
use crate::{
    PRIVATE,
    paging::{self, Control},
};

/// `Shared::mode` of the execution mode. 34: `Control` dropped `armed`/`armed_words` and gained tail/stop-test fields (a
/// resident of another layout stops at its start, as for any other mode, instead of faulting at EL1).
/// 36: adds `REQUEST_CHECK_TRANSLATE` (`3`).
/// 37: S3 per-vCPU state out of records (`Block::checked`/`lnext`, `LINEAR_HEADS`, `TL1_PAGES` -> `L1_PAGES` + `L1_GLOBAL_PAGES`).
/// 38: S3b VM-wide flush barrier (`Control::away`, `shadow_generation`, `barrier_epoch`, `barrier_requests`, `barrier_joins`).
/// 39: S3b `GLOBAL_VA` layout (`HOST_AWAY` + `SPLIT_SEQ` before `EVENTS`, `io_test` stride 128).
/// 40: S3b 256-stripe per-page seqlock `SPLIT_GEN[256]` replacing global `SPLIT_SEQ`.
/// 41: S4a shared-store placement, `ChunkTable`, `PAGE_L1_HEADS` + `L1_ARENA`, `SYS_REC_CHUNKS`, D14.
/// 42: U1, the unified store's clean-up: one layout (the store always on, each vCPU's private code its head alone) and the
/// mechanisms of the staged design removed (`Control`, `Block` and the lookup area's layout change).
/// 43: U2/U3 (docs/restructure/u2-u3-impl.md, piece 0): `store::Header::armed`/`gen16_wraps` and the `synced` page,
/// `Block::spec`/`stamp`, `L1FrameItem::lnext` with the linear heads ([`cache::LIN_LOCAL`]), `Control`'s unified counters.
/// 44: U3 guard A (piece 8): the guard stub is 16 words and compares its page's code generation
/// ([`cache::guard_words`], [`cache::ctlb_entry`], `GUARD_LEAD` 64).
/// 45: U3: each vCPU's stop RIP and host fences published beside `synced` ([`cache::store::limits_at`]).
/// 46: `Block::adopters`, `Unified::adoption_refills`.
/// 47: U6: `Control::sys_current`.
/// 49: U6 experiment 1 (its branch's 47 and 48, renumbered over the other U6 track's 47): the counters
/// (`Unified::link_none`, `links_checked_by`, `transfers_checked`, `cold_exits_by`, ...), forwarding at dead guard
/// stubs (`Control::guard_dead_stub`), the global-page code TLB ([`cache::GTLB`]: supervisor blocks of global pages
/// get guard stubs, the supervisor space maps the code TLB's block too), `Control::synced_kicked`.
/// 50: U6 experiment 1, the position-independent guard: a code-TLB entry's frame is 27 bits and bit 27 says the page
/// can run position-independent code ([`cache::ctlb_entry`]); a [`cache::GUARDED`] [`cache::PIC`] translation has
/// a stub before its lead ([`cache::guard_words_pic`]); `Control::gtlb_off` removed.
/// 51: U6 (docs/restructure/u6-locks.md): `Control::low_cr3_off`, `Control::low_cr3`; `Unified::low_cr3_entries`,
/// `l1_direct_fills`.
/// 52: `Unified::sys_current_misses`; [`cache::SYS_CURRENT`] 32.
/// 53: U7 (docs/restructure/u7-compat.md): `Control::sys_regions`; a [`cache::Control::sys_current`] entry carries no
/// INVLPG serial (INVLPG and #PF empty the entries of their 2 MiB region instead); two entries a set
/// ([`cache::SYS_CURRENT`] 64).
/// 54: U7 (docs/restructure/u7-io5.md): the shared L2 files a record that runs at one address under [`crate::fkeys::hash_at`] (a translation stays
/// under [`crate::fkeys::hash`]); `Unified::l2_finds`, `l2_read`.
/// 58: the guard-dead change (`Control::guard_far_test`, `Unified::forward_none` 5 entries, `guard_checked`); 56 and 57 were
/// unlanded branches (`xpage-memory`).
/// 59: a guest-RAM page's IPA by arithmetic (`Control::ram_ipa`, docs/work/shadow-fault-cost.md).
/// 60: PCID stages 1 and 2 (docs/restructure/pcid-design.md section 5): `Control::pcid`, `pcid_held`, `pcid_seen`,
/// `pcid_slots`, `writer_slots`, `pcid_switch`; [`system::INVPCID`].
/// 61: PCID stage 3, the code TLB per slot: `Control::ctlb_gen`, `pcid_code`, `ctlb_globals`.
/// 62: the re-armable ACPI mailbox (docs/restructure/distro-boot-design.md 2.2): each vCPU's [`Wake`] record at
/// [`WAKE_OFFSET`], mapped by the host and read by the resident.
/// 63: the L1 set index hashed ([`cache::l1_set_of`]: RIP bits 14:0 folded with 29:15 and 44:30), in the dispatcher's
/// probe and every slot index the resident and the host compute.
/// 64: private dirty-group bitmaps in [`cache::Control`] (`l1_dirty_any`, `l1_dirty`, `gtlb_dirty`) and `global_epoch`-tagged [`cache::LIN_GLOBAL`].
/// 65: partition-wide Hyper-V synthetic MSRs (`cache::HV_MSRS`) in `GLOBAL_VA`.
/// 66: Tier-0 promotion foundation (`Control::promotion`, `promotion_threshold`, `promotion_budget_bytes`,
/// `promotion_force_rip*`, `promotion_nomination`, `promotion_deferred`, `promotion_stats`,
/// `store::PromotionStore` at `PROMOTION_OFFSET`, `Block::flags` `SLOTTED` / `DETACHED`).
/// 67: Stage 1 hot-page Tier-0 promotion (`store::PROMOTION_HOT_PAGE`, `PromotionStore::hot_pages`,
/// `Control::promotion_warm_threshold`, `promotion_hot_threshold`, `promotion_fallback_samples`,
/// `hot_page_queue`, and `PromotionStats::{warm_pages, turnover_*, fallback_stops}`).
/// 68: Stage 2 Variant C multiblock regions (`Block::REGION = 1 << 29`, `Block::{span_lo, region_stops}`,
/// `State::region_request`, `NFXOBJ` v6 `RegionStop`).
/// 69: Removed dead `pic-count` and `dispatch-study` features, `PIC_FRAMES` lookup area, and dead `Control` fields
/// (`computed_stubs`, `tl1_walked`, `fkey_entries`, `fkey_full`, `slot_rebinds`, and `pic::count::MISS_*`).
/// 70: Partition-wide host CPU identity overrides (`cache::HOST_CPU`, [`crate::cpu::HostCpu`]) in `GLOBAL_VA`.
/// 71: Removed legacy `SLOTTED`/`DETACHED` promotion (`PROMOTION_SLOT`/`IDENTICAL`/`FEXC`, `REQUEST_PROMOTE`,
/// `PromotionNomination`/`PromotionDeferred`, `Control::multiblock`); Variant C hot-page promotion is the sole
/// promotion implementation (`Control::promotion` boolean 0/1).
/// 72: Non-global upper-half supervisor code guards in per-slot `CTLB`: `Block::GUARDED_GLOBAL = 1 << 27` distinguishes
/// `GTLB`-guarded blocks from `CTLB`-guarded blocks, and `ctlb_entry` packs 26-bit frame + bit 26 upper-half tag.
/// 73: `cache::TABLE_PAGES` and `cache::IoWindow::tables_written` removed.
/// 74: Partition-wide EL1 resident port mirrors (`cache::PORTS`, [`cache::ResidentPorts`]) in `GLOBAL_VA`.
/// 75: Live device memory (`cache::LIVE`, [`cache::LiveRegions`]) and its alias window ([`LIVE_VA`]).
/// 76: `cache::MAX_LIVE` 4096 (was 1024).
/// 77: Expanded `writers` (`512 Ki` entries, window `64`) and shared `PtPage`-pooled `root_cache` (`2048` PT pages).
/// 78: `MAX_LINK_POINTS` 8 (was 4), `REGION_MAX_WORDS_TO_STOP` 512 (was 256).
/// 79: 4-way `DL1` experiment (reverted to 2-way `DL1`: `L1_SET_BITS = 15`, `L1_WAYS = 2`, `SEGMENT_SLOTS = [3, 5]`).
/// 80: `Control::flag_lookahead_off` (`debug.translation.flag_lookahead`).
/// 81: pure-integer EL1 fast `SYSCALL`/`SYSRET` gate (`Control::fast_sys`).
/// 82: Hot/cold deduplication (split blocks store only `[hot_size..code_size)` in cold, `Block::code = cold_start - hot_size`)
/// and `Block::tramp_mask: u16` (only hot-referenced exits `> hot_size` allocate pre-body trampolines).
/// 83: Bijective XOR-hashed `CTLB` (`(va >> 12) ^ (va >> 27)`), `guard_words_pic` (`GUARD_MISS_ADR_PIC = 52`,
/// `b GUARD_MISS` at `+56`), and distinct `fkeys::hash_translation` L2 key.
pub const MODE: u64 = 83;
/// Whether the resident accepts `Shared::mode` to enter execution mode before touching [`cache::Control`].
pub const fn mode_accepted(mode: u64) -> bool {
    mode == MODE
}
/// Resident → host: translate at `cpu.rip` (state record holds the request).
pub const TRANSLATE_HVC: u64 = 0x4b;
/// The GIC SGI a resident sends a peer to stop it ([`STOP_WORD`]; `ICC_SGI1R_EL1`). The host's doorbell for vCPU v is
/// the SPI `spi_base + v` (`hv_gic_set_spi`), routed to it.
pub const KICK_SGI: u64 = 1;
/// Arm interrupt affinity, independent of the guest's linear x86 APIC IDs.
/// Sixteen targets per affinity group avoid depending on GIC range-selector support.
pub const fn vcpu_affinity(v: usize) -> u64 {
    ((v as u64 >> 4) << 8) | (v as u64 & 15)
}
pub const fn vcpu_sgi(v: usize) -> u64 {
    KICK_SGI << 24 | ((v as u64 >> 4) << 16) | (1 << (v % 16))
}
pub const fn vcpu_mask(count: u64) -> u64 {
    if count == 0 {
        0
    } else {
        u64::MAX >> (64 - count)
    }
}
/// A precise stop by the private tail (shared-code plan, section 5): the resident's IRQ handler (a doorbell: a host SPI or
/// a peer's SGI) stops a vCPU interrupted in the dispatcher, L1 or at a block's first word at once; interrupted inside a
/// block, it copies the block into the tail slot ([`cache::TAIL`]) with every exit (each link point's first word and
/// its `svc` word, and the computed exit's `b`) this `brk` ([`tail_word`] for the other words) and resumes there, so the
/// copy stops at the block's next exit with the exit's exact state. No placed code is patched.
pub const STOP_IMM: u16 = 6;
pub const STOP_WORD: u32 = 0xd420_0000 | (STOP_IMM as u32) << 5;

/// `svc` immediates of the resident entries made from generated code (fexc `FexcSvc`). Generated code touches no
/// emulator data: these, the check stubs, aborts and interrupts are its only ways into the resident.
pub mod svc {
    /// A literal exit (a [`super::LinkPoint`]), its target RIP in x0: the linker.
    pub const LINK: u16 = 1;
    /// The dispatcher's L1 miss (resident code in the code area, [`super::cache::DISPATCH`]), the RIP in x0.
    pub const MISS: u16 = 2;
    /// 128/64 unsigned / signed division ([`super::divide`]): x0 high, x1 low, x2 divisor in; x0 quotient, x1
    /// remainder, x2 = 1 for #DE (else 0) out. Nothing else changes.
    pub const DIV_U: u16 = 3;
    pub const DIV_S: u16 = 4;
    /// I6b: an x87 transcendental, remainder, scale or extract instruction ([`crate::x87::helper`]), run whole on the x87
    /// state in the guest-state page: w0 = the instruction's second byte (D9 F0..FF: F2XM1 FYL2X FPTAN FPATAN FXTRACT
    /// FPREM1 FPREM FYL2XP1 FSINCOS FSCALE FSIN FCOS). No register changes; only the page's x87 fields.
    pub const X87: u16 = 5;
    /// I6b (I5c's PCMPxSTRx): FEX's VPCMPISTRX/VPCMPESTRX intermediate ([`crate::strings::pcmpstr`]): v0 = xmm1, v1 =
    /// xmm2/m128, w0 = imm8 | REX.W/VEX.W << 8 | explicit << 9, x1 = RAX and x2 = RDX (explicit forms); w0 out = IntRes2
    /// (bits 15:0) | flags (bits 31:28: SF ZF CF OF as NZCV). Nothing else changes.
    pub const STRING: u16 = 6;
}
/// The 128/64 division of [`svc::DIV_U`] / [`svc::DIV_S`] (FEX's LUDIV/LDIV helpers): the dividend `high:low`
/// by `divisor`, as (quotient, remainder), or `None` for #DE (a zero divisor, or a quotient that does not fit 64
/// bits, signed or unsigned). The signed remainder has the dividend's sign.
pub fn divide(signed: bool, high: u64, low: u64, divisor: u64) -> Option<(u64, u64)> {
    let n = (high as u128) << 64 | low as u128;
    if signed {
        let (n, d) = (n as i128, divisor as i64 as i128);
        let q = n.checked_div(d)?;
        i64::try_from(q).ok().map(|q| (q as u64, (n % d) as u64))
    } else {
        let d = divisor as u128;
        (high < divisor).then(|| ((n / d) as u64, (n % d) as u64))
    }
}
/// The register holding an `nzcv=saved` site's incoming NZCV (`mrs x25, nzcv` at its instruction's start; fexc
/// `FexcPrecision::PreNzcvReg`, the object header's `pre_nzcv_register`).
pub const PRE_NZCV_REG: u8 = 25;

pub const STATE_OFFSET: usize = 0x22000;
pub const STATE_VA: u64 = PRIVATE + STATE_OFFSET as u64;
/// FEX `CpuStateFrame` (one page per vCPU, the guest-state page): the resident's EL1-only alias. Admitted code accesses
/// only its guest-state fields ([`frame::GUEST_STATE`]), through x28 = [`cache::Control::guest_state_va`].
pub const FRAME_OFFSET: usize = 0x23000;
pub const FRAME_VA: u64 = PRIVATE + FRAME_OFFSET as u64;
/// A deterministic test address for the guest-state page's EL0 read/write alias (G1, I1). Production selects a fresh
/// random page in [`GUEST_STATE_SLOT`] per VM; x28 points to that selected page at every block entry, so generated code reaches
/// the guest-state fields at EL0. It lies outside the private window, in the upper Arm translation table's entries
/// 0..255 (`0xffff_0000_0000_0000..0xffff_8000_0000_0000`: non-canonical on x86 with bit 63 set, never a guest shadow,
/// `shadow::Space` refuses it), mapped by both shadow spaces' upper roots through the owner's own tables
/// ([`GUEST_STATE_TABLES`], written by the host, never mapped in the window). Bit 63 matters: Linux's user-access paths
/// fold or refuse an address with it set before any access (`put_user`'s `sar $63; or`, `access_ok`), so a user pointer
/// naming the page faults there, as on x86, instead of the kernel storing into it. Documented deviation: ordinary
/// translated guest accesses can reach the selected page instead of faulting; the rest of its slot is unmapped
/// (#GP/#SS for guest data accesses). Randomization does not isolate the selected page.
/// The page contains designated guest-state fields and padding. The resident rewrites flag bytes and FS/GS bases
/// from its bank at every block entry. Of the flag bytes it reads back DF and, after a CPL-0 block, IF (perf chunk 15):
/// a CPL-0 store to IF's byte acts as CLI/STI would; a CPL-3 store to IF does not change banked IF.
/// Other frame bytes remain guest-accessible.
/// Perf chunk 15 adds two resident-written fields CPL 3 may read there:
/// the event-pending byte (whether an interrupt is pending, which the vCPU's own code sees anyway when IF is set) and the
/// TSC offset (useless without the count: admission refuses counter reads outside a CPL-0 RDTSC, and RDTSC at CPL 3 stays
/// the resident's, which faults under CR4.TSD). Perf chunk 17: IA32_KERNEL_GS_BASE ([`frame::KERNEL_GS_BASE`], 0 at CPL 3)
/// and the GS base are read back after CPL-0 code (a CPL-0 store into either acts as SWAPGS's writes would; a CPL-3 one
/// changes neither). Perf chunk 25: MXCSR's entry value ([`frame::MXCSR`]), which only a translated STMXCSR reads: a store
/// into it changes what that vCPU's STMXCSRs store until its next block entry, as a store into FCW's field changes what
/// its FNSTCWs store. Perf P2: the GDT base and limit a CPL-0 inline VERW reads ([`frame::VERW_GDT_BASE`], 0 at CPL 3): a
/// CPL-0 store into either changes which memory that vCPU's inline VERWs read as its GDT until its next block entry (a load
/// through the shadow at CPL 0, nothing it could not read anyway). Needs 48-bit linear addresses and no LAM: with LA57 it
/// would be canonical, with LAM_SUP it would alias a canonical kernel address (neither is advertised).
pub const GUEST_STATE_VA: u64 = 0xffff_4000_0000_1000;
/// The alias's level-1, level-2 and leaf tables (window pages after the guest-RAM alias's level-2 tables).
const GUEST_STATE_TABLES_START: usize =
    (crate::STACK_TOP - PRIVATE) as usize - STACK_BYTES - 3 * 4096;
pub const GUEST_STATE_TABLES: [usize; 3] = [
    GUEST_STATE_TABLES_START,
    GUEST_STATE_TABLES_START + 4096,
    GUEST_STATE_TABLES_START + 8192,
];
/// The user (CPL 3) space's own level-1 and level-2 tables of the alias's slot (window pages after the user roots): its
/// level 2 links the shared leaf table but maps the user block of data tables, so each space's slot holds only its own
/// class's ([`cache::DL1`]). Written by the host, never mapped in the window.
pub const GUEST_STATE_USER_TABLES: [usize; 2] =
    [crate::shadow::USER_UPPER_ROOT + 4096, crate::shadow::USER_UPPER_ROOT + 8192];
const _: () = assert!(GUEST_STATE_USER_TABLES[1] + 4096 <= crate::SHARED_OFFSET);
/// The alias's top-level slot (512 GiB, 2^27 pages, one upper-root entry): every address walks only the owner's tables.
pub const GUEST_STATE_SLOT: core::ops::Range<u64> =
    (GUEST_STATE_VA & !((1 << 39) - 1))..(GUEST_STATE_VA & !((1 << 39) - 1)) + (1 << 39);
const _: () = assert!(
    GUEST_STATE_SLOT.start >= 0xffff_0000_0000_0000
        && GUEST_STATE_SLOT.end <= crate::shadow::HIGH_BASE
);
/// A complete aligned frame page inside the reserved noncanonical slot.
pub const fn guest_state_alias_valid(va: u64) -> bool {
    va >= GUEST_STATE_SLOT.start && va < GUEST_STATE_SLOT.end && va & 4095 == 0
}
/// Host-written admitted object (header, code, tables).
pub const STAGING_OFFSET: usize = 0x70000;
pub const STAGING_BYTES: usize = 0x20000;
pub const STAGING_VA: u64 = PRIVATE + STAGING_OFFSET as u64;
/// Native stack mapped below `crate::STACK_TOP` while code runs (SP_EL0; admitted code never uses it).
pub const STACK_BYTES: usize = 0x8000;
/// Installed RAM R is chosen at run time (a 2 MiB multiple up to [`MAX_GUEST_RAM_BYTES`];
/// [`cache::Control::ram_bytes`]). RAM above 3 GiB resumes at 4 GiB, preserving the PC device hole.
/// The resident's EL1-only alias starts 2 GiB into the private window and is mapped in 2 MiB blocks through one level-2 table per GiB (window pages from
/// [`RAM_TABLES_OFFSET`], written by the host, never mapped); the backing holds RAM after every vCPU's block (the host's
/// `Backing`).
pub const GUEST_RAM_VA: u64 = PRIVATE + (2 << 30);
/// Mapped device memory: the resident's EL1-only alias of the VM's mapped regions, region i at `MAPPED_VA` plus the sum of
/// the lengths before it (host `vm::mapping_plan`). The alias slots of the 3-4 GiB PC hole: present in every window's
/// tables and never used by RAM (the hole is not RAM; RAM above 3 GiB is aliased from 4 GiB), below the firmware image's.
pub const MAPPED_VA: u64 = GUEST_RAM_VA + (3 << 30);
/// At most this many regions, of at most [`MAX_MAPPED_BYTES`] together (256 MiB: the display's largest framebuffer).
pub const MAX_MAPPED_REGIONS: usize = 8;
pub const MAX_MAPPED_BYTES: u64 = 256 << 20;
const _: () = assert!(
    MAPPED_VA == GUEST_RAM_VA + LOW_RAM_END
        && MAPPED_VA + MAX_MAPPED_BYTES <= GUEST_RAM_VA + FIRMWARE_END - MAX_FIRMWARE_BYTES
        && FIRMWARE_END == HIGH_RAM_START
        && MAPPED_VA + MAX_MAPPED_BYTES <= PRIVATE + PRIVATE_BYTES
);
/// Live device memory (docs/design/memory.md): the resident's EL1-only alias of the
/// IPA pool that device threads map Mac memory into while vCPUs run, 1 GiB blocks of the private window's level-1 table
/// above the code store. Written once, before any vCPU runs, only in a VM with a live window: `hv_vm_map` and
/// `hv_vm_unmap` alone change what is behind it.
pub const LIVE_VA: u64 = cache::store::END_VA;
/// The largest live window; its pool is as large as itself.
pub const MAX_LIVE_BYTES: u64 = 8 << 30;
const _: () = assert!(
    LIVE_VA % (1 << 30) == 0
        && 1 + (LIVE_VA + MAX_LIVE_BYTES - PRIVATE) / (1 << 30) <= 512
        && (LIVE_VA + MAX_LIVE_BYTES - 1) >> 47 == 1
);
/// Capacity follows the private page-table space below the resident stacks.
pub const MAX_GUEST_RAM_BYTES: usize =
    MAX_GUEST_PHYS_BYTES - (HIGH_RAM_START - LOW_RAM_END) as usize;
/// Keep the PC's device aperture below 4 GiB; additional RAM starts above it.
pub const LOW_RAM_END: u64 = 3 << 30;
pub const HIGH_RAM_START: u64 = 4 << 30;
pub const fn ram_end(bytes: u64) -> u64 {
    if bytes > LOW_RAM_END {
        bytes + HIGH_RAM_START - LOW_RAM_END
    } else {
        bytes
    }
}
pub const PRIVATE_GIBS: usize = 1 + (GUEST_STATE_TABLES_START - RAM_TABLES_OFFSET) / 4096;
pub const MAX_GUEST_PHYS_BYTES: usize = (PRIVATE_GIBS << 30) - (GUEST_RAM_VA - PRIVATE) as usize;
/// Guest-physical pages the per-page structures cover, including unused address-hole slots.
pub const MAX_GUEST_PAGES: usize = MAX_GUEST_PHYS_BYTES / 4096;
pub const RAM_TABLES_OFFSET: usize = 0x25000;
const RAM_TABLES_END: usize = RAM_TABLES_OFFSET + (PRIVATE_GIBS - 1) * 4096;
/// The PC's legacy hole (VGA memory and option/system ROM on a PC) is not RAM (owner decision, October 29: unassigned
/// ports and addresses behave as on a PC): an access goes the device path (unassigned until a device claims it: a read
/// then shadows the page read-only onto the shared all-ones page, `crate::ALL_ONES_IPA`, never onto its RAM alias), a
/// fetch from it is not RAM. Its alias and per-page slots exist but are never used. Everything else
/// below 16 MiB that the boot map reserves (loader tables, the NVS ranges) is RAM, as on a PC.
pub const LEGACY_HOLE: core::ops::Range<u64> = 0xa_0000..0x10_0000;
/// Whether a byte belongs to installed RAM rather than a PC address hole.
pub const fn ram_contains(bytes: u64, gpa: u64) -> bool {
    gpa < ram_end(bytes)
        && !(gpa >= LEGACY_HOLE.start && gpa < LEGACY_HOLE.end)
        && !(gpa >= LOW_RAM_END && gpa < HIGH_RAM_START)
}
/// Installed guest RAM, excluding both PC holes, aliased from `va` (host or resident).
///
/// # Safety
/// As `GuestRam::new`: `[va, va + ram_end(bytes))` backs the physical span while the value is used;
/// `bytes` >= 1 MiB. The two holes need no accessible backing.
pub const unsafe fn guest_ram(bytes: u64, va: u64) -> crate::guest_memory::GuestRam {
    let (start, end) = (LEGACY_HOLE.start, LEGACY_HOLE.end);
    let low = if bytes > LOW_RAM_END {
        LOW_RAM_END
    } else {
        bytes
    };
    let ram =
        unsafe { crate::guest_memory::GuestRam::new(0, start, va).and(end, low - end, va + end) };
    if bytes > low {
        unsafe { ram.and(HIGH_RAM_START, bytes - low, va + HIGH_RAM_START) }
    } else {
        ram
    }
}
/// M2 Part 2, the firmware boot mode (docs/restructure/firmware-mode.md): a firmware image of `bytes` lies at guest-physical
/// `[FIRMWARE_END - bytes, FIRMWARE_END)`, inside the PC hole above 3 GiB (so disjoint from RAM) and above the I/O APIC and
/// the local APIC ([`MAX_FIRMWARE_BYTES`]). It is read and fetched as RAM is, and x86's rule for ROM applies to it: a store
/// to it is dropped. It is not RAM ([`ram_contains`], [`guest_ram`]): the paths that find a page outside RAM look for it.
pub const FIRMWARE_END: u64 = 4 << 30;
/// The largest firmware image: 16 MiB, `[FF000000H, 4 GiB)`.
pub const MAX_FIRMWARE_BYTES: u64 = 16 << 20;
/// Whether `bytes` is a firmware image's size: nonzero, whole pages, at most [`MAX_FIRMWARE_BYTES`].
pub const fn firmware_size(bytes: u64) -> bool {
    bytes != 0 && bytes % 4096 == 0 && bytes <= MAX_FIRMWARE_BYTES
}
/// The firmware image of `bytes` (0: none, an empty region) through the alias of guest-physical 0 at `va`.
///
/// # Safety
/// As `GuestRam::new`: `[va + FIRMWARE_END - bytes, va + FIRMWARE_END)` backs the image while the value is used.
pub const unsafe fn firmware_ram(bytes: u64, va: u64) -> crate::guest_memory::GuestRam {
    unsafe { crate::guest_memory::GuestRam::new(FIRMWARE_END - bytes, bytes, va + FIRMWARE_END - bytes) }
}
/// Intel 82441FX (i440FX) PAM0..PAM6 (`0x59..=0x5F`) shadow-RAM attributes for guest-physical `gpa`:
/// `(read_enable, write_enable)`. `pam` packs `PAM0` in bits `7:0` (`0xF0000..0x100000` in `[5:4]`) and `PAM1..PAM6`
/// in bytes `1..=6` (twelve 16 KiB regions `0xC0000..0xF0000`, `[1:0]` even, `[5:4]` odd). Returns `(false, false)`
/// outside `0xC0000..0x100000` or when `pam == 0`.
pub const fn pam_access(pam: u64, gpa: u64) -> (bool, bool) {
    if pam == 0 || gpa < 0xc_0000 || gpa >= 0x10_0000 {
        return (false, false);
    }
    let bits = if gpa >= 0xf_0000 {
        (pam >> 4) & 3
    } else {
        let idx = ((gpa - 0xc_0000) >> 14) as u32;
        let reg = 1 + (idx >> 1);
        let shift = reg * 8 + ((idx & 1) * 4);
        (pam >> shift) & 3
    };
    (bits & 1 != 0, bits & 2 != 0)
}
/// The i440FX PAM-controlled region `(base, len)` containing `gpa` (`0xC0000..0x100000`), or `None` outside it.
pub const fn pam_region(gpa: u64) -> Option<(u64, u64)> {
    if gpa < 0xc_0000 || gpa >= 0x10_0000 {
        None
    } else if gpa >= 0xf_0000 {
        Some((0xf_0000, 0x1_0000))
    } else {
        Some((gpa & !0x3fff, 0x4000))
    }
}
/// Maximal contiguous `(RE=1, WE=1)` PAM shadow-RAM region `(base, len)` containing `gpa`, coalescing adjacent
/// RW slices so accesses crossing a 16 KiB PAM boundary stay inside one `Region`.
pub const fn pam_rw_region(pam: u64, gpa: u64) -> Option<(u64, u64)> {
    let Some((mut start, len)) = pam_region(gpa) else {
        return None;
    };
    let (re, we) = pam_access(pam, gpa);
    if !(re && we) {
        return None;
    }
    let mut end = start + len;
    while start > 0xc_0000 {
        let Some((prev_base, _)) = pam_region(start - 1) else {
            break;
        };
        let (pre, pwe) = pam_access(pam, prev_base);
        if !(pre && pwe) {
            break;
        }
        start = prev_base;
    }
    while end < 0x10_0000 {
        let Some((_, next_len)) = pam_region(end) else {
            break;
        };
        let (nre, nwe) = pam_access(pam, end);
        if !(nre && nwe) {
            break;
        }
        end += next_len;
    }
    Some((start, end - start))
}

/// Platform-devices plan (SMBIOS): whether `(start, end)` names a legacy ROM range (`cache::Control::legacy_rom`): `(0, 0)`
/// (none), or whole pages `[start, end)`, nonempty, inside [`LEGACY_HOLE`]. On a PC the system BIOS ROM is there
/// (F0000H-FFFFFH); natemu's holds the SMBIOS entry point. Read as memory, a store to it dropped, never fetched from: no
/// code is put there, so a fetch from it is not RAM, as from the rest of the hole.
pub const fn legacy_rom_valid((start, end): (u64, u64)) -> bool {
    start == 0 && end == 0
        || start % 4096 == 0 && end % 4096 == 0 && LEGACY_HOLE.start <= start && start < end && end <= LEGACY_HOLE.end
}
/// The read-only guest memory: the firmware image of `firmware` bytes ([`firmware_ram`]) and the legacy ROM range
/// `legacy` ([`legacy_rom_valid`]), through the alias of guest-physical 0 at `va`. Two regions, either empty.
///
/// # Safety
/// As [`firmware_ram`]; `[va + start, va + end)` backs the legacy ROM range while the value is used.
pub const unsafe fn rom_ram(firmware: u64, legacy: (u64, u64), va: u64) -> crate::guest_memory::GuestRam {
    let image = unsafe { firmware_ram(firmware, va) };
    unsafe { image.and(legacy.0, legacy.1 - legacy.0, va + legacy.0) }
}
/// Installed RAM ([`guest_ram`]) and, when `firmware` is nonzero, the firmware image as one more region: guest memory
/// that can be read or fetched. Its users drop stores to the image themselves.
///
/// # Safety
/// As [`guest_ram`] and [`firmware_ram`].
pub const unsafe fn guest_memory(bytes: u64, firmware: u64, va: u64) -> crate::guest_memory::GuestRam {
    let ram = unsafe { guest_ram(bytes, va) };
    if firmware == 0 {
        ram
    } else {
        unsafe { ram.and(FIRMWARE_END - firmware, firmware, va + FIRMWARE_END - firmware) }
    }
}
/// The private window: per-vCPU areas, shared bookkeeping, then the guest-RAM alias.
pub const PRIVATE_BYTES: u64 = (PRIVATE_GIBS as u64) << 30;
const _: () = assert!(MAX_GUEST_RAM_BYTES % (2 << 20) == 0 && MAX_GUEST_PAGES % 64 == 0);
const _: () = assert!(FRAME_OFFSET + frame::BYTES <= RAM_TABLES_OFFSET);
const _: () = assert!(RAM_TABLES_END <= GUEST_STATE_TABLES[0]);
const _: () =
    assert!(GUEST_STATE_TABLES[2] + 4096 <= (crate::STACK_TOP - PRIVATE) as usize - STACK_BYTES);
/// The exception stack's 80 KiB (the host's span, `crate::EXCEPTION_STACK_TOP`) lie above the boot stack, with an unmapped
/// guard page between them, and end where the staging area begins.
const _: () = assert!(
    (crate::STACK_TOP - PRIVATE) as usize + 4096 <= (crate::EXCEPTION_STACK_TOP - PRIVATE) as usize - 0x1_4000
        && (crate::EXCEPTION_STACK_TOP - PRIVATE) as usize <= STAGING_OFFSET
);

/// The code cache (slice 2). Per vCPU: an executable code area with a writable
/// alias, a metadata arena (block records and their access sites) and the lookup
/// structures. Shared between vCPUs ([`cache::GLOBAL_VA`]): the code-page and
/// writable-shadow masks over guest-physical pages, one invalidation record and one
/// shadow-reset counter per vCPU. Areas are mapped in 2 MiB blocks; vCPU v's block of
/// the backing holds its window and the resident's text block, then these areas at the offsets below, the code area
/// last because its size is set at `prepare`; guest RAM follows the last block. vCPU v's own areas (window, lookup, metadata, code) sit at the same
/// private addresses as every other vCPU's, backed by its own block of the backing.
pub mod cache {
    use crate::PRIVATE;
    const MIB: usize = 1 << 20;
    /// Code area: executable alias (blocks run here) and writable alias (the resident places them there). It starts
    /// with a head the resident fills ([`SLOT`], [`DISPATCH`], [`PROBES`], [`TAIL`]); blocks follow from [`HEAD_BYTES`].
    ///
    /// Regions (shared-code plan, section 3): a block reaches the head by one `b` (±128 MiB), so the area is a row of
    /// regions of [`REGION_BYTES`] of address space, each beginning with an alias of the one head ([`REGION_HEAD`]: the
    /// backing's first 2 MiB mapped again) and then holding code of its own. A code-area offset is linear over the row,
    /// in both aliases: [`region`] and [`in_region`] split it, [`backing`] gives its byte of the vCPU's code backing.
    /// One region is the area as it was before regions. The row lies above the private window
    /// ([`super::PRIVATE_BYTES`]) in the same level-1 table, mapped through level-2 tables of the vCPU's block
    /// ([`REGION_TABLES_OFFSET`]), at addresses no x86 access can form, as the window's.
    pub const CODE_VA: u64 = PRIVATE + (64 << 30);
    pub const CODE_WRITE_VA: u64 = PRIVATE + (68 << 30);
    /// Default capacity for blocks (after the head).
    pub const CODE_BYTES: usize = 16 * MIB;
    /// One region, head included: every branch inside it (links, the dispatcher `b`) is one `b` (±128 MiB).
    pub const CODE_BYTES_MAX: usize = 128 * MIB;
    pub const REGION_BYTES: u64 = CODE_BYTES_MAX as u64;
    /// The head's alias at the start of every region: one mapping block. Region 0's blocks begin at [`HEAD_BYTES`],
    /// inside it; a later region's code begins after it (its first block would otherwise be region 0's memory).
    pub const REGION_HEAD: u64 = BLOCK as u64;
    /// At most this many regions: a code-area offset stays below 4 GiB (the `u32` fields of [`Block`]).
    pub const MAX_REGIONS: usize = 31;
    pub const ROW_BYTES: u64 = MAX_REGIONS as u64 * REGION_BYTES;
    /// The region of code-area offset `o`, and `o`'s offset in it.
    pub const fn region(o: u64) -> u64 {
        o / REGION_BYTES
    }
    pub const fn in_region(o: u64) -> u64 {
        o % REGION_BYTES
    }
    /// Head offset `h` as the code at code-area offset `at` reaches it: in the head alias of `at`'s own region.
    pub const fn head_at(at: u64, h: u64) -> u64 {
        at - in_region(at) + h
    }
    /// A code-area offset inside any region's head alias as region 0's (the head is one memory, and what the resident
    /// knows about a head word it knows by its offset in the head); any other offset unchanged.
    pub const fn head_offset(o: u64) -> u64 {
        if o < ROW_BYTES && in_region(o) < HEAD_BYTES as u64 { in_region(o) } else { o }
    }
    /// [`head_offset`] of a native address: a PC in any region's head alias as region 0's, any other unchanged. Code in
    /// the head runs at the alias of the region its block branched from; the resident classifies such a PC by this
    /// (the dispatcher, its miss, a probe) and resumes it where it was.
    /// (The store's row too, [`store`]: its regions begin with the same head.)
    pub const fn head_pc(pc: u64) -> u64 {
        let o = pc.wrapping_sub(CODE_VA);
        let s = pc.wrapping_sub(store::CODE_VA);
        if o < ROW_BYTES {
            CODE_VA + head_offset(o)
        } else if s < store::ROW_BYTES && in_region(s) < HEAD_BYTES as u64 {
            CODE_VA + in_region(s)
        } else {
            pc
        }
    }
    /// Whether `pc` lies in any region's dispatcher slot or miss (`DISPATCH_VA..DISPATCH_VA + DISPATCH_BYTES`).
    pub const fn is_dispatch_pc(pc: u64) -> bool {
        let h = head_pc(pc);
        h >= DISPATCH_VA && h < DISPATCH_VA + DISPATCH_BYTES as u64
    }
    /// Whether `word` at code-area offset `at` is an A64 `b` into the shared probes in the same region.
    pub const fn is_probe_branch(word: u32, at: u64) -> bool {
        if word & 0xfc00_0000 != 0x1400_0000 {
            return false;
        }
        let to = at.wrapping_add((((word << 6) as i32 >> 6) as i64 * 4) as u64);
        let h = head_offset(to);
        region(to) == region(at) && h >= PROBES as u64 && h < (PROBES + PROBES_BYTES) as u64
    }
    /// Where region `r`'s own code begins (an offset in the region).
    pub const fn region_start(r: u64) -> u64 {
        if r == 0 { HEAD_BYTES as u64 } else { REGION_HEAD }
    }
    /// Where the fill of region `r` ends (a code-area offset): the region's end, or `cap` bytes past its start
    /// ([`Control::region_cap`], test only; 0: none).
    pub const fn region_limit(r: u64, cap: u64) -> u64 {
        let room = REGION_BYTES - region_start(r);
        r * REGION_BYTES + region_start(r) + if cap >= MIN_REGION_CAP && cap < room { cap } else { room }
    }
    /// Least test-only [`Control::region_cap`] (the host rejects less; the resident takes less as none): whatever is
    /// placed at once (a block, a segment, a shared translation with its lead) fits a region just begun.
    pub const MIN_REGION_CAP: u64 = 4 * MAX_BLOCK_BYTES as u64;
    /// Where `size` bytes placed at or after code-area offset `code` begin: `code`, or the first code byte of the next
    /// region when they would not end in `code`'s (nothing placed straddles a region's end or lies in a head alias).
    /// `size` is at most [`MIN_REGION_CAP`], so it fits a region just begun.
    pub const fn fill_at(code: u64, size: u64, cap: u64) -> u64 {
        let r = region(code);
        let code = if in_region(code) < region_start(r) { r * REGION_BYTES + region_start(r) } else { code };
        if code + size <= region_limit(r, cap) { code } else { (r + 1) * REGION_BYTES + REGION_HEAD }
    }
    /// The byte of the vCPU's code backing (from [`CODE_OFFSET`]) behind code-area offset `o`: a head alias is the
    /// backing's first [`REGION_HEAD`] bytes, and the regions' own code follows it in order.
    pub const fn backing(o: u64) -> usize {
        let (r, x) = (region(o), in_region(o));
        (if x < REGION_HEAD { x } else { r * (REGION_BYTES - REGION_HEAD) + x }) as usize
    }
    /// The offset in a vCPU's block of the backing of the code byte at code-area offset `o`: what every host-side reader
    /// of placed code goes through.
    pub const fn code_at(o: u64) -> usize {
        CODE_OFFSET + backing(o)
    }
    /// The store (shared-code plan section 3): the code area, records and lookup that every vCPU maps at the same
    /// addresses, beside its private areas. Chunk 2 lays it out, sizes it and maps it; nothing is placed in it yet (the
    /// test hook [`Control::store_test`] alone runs a word of it).
    ///
    /// - *Code:* a row of [`Layout::regions`] regions of [`REGION_BYTES`] at [`CODE_VA`], each beginning with an alias
    ///   of the vCPU's own head ([`REGION_HEAD`], EL0 execute-only, as in its private row) and then holding
    ///   [`REGION_CODE`] bytes of the store's one code span, the same in every vCPU. Offsets are linear over the row
    ///   ([`region`], [`in_region`]); a block reaches its vCPU's head in its own region's alias ([`head_at`]); a PC in
    ///   a head alias reduces to the head's ([`head_pc`]). Its writable alias at [`CODE_WRITE_VA`] (EL1) maps the code
    ///   only: the head is written through the private row's alias, once.
    /// - *Records* at [`RECORDS_VA`] (EL1 read/write): the block records and sites, twice the code ([`Layout::records_bytes`]:
    ///   a slot of the L2 names a record by its offset / 16 in 28 bits, [`crate::shared::RECORD_BITS`], so at most 4 GiB),
    ///   then the chunk tables ([`Layout::chunks_offset`]).
    /// - *Lookup* at [`LOOKUP_VA`] (EL1 read/write): the [`Header`] in its first 2 MiB, then the L2
    ///   ([`Layout::l2_offset`]: 8-byte slot words, [`crate::shared::Table`], 16 bytes of them per 128 bytes of code) and the
    ///   per-page generations ([`Layout::generations_offset`], an `AtomicU32` a guest-physical page).
    ///
    /// The plan put the lookup span after the global area, in the private window; at the most regions its L2 alone is
    /// 256 MiB, more than that window has free, so the store's three parts lie together above the private row (plan
    /// section 14). In the backing the store follows the last vCPU's block (the host's `prepare`): code, records, lookup.
    pub mod store {
        use super::{BLOCK, HEAD_BYTES, REGION_BYTES, REGION_HEAD};
        use crate::PRIVATE;
        const GIB: u64 = 1 << 30;
        /// Most regions: their records (twice the code) stay within a slot word's 4 GiB.
        pub const MAX_REGIONS: u64 = 16;
        /// Code bytes of one region (after its head alias).
        pub const REGION_CODE: u64 = REGION_BYTES - REGION_HEAD;
        /// S4a chunk constants (exact divisors of `REGION_CODE` and `Layout::records_bytes`).
        pub const CHUNK_BYTES: u64 = 256 * 1024;
        pub const CHUNKS_PER_REGION: u64 = REGION_CODE / CHUNK_BYTES;
        pub const RECORD_CHUNK_BYTES: u64 = 256 * 1024;
        pub const CHUNK_TABLE_BYTES: usize = 16 * 1024;
        pub const CHUNK_MAX_RECORDS: usize = (CHUNK_TABLE_BYTES - 16) / 4;
        pub const SYS_RECORD_STRIDE: u64 =
            (core::mem::size_of::<super::Block>() + core::mem::size_of::<crate::execution::System>())
                .next_multiple_of(16) as u64;
        pub const MAX_SYSTEM_CHUNKS: usize =
            (MAX_REGIONS as usize) * 2 * (CHUNKS_PER_REGION as usize);
        /// Race-free terminal generation sentinel (`u32::MAX`) triggering barrier reclamation before wrapping.
        pub const GEN_ROLLED: u32 = u32::MAX;
        /// S4a per-chunk PC ownership table (`16 KiB` per `256 KiB` code chunk).
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct ChunkTable {
            pub epoch: u64,
            pub count: u32,
            pub owner: u32,
            pub records: [u32; CHUNK_MAX_RECORDS],
        }
        /// The row's linear offset for code backing offset `backing` (`0..layout.code_bytes()`).
        pub const fn row_offset(backing: u64) -> u64 {
            let r = backing / REGION_CODE;
            let in_code = backing % REGION_CODE;
            r * REGION_BYTES + REGION_HEAD + in_code
        }
        /// Chunk table index for store row offset `row_offset` (not in a head alias).
        pub const fn chunk_index(row_offset: u64) -> usize {
            debug_assert!(in_region(row_offset) >= REGION_HEAD);
            (backing(row_offset) / CHUNK_BYTES) as usize
        }
        /// The row at the most regions: the address space each alias of the code reserves.
        pub const ROW_BYTES: u64 = MAX_REGIONS * REGION_BYTES;
        pub const CODE_VA: u64 = PRIVATE + 72 * GIB;
        pub const CODE_WRITE_VA: u64 = CODE_VA + ROW_BYTES;
        pub const RECORDS_VA: u64 = CODE_WRITE_VA + ROW_BYTES;
        /// Address space reserved for the records span at the most regions (records and chunk tables).
        pub const RECORDS_MAX: u64 = 5 * GIB;
        pub const LOOKUP_VA: u64 = RECORDS_VA + RECORDS_MAX;
        pub const LOOKUP_MAX: u64 = GIB;
        /// The store's window's end: from [`CODE_VA`] one level-2 table page a GiB ([`table`]).
        pub const END_VA: u64 = LOOKUP_VA + LOOKUP_MAX;
        pub const GIBS: usize = ((END_VA - CODE_VA) / GIB) as usize;
        /// The backing offset in a vCPU's block of the level-2 table mapping the store's window at `va` (its GiB), after the
        /// private row's ([`super::region_table`]).
        pub const fn table(va: u64) -> usize {
            super::REGION_TABLES_OFFSET + (2 * super::ROW_GIBS + ((va - CODE_VA) / GIB) as usize) * 4096
        }
        /// Region of store-row offset `o`, and `o`'s offset in it (as the private row's).
        pub const fn region(o: u64) -> u64 {
            o / REGION_BYTES
        }
        pub const fn in_region(o: u64) -> u64 {
            o % REGION_BYTES
        }
        /// Where region `r`'s code begins (a row offset): after its head alias, in every region.
        pub const fn code_start(r: u64) -> u64 {
            r * REGION_BYTES + REGION_HEAD
        }
        /// Head offset `h` as code at row offset `at` reaches it: in its own region's head alias.
        pub const fn head_at(at: u64, h: u64) -> u64 {
            at - in_region(at) + h
        }
        /// The byte of the store's code span behind row offset `o` (`o` not in a head alias).
        pub const fn backing(o: u64) -> u64 {
            region(o) * REGION_CODE + in_region(o) - REGION_HEAD
        }
        /// A PC in any region's head alias of the store's row as the private row's region 0's ([`super::head_pc`] does
        /// both rows); any other unchanged.
        pub const fn head_pc(pc: u64) -> u64 {
            super::head_pc(pc)
        }
        /// The store's size: `regions` regions of code, and per-page generations for the guest-physical pages below
        /// `phys_end` ([`Layout::new`]).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Layout {
            pub regions: u64,
            pub guest_pages: u64,
        }
        impl Layout {
            /// The store for `regions` regions and code pages up to guest-physical `phys_end` (RAM's end, and at least 4
            /// GiB: a firmware image lies below it).
            pub const fn new(regions: u64, phys_end: u64) -> Self {
                let end = if phys_end > crate::execution::FIRMWARE_END { phys_end } else { crate::execution::FIRMWARE_END };
                Self { regions, guest_pages: end.div_ceil(4096) }
            }
            /// The row's linear end (row offsets are below it).
            pub const fn code_end(self) -> u64 {
                self.regions * REGION_BYTES
            }
            /// Bytes of the code span (every region's code).
            pub const fn code_bytes(self) -> u64 {
                self.regions * REGION_CODE
            }
            /// Records and sites: twice the code (plan section 3: 164 bytes of code and 265 of record a block).
            pub const fn records_bytes(self) -> u64 {
                2 * self.code_bytes()
            }
            /// The chunk tables (8 bytes per 128 of code), after the records in their span.
            pub const fn chunks_offset(self) -> u64 {
                self.records_bytes()
            }
            pub const fn chunks_bytes(self) -> u64 {
                (self.code_bytes() / 16).next_multiple_of(BLOCK as u64)
            }
            pub const fn records_span(self) -> u64 {
                self.chunks_offset() + self.chunks_bytes()
            }
            /// The L2, after the header's 2 MiB: 16 bytes per 128 of code, the next power of two (load at most a half).
            pub const fn l2_offset(self) -> u64 {
                BLOCK as u64
            }
            pub const fn l2_bytes(self) -> u64 {
                let b = (self.code_bytes() / 8).next_power_of_two();
                if b < BLOCK as u64 { BLOCK as u64 } else { b }
            }
            /// The generations, after the L2: 4 bytes a guest-physical page.
            pub const fn generations_offset(self) -> u64 {
                self.l2_offset() + self.l2_bytes()
            }
            pub const fn generations_bytes(self) -> u64 {
                (4 * self.guest_pages).next_multiple_of(BLOCK as u64)
            }
            pub const fn lookup_span(self) -> u64 {
                self.generations_offset() + self.generations_bytes()
            }
            /// In the store's backing: the code span, then the records span, then the lookup span.
            pub const fn records_at(self) -> u64 {
                self.code_bytes()
            }
            pub const fn lookup_at(self) -> u64 {
                self.records_at() + self.records_span()
            }
            pub const fn backing_bytes(self) -> u64 {
                self.lookup_at() + self.lookup_span()
            }
            /// 1 to [`MAX_REGIONS`] regions, every span inside its reservation, records within a slot word's reach.
            pub const fn valid(self) -> bool {
                self.regions >= 1
                    && self.regions <= MAX_REGIONS
                    && self.records_bytes() <= (1 << crate::shared::RECORD_BITS) * 16
                    && self.records_span() <= RECORDS_MAX
                    && self.lookup_span() <= LOOKUP_MAX
            }
        }
        /// What a host leaves the guest besides its RAM (plan section 3's headroom): macOS's share.
        pub const MACOS_BYTES: u64 = 3 * GIB;
        /// D9 unified memory budget outcome for the shared store and elastic answer cache.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Budget {
            pub store_regions: u64,
            pub answer_cap: u64,
            pub over_budget: bool,
            pub avail: u64,
            pub per_vcpu: u64,
        }
        const fn clamp_ans(room: u64, floor: u64, ceil: u64) -> u64 {
            if room < floor {
                floor
            } else if room > ceil {
                ceil
            } else {
                room
            }
        }
        #[allow(clippy::too_many_arguments)]
        const fn budget_inputs(
            ram: u64,
            host_memory: u64,
            n_vcpus: u64,
            shadow_pool_pages: u64,
            pool_bytes: u64,
            desired_answer_cap: u64,
            min_answer_cap: u64,
        ) -> (u64, u64, u64, u64, u64) {
            let phys_end = crate::execution::ram_end(ram);
            let floor_ans = if min_answer_cap <= desired_answer_cap {
                min_answer_cap
            } else {
                desired_answer_cap
            };
            // S4a perf plan (1): each vCPU's private code row is its head alone, and its metadata arena holds the
            // interpreter's records only; the store holds every block.
            let per_vcpu = crate::resident::TEXT_END as u64
                + super::LOOKUP_BYTES as u64
                + super::META_BYTES as u64
                + super::REGION_TABLES_BYTES as u64
                + shadow_pool_pages.saturating_mul(4096)
                + super::PRIVATE_CODE_BYTES as u64;
            let fixed = ram
                .saturating_add(MACOS_BYTES)
                .saturating_add(pool_bytes)
                .saturating_add(super::GLOBAL_BYTES as u64);
            let avail = host_memory.saturating_sub(fixed.saturating_add(n_vcpus.saturating_mul(per_vcpu)));
            (phys_end, floor_ans, desired_answer_cap, avail, per_vcpu)
        }
        /// The store regions that hold the code `n_vcpus` vCPUs of `code_bytes` each would (S4a perf plan (1)): the
        /// size the budget wants at least. Unclamped: above [`MAX_REGIONS`] no layout reaches it.
        pub const fn floor_regions(n_vcpus: u64, code_bytes: u64) -> u64 {
            n_vcpus.saturating_mul(code_bytes).div_ceil(REGION_CODE)
        }
        /// Automatic D9 budget: accounts for guest RAM, macOS, pool, global state, all `n_vcpus` private spans (their
        /// heads and interpreter records), the elastic answer cache (`desired_answer_cap` trimmed toward
        /// `min_answer_cap`), and `store::Layout`. The store wants at least [`floor_regions`] regions (at most
        /// [`MAX_REGIONS`]) and more for a large guest; a host that cannot fit that runs a smaller store (more capacity
        /// flushes), down to one region, which is over budget when even it does not fit (D9, R6: the budget sizes the
        /// store only; there is no other code path).
        #[allow(clippy::too_many_arguments)]
        pub const fn budget(
            ram: u64,
            host_memory: u64,
            n_vcpus: u64,
            code_bytes: u64,
            shadow_pool_pages: u64,
            pool_bytes: u64,
            desired_answer_cap: u64,
            min_answer_cap: u64,
        ) -> Budget {
            let (phys_end, floor_ans, ceil_ans, avail, per_vcpu) = budget_inputs(
                ram,
                host_memory,
                n_vcpus,
                shadow_pool_pages,
                pool_bytes,
                desired_answer_cap,
                min_answer_cap,
            );
            let floor = floor_regions(n_vcpus, code_bytes);
            let floor = if floor < 1 {
                1
            } else if floor > MAX_REGIONS {
                MAX_REGIONS
            } else {
                floor
            };
            let want_raw = ram / 8 / REGION_CODE;
            let want = if want_raw < floor {
                floor
            } else if want_raw > MAX_REGIONS {
                MAX_REGIONS
            } else {
                want_raw
            };
            // The wanted size down to the floor with the desired answer cap; then the floor down to one region with the
            // answer cap trimmed toward its floor.
            let mut r = want;
            while r >= floor {
                let l = Layout::new(r, phys_end);
                let cost = l.backing_bytes();
                if l.valid() && avail >= ceil_ans && cost <= avail - ceil_ans {
                    return Budget { store_regions: r, answer_cap: ceil_ans, over_budget: false, avail, per_vcpu };
                }
                r -= 1;
            }
            let mut r = floor;
            while r >= 1 {
                let l = Layout::new(r, phys_end);
                let cost = l.backing_bytes();
                if l.valid() && avail >= cost && avail - cost >= floor_ans {
                    return Budget { store_regions: r, answer_cap: clamp_ans(avail - cost, floor_ans, ceil_ans), over_budget: false, avail, per_vcpu };
                }
                r -= 1;
            }
            Budget { store_regions: 1, answer_cap: floor_ans, over_budget: true, avail, per_vcpu }
        }
        /// Explicit `--shared-code` override D9 budget for `regions` store regions (`1..=MAX_REGIONS`).
        #[allow(clippy::too_many_arguments)]
        pub const fn budget_for_regions(
            regions: u64,
            ram: u64,
            host_memory: u64,
            n_vcpus: u64,
            shadow_pool_pages: u64,
            pool_bytes: u64,
            desired_answer_cap: u64,
            min_answer_cap: u64,
        ) -> Budget {
            let (phys_end, floor_ans, ceil_ans, avail, per_vcpu) = budget_inputs(
                ram,
                host_memory,
                n_vcpus,
                shadow_pool_pages,
                pool_bytes,
                desired_answer_cap,
                min_answer_cap,
            );
            let store_cost = Layout::new(regions, phys_end).backing_bytes();
            let over_budget = store_cost > avail || floor_ans > avail.saturating_sub(store_cost);
            let ans_room = avail.saturating_sub(store_cost);
            Budget {
                store_regions: regions,
                answer_cap: clamp_ans(ans_room, floor_ans, ceil_ans),
                over_budget,
                avail,
                per_vcpu,
            }
        }
        /// `machine.shared_code_mib`, which overrides the rule: its MiB in whole regions (rounded up); `None` for 0 or more
        /// than [`MAX_REGIONS`] regions' code.
        pub const fn regions_for_mib(mib: u64) -> Option<u64> {
            let r = mib.div_ceil(REGION_CODE >> 20);
            if mib == 0 || r > MAX_REGIONS { None } else { Some(r) }
        }
        /// The lookup span's first words. The host writes `regions` and `guest_pages` (and every slot context empty) at
        /// prepare; the rest is chunk 7's (the fill words, the flush epoch, the barrier, `synced`, the VM-wide slot
        /// contexts: zero until then) and the test hook's.
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct Header {
            pub regions: u64,
            pub guest_pages: u64,
            pub code_fill: u64,
            pub record_fill: u64,
            pub epoch: u64,
            pub request: u64,
            pub released: u64,
            pub ack: [u64; super::MAX_VCPUS],
            pub away: [u64; super::MAX_VCPUS],
            /// Unused (U2/U3 piece 0): `synced[v]` lies at [`SYNCED_OFFSET`], a line a vCPU.
            pub _reserved_synced: [u64; super::MAX_VCPUS],
            pub slot_contexts: [u64; super::DISPATCH_SLOTS],
            /// The test hook ([`super::Control::store_test`]): the vCPU (+ 1) that won the trampoline's writing, and 1 once
            /// it has written and synchronized it (a release store; an entry through it loads it first).
            pub test_writer: u64,
            pub test_ready: u64,
            /// S4a store caps, live L2 count, rollover & `STOP_TEST_FLUSH` handoff.
            pub code_limit: u64,
            pub record_limit: u64,
            pub l2_slots: u64,
            pub l2_limit: u64,
            pub l2_window: u64,
            pub l2_live: u64,
            pub region_chunk_cap: u64,
            pub gen_wrapped: u64,
            pub test_reserved: u64,
            pub test_retired_epoch: u64,
            pub test_retired_id: u32,
            pub _pad_retired: u32,
            /// U2/U3: the vCPUs with an enabled instruction breakpoint (while not 0, no direct link is made).
            pub armed: u64,
            /// U2/U3: bumps that wrapped a page generation's low 16 bits (or saturated it), VM-wide.
            pub gen16_wraps: u64,
            /// U3: direct links tried since the store was last emptied (raised BEFORE the linker reads the limits): a
            /// vCPU whose limits change flushes only if this is not 0 when read AFTER it published them.
            pub direct_links: u64,
            /// Count of page-generation invalidation sequences started (`gen_bump_begin`) and completed (`gen_bump_end`).
            /// `ctlb_save` snapshots `gen_bump_begin` only when `begin == end` and this vCPU has no pending `PAGES | FLUSH`
            /// work; `ctlb_restore` skips per-entry `PAGE_GENS` / `CODE_PAGES` validation when `gen_bump_begin` is
            /// unchanged and `!gen_wrapped`.
            pub gen_bump_begin: u64,
            pub gen_bump_end: u64,
        }
        /// U2/U3 (shared-code plan section 4): `synced[v]`, an `AtomicU64` at lookup-span offset
        /// `SYNCED_OFFSET + SYNCED_STRIDE * v`, a cache line of its own a vCPU: all ones while v is in its resident, else
        /// the counter at its last return to generated code.
        pub const SYNCED_OFFSET: u64 = 0x2000;
        const _: () = assert!(core::mem::size_of::<Header>() <= SYNCED_OFFSET as usize);
        pub const SYNCED_STRIDE: u64 = 128;
        pub const fn synced_at(v: usize) -> u64 {
            SYNCED_OFFSET + SYNCED_STRIDE * v as u64
        }
        /// U3: each vCPU's limits, [`LIMITS`] ranges `[start, stop)` of `u64` pairs at lookup-span offset
        /// [`limits_at`]: its stop RIP (as `[rip, rip + 1)`) and the host's fences ([`super::Control::reuse_fences`]);
        /// `start >= stop`: none. The host cuts that vCPU's own blocks there, and it refuses a peer's block that holds
        /// one; a direct link is everyone's, so nobody links directly into a block that overlaps any vCPU's limit. A
        /// vCPU whose limits change publishes them and then asks for the VM-wide flush, which takes the links made
        /// before.
        pub const LIMITS_OFFSET: u64 = SYNCED_OFFSET + SYNCED_STRIDE * super::MAX_VCPUS as u64;
        pub const LIMITS: usize = 5;
        pub const fn limits_at(v: usize) -> u64 {
            LIMITS_OFFSET + (16 * LIMITS * v) as u64
        }
        /// Hot-page Variant C promotion defaults (100 Hz = 10_000 us, Warm K=4, Hot K=12, Region K=20, fallback F=2).
        pub const PROMOTION_INTERVAL_US_DEFAULT: u64 = 10_000;
        pub const PROMOTION_WARM_THRESHOLD_DEFAULT: u64 = 4;
        pub const PROMOTION_HOT_THRESHOLD_DEFAULT: u64 = 12;
        pub const PROMOTION_FALLBACK_SAMPLES_DEFAULT: u64 = 2;
        pub const PROMOTION_REGION_THRESHOLD_DEFAULT: u64 = 20;
        /// Shared 4 KiB page-hotness table (16,384 entries = 2,048 disjoint 8-way sets * 32 B = 512 KiB
        /// inside the existing 2 MiB `Header` block).
        pub const HOT_PAGES: usize = 16384;
        pub const HOT_PAGE_WAYS: usize = 8;
        pub const HOT_PAGE_SETS: usize = HOT_PAGES / HOT_PAGE_WAYS;
        pub const HOT_PAGE_SET_LOCK_WORDS: usize = HOT_PAGE_SETS / 64;
        /// Hot-page compiler-selection states (`state` bits `[34:32]` of `HotPageEntry::meta`).
        pub const HOT_PAGE_STATE_COLD: u8 = 0;
        pub const HOT_PAGE_STATE_WARM: u8 = 1;
        pub const HOT_PAGE_STATE_TURNOVER_PENDING: u8 = 2;
        pub const HOT_PAGE_STATE_CLAIMED: u8 = 3;
        pub const HOT_PAGE_STATE_REGION: u8 = 5;
        /// Exclusive writer lock sentinel in `HotPageEntry::meta` (uses impossible `state = 7`).
        pub const HOT_PAGE_LOCKED: u64 = u64::MAX;
        pub const HOT_PAGE_STATE_SHIFT: u32 = 32;
        pub const HOT_PAGE_STATE_MASK: u64 = 0x7;
        pub const HOT_PAGE_SAMPLES_SHIFT: u32 = 35;
        pub const HOT_PAGE_SAMPLES_MASK: u64 = 0xffff;
        pub const HOT_PAGE_VER_SHIFT: u32 = 51;
        pub const HOT_PAGE_VER_MASK: u64 = 0x1fff;

        /// Packs `(expected_gen, state, samples, ver)` into `HotPageEntry::meta`.
        #[inline]
        pub const fn hot_page_pack(expected_gen: u32, state: u8, samples: u16, ver: u16) -> u64 {
            (expected_gen as u64)
                | (((state as u64) & HOT_PAGE_STATE_MASK) << HOT_PAGE_STATE_SHIFT)
                | ((samples as u64) << HOT_PAGE_SAMPLES_SHIFT)
                | (((ver as u64) & HOT_PAGE_VER_MASK) << HOT_PAGE_VER_SHIFT)
        }
        #[inline]
        pub const fn hot_page_gen(meta: u64) -> u32 {
            meta as u32
        }
        #[inline]
        pub const fn hot_page_state(meta: u64) -> u8 {
            ((meta >> HOT_PAGE_STATE_SHIFT) & HOT_PAGE_STATE_MASK) as u8
        }
        #[inline]
        pub const fn hot_page_samples(meta: u64) -> u16 {
            ((meta >> HOT_PAGE_SAMPLES_SHIFT) & HOT_PAGE_SAMPLES_MASK) as u16
        }
        #[inline]
        pub const fn hot_page_ver(meta: u64) -> u16 {
            ((meta >> HOT_PAGE_VER_SHIFT) & HOT_PAGE_VER_MASK) as u16
        }
        /// Disjoint 8-way set index (`0..HOT_PAGE_SETS`) for 4 KiB physical `frame`.
        #[inline]
        pub const fn hot_page_set(frame: u64) -> usize {
            let pfn = frame >> 12;
            ((pfn.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - HOT_PAGE_SETS.trailing_zeros())) as usize)
                & (HOT_PAGE_SETS - 1)
        }
        /// Base entry index (`set * HOT_PAGE_WAYS`) of `frame`'s disjoint 8-way set in `PromotionStore::hot_pages`.
        #[inline]
        pub const fn hot_page_slot(frame: u64) -> usize {
            hot_page_set(frame) * HOT_PAGE_WAYS
        }

        /// Shared 4 KiB page-hotness metadata entry (32 bytes = 2 entries per 64-byte cache line).
        /// `seq` is a seqlock version (even = stable, odd = writer installing/evicting `(epoch, frame)`);
        /// `meta` embeds `(seq >> 1) & 0x1fff` in bits `[63:51]` so in-place CASes never suffer slot-eviction ABA.
        #[repr(C, align(32))]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct HotPageEntry {
            pub seq: u64,
            pub epoch: u64,
            pub frame: u64,
            pub meta: u64,
        }

        /// Shared store promotion state, cache-line aligned after `limits_at(MAX_VCPUS)` and ending within `BLOCK`.
        #[repr(C, align(64))]
        #[derive(Clone, Copy, Debug)]
        pub struct PromotionStore {
            /// Per-set allocation try-lock bitset (1 bit per disjoint 8-way set; Pass 1 & readers stay lock-free).
            pub hot_page_set_locks: [u64; HOT_PAGE_SET_LOCK_WORDS],
            /// Cross-vCPU 4 KiB page-hotness metadata table for Variant C hot-page promotion.
            pub hot_pages: [HotPageEntry; HOT_PAGES],
        }

        /// Byte offset in the store lookup span where [`PromotionStore`] resides (64-byte aligned).
        pub const PROMOTION_OFFSET: u64 = (limits_at(super::MAX_VCPUS) + 63) & !63;

        const _: () = assert!(
            core::mem::size_of::<Header>() as u64 <= SYNCED_OFFSET
                && SYNCED_OFFSET + SYNCED_STRIDE * super::MAX_VCPUS as u64 <= BLOCK as u64
                && limits_at(super::MAX_VCPUS) <= PROMOTION_OFFSET
                && PROMOTION_OFFSET.is_multiple_of(64)
                && core::mem::align_of::<PromotionStore>() >= 64
                && PROMOTION_OFFSET + core::mem::size_of::<PromotionStore>() as u64 <= BLOCK as u64
        );
        /// Where the test hook's trampoline lies: the first code word of the last region (`regions` regions).
        pub const fn trampoline(regions: u64) -> u64 {
            assert!(regions >= 1);
            code_start(regions - 1)
        }
        // The window: above the private row's two aliases, in whole GiBs of the private window's level-1 table (entry
        // 1 + g maps PRIVATE + g GiB; 512 entries), each part in its reservation, one table page a GiB in the vCPU's
        // region-table area; and x86-noncanonical (bit 47 set, bits 63:48 clear), so no guest access forms an address in
        // it. Row offsets (and records' code offsets) stay below 4 GiB, as the private row's.
        const _: () = assert!(
            CODE_VA >= super::CODE_WRITE_VA + ((super::ROW_GIBS as u64) << 30)
                && (CODE_VA - PRIVATE) % GIB == 0
                && ROW_BYTES % GIB == 0
                && RECORDS_MAX % GIB == 0
                && 1 + ((END_VA - PRIVATE) / GIB) as usize <= 512
                && CODE_VA >> 47 == 1
                && (END_VA - 1) >> 47 == 1
                && ROW_BYTES <= 1 << 32
                && table(END_VA - 1) + 4096 <= super::REGION_TABLES_OFFSET + super::REGION_TABLES_BYTES
        );
        // The largest store (every region, the most guest pages) fits its reservations, its records a slot word.
        const _: () = assert!(
            Layout::new(MAX_REGIONS, crate::execution::MAX_GUEST_PHYS_BYTES as u64).valid()
                && !Layout::new(MAX_REGIONS + 1, 0).valid()
                && !Layout::new(0, 0).valid()
        );
        const _: () = assert!(
            core::mem::size_of::<Header>() as u64 <= BLOCK as u64
                && HEAD_BYTES as u64 <= REGION_HEAD
                && REGION_CODE % BLOCK as u64 == 0
                && REGION_CODE % CHUNK_BYTES == 0
                && (2 * REGION_CODE) % RECORD_CHUNK_BYTES == 0
                && core::mem::size_of::<ChunkTable>() == CHUNK_TABLE_BYTES
                && core::mem::size_of::<super::Block>()
                    + crate::execution::STAGING_BYTES
                    + 4 * (super::MAX_RELOCS as usize)
                    + 16
                    <= RECORD_CHUNK_BYTES as usize - super::FIRST_RECORD_OFFSET as usize
                && (super::SEG_BYTES as usize)
                    + super::MAX_BLOCK_BYTES
                    + (super::PIC_LEAD as usize)
                    <= CHUNK_BYTES as usize
        );
    }
    /// The single-step slot: the uncached one-instruction block ([`STEP`]).
    pub const SLOT: usize = 0;
    pub const SLOT_BYTES: usize = 0x10000;
    pub const SLOT_VA: u64 = CODE_VA + SLOT as u64;
    pub const SLOT_WRITE_VA: u64 = CODE_WRITE_VA + SLOT as u64;
    /// The dispatcher, copied from the resident: slot 0's words fall through to its `svc #MISS` with the next RIP in x0.
    /// Its `svc #MISS` at [`DISPATCH_MISS`] enters the resident. Perf chunk 12: probes beginning with its hash words ([`L1_HASH_WORDS`]) follow in
    /// [`DISPATCH_SLOTS`] - 1 slots of [`DISPATCH_SLOT_BYTES`] (slot k at `DISPATCH + k * DISPATCH_SLOT_BYTES`, k >= 1), one
    /// per code context seen since the last flush. D10: slot numbers are VM-wide (`store::Header::slot_contexts`, each
    /// claimed by compare-and-swap and kept until the store's reclamation), so a block means the same slot on every vCPU
    /// that runs it; [`Control::slot_contexts`] says which of them this vCPU has bound. A block's computed exit branches to its
    /// context's slot (its `b` relocated at placement), whose `adrp` names the L1 table holding that context, or which
    /// starts with `b` to [`DISPATCH_MISS`] while no table does; a context without a slot exits to [`DISPATCH_MISS`]. So
    /// a change of context rewrites no code: only giving a table to another context does (two slots).
    pub const DISPATCH: usize = SLOT + SLOT_BYTES;
    pub const DISPATCH_BYTES: usize = 0x4000;
    pub const DISPATCH_VA: u64 = CODE_VA + DISPATCH as u64;
    pub const DISPATCH_MISS: usize = DISPATCH + 16;
    /// Frame-keyed plan 8.2: a second `svc #MISS`, in slot 0's unused words, where a guard stub's miss exits (x0 = the RIP),
    /// so the resident counts guard misses apart from the dispatcher's (`Control::guard_misses`) and then serves both alike.
    pub const GUARD_MISS: usize = DISPATCH + 64;
    pub const DISPATCH_SLOT_BYTES: usize = 128;
    pub const DISPATCH_SLOTS: usize = DISPATCH_BYTES / DISPATCH_SLOT_BYTES;

    /// Checks whether a checked-link `svc` word targets an active dispatch slot belonging to `source_context`.
    #[inline]
    pub fn checked_slot_valid(
        svc: u64,
        to: u64,
        slot_contexts: &[u64; DISPATCH_SLOTS],
        source_context: u64,
    ) -> bool {
        if region(to) != region(svc) {
            return false;
        }
        let head = head_offset(to);
        let Some(off) = head.checked_sub(DISPATCH as u64) else {
            return false;
        };
        let slot = DISPATCH_SLOT_BYTES as u64;
        if off == 0 || off >= DISPATCH_BYTES as u64 || off % slot != 0 {
            return false;
        }
        let slot_k = (off / slot) as usize;
        slot_k < DISPATCH_SLOTS && slot_contexts[slot_k] == source_context
    }
    /// L1: [`L1_TABLES`] tables of two-way sets, kept as data ([`DL1`]). A set is [`L1_WAYS`] entries, indexed by
    /// [`l1_set_of`]`(rip)`: [`L1_SET_BITS`] bits, RIP bits 14:0 folded with bits 29:15 and 44:30. Each table holds entries of one code context
    /// ([`Control::l1_contexts`]); a context's dispatcher slot names its table (perf chunk 5: a CPL change switches tables
    /// instead of clearing one). Perf chunk 19: 16 RIP bits indexed a direct-mapped table (12 before: most misses were two
    /// hot RIPs at the same page offset); now 15 index a set of two. Tables `0..L1_SPACE_TABLES` serve supervisor (CPL 0-2)
    /// contexts, the others user (CPL 3) contexts ([`l1_user_table`]): each shadow space maps only its own class's.
    pub const L1_SET_BITS: u32 = 15;
    pub const L1_WAYS: usize = 2;
    pub const L1_SETS: usize = 1 << L1_SET_BITS;
    pub const L1_SET_MASK: u64 = L1_SETS as u64 - 1;
    /// Slots (entries) per table: slot `2 * set + way`; the owner and list arrays are indexed by slot.
    pub const L1_ENTRIES: usize = L1_SETS * L1_WAYS;
    pub const L1_TABLES: usize = 4;
    /// Tables per shadow space (privilege class): one 2 MiB block of data tables.
    pub const L1_SPACE_TABLES: usize = 2;
    /// Two last-probed tags of the first user table hold the resident's current FS and GS records for
    /// 32-bit user code ([`super::Cpu::compat_segment_records`]). Their native targets are always DISPATCH_MISS; they have no L1 owner.
    pub const SEGMENT_TABLE: usize = L1_SPACE_TABLES;
    pub const SEGMENT_SLOTS: [usize; 2] = [L1_WAYS + 1, 2 * L1_WAYS + 1];
    pub const fn segment_slot(table: usize, slot: usize) -> bool {
        table == SEGMENT_TABLE && (slot == SEGMENT_SLOTS[0] || slot == SEGMENT_SLOTS[1])
    }
    /// Private dirty-group bitmap geometry matching Apple Silicon 128-byte cache lines:
    /// 8 L1 slots (4 sets = 128 B of `DL1`) and 16 GTLB slots (128 B of `GTLB`).
    pub const L1_DIRTY_SHIFT: usize = 3;
    pub const L1_DIRTY_GROUP: usize = 1 << L1_DIRTY_SHIFT;
    pub const L1_DIRTY_WORDS: usize = L1_ENTRIES / L1_DIRTY_GROUP / 64;
    pub const GTLB_DIRTY_SHIFT: usize = 4;
    pub const GTLB_DIRTY_GROUP: usize = 1 << GTLB_DIRTY_SHIFT;
    pub const GTLB_DIRTY_WORDS: usize = GTLB_ENTRIES / GTLB_DIRTY_GROUP / 64;
    const _: () = assert!(L1_ENTRIES % (L1_DIRTY_GROUP * 64) == 0);
    const _: () = assert!(GTLB_ENTRIES % (GTLB_DIRTY_GROUP * 64) == 0);
    const _: () = assert!(L1_DIRTY_GROUP >= L1_WAYS && L1_DIRTY_GROUP % L1_WAYS == 0);
    const _: () = assert!(SEGMENT_SLOTS[0] < L1_DIRTY_GROUP && SEGMENT_SLOTS[1] < L1_DIRTY_GROUP);
    /// Whether table `t` serves user (CPL 3) contexts.
    pub const fn l1_user_table(t: usize) -> bool {
        t >= L1_SPACE_TABLES
    }
    /// [`Control::l1_contexts`]: a table that holds no context's entries (it is cleared before it takes one).
    pub const NO_CONTEXT: u64 = u64::MAX;
    /// The shared probes of page-crossing stores ([`super::probe`]): [`super::probe::THUNKS`] of
    /// [`super::probe::THUNK_BYTES`] each, written once by the resident ([`super::probe::words`]); a probing split stub's `b`
    /// goes to its store's. Inside every block's `b` reach, as the dispatcher is.
    pub const PROBES: usize = DISPATCH + DISPATCH_BYTES;
    pub const PROBES_BYTES: usize = super::probe::THUNKS * super::probe::THUNK_BYTES as usize;
    pub const PROBES_VA: u64 = CODE_VA + PROBES as u64;
    /// The tail slot (shared-code plan sections 3 and 5): 64 KiB of the head for the private copy of an interrupted block's
    /// tail (its exits stop words, [`super::tail_word`]; [`TAIL_RECORD`], [`TAIL_FLAG`]), which runs at the head alias of its
    /// block's region (and holds [`store_test_start`]'s hook when `NATEMU_STORE_TEST=1` without `NATEMU_STOP_TEST`).
    pub const TAIL: usize = PROBES + PROBES_BYTES;
    pub const TAIL_BYTES: usize = 0x10000;
    pub const TAIL_VA: u64 = CODE_VA + TAIL as u64;
    pub const TAIL_WRITE_VA: u64 = CODE_WRITE_VA + TAIL as u64;
    /// The head's size: blocks are placed in the store, never in the private row.
    pub const HEAD_BYTES: usize = TAIL + TAIL_BYTES;
    /// The private code row's backing: the head alone, one mapping block, which every region of the store's row aliases.
    pub const PRIVATE_CODE_BYTES: usize = BLOCK;
    const _: () = assert!(HEAD_BYTES <= PRIVATE_CODE_BYTES);
    /// The largest block admitted; the code area holds at least one.
    pub const MAX_BLOCK_BYTES: usize = 32 * 1024;
    pub const META_VA: u64 = PRIVATE + 0x2800_0000;
    /// The metadata arena holds the boot-time interpreter's records only (blocks' records are in the store), at most
    /// [`INTERP_MAX`] between the resets that also reset `meta_used` (about 4.25 MiB).
    pub const META_BYTES: usize = 8 * MIB;
    pub const RECORD_ALIGN: u64 = 16;
    pub const FIRST_RECORD_OFFSET: u64 = 16;
    const _: () = assert!(
        FIRST_RECORD_OFFSET as usize
            + INTERP_MAX
                * (core::mem::size_of::<Block>() + core::mem::size_of::<crate::interp::Insn>())
                    .next_multiple_of(RECORD_ALIGN as usize)
            <= META_BYTES
    );
    pub const LOOKUP_VA: u64 = PRIVATE + 0x3800_0000;
    pub const MMIO_CACHE: usize = (ROOT_CACHE + crate::root_cache::BYTES).next_multiple_of(4096);
    pub const LOOKUP_BYTES: usize = (MMIO_CACHE + crate::mmio::CACHE_BYTES).next_multiple_of(BLOCK);
    /// Frame-keyed plan 8.2: the code TLB, user-class fetch translations as an ITLB holds them, one 2 MiB block after the
    /// data tables, mapped EL0 read-only in the user space's level 2 beside the guest-state alias ([`ctlb_block`]): a guarded
    /// block's stub loads its slot ([`ctlb_slot`]) and compares it with the entry its page and frame make ([`ctlb_entry`]).
    /// [`CTLB_ENTRIES`] u64 (0: empty), then the list of the slots filled since the table was last emptied
    /// ([`CTLB_LIST_ENTRIES`] u32; `Control::ctlb_listed` of them; past that the whole table is emptied).
    pub const CTLB: usize = DL1 + DL1_BYTES;
    pub const CTLB_BYTES: usize = BLOCK;
    pub const ROOT_CACHE: usize = (CTLB + CTLB_BYTES).next_multiple_of(4096);
    pub const CTLB_ENTRIES: usize = 1 << 15;
    pub const CTLB_LIST: usize = CTLB + 8 * CTLB_ENTRIES;
    pub const CTLB_LIST_ENTRIES: usize = 16384;
    /// U6: the global-page code TLB, in the code TLB's block after its list: supervisor fetch translations through
    /// global leaves, as a TLB holds its global entries. [`GTLB_ENTRIES`] u64 (0: empty), slot [`gtlb_slot`], entry
    /// [`gtlb_entry`]. A CR3 load leaves it; a flush of global translations, a reset and a rebuilt frame arena empty
    /// it; INVLPG and #PF empty the page's slot (its 2 MiB region's when a large leaf filled one there); a kill of a
    /// frame empties the slots that hold it ([`GTLB_ITEM`]). The stub of a guarded supervisor block reads it
    /// ([`guard_words`]); both shadow spaces map the block read-only.
    pub const GTLB: usize = CTLB_LIST + 4 * CTLB_LIST_ENTRIES + 16 * 1024;
    pub const GTLB_ENTRIES: usize = 1 << 14;
    const _: () = assert!(GTLB % 4096 == 0 && GTLB + 8 * GTLB_ENTRIES <= ORACLE_IDS);
    /// Whether `rip` is in the canonical upper half (bit 63 set; x86-64 supervisor space).
    pub const fn upper_half(rip: u64) -> bool {
        rip >> 63 != 0
    }
    /// The global-page code TLB's slot of linear address `va`'s page: its page number's low 14 bits.
    pub const fn gtlb_slot(va: u64) -> usize {
        (va >> 12) as usize & (GTLB_ENTRIES - 1)
    }
    /// The entry that says the upper-half page of `va` is fetched from the 4 KiB frame at `gpa`: the frame's page
    /// number (below 2^27 - 1, [`gtlb_frame_ok`]) and the address's bits 26-46 (the ones above the slot's; bit 47 and
    /// up are ones), packed to 48 bits, plus one (0 is empty), with the low 16 bits of the frame's code generation in
    /// bits 48-63 as in [`ctlb_entry`].
    pub const fn gtlb_entry(va: u64, gpa: u64, generation: u32) -> u64 {
        (((gpa >> 12) | (va >> 26 & 0x1f_ffff) << 27) + 1) | (generation as u64 & 0xffff) << 48
    }
    /// The frame (its page number) a global-page code-TLB entry names; an empty one names none.
    pub const fn gtlb_frame(entry: u64) -> Option<u64> {
        if entry == 0 { None } else { Some(((entry & ((1 << 48) - 1)) - 1) & ((1 << 27) - 1)) }
    }
    /// Whether a global-page code-TLB entry is `va`'s page from the frame at `gpa`, under any generation.
    pub const fn gtlb_names(entry: u64, va: u64, gpa: u64) -> bool {
        entry & ((1 << 48) - 1) == gtlb_entry(va, gpa, 0)
    }
    /// A block of the page at `va` from the frame at `gpa` can have a global-page code-TLB entry: a canonical address
    /// of the upper half and a frame page number below 2^27 - 1 (so the entry plus one stays below 2^48).
    pub const fn gtlb_frame_ok(va: u64, gpa: u64) -> bool {
        gpa >> 12 < (1 << 27) - 1 && va >> 47 == 0x1_ffff
    }
    /// S4a oracle: independent block ID log placed in unused [`CTLB`] tail (outside `ctlb_clear()`), populated
    /// before `ChunkTable` publication when `Control::check_block_at != 0`.
    pub const ORACLE_IDS: usize = CTLB + 512 * 1024;
    pub const ORACLE_MAX: usize = (CTLB + CTLB_BYTES - ORACLE_IDS) / 4;
    const _: () = assert!(
        CTLB % BLOCK == 0
            && CTLB_LIST + 4 * CTLB_LIST_ENTRIES <= ORACLE_IDS
            && ORACLE_IDS + 4 * ORACLE_MAX <= CTLB + CTLB_BYTES
    );
    /// The level-2 index (in the alias's 1 GiB) of the code TLB's block in the user space: beside the data tables' block,
    /// on the same side of the alias when it fits ([`dl1_after`]: the alias's block `i`, the tables at `i + 1` or `i - 1`).
    pub const fn ctlb_block(guest_state_va: u64) -> usize {
        let i = (guest_state_va >> 21 & 511) as usize;
        if dl1_after(guest_state_va) {
            if i + 2 <= 511 { i + 2 } else { i - 1 }
        } else {
            i - 2
        }
    }
    /// The code TLB's first byte less the guest-state alias's (x28 of generated code), a whole number of pages.
    pub const fn ctlb_delta(guest_state_va: u64) -> i64 {
        let block = (guest_state_va & !(BLOCK as u64 - 1)) as i64;
        let i = (guest_state_va >> 21 & 511) as i64;
        block + (ctlb_block(guest_state_va) as i64 - i) * BLOCK as i64 - guest_state_va as i64
    }
    /// The slot of linear address `va`'s page: bijective 1-instruction XOR hash `((va >> 12) ^ (va >> 27)) & 0x7fff`
    /// eliminating 128 MiB direct-mapped VA alias conflicts while preserving lossless decode via [`ctlb_va_frame`].
    pub const fn ctlb_slot(va: u64) -> usize {
        (((va >> 12) ^ (va >> 27)) as usize) & (CTLB_ENTRIES - 1)
    }
    /// The entry that says `va`'s page is fetched from the 4 KiB frame at `gpa`: a 26-bit frame page number (below
    /// 2^26 - 1, [`ctlb_frame_ok`]), bit 26 upper-half tag (`(va >> 63) & 1`), bit 27 [`pic_page`], and bits 28-47
    /// holding `va`'s 20 page-number bits above the slot's (`(va >> 27) & 0xf_ffff`), packed to 48 bits plus one
    /// (0 is empty): three move words build it.
    ///
    /// U3 (guard A): bits 48-63 hold the low 16 bits of the frame's code generation as the filling vCPU read it after
    /// its mark (`generation`): a stub placed under an earlier generation of the frame does not compare equal, so a
    /// block killed by a write is not entered through its stub once the slot was drained and filled again. (A bump
    /// that wraps those 16 bits asks for a flush of the whole store first, `shared::bump_latched`.) A fourth move
    /// word builds them.
    ///
    /// U6 (the position-independent guard): bit 27 is [`pic_page`] of the address (always 0 for upper-half pages),
    /// so an absolute block's stub builds it with the rest, and a position-independent translation's stub
    /// ([`guard_words_pic`]), which takes the page from x0, asks for it set.
    ///
    /// MODE 72 (non-global kernel code retention): bit 26 keeps lower-half user (`0`) and upper-half supervisor (`1`)
    /// entries strictly disjoint in the per-slot `CTLB`, while the 26-bit frame field covers up to 256 GiB (well above
    /// [`super::MAX_GUEST_PAGES`]).
    pub const fn ctlb_entry(va: u64, gpa: u64, generation: u32) -> u64 {
        let upper = (va >> 63) & 1;
        (((gpa >> 12) | upper << 26 | (pic_page(va) as u64) << 27 | ((va >> 27) & 0xf_ffff) << 28) + 1)
            | (generation as u64 & 0xffff) << 48
    }
    /// U6: whether position-independent code can run at `va`'s page: its moves' reach (`WIDE_REACH` = 2 GiB either way,
    /// and the next page for a block's end) stays in the lower canonical half without wrapping (matching lower-half
    /// `pic::reaches`, which the resident asks before it enters a translation at an address: the stub cannot, so the
    /// entry carries it).
    pub const fn pic_page(va: u64) -> bool {
        let base = va & !0xfff;
        base >= crate::pic::WIDE_REACH && base.saturating_add(crate::pic::WIDE_REACH + 8192) < 1 << 47
    }
    /// The frame (its page number) a code-TLB entry names; an empty one names none.
    pub const fn ctlb_frame(entry: u64) -> Option<u64> {
        if entry == 0 { None } else { Some(((entry & ((1 << 48) - 1)) - 1) & ((1 << 26) - 1)) }
    }
    /// Decodes a live `CTLB` slot + entry back into `(canonical_page_va, frame_page_number)`.
    pub const fn ctlb_va_frame(slot: u64, entry: u64) -> Option<(u64, u64)> {
        if entry == 0 {
            return None;
        }
        let x = (entry & ((1 << 48) - 1)) - 1;
        let low15 = (slot ^ (x >> 28)) & (CTLB_ENTRIES as u64 - 1);
        let low47 = ((x >> 28) << 27) | (low15 << 12);
        let va = if (x >> 26) & 1 != 0 { 0xffff_8000_0000_0000 | low47 } else { low47 };
        Some((va, x & ((1 << 26) - 1)))
    }
    /// Whether a code-TLB entry is `va`'s page from the frame at `gpa`, under any generation.
    pub const fn ctlb_names(entry: u64, va: u64, gpa: u64) -> bool {
        entry & ((1 << 48) - 1) == ctlb_entry(va, gpa, 0)
    }
    /// U3 (guard A): the stub's word (its offset) whose `adr x1, .` names the stub to the resident at a miss.
    pub const GUARD_MISS_ADR: u64 = 40;
    /// U6: the same word of a position-independent translation's stub ([`guard_words_pic`]).
    pub const GUARD_MISS_ADR_PIC: u64 = 52;
    /// U6: the 16 words of the guard stub of a guarded position-independent translation of the frame at `gpa` (under
    /// its code `generation`), placed at code-area offset `at`, whose full entry (`and x0, x0, #!0xfff`) is at
    /// code-area offset `entry`. It is entered with x0 = the RIP to run at (an L1 entry's dispatcher slot, or a link
    /// in an exit's `svc` word, after its RIP move: never a trampoline), and enters the translation only if the
    /// code-TLB slot of x0's page holds that page from this frame at this generation, with the page fit for
    /// position-independent code ([`pic_page`]). The page offset is the caller's to have right (an L1 entry's tag is
    /// the whole RIP; a link's exit RIP has its target's offset at every address its source runs at). No word writes
    /// NZCV or x0; x1 and x2 are its only scratch.
    ///
    /// ```text
    ///  +0 nop                                   reserved for forwarding (nop -> b)
    ///  +4 eor x1, x0, x0, lsr #15               XOR-fold va[41:27] into va[26:12]
    ///  +8 ubfx x1, x1, #12, #15                 the hashed CTLB slot of x0's page
    /// +12 add/sub x2, x28, #pages, lsl #12
    /// +16 add x2, x2, x1, lsl #3
    /// +20 ldr x1, [x2, #off]
    /// +24 movz x2, #c0;  movk x2, #c1, lsl #16;  movk x2, #g16, lsl #48
    ///                                           c = frame + 1 | 1 << 27: bits 32..47 are always 0
    /// +36 eor x1, x1, x2
    /// +40 lsr x2, x0, #27
    /// +44 eor x1, x1, x2, lsl #28               0 iff the slot is that entry with x0's tag
    /// +48 cbz x1, entry                         1 branch on pass path into PIC_LEAD (`and` at code - 4)
    /// +52 adr x1, .                             names the stub to the resident ([`GUARD_MISS_ADR_PIC`]); x0 is the RIP
    /// +56 b GUARD_MISS
    /// +60 0
    /// ```
    pub const fn guard_words_pic(at: u64, entry: u64, gpa: u64, generation: u32, guest_state_va: u64) -> [u32; 16] {
        let a = ctlb_delta(guest_state_va);
        let off = a.rem_euclid(4096) as u32;
        let pages = if a >= 0 { 0x9140_0000u32 | ((a >> 12) as u32) << 10 } else { 0xd140_0000 | (((off as i64 - a) >> 12) as u32) << 10 };
        let c = ((gpa >> 12) + 1) | 1 << 27 | (generation as u64 & 0xffff) << 48;
        assert!((c >> 32) & 0xffff == 0);
        const fn mov(keep: bool, hw: u32, v: u64) -> u32 {
            (if keep { 0xf280_0000u32 } else { 0xd280_0000 }) | hw << 21 | ((v >> (16 * hw)) as u32 & 0xffff) << 5 | 2
        }
        const fn b(from: u64, to: u64) -> u32 {
            0x1400_0000 | (to.wrapping_sub(from) >> 2) as u32 & 0x03ff_ffff
        }
        const fn cbz_x1(from: u64, to: u64) -> u32 {
            let d = (to.wrapping_sub(from) as i64) >> 2;
            assert!(d >= -(1 << 18) && d < (1 << 18));
            0xb400_0001 | ((d as u32) & 0x7_ffff) << 5
        }
        [
            0xd503_201f,
            0xca40_3c01,                                   // eor x1, x0, x0, lsr #15
            0xd34c_6821,                                   // ubfx x1, x1, #12, #15 (ubfm immr 12, imms 26, Rn=x1)
            pages | 28 << 5 | 2,
            0x8b01_0c42,                                   // add x2, x2, x1, lsl #3
            0xf940_0000 | (off >> 3) << 10 | 2 << 5 | 1,   // ldr x1, [x2, #off]
            mov(false, 0, c),
            mov(true, 1, c),
            mov(true, 3, c),
            0xca02_0021,                                   // eor x1, x1, x2
            0xd35b_fc02,                                   // lsr x2, x0, #27 (ubfm immr 27, imms 63)
            0xca02_7021,                                   // eor x1, x1, x2, lsl #28
            cbz_x1(at + 48, entry),                        // cbz x1, entry
            0x1000_0001,                                   // adr x1, .
            b(at + 56, head_at(at + 56, GUARD_MISS as u64)),
            0,
        ]
    }
    /// Frame-keyed plan 8.2, U3 guard A: the 16 words of the guard stub of a guarded block at `rip` (frame `gpa`, under its code `generation`), placed at code-area
    /// offset `at` (its code at `at + GUARD_LEAD`), its entry at code-area offset `entry`, for the guest-state alias
    /// `guest_state_va` (x28): load the code-TLB slot of `rip`'s page, compare it with the entry of its page and frame, and
    /// enter, or exit to [`GUARD_MISS`] (the dispatcher's miss, counted apart) with x0 = `rip`. No word writes NZCV; x1 and x2 are
    /// its only scratch.
    ///
    /// ```text
    ///  +0 nop                                   links and L1 entries enter here; reserved for forwarding (nop -> b)
    ///  +4 add/sub x1, x28, #pages, lsl #12
    ///  +8 ldr x1, [x1, #off]
    /// +12 movz x2, #e0;  movk x2, #e1, lsl #16;  movk x2, #e2, lsl #32;  movk x2, #g16, lsl #48
    /// +28 eor x1, x1, x2
    /// +32 cbnz x1, +40
    /// +36 b entry
    /// +40 adr x1, .                             names the stub to the resident ([`GUARD_MISS_ADR`])
    /// +44 movz x0, #r0;  movk x0, #r1, lsl #16;  movk x0, #r2, lsl #32      (`movn x0, #!r0` first for an upper-half RIP)
    /// +56 b GUARD_MISS
    /// +60 brk #0                                never reached
    /// ```
    pub const fn guard_words(
        at: u64,
        entry: u64,
        rip: u64,
        gpa: u64,
        generation: u32,
        guest_state_va: u64,
        global_guard: bool,
    ) -> [u32; 16] {
        // `global_guard` selects `GTLB` vs per-slot `CTLB`; `upper` selects `movn` to rebuild an upper-half RIP
        // (bits 48-63 are ones) on miss for both global (`GTLB`) and non-global (`CTLB`) upper-half supervisor blocks.
        let upper = upper_half(rip);
        let a = if global_guard {
            ctlb_delta(guest_state_va) + (GTLB - CTLB) as i64 + 8 * gtlb_slot(rip) as i64
        } else {
            ctlb_delta(guest_state_va) + 8 * ctlb_slot(rip) as i64
        };
        let off = a.rem_euclid(4096) as u32;
        let pages = if a >= 0 { 0x9140_0000u32 | ((a >> 12) as u32) << 10 } else { 0xd140_0000 | (((off as i64 - a) >> 12) as u32) << 10 };
        let e = if global_guard { gtlb_entry(rip, gpa, generation) } else { ctlb_entry(rip, gpa, generation) };
        const fn mov(keep: bool, hw: u32, v: u64, rd: u32) -> u32 {
            (if keep { 0xf280_0000u32 } else { 0xd280_0000 }) | hw << 21 | ((v >> (16 * hw)) as u32 & 0xffff) << 5 | rd
        }
        const fn b(from: u64, to: u64) -> u32 {
            0x1400_0000 | (to.wrapping_sub(from) >> 2) as u32 & 0x03ff_ffff
        }
        [
            0xd503_201f,
            pages | 28 << 5 | 1,
            0xf940_0000 | (off >> 3) << 10 | 1 << 5 | 1,
            mov(false, 0, e, 2),
            mov(true, 1, e, 2),
            mov(true, 2, e, 2),
            mov(true, 3, e, 2),
            0xca02_0021,
            0xb500_0001 | 2 << 5,
            b(at + 36, entry),
            0x1000_0001,
            if upper { 0x9280_0000 | (!rip as u32 & 0xffff) << 5 } else { mov(false, 0, rip, 0) },
            mov(true, 1, rip, 0),
            mov(true, 2, rip, 0),
            b(at + 56, head_at(at + 56, GUARD_MISS as u64)),
            0xd420_0000,
        ]
    }
    const _: () = assert!(super::MAX_GUEST_PAGES < (1 << 26) - 1);
    /// A block of a canonical page at `va` from the frame at `gpa` can have a per-slot code-TLB entry: the frame's
    /// page number fits 26 bits (`< 2^26 - 1`, so `+ 1` never carries into bit 26 `upper`) and `va` is canonical.
    pub const fn ctlb_frame_ok(va: u64, gpa: u64) -> bool {
        gpa >> 12 < (1 << 26) - 1 && (va >> 47 == 0 || va >> 47 == 0x1_ffff)
    }
    /// The dispatcher's data tables: table t's entry i two words at `DL1 + 16 (t L1_ENTRIES + i)`: the RIP it serves
    /// ([`DL1_EMPTY`]: none) and the address to branch to. Filling or emptying one is two stores: no code is written,
    /// nothing is synchronized. Each shadow space's upper root maps its own class's block of [`L1_SPACE_TABLES`] tables
    /// (the supervisor space block 0, the user space block 1: [`l1_user_table`]) EL0 read-only at the same address, beside
    /// the guest-state alias in that space's own level-2 table, after the alias's 2 MiB when it fits there
    /// ([`dl1_after`]), else before it; a slot reaches table t from x28 by a page count. So user code can read no
    /// supervisor context's entries.
    /// The vCPU's reverse map of its writable shadows (`crate::writers`, docs/writable-drop.md), after the PCID study's
    /// part; backed as touched.
    pub const WRITERS: usize = (PCID_STUDY + PCID_STUDY_BYTES).next_multiple_of(4096);
    /// System-decode L2 (`[rip, id as u64]`): fits inside the padding before 2 MiB-aligned [`DL1`].
    pub const SYS_L2: usize = WRITERS + crate::writers::BYTES;
    pub const SYS_L2_ENTRIES: usize = 1 << 12;
    pub const SYS_L2_MAX: usize = SYS_L2_ENTRIES / 2;
    /// 4-way direct-mapped `(rip, context) -> (tag32, record_id)` index (`131,072` `u64` slots = `1 MiB`) inside the
    /// remaining alignment padding before [`DL1`], serving both O(1) walk-free `cache::current_at` and `remap_check` on
    /// full-path misses (to preserve `Control::remapped` when `gpa0` changed).
    pub const REMAP_INDEX: usize = SYS_L2 + 16 * SYS_L2_ENTRIES;
    pub const REMAP_INDEX_SETS: usize = 1 << 15;
    pub const REMAP_INDEX_WAYS: usize = 4;
    pub const REMAP_INDEX_ENTRIES: usize = REMAP_INDEX_SETS * REMAP_INDEX_WAYS;
    pub const REMAP_OVERFLOW: usize = REMAP_INDEX + 8 * REMAP_INDEX_ENTRIES;
    pub const REMAP_OVERFLOW_BYTES: usize = REMAP_INDEX_SETS / 8; // 4 KiB = 1 bit per set
    /// S4a private frame-to-L1 `{entry, block_id, next}` arena, headed per guest-physical page in [`PAGE_L1_HEADS`].
    pub const L1_ARENA: usize = (REMAP_OVERFLOW + REMAP_OVERFLOW_BYTES).next_multiple_of(4096);
    /// (U2 piece L: twice the L1 entries' count, an entry holding an item a frame and one a linear page or region.)
    pub const L1_ARENA_ITEMS: usize = 524_288;
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct L1FrameItem {
        pub entry: u32,
        pub block_id: u32,
        pub next: u32,
        /// U2 piece L: the next item (index + 1; 0: none) of its linear chain ([`LIN_LOCAL`], [`LIN_GLOBAL`]).
        pub lnext: u32,
    }
    /// U3: an item's `entry >> 16` for a code-TLB slot (its `block_id` field holds the slot), on a frame chain only.
    /// U6: how long (counter ticks; about 85 us at 24 MHz) a vCPU may stay in generated code, behind a block's stamp,
    /// before a vCPU whose direct link waits for it kicks it through its resident. A guest's timer tick does that
    /// anyway every few milliseconds; a vCPU that spins with no interrupt at all never would, and every link into
    /// code newer than its last entry would wait for good.
    pub const SYNCED_KICK_TICKS: u64 = 2048;
    /// U6: how long after its kick (counter ticks; about 100 ms at 24 MHz) a vCPU whose word has not moved is given up
    /// on: the waiting exit is linked checked, for good. A vCPU whose doorbell is off gets there. So can one whose
    /// host thread macOS has not run for that long, or one that sits in its resident that long without being away
    /// (the word says when it was last seen in its resident, not that it left), which is why the bound is long:
    /// `links_checked_by.stuck` counts the exits it costs.
    pub const SYNCED_STUCK_TICKS: u64 = 2_400_000;
    /// U6: the deferred links a vCPU keeps ([`Control::link_queue`]), and how many later trips each is tried at.
    pub const LINK_QUEUE: usize = 8;
    pub const LINK_QUEUE_TRIES: u64 = 16;
    pub const CTLB_ITEM: u32 = 0xffff;
    /// U6: the same for a slot of the global-page code TLB ([`GTLB`]).
    pub const GTLB_ITEM: u32 = 0xfffe;
    /// U2 piece L: the heads of the linear chains of this vCPU's L1 items, [`LIN_BUCKETS`] `u64` words each: `{TLB epoch
    /// (high 32 bits, [`Control::epoch`]'s low ones for [`LIN_LOCAL`], [`Control::global_epoch`]'s for [`LIN_GLOBAL`]), first item + 1 (low 32)}`. A bucket is
    /// [`lin_bucket`] of a linear page number, or of [`LIN_REGION`]` | page >> 9` for an entry filled through a 2 MiB
    /// leaf. Non-global entries' items are on [`LIN_LOCAL`]'s chains (a head of another epoch is empty: a CR3 load
    /// empties them all by moving the epoch), global ones' on [`LIN_GLOBAL`]'s.
    pub const LIN_LOCAL: usize = (L1_ARENA + L1_ARENA_ITEMS * core::mem::size_of::<L1FrameItem>()).next_multiple_of(4096);
    pub const LIN_BUCKETS: usize = 1 << 15;
    pub const LIN_GLOBAL: usize = LIN_LOCAL + 8 * LIN_BUCKETS;
    pub const LIN_REGION: u64 = 1 << 52;
    pub const fn lin_bucket(key: u64) -> usize {
        (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - LIN_BUCKETS.trailing_zeros())) as usize
    }
    /// S4a private walk-free system-record chunk directory (`[0..count)` committed prefix per chunk).
    pub const SYS_REC_CHUNKS: usize = LIN_GLOBAL + 8 * LIN_BUCKETS;
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct SysRecChunk {
        pub chunk_off: u32,
        pub count: u32,
    }
    /// O(1) native-PC -> block ID cache in the alignment padding before [`DL1`]: 32K 4-way sets of `[u32; 4]` (512 KiB),
    /// indexed by 64-byte code-area line [`pc_hint_set`].
    pub const PC_HINTS_SETS: usize = 1 << 15;
    pub const PC_HINTS_WAYS: usize = 4;
    pub const PC_HINTS_TABLE: usize = (SYS_REC_CHUNKS
        + store::MAX_SYSTEM_CHUNKS * core::mem::size_of::<SysRecChunk>())
    .next_multiple_of(4096);
    pub const fn pc_hint_set(offset: u64) -> usize {
        let line = offset >> 6;
        ((line ^ (line >> 15)) as usize) & (PC_HINTS_SETS - 1)
    }
    pub const DL1: usize = (PC_HINTS_TABLE + PC_HINTS_SETS * PC_HINTS_WAYS * 4).next_multiple_of(BLOCK);
    pub const DL1_BYTES: usize = L1_TABLES * L1_ENTRIES * 16;
    pub const DL1_EMPTY: u64 = 1 << 62;
    pub const fn dl1_after(guest_state_va: u64) -> bool {
        (guest_state_va >> 21 & 511) as usize + 1 <= 511
    }
    const _: () = assert!(DL1_BYTES == 2 * BLOCK && L1_SPACE_TABLES * L1_ENTRIES * 16 == BLOCK && DL1 % BLOCK == 0);
    /// PCID gain study (`pcid-study` resident builds; the EL0 sampler's ring in `profile` builds; untouched, so unbacked,
    /// otherwise): the modelled sets, after the page record.
    pub const PCID_STUDY: usize = (ENTERED_AT + 32 * ENTERED_ENTRIES).next_multiple_of(4096);
    /// Frame-keyed plan step 1b: the frames each RIP a shared translation was last entered at was fetched from, direct-mapped by
    /// the RIP ([`ENTERED_ENTRIES`] of {RIP, first frame, second frame or `u64::MAX`, 0}): a later fetch of that RIP from other
    /// frames (or none, or through a global leaf) is a remap ([`Control::remapped`]), as a stale instance's revalidation counted
    /// it. Counting only; a collision forgets a RIP.
    pub const ENTERED_AT: usize = (CHECKED_AT + 16 * CHECKED_ENTRIES).next_multiple_of(4096);
    pub const ENTERED_ENTRIES: usize = 4096;
    /// Frame-keyed plan step 1b, under the reuse check only: the (RIP, shared translation number + 1) pairs whose entry was
    /// compared with the host's answer, in sets of [`CHECKED_WAYS`] by a hash of both ([`CHECKED_ENTRIES`] of {RIP, number +
    /// 1}): each such entry is compared once, as stage 3 compared each instance it filed once (a pair a full set evicted is
    /// compared again). Emptied by a reset. Untouched, so unbacked, without the check.
    pub const CHECKED_AT: usize = (L1_GLOBAL_PAGES + L1_FILTER_BYTES).next_multiple_of(4096);
    pub const CHECKED_ENTRIES: usize = 1 << 14;
    pub const CHECKED_WAYS: usize = 4;
    /// S3 private linear page filters (`page & (L1_FILTER_BITS - 1)`): non-global ([`L1_PAGES`], cleared on every
    /// `tlb(false)`/`tlb(true)`/`reset`) and global ([`L1_GLOBAL_PAGES`], cleared only on `tlb(true)`/`reset`) unguarded
    /// active L1 entries.
    pub const L1_FILTER_BITS: usize = 1 << 15;
    pub const L1_FILTER_BYTES: usize = L1_FILTER_BITS / 8;
    pub const L1_PAGES: usize = (PAGE_STAMPS + crate::page_study::BYTES).next_multiple_of(4096);
    pub const L1_GLOBAL_PAGES: usize = L1_PAGES + L1_FILTER_BYTES;
    pub const PCID_STUDY_BYTES: usize = 17 * MIB;
    /// EL0 sampler (`profile` resident builds): the study part holds the sample ring ([`crate::sample`]).
    /// [`Control::pcid_study`]'s counters: CR3 loads to a space still modelled, to a new one and of the current value, and
    /// the flush ticks of each; shadow misses and block revalidations that were first uses or refills (of what a CR3 load
    /// alone took; `REFILL_GLOBAL`: a kept global shadow a CR3 load's full reset took); spaces cleared because the guest
    /// left them for a kernel-only root (Linux's flush of a lazily held space); resident entries holding a data refill, a
    /// code refill, and only first uses (each: count, ticks of the entry without host, halt, flush, system and delivery
    /// work when the entry was a miss, a link or an abort, and the ticks of its lookup, revalidation and shadow
    /// walk alone); sets found full and the most regions one held.
    pub mod pcid_study {
        pub const KNOWN: usize = 0;
        pub const NEW: usize = 1;
        pub const SAME: usize = 2;
        pub const TLB_TICKS: usize = 3;
        pub const DATA: usize = 6;
        pub const CODE: usize = 9;
        pub const FIRST: usize = 0;
        pub const REFILL: usize = 1;
        pub const REFILL_GLOBAL: usize = 2;
        pub const LAZY: usize = 11;
        pub const ENTRY_DATA: usize = 12;
        pub const ENTRY_CODE: usize = 15;
        pub const ENTRY_DATA_FIRST: usize = 18;
        pub const ENTRY_CODE_FIRST: usize = 21;
        pub const FULL: usize = 24;
        pub const PEAK: usize = 25;
        /// Bulk revalidation counters of the PCID study (`pcid-study` resident builds): blocks made current with a sibling on
        /// their page, and the revalidations that looked for siblings.
        pub const BULK: usize = 26;
        pub const BULK_PAGES: usize = 27;
        pub const COUNT: usize = 28;
    }
    /// `Control::ram_ipa_mode`'s values besides 0 (on).
    pub const RAM_IPA_OFF: u64 = 1;
    pub const RAM_IPA_CHECK: u64 = 2;
    pub const GLOBAL_VA: u64 = PRIVATE + (1 << 30);
    /// Live device memory's table ([`LiveRegions`]), last in the area.
    pub const LIVE: usize = (RECORDS + MAX_VCPUS * core::mem::size_of::<Record>()).next_multiple_of(64);
    pub const GLOBAL_BYTES: usize = (LIVE + core::mem::size_of::<LiveRegions>()).next_multiple_of(BLOCK);
    /// The template pool ([`crate::pool`], cross-vCPU reuse plan chunk 2): one span shared by all vCPUs like the global
    /// area, written by the host only and mapped EL1 read-only, in the window's room between the global area and the
    /// guest-RAM alias. In the backing it follows the last vCPU's block and precedes guest RAM (the host's `prepare`).
    pub const POOL_VA: u64 = PRIVATE + 0x6000_0000;
    pub const POOL_BYTES: usize = crate::pool::PRODUCTION.span_bytes();
    /// Mapping granule of the areas.
    pub const BLOCK: usize = 2 * MIB;

    /// Backing offsets in a vCPU's block (2 MiB aligned), after its window's 2 MiB, the resident's text block
    /// ([`crate::resident::TEXT_OFFSET`]) and the shadow-table pool's reservation ([`crate::shadow::POOL_OFFSET`], 64 MiB),
    /// the last two backed at their own private offsets.
    pub const LOOKUP_OFFSET: usize = crate::shadow::POOL_END;
    pub const GLOBAL_OFFSET: usize = LOOKUP_OFFSET + LOOKUP_BYTES;
    pub const META_OFFSET: usize = GLOBAL_OFFSET + GLOBAL_BYTES;
    /// The level-2 tables of the region row: one page per GiB of the executable alias, then of the writable one
    /// ([`region_table`]). Written by the host; never mapped in the resident. (Not window pages: the window's table
    /// pages are what bounds guest RAM, [`super::PRIVATE_GIBS`].)
    pub const REGION_TABLES_OFFSET: usize = META_OFFSET + META_BYTES;
    pub const REGION_TABLES_BYTES: usize = BLOCK;
    /// GiBs of each alias of the row.
    pub const ROW_GIBS: usize = (ROW_BYTES as usize).div_ceil(1 << 30);
    /// The backing offset in a vCPU's block of the level-2 table of GiB `g` of the row's executable (`write` false) or
    /// writable alias.
    pub const fn region_table(write: bool, g: usize) -> usize {
        REGION_TABLES_OFFSET + (if write { ROW_GIBS } else { 0 } + g) * 4096
    }
    pub const CODE_OFFSET: usize = REGION_TABLES_OFFSET + REGION_TABLES_BYTES;

    /// Lookup area layout: [`Control`], L1's owners, L2, block index (L1's entries are at [`DL1`]).
    pub const CONTROL: usize = 0;
    /// K1: the block each L1 entry enters (u32 block number + 1; 0: empty; table t's at `L1_OWNERS + 4 * L1_ENTRIES * t`),
    /// so a CR3 load empties only the entries of blocks it makes stale.
    pub const L1_OWNERS: usize = 0x1_0000;
    /// S3: per L1 table, the indices of its entries filled at a non-global body (an unguarded block's, or a guarded
    /// one's entered directly) since the table was last cleared or its vCPU last loaded CR3: the set a CR3 load empties
    /// (`Control::l1_listed[t]` of them, table t's at `L1_LISTS + 4 * L1_ENTRIES * t`; an owner word's [`L1_LISTED`]
    /// bit says its index is on the list, so it is there once). U7 (u7-cr3): a global entry is not listed (a CR3 load
    /// keeps it; INVLPG finds it by its linear chain); a slot refilled with one stays listed until the next CR3 load.
    pub const L1_LISTS: usize = L1_OWNERS + 4 * L1_ENTRIES * L1_TABLES;
    /// Low 28 bits of an `L1_OWNERS` word hold the `record_id` (`0` = empty slot).
    pub const L1_ID_MASK: u32 = (1 << crate::shared::RECORD_BITS) - 1;
    /// Entry mapped via an effective global translation (`CR4.PGE == 1 && PTE.G == 1`); survives `tlb(false)`.
    pub const L1_GLOBAL: u32 = 1 << 28;
    /// Entry's guest bytes sit on at least one `2 MiB` page-table leaf.
    pub const L1_LARGE: u32 = 1 << 29;
    /// Kept in way 0's owner word only: the set's next victim is way 1 (fill-order replacement; a hint for performance,
    /// never a condition of correctness). Every raw read of an owner word masks [`L1_FLAGS`].
    pub const L1_NEXT: u32 = 1 << 30;
    pub const L1_LISTED: u32 = 1 << 31;
    /// Preserved across `empty_l1(t, i)` (keeps list membership and set replacement toggle while clearing owner ID/TLB flags).
    pub const L1_META_FLAGS: u32 = L1_LISTED | L1_NEXT;
    pub const L1_FLAGS: u32 = L1_LISTED | L1_NEXT | L1_GLOBAL | L1_LARGE;
    /// The set `rip` indexes: `(rip ^ rip >> 15 ^ rip >> 30) & L1_SET_MASK`, as the dispatcher computes it
    /// ([`L1_HASH_WORDS`], [`L1_SET_INSERT`]).
    /// Before the hash the set was RIP bits 14:0, and RIPs 32 KiB apart (JIT code and a library's functions at the same
    /// page offsets) piled into one set while most sets were empty (`speedometer-crit-study`). The hash is linear over
    /// XOR: `rip` and `rip ^ d` share a set exactly when `l1_set_of(d) == 0`, e.g. `d = x | x << 15` for `x < 2^15`.
    /// Every producer and consumer of an L1 slot index goes through this function (or [`l1_slots_of`]).
    pub const fn l1_set_of(rip: u64) -> usize {
        ((rip ^ rip >> 15 ^ rip >> 30) & L1_SET_MASK) as usize
    }
    /// [`l1_set_of`] as the dispatcher computes it from x0: the hash into x1 (the first two words of `gates.S`
    /// `dispatch_template`, which the resident checks at start-up, `fill_head`: `eor x1, x0, x0, lsr #15; eor x1, x1, x0,
    /// lsr #30`), then, once x2 holds the table's base, [`L1_SET_INSERT`] takes its low [`L1_SET_BITS`] bits as the set.
    pub const L1_HASH_WORDS: [u32; 2] = [0xca40_3c01, 0xca40_7821];
    /// `bfi x2, x1, #5, #L1_SET_BITS`: x2, a table's base, becomes its set's address (32 bytes a set). Exact because a
    /// table's base is aligned to its size, `L1_SETS * 32` bytes ([`DL1`] is 2 MiB-aligned, a table 1 MiB, and a
    /// dispatcher slot reaches its table by whole pages from x28 to the 2 MiB boundary: `write_slot`).
    pub const L1_SET_INSERT: u32 = 0xb340_0022 | (64 - 5) << 16 | (L1_SET_BITS - 1) << 10;
    const _: () = assert!(L1_SETS * L1_WAYS * 16 == 1 << (L1_SET_BITS + 5) && (1 << (L1_SET_BITS + 5)) == MIB && DL1 % (2 * MIB) == 0);
    /// The slots of the set `rip` indexes ([`l1_set_of`]): (way 0, way 1).
    pub const fn l1_slots_of(rip: u64) -> (usize, usize) {
        l1_set_slots(l1_set_of(rip))
    }
    /// The slots of set `set`: (way 0, way 1).
    pub const fn l1_set_slots(set: usize) -> (usize, usize) {
        (set * L1_WAYS, set * L1_WAYS + 1)
    }
    /// What [`l1_fill`] decided: the way to write, whether the block is there already (no write but the code check), and
    /// whether the set's [`L1_NEXT`] flips.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct L1Fill {
        pub way: usize,
        pub there: bool,
        pub victim: bool,
    }
    /// Fill of the set whose ways' raw owner words are `o0`, `o1` (flags included) with the block whose owner number is
    /// `block` (number + 1, never 0): a way already holding it (so no block is in both ways); else an empty way 0, an
    /// empty way 1; else the victim way 1 if way 0's word has [`L1_NEXT`], else way 0, and `victim`: the bit flips.
    pub const fn l1_fill(o0: u32, o1: u32, block: u32) -> L1Fill {
        let (b0, b1) = (o0 & !L1_FLAGS, o1 & !L1_FLAGS);
        if b0 == block || b1 == block {
            L1Fill { way: (b0 != block) as usize, there: true, victim: false }
        } else if b0 == 0 || b1 == 0 {
            L1Fill { way: (b0 != 0) as usize, there: false, victim: false }
        } else {
            L1Fill { way: (o0 & L1_NEXT != 0) as usize, there: false, victim: true }
        }
    }
    /// Two user sets have only their first way available. The spare tag of the other way
    /// is data, including when it happens to equal the incoming RIP.
    pub const fn l1_fill_set(table: usize, way1: usize, o0: u32, o1: u32, block: u32) -> L1Fill {
        if segment_slot(table, way1) {
            let old = o0 & !L1_FLAGS;
            L1Fill { way: 0, there: old == block, victim: old != 0 && old != block }
        } else {
            l1_fill(o0, o1, block)
        }
    }
    /// Boot-time interpreter L2 (`[linear, record_id as u64]`), isolated from the store's L2.
    pub const INTERP_L2: usize = (L1_LISTS + 4 * L1_ENTRIES * L1_TABLES).next_multiple_of(0x1_0000);
    pub const INTERP_L2_ENTRIES: usize = 1 << 15;
    pub const INTERP_MAX: usize = INTERP_L2_ENTRIES / 2;
    /// The single-step block's record (its code is in the slot, `SLOT_VA`) and its access sites after it.
    pub const STEP_RECORD: usize = INTERP_L2 + 16 * INTERP_L2_ENTRIES;
    pub const STEP_RECORD_BYTES: usize = 0x3_b000;
    /// The tail's record ([`TAIL`]): its origin's record with its code in [`TAIL`] and no hot copy; its sites are
    /// its origin's ([`Control::tail_origin`]), read where they are.
    pub const TAIL_RECORD: usize = STEP_RECORD + STEP_RECORD_BYTES;
    pub const TAIL_RECORD_BYTES: usize = 0x1000;
    /// M1: this vCPU's summaries of the code-page and writable mask words it set bits in (bit i % 64 of u64 i / 64: word
    /// i of the mask may hold its bits), so clearing its bits visits only those words, not all of guest RAM's (only the
    /// resident of this vCPU reads or writes them).
    pub const CODE_SUMMARY: usize = TAIL_RECORD + TAIL_RECORD_BYTES;
    pub const SUMMARY_BYTES: usize = MASK_BYTES / 64;
    pub const WRITABLE_SUMMARY: usize = CODE_SUMMARY + SUMMARY_BYTES;
    /// S4a private frame-to-L1 head (1-based `L1_ARENA` index; 0: none) per guest-physical page ([`super::MAX_GUEST_PAGES`]).
    /// Nonzero only for pages in this vCPU's code summary.
    pub const PAGE_L1_HEADS: usize = (WRITABLE_SUMMARY + SUMMARY_BYTES).next_multiple_of(4096);
    /// Perf chunk 10's hint table, kept only to count what it would have lost (frame-keyed plan step 1a): a direct-mapped table of
    /// [`HINT_ENTRIES`] u32 (block record_id) by a hash of (guest-physical page, page offset, context), written for every
    /// [`RELOCATABLE`] block placed. Templates are found through [`FKEYS`]; a hint is only compared with what that finds.
    pub const HINTS: usize = PAGE_L1_HEADS + 4 * super::MAX_GUEST_PAGES;
    pub const HINT_ENTRIES: usize = 1 << 18;
    /// Page-currency plan: the vCPU's record of fetch-walk results ([`crate::page_study::ENTRIES`] records of 32 bytes, 256
    /// KiB), after the hint table. Written by a `page-study` resident only (chunk 0); untouched, so unbacked, otherwise.
    pub const PAGE_STAMPS: usize = HINTS + 4 * HINT_ENTRIES;

    /// Global area layout, shared by all vCPUs and updated only by atomic read-modify-writes (host and resident): one
    /// shadow-reset counter (u64) per vCPU and the per-vCPU [`Events`] in its first 64 KiB; then the per-page structures,
    /// sized for [`super::MAX_GUEST_PAGES`] (the VM uses its physical span; pages never touched are never backed):
    /// the code-page mask (bit v: vCPU v holds translations from the page) and the writable mask
    /// (bit v: vCPU v may hold a writable shadow of it), one u64 per page, so one atomic word operation
    /// reads or changes every vCPU's bit of a page; then one invalidation
    /// [`Record`] per vCPU.
    pub const CODE_PAGES: usize = 0x1_0000;
    pub type CpuMask = u64;
    pub const MAX_VCPUS: usize = CpuMask::BITS as usize;
    pub const MASK_BITS: usize = MAX_VCPUS;
    pub const MASK_PAGES_PER_WORD: usize = 64 / MASK_BITS;
    pub const MASK_BYTES: usize = super::MAX_GUEST_PAGES * MASK_BITS / 8;
    pub const fn mask_location(page: usize) -> (usize, u32) {
        (
            page / MASK_PAGES_PER_WORD,
            (MASK_BITS * (page % MASK_PAGES_PER_WORD)) as u32,
        )
    }
    pub const fn mask_peers(word: u64, shift: u32) -> CpuMask {
        (word >> shift) as CpuMask
    }
    pub const WRITABLE_PAGES: usize = CODE_PAGES + MASK_BYTES;
    pub const RECORDS: usize = WRITABLE_PAGES + MASK_BYTES;
    pub const RESETS: usize = 0x3000;
    /// Split locks (no-stop change, November 6): the owner of the split lock (vCPU + 1; 0: free), then the two
    /// guest-physical page numbers + 1 it holds (0: none), then per vCPU a word that is 1 while it may hold a shadow
    /// (runtime `cache::split_begin`).
    pub const SPLIT: usize = RESETS + MAX_VCPUS * 8;
    /// S3b: per-vCPU Dekker host-exit flags (`1` while in a host exit, `0` while active or in an EL1 wait),
    /// in `GLOBAL_VA` so peer wait loops (`split_begin`, `shoot_peers`, `mark`) stay `GLOBAL_VA`-only (R5 safe)
    /// and host exits preserve data shadows.
    pub const HOST_AWAY: usize = SPLIT + (3 + MAX_VCPUS) * 8;
    pub const SPLIT_GEN_LEN: usize = 256;
    /// S3b: 256-stripe per-page split-lock seqlock counters in `GLOBAL_VA` (incremented in `cache::split_begin`
    /// right after acquiring `split_word(0)` so the stripe is odd before `copy_in`, and again in `cache::split_end`
    /// after `dsb ish` and before releasing `split_word(0)` so the stripe returns even; R5 safe).
    pub const SPLIT_GEN: usize = HOST_AWAY + MAX_VCPUS * 8;
    /// Per-vCPU [`Events`] records (X2).
    pub const EVENTS: usize = (SPLIT_GEN + SPLIT_GEN_LEN * 8).next_multiple_of(64);
    /// `Control::away` bitflags: away from VM-wide flush barrier (`AWAY_BARRIER`) and in a host exit (`AWAY_HOST`).
    pub const AWAY_BARRIER: u64 = 1;
    pub const AWAY_HOST: u64 = 2;
    /// Copy-first I/O rendezvous. Only the host coordinator publishes epochs; each resident acknowledges
    /// at a banked instruction boundary after completing a full memory barrier. Parked residents
    /// retain mappings but serve peer shadow-drop requests until release, then drain invalidations.
    pub const IO_WINDOW: usize =
        (EVENTS + MAX_VCPUS * core::mem::size_of::<Events>()).next_multiple_of(64);
    #[repr(C)]
    pub struct IoWindow {
        /// Monotonically increasing request (0 before the first window), serialized by the host.
        pub request: u64,
        /// All epochs through this one are released, including canceled requests that made no RAM access.
        /// After every release a resident drains its posted physical-page invalidations before
        /// another acknowledgement or guest access, whether or not the window wrote RAM.
        pub released: u64,
        /// Exact epoch at which each resident is quiescent. Host exit/accounting flags are not acknowledgements.
        pub acknowledged: [u64; MAX_VCPUS],
        /// Resident-published HLT quiescence, after completing guest accesses. A withdrawing
        /// resident clears this, orders the clear before checking request, and drains every
        /// skipped epoch's invalidations before any guest access. Not a host-exit indicator.
        pub quiescent: [u64; MAX_VCPUS],
    }

    /// Private scheduling-test metadata in an existing unused gap. No production offsets change.
    pub mod io_test {
        pub const BASE: usize =
            (super::IO_WINDOW + core::mem::size_of::<super::IoWindow>()).next_multiple_of(64);
        pub const STRIDE: usize = 128;
        pub const HOST: usize = super::MAX_VCPUS;
        pub const ARM: usize = 0;
        pub const REACHED: usize = 8;
        pub const RELEASE: usize = 16;
        pub const TIMEOUT: usize = 24;
        pub const HITS: usize = 32;
        pub const LATE_SHADOWS: usize = 40;
        pub const READY: usize = 48;
        pub const HEADER_ACCESSES: usize = 56;
        pub const MARK_AWAY_WAITS: usize = 64;
        pub const MAGIC: u64 = 0x696f746573743031;
        pub const BEFORE_QUIET: u64 = 1;
        pub const AFTER_WITHDRAW: u64 = 4;
        pub const AFTER_ACK: u64 = 5;
        pub const BEFORE_SPLIT: u64 = 6;
        pub const BEFORE_GRANT: u64 = 8;
        pub const AFTER_GRANT: u64 = 9;
        /// Host windowless copy: after the pre-copy mark check, between the copy and its
        /// recheck, and before publication (after the drain wait).
        pub const AFTER_PRECHECK: u64 = 10;
        pub const BEFORE_RECHECK: u64 = 11;
        pub const BEFORE_PUBLISH: u64 = 12;
        /// The fast miss path's entry (fast-miss plan section 5): before its checks, with the target and the state record as the
        /// miss left them.
        pub const MISS_FAST_CHECK: u64 = 13;
        /// Mapped device memory's install (`execution.rs` `install_mapped`): after the region table's read, before the
        /// shadow's install (the holder race: a remap published while a vCPU is held here).
        pub const MAPPED_BEFORE_INSTALL: u64 = 14;
        /// S3b: inside `split_begin` after sampling `HOLD[p]` and before posting `SHADOWS`.
        pub const SPLIT_BEFORE_ASK: u64 = 15;
        /// S3b: inside `split_lock` while the split lock is held across target RAM pages.
        pub const IN_SPLIT_LOCK: u64 = 16;
        /// S3b: inside `split_wait` after encountering a held split lock on a target page.
        pub const SPLIT_WAITED: u64 = 17;
        /// S3b: inside `Backing::host_flush` after storing `Header::request` and before storing `Header::released`.
        pub const HOST_FLUSH_AFTER_REQUEST: u64 = 18;
        /// S3b: inside `serve_peers` before servicing `DROPS` on a contended peer.
        pub const BEFORE_SERVE_DROPS: u64 = 19;
        /// S4a: inside `handle_store_full` right after a store barrier retry returns `true`.
        pub const AFTER_STORE_RETRY: u64 = 20;
        /// S4a: inside `handle_store_full` right before falling back to `step_here` (`return false`).
        pub const BEFORE_STORE_FALLBACK: u64 = 21;
        /// S4a: inside `linker` after resolving `ran`, right before inspecting `ran`'s state (`is_dead` / `BAD_LINK`).
        pub const BEFORE_LINKER_SOURCE: u64 = 22;
        /// S4a: a pooled answer's validation, after its byte compare and before the drain that checks its generation.
        pub const POOLED_BEFORE_DRAIN: u64 = 23;
        /// R4: the host's post-copy recheck, between its generation bump and its clear of the marks (a unit-test seam of
        /// `windowless`'s point callback; no vCPU hook).
        pub const RECHECK_BETWEEN: u64 = 24;
        const _: () = assert!(
            READY + 8 == HEADER_ACCESSES
                && HEADER_ACCESSES + 8 == MARK_AWAY_WAITS
                && MARK_AWAY_WAITS + 8 <= STRIDE
        );
        const _: () = assert!(BASE + (HOST + 1) * STRIDE <= super::CODE_PAGES);
    }

    /// The region table: written only by the host (one writer at a time: the bus's lock), read by residents.
    pub const MAPPED: usize =
        (io_test::BASE + (io_test::HOST + 1) * io_test::STRIDE).next_multiple_of(64);
    const _: () = assert!(MAPPED + core::mem::size_of::<MappedRegions>() <= CODE_PAGES);
    /// Partition-wide Hyper-V state (`guest_os_id`, `hypercall`, `reference_tsc`, stats, per-vCPU SynIC/stimer/TLB).
    pub const HV_MSRS: usize = (MAPPED + core::mem::size_of::<MappedRegions>()).next_multiple_of(64);
    pub const HV_STAT_STIMER_FIRES: usize = 0;
    pub const HV_STAT_TLB_SPACE: usize = 1;
    pub const HV_STAT_TLB_LIST: usize = 2;
    pub const HV_STAT_TLB_INVLPG_PAGES: usize = 3;
    pub const HV_STAT_IPI_CALLS: usize = 4;
    pub const HV_STAT_SPIN_WAITS: usize = 5;
    pub const HV_STAT_LAZY_EOIS: usize = 6;
    pub const HV_STAT_OTHER_HYPERCALLS: usize = 7;
    pub const HV_STATS_LEN: usize = 8;
    pub const HV_TLB_MAX_RANGES: usize = 32;
    pub const HV_TLB_POOL_SLOTS: usize = 4;

    #[repr(C, align(64))]
    pub struct HvTlb {
        pub req_nonglobal: u64,
        pub ack_nonglobal: u64,
        pub req_global: u64,
        pub ack_global: u64,
        /// 0 = free, 1 = sender writing, 2 = pending, 3 = peer copying pool, 4 = peer flushing.
        pub va_busy: u64,
        /// Bit 0 = global; bits 8..16 = the number of ranges; bits 16..24 = pool slot.
        pub va_meta: u64,
        /// The range when there is one (no shared pool slot needed).
        pub va_range0: u64,
    }
    const _: () = assert!(core::mem::size_of::<HvTlb>() == 64);

    #[repr(C, align(64))]
    pub struct HvVcpu {
        pub stimer_config: [u64; 4],
        pub stimer_count: [u64; 4],
        /// Next expiry in Arm CNTVCT ticks (`0` = disarmed; armed values clamped `.max(1)`).
        pub stimer_deadline: [u64; 4],
        pub scontrol: u64,
        pub siefp: u64,
        pub simp: u64,
        pub vp_assist: u64,
        pub lazy_eoi: u64,
        pub stimer_pending: u64,
        /// SINT0..=15 stored XOR `1 << 16` so zero-init reads with masked bit 16 set.
        pub sint: [u64; 16],
        pub tlb: HvTlb,
    }

    #[repr(C, align(64))]
    pub struct HvGlobal {
        pub guest_os_id: u64,
        pub hypercall: u64,
        pub reference_tsc: u64,
        pub stats: [u64; HV_STATS_LEN],
        pub tlb_pool_busy: [u64; HV_TLB_POOL_SLOTS],
        pub tlb_pool: [[u64; HV_TLB_MAX_RANGES]; HV_TLB_POOL_SLOTS],
        pub vcpus: [HvVcpu; MAX_VCPUS],
    }

    const _: () = assert!(HV_MSRS + core::mem::size_of::<HvGlobal>() <= CODE_PAGES && HV_MSRS % 64 == 0);
    /// Partition-wide host CPU identity overrides (`crate::cpu::HostCpu`), written once by the host before vCPUs start.
    pub const HOST_CPU: usize = (HV_MSRS + core::mem::size_of::<HvGlobal>()).next_multiple_of(64);
    const _: () = assert!(HOST_CPU + core::mem::size_of::<crate::cpu::HostCpu>() <= CODE_PAGES && HOST_CPU % 64 == 0);
    /// Partition-wide EL1 resident port mirrors ([`ResidentPorts`]), shared between host devices and vCPU residents.
    pub const PORTS: usize = (HOST_CPU + core::mem::size_of::<crate::cpu::HostCpu>()).next_multiple_of(64);
    pub const PORTS_PM: u32 = 1 << 0;
    pub const PORTS_PM_KBD: u32 = 1 << 1;
    pub const PORTS_RTC: u32 = 1 << 2;
    pub const PORTS_PS2: u32 = 1 << 3;
    pub const PORTS_ELCR: u32 = 1 << 4;

    /// Consistent snapshot of host-owned RTC/CMOS state read by EL1 under [`ResidentPorts::rtc_seq`].
    #[derive(Clone, Copy)]
    pub struct RtcSnapshot {
        pub next_event: u64,
        pub base: i64,
        pub last_update: u64,
        pub offset: u64,
        pub next_update: u64,
        pub cmos_a: u8,
        pub cmos_b: u8,
        pub cmos_val: u8,
    }

    /// Partition-wide EL1 resident port mirrors in `GLOBAL_VA + PORTS` (`ports::local` in the resident).
    /// Each device sets its [`PORTS_*`] bit only when installed; minimal test VMs leave it 0.
    #[repr(C, align(64))]
    pub struct ResidentPorts {
        pub enabled: core::sync::atomic::AtomicU32,
        pub pm_cnt: core::sync::atomic::AtomicU32,
        pub elcr: core::sync::atomic::AtomicU32,
        pub ps2_status: core::sync::atomic::AtomicU32,
        pub clock_freq: core::sync::atomic::AtomicU64,
        pub pm_timer_start: core::sync::atomic::AtomicU64,
        pub rtc_index: core::sync::atomic::AtomicU32,
        pub _pad0: u32,
        pub rtc_seq: core::sync::atomic::AtomicU64,
        pub rtc_next_event: core::sync::atomic::AtomicU64,
        pub rtc_base: core::sync::atomic::AtomicI64,
        pub rtc_last_update: core::sync::atomic::AtomicU64,
        pub rtc_offset: core::sync::atomic::AtomicU64,
        pub rtc_next_update: core::sync::atomic::AtomicU64,
        pub rtc_cmos: [core::sync::atomic::AtomicU8; 128],
    }
    impl ResidentPorts {
        /// Publishes a consistent RTC/CMOS snapshot from the host (single writer under the RTC mutex).
        pub fn publish_rtc(
            &self,
            next_event: u64,
            base: i64,
            last_update: u64,
            offset: u64,
            next_update: u64,
            cmos: &[u8; 128],
        ) {
            use core::sync::atomic::{Ordering::{Relaxed, Release}, fence};
            let seq = self.rtc_seq.load(Relaxed);
            self.rtc_seq.store(seq + 1, Relaxed);
            fence(Release);
            self.rtc_next_event.store(next_event, Relaxed);
            self.rtc_base.store(base, Relaxed);
            self.rtc_last_update.store(last_update, Relaxed);
            self.rtc_offset.store(offset, Relaxed);
            self.rtc_next_update.store(next_update, Relaxed);
            for (dst, &src) in self.rtc_cmos.iter().zip(cmos.iter()) {
                dst.store(src, Relaxed);
            }
            self.rtc_seq.store(seq + 2, Release);
        }
        /// Reads a consistent RTC/CMOS snapshot for register `idx` (`0..128`), retrying if a host update overlaps.
        pub fn read_rtc(&self, idx: usize) -> RtcSnapshot {
            use core::sync::atomic::{Ordering::{Acquire, Relaxed}, fence};
            loop {
                let seq = self.rtc_seq.load(Acquire);
                if seq & 1 != 0 {
                    core::hint::spin_loop();
                    continue;
                }
                let snap = RtcSnapshot {
                    next_event: self.rtc_next_event.load(Relaxed),
                    base: self.rtc_base.load(Relaxed),
                    last_update: self.rtc_last_update.load(Relaxed),
                    offset: self.rtc_offset.load(Relaxed),
                    next_update: self.rtc_next_update.load(Relaxed),
                    cmos_a: self.rtc_cmos[10].load(Relaxed),
                    cmos_b: self.rtc_cmos[11].load(Relaxed),
                    cmos_val: self.rtc_cmos[idx & 0x7f].load(Relaxed),
                };
                fence(Acquire);
                if self.rtc_seq.load(Relaxed) == seq {
                    return snap;
                }
            }
        }
    }
    const _: () = assert!(PORTS + core::mem::size_of::<ResidentPorts>() <= CODE_PAGES && PORTS % 64 == 0);
    /// Mappings a live window holds at once: as many as virtio-gpu's 3D device allows blobs. The
    /// devices-live/live-reset case fills it (tests/devices: `MANY` in live_map.c, `LIVE_ROUND` in run_platform.py).
    pub const MAX_LIVE: usize = 4096;
    /// One mapping of a live window: `len` bytes at `offset` of the window, at `pool` of the IPA pool.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct LiveRegion {
        pub offset: u64,
        pub len: u64,
        pub pool: u64,
    }
    #[repr(C)]
    pub struct LiveSlot {
        offset: core::sync::atomic::AtomicU64,
        len: core::sync::atomic::AtomicU64,
        pool: core::sync::atomic::AtomicU64,
    }
    /// The live window and its mappings. Two writers, each its own words: the PCI bus writes `base` (0: the window does not
    /// decode) and then moves [`MappedRegions::seq`], whose notice drops the shadows of the old base; the window's device
    /// thread writes the entries under `seq`, a seqlock as [`MappedRegions`]'. An entry is removed only while every vCPU is
    /// parked (the host's `Backing::revoke`).
    #[repr(C)]
    pub struct LiveRegions {
        pub base: core::sync::atomic::AtomicU64,
        /// The window's length: written before any vCPU runs.
        pub len: core::sync::atomic::AtomicU64,
        pub seq: core::sync::atomic::AtomicU64,
        /// Per vCPU, 1 while it may hold a shadow of the window or an alias of its memory: the vCPU sets it before each lookup
        /// inside the window (a hole's too) and clears it when all its shadows are gone. Only that vCPU writes it; an unmap
        /// reads it while every vCPU is parked, and asks only those with 1 to drop their shadows.
        pub held: [core::sync::atomic::AtomicU64; MAX_VCPUS],
        count: core::sync::atomic::AtomicU64,
        /// The first `count`, disjoint, in ascending offset order.
        entries: [LiveSlot; MAX_LIVE],
    }
    impl LiveRegions {
        /// Replaces the entries from index `from` on with `rest`, which end the table (the window's device thread only).
        /// They are ordered and disjoint, and at most [`MAX_LIVE`] together.
        pub fn publish(&self, from: usize, rest: impl ExactSizeIterator<Item = LiveRegion>) {
            use core::sync::atomic::{Ordering::{Relaxed, Release}, fence};
            let count = from + rest.len();
            assert!(count <= MAX_LIVE);
            let seq = self.seq.load(Relaxed);
            self.seq.store(seq + 1, Relaxed);
            fence(Release);
            for (e, r) in self.entries[from..count].iter().zip(rest) {
                e.offset.store(r.offset, Relaxed);
                e.len.store(r.len, Relaxed);
                e.pool.store(r.pool, Relaxed);
            }
            self.count.store(count as u64, Relaxed);
            self.seq.store(seq + 2, Release);
        }
        /// The mapping holding byte `offset` of the window, from one publication's entries. A search that raced a
        /// publication may have read any mix of entries: it stays in bounds and ends, and its result is dropped.
        pub fn find(&self, offset: u64) -> Option<LiveRegion> {
            use core::sync::atomic::{Ordering::{Acquire, Relaxed}, fence};
            loop {
                let seq = self.seq.load(Acquire);
                if seq & 1 != 0 {
                    core::hint::spin_loop();
                    continue;
                }
                // The entries that start at or before `offset` are `..low`.
                let (mut low, mut high) = (0, (self.count.load(Relaxed) as usize).min(MAX_LIVE));
                while low < high {
                    let mid = (low + high) / 2;
                    if self.entries[mid].offset.load(Relaxed) <= offset {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                let found = low.checked_sub(1).map(|i| {
                    let e = &self.entries[i];
                    LiveRegion { offset: e.offset.load(Relaxed), len: e.len.load(Relaxed), pool: e.pool.load(Relaxed) }
                });
                fence(Acquire);
                if self.seq.load(Relaxed) == seq {
                    return found.filter(|r| offset.wrapping_sub(r.offset) < r.len);
                }
            }
        }
    }
    /// One region as [`MappedRegions::read`] gives it: its guest-physical `base` and `len` (bytes), the resident's alias
    /// of its first byte (`alias`, at [`super::MAPPED_VA`] or above) and whether it decodes (`enabled` nonzero).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MappedRegion {
        pub base: u64,
        pub len: u64,
        pub alias: u64,
        pub enabled: u32,
    }
    #[repr(C)]
    pub struct MappedSlot {
        base: core::sync::atomic::AtomicU64,
        len: core::sync::atomic::AtomicU64,
        alias: core::sync::atomic::AtomicU64,
        enabled: core::sync::atomic::AtomicU32,
        reserved: u32,
    }
    /// The region table: written only by the host (one writer at a time: the bus's lock), read by residents. A seqlock:
    /// `seq` is even while the entries are stable and odd while one is being written, so a reader that sees the same
    /// even `seq` before and after its reads saw one publication's entries whole. No field of [`Control`]: it is shared.
    #[repr(C)]
    pub struct MappedRegions {
        pub seq: core::sync::atomic::AtomicU64,
        pub entries: [MappedSlot; super::MAX_MAPPED_REGIONS],
        /// Packed i440FX PAM0..PAM6 bytes (`0x59..=0x5F`) in bits `55:0`; written under `seq` via [`Self::publish_pam`].
        pub pam: core::sync::atomic::AtomicU64,
    }
    impl MappedRegions {
        /// Replaces entry `i` (the single writer only).
        pub fn publish(&self, i: usize, region: MappedRegion) {
            use core::sync::atomic::{Ordering::{Relaxed, Release}, fence};
            let seq = self.seq.load(Relaxed);
            self.seq.store(seq + 1, Relaxed);
            fence(Release);
            let e = &self.entries[i];
            e.base.store(region.base, Relaxed);
            e.len.store(region.len, Relaxed);
            e.alias.store(region.alias, Relaxed);
            e.enabled.store(region.enabled, Relaxed);
            self.seq.store(seq + 2, Release);
        }
        /// Updates the packed i440FX PAM0..PAM6 shadow-RAM bits and bumps `seq` so residents shoot down stale shadows
        /// in `0xC0000..0x100000` (single writer under the PCI bus lock).
        pub fn publish_pam(&self, pam: u64) {
            use core::sync::atomic::{Ordering::{Relaxed, Release}, fence};
            let seq = self.seq.load(Relaxed);
            self.seq.store(seq + 1, Relaxed);
            fence(Release);
            self.pam.store(pam, Relaxed);
            self.seq.store(seq + 2, Release);
        }
        /// Moves `seq` alone, so residents drop the shadows of a live window that moved (single writer, as above).
        pub fn bump(&self) {
            self.publish_pam(self.pam.load(core::sync::atomic::Ordering::Relaxed))
        }
        /// A consistent copy of every entry, the packed PAM state, and the (even) `seq` they were published under.
        pub fn read_with_pam(&self) -> (u64, [MappedRegion; super::MAX_MAPPED_REGIONS], u64) {
            use core::sync::atomic::{Ordering::{Acquire, Relaxed}, fence};
            loop {
                let seq = self.seq.load(Acquire);
                if seq & 1 != 0 {
                    core::hint::spin_loop();
                    continue;
                }
                let regions = core::array::from_fn(|i| {
                    let e = &self.entries[i];
                    MappedRegion {
                        base: e.base.load(Relaxed),
                        len: e.len.load(Relaxed),
                        alias: e.alias.load(Relaxed),
                        enabled: e.enabled.load(Relaxed),
                    }
                });
                let pam = self.pam.load(Relaxed);
                fence(Acquire);
                if self.seq.load(Relaxed) == seq {
                    return (seq, regions, pam);
                }
            }
        }
        /// A consistent copy of every entry and the (even) `seq` it was published under; retries while a write is in
        /// progress or one completed during the reads.
        pub fn read(&self) -> (u64, [MappedRegion; super::MAX_MAPPED_REGIONS]) {
            let (seq, regions, _) = self.read_with_pam();
            (seq, regions)
        }
    }

    /// The word and bit of `rip` in [`Control::x87_varied`].
    pub fn x87_varied_bit(rip: u64) -> (usize, u64) {
        let h = rip.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52;
        ((h >> 6) as usize, 1 << (h & 63))
    }
    /// Per-vCPU cache bookkeeping at [`CONTROL`]. The host sets `ram_bytes` (the VM's guest RAM, R), `store_regions` and
    /// `guest_state_va` at prepare; the resident owns the rest.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Control {
        /// Bump pointer of the metadata arena (the interpreter's records, [`META_VA`]).
        pub meta_used: u64,
        /// The L1 table the dispatcher probes; per table, the context word ([`super::Cpu::code_context`]) its entries were
        /// filled under ([`NO_CONTEXT`]: none) and the `l1_switches` count when it was last left (the least recent is
        /// reused first).
        pub l1_table: u64,
        pub l1_contexts: [u64; L1_TABLES],
        pub l1_used: [u64; L1_TABLES],
        /// Doorbells: IRQs acknowledged (spurious ones excluded), of which SGIs, and the CNTVCT ticks spent in their
        /// acknowledge and end (`ICC_IAR1_EL1` read to `ICC_EOIR1_EL1` write); SGIs sent to peers and the ticks of
        /// their `ICC_SGI1R_EL1` writes.
        pub irqs: u64,
        pub irq_sgis: u64,
        pub irq_ticks: u64,
        pub sgis: u64,
        pub sgi_ticks: u64,
        /// Stops still wanted at a resident entry that resumed generated code mid-block (a division, a retried access, a
        /// split store): the vCPU resumes in the tail (built then, unless it was in it already).
        pub rearms: u64,
        /// The VM's guest RAM, R (M1; set by the host at prepare, last so the resident's fields keep their places).
        pub ram_bytes: u64,
        /// PCID plan P1: 1 when the host turned the page-walk speculation barriers on (RDCL_NO is then advertised); set
        /// by the host at prepare (`set_cpu`), read by the resident at each `paging::walk` to pick the barrier-on or
        /// barrier-off form. Default 0 (off).
        pub speculation_barriers: u64,
        /// K1: this vCPU's TLB epochs. `epoch` moves at every CR3 load and every global TLB flush (a paging control
        /// change, an MTRR write); `global_epoch` is the `epoch` of the last global flush. A block is current (its source
        /// mapping may be used as a TLB entry) when [`Block::checked`] is `epoch`, or, for a [`GLOBAL`] block, at least
        /// `global_epoch` (MOV to CR3 keeps global entries, SDM Vol.3 4.10.4.1).
        pub epoch: u64,
        pub global_epoch: u64,
        /// K1 counters: CR3 loads, global TLB flushes, INVLPGs; blocks found again by a fetch walk (`revalidated`) or not
        /// (`remapped`: the linear page maps other bytes now); flushes for capacity; blocks killed (a write to a source
        /// page) and made not current by an INVLPG.
        pub cr3_loads: u64,
        pub global_flushes: u64,
        pub invlpgs: u64,
        pub revalidated: u64,
        pub remapped: u64,
        pub capacity_flushes: u64,
        pub killed: u64,
        pub unvalidated: u64,
        /// K1: CNTVCT ticks spent in TLB flushes (`cache::tlb`) and INVLPGs (shadows and blocks).
        pub tlb_ticks: u64,
        pub invlpg_ticks: u64,
        /// K1: #PFs delivered (each invalidates its page's blocks) and their ticks; blocks visited on linear chains and
        /// link records visited by `cache::prune`'s passes (a block's death never makes one: it undoes its links out by its
        /// outbound list).
        pub page_faults: u64,
        pub page_fault_ticks: u64,
        pub scanned: u64,
        /// S4 counters: instructions run alone under TF, trap-class #DBs and instruction-breakpoint #DBs delivered,
        /// watchpoint exceptions taken; and the Arm watchpoints this PE implements (ID_AA64DFR0_EL1.WRPs + 1).
        pub debug_steps: u64,
        pub debug_traps: u64,
        pub code_breaks: u64,
        pub watch_hits: u64,
        pub watchpoints: u64,
        /// AFP accurate plan chunk 3: trapped FP exceptions (EC 0x2C) the resident handled, and the software steps that re-ran their
        /// words (counted apart from `debug_steps`, which are watchpoint steps).
        pub fp_traps: u64,
        pub fp_steps: u64,
        /// AFP accurate plan chunk 6: `fp_traps` by cause (the ISS flag: 0 UFE, 1 IOE, 2 other, 3 the FMA check) times word class
        /// (0 add/sub/sqrt, 1 multiply, 2 divide, 3 FMA, 4 narrowing convert, 5 `fcmp`/`fcmpe`, 6 scalar `fcvtz`, 7 any other kept word):
        /// index `8 * cause + class`.
        pub fp_hist: [u64; 32],
        /// M2: data shadows of guest RAM installed, by the page's effective memory type (index: the encoding,
        /// [`crate::cpu::memory_type`]). A UC page is shadowed only while the instruction accessing it runs alone (owner
        /// decision, November 2: uncached RAM keeps x86 strong ordering), so its count is one per such access and page (and per re-install, e.g. an upgrade to writable).
        pub memory_types: [u64; 8],
        /// M2 (UC): the linear pages of UC RAM shadowed for the instruction running alone (`uncached_count` of them; more
        /// than fit: every shadow goes when it ends), removed at the next boundary after a full barrier; `uncached_fence`:
        /// the resident accessed UC RAM itself since the last boundary (that barrier is owed too).
        pub uncached: [u64; 4],
        pub uncached_count: u64,
        pub uncached_fence: u64,
        /// M2 (UC): instructions run alone for an access to UC RAM, and the resident's own accesses to UC RAM (operands of
        /// system instructions, event frames, split stores).
        pub uncached_steps: u64,
        pub uncached_resident: u64,
        /// Perf chunk 5: code-context changes (L1 table switches) and the tables cleared for a context that had none.
        pub l1_switches: u64,
        pub l1_clears: u64,
        /// Whole-cache flushes (every reason: capacity, an invalidation request's [`FLUSH`], a new instruction breakpoint)
        /// and their CNTVCT ticks (the reset); the placements that found the store's code, its records or its L2 full
        /// (`full`, in that order); and the most of each used before a reset (`peak`: the store's code fill point in this
        /// vCPU's chunks, metadata bytes).
        pub flushes: u64,
        pub flush_ticks: u64,
        pub full: [u64; 3],
        pub peak: [u64; 2],
        /// The last request's fetch walks: byte i holds page i's leaf's [`WALK_GLOBAL`] (masked by CR4.PGE), [`WALK_LARGE`] and [`LEAF_DIRTY`]
        /// (its D bit).
        pub fetched: u64,
        /// Perf chunk 10, reuse inside the resident, set by the host before the vCPU runs: [`REUSE_OFF`], [`REUSE_ON`] or
        /// [`REUSE_CHECK`] (each copy is also asked of the host and must equal its answer); and up to four linear ranges
        /// `[start, end)` the host answers or cuts blocks at (a test driver's hooks): no copy is made whose fetch would
        /// reach one (the vCPU's stop RIP is checked as such a range too).
        pub reuse: u64,
        pub reuse_fences: [[u64; 2]; 4],
        /// Blocks copied from a template instead of asked of the host; templates found but refused, by kind
        /// ([`crate::execution::refusal`]; 0: a fence, a second page of another frame, a template that died); copies the
        /// host's answer was compared with ([`REUSE_CHECK`]).
        pub reuse_copies: u64,
        pub reuse_refused: [u64; 5],
        pub reuse_checks: u64,
        /// Perf chunk 12: system instructions executed, by kind ([`super::System::kind`] modulo 128; a plain increment in
        /// every build, the fast paths' SYSCALL/SYSRET-class instructions not included), and, written by a `perf` resident
        /// only, the CNTVCT ticks of their transactions; by the perf bucket current
        /// when each began (the resident entry that reached it: `link`, `miss`, ...; modulo 32); and those that followed
        /// another system instruction in the same block search (no block between them).
        /// M2 task 4: RIPs (a bit each, by [`x87_varied_bit`]) whose unit, compiled for an x87 stack top and tag byte, was
        /// entered with another pair: requested without a guess from then on. Never cleared (a set bit costs the constants
        /// of a guess, nothing else); bits alias, so some units that never varied go without too.
        pub x87_varied: [u64; 64],
        pub system_counts: [u64; 128],
        pub system_ticks: [u64; 128],
        pub system_from: [u64; 32],
        pub system_chained: u64,
        /// Perf chunk 12: [`PC_HINTS`] block numbers by native code word (code-area offset / 4, modulo), each the last
        /// block `block_at` found holding that word: tried first, used only when its code still holds the word (block
        /// code ranges never overlap, so a stale number, or one of a block placed since a reset, is then still right).
        pub pc_hints: [u32; PC_HINTS],
        /// Perf chunk 12: the code context each dispatcher slot serves ([`DISPATCH`]; [`NO_CONTEXT`]: free; slot 0 is the
        /// dispatcher itself, never a context's), bound when a context first takes a table and freed only at a flush (no
        /// block then exits to it); the slot of each L1 table's context (0: none, its blocks exit to the miss); and the
        /// slot rewrites (a table given to another context: the old context's slot made to miss, the new one's to name it).
        pub slot_contexts: [u64; DISPATCH_SLOTS],
        pub l1_slots: [u64; L1_TABLES],
        pub slot_writes: u64,
        /// Perf chunk 14: CR3 loads that kept the supervisor space's global upper-half shadows (the rest reset them all).
        pub kept_resets: u64,
        /// Perf chunk 19: the length of each L1 table's list ([`L1_LISTS`]).
        pub l1_listed: [u64; L1_TABLES],
        /// Why a kept SYSCALL/SYSRET declined the fast path (`perf` resident only), indexed by
        /// [`super::perf::SysFastDecline`]. Separate from instruction-kind counts; appended to keep earlier offsets.
        pub sys_fast_declined: [u64; 4],
        /// Host-selected EL0 frame alias; immutable for this VM's lifetime, preserved across cache/shadow resets.
        /// Every vCPU uses this VA, mapped to its own frame. Appended to preserve earlier field offsets.
        pub guest_state_va: u64,
        /// Device-page claims ([`super::mmio::CLAIMED`] answers to `REQUEST_PAGE`) this vCPU remembers, so a read of a
        /// claimed page asks the host once, not at every access (0: empty; page 0 is always RAM). The host's registry is
        /// frozen before any vCPU runs, so a claim never ends. Replaced round-robin (`claimed_next`). Appended.
        pub claimed_pages: [u64; CLAIMED_PAGES],
        pub claimed_next: u64,
        /// PIC study counters ([`crate::pic::count`]). Appended.
        pub pic_counts: [u64; crate::pic::count::COUNTS],
        /// PIC study stage 2, set by the host before the vCPU runs: which templates are placed position-independent
        /// ([`PIC_OFF`], [`PIC_USER`]: CPL-3 code only, the design's rule; [`PIC_ALL`]: every privilege level, a test mode
        /// that runs the suites' CPL-0 programs through the rewritten code too; [`PIC_USER64`]: as [`PIC_USER`] but 64-bit
        /// code only, 32-bit code copied as before it was shared, the A/B and off switch of 32-bit sharing). Appended.
        pub pic: u64,
        /// PIC study stage 2 tests (the host's `NATEMU_PIC_TEST`), on every second entry of a position-independent block
        /// from the resident: [`PIC_TEST_AND`], [`PIC_TEST_STR`], [`PIC_TEST_BODY`] enter it at that word with the vCPU's
        /// own doorbell rung (a stop at that word); [`PIC_TEST_SVC`] arms only the `svc`-word links of any block (a stop there);
        /// [`PIC_TEST_FORGE`] writes another page's base in the slot (the guest's corruption of its own state). 0: none.
        pub pic_test: u64,
        /// PIC study forge tests ([`PIC_TEST_FORGE`] and its variants): entries made with a forged slot so far; only the
        /// run's first [`PIC_FORGES`] are (the programs then run clean, their values exact again).
        pub pic_forged: u64,
        /// Crash tripwire: the last [`TRIP_ENTRIES`] user-mode faults in generated code that look like a crash (#UD, #GP, a #PF below 64
        /// KiB) as delivered (`cache::trip`): RIP, vector | error << 8, CR2, the block found current at RIP (its
        /// flags | translation << 32, its code's RIP), the page-base slot, CR3, and its link points' targets' low 16 bits
        /// (four, packed); `trip_count` counts them all. The host prints them at the vCPU's end.
        pub trip: [[u64; 8]; TRIP_ENTRIES],
        pub trip_count: u64,
        /// L1 replacement counters (`perf` resident builds only, zero otherwise; [`L1_NEW_CONFLICT`]). Appended.
        pub l1_counts: [u64; L1_COUNTS],
        /// CTR_EL0, read once by the resident at start-up (`cache::read_ctr_el0`) for code synchronization. Appended.
        pub ctr_el0: u64,
        /// Page-currency chunk 0 (`page-study` resident builds only, zero otherwise; [`crate::page_study::Counts`]). Appended.
        pub page_study: crate::page_study::Counts,
        /// Template pool (cross-vCPU reuse plan, chunk 3), set by the host before the vCPU runs: [`POOL_OFF`] or [`POOL_ON`]
        /// (the resident asks the pool, mapped at [`POOL_VA`], after its own hint table found no template and before it asks
        /// the host), and the span's [`crate::pool::Layout`] (index slots, ring bytes, control granule). Appended.
        pub pool: u64,
        pub pool_layout: [u64; 3],
        /// Pool lookups made (a block request the vCPU's own hint table could not serve), blocks copied from an entry, and
        /// refusals by [`pool_refusal`] (an entry found and refused, or none found).
        pub pool_probes: u64,
        pub pool_hits: u64,
        pub pool_refused: [u64; pool_refusal::COUNT],
        /// Pool candidates examined (entries copied and checked; a lookup may examine several), and the refusals for
        /// [`pool_refusal::RECHECK`] by [`pool_recheck`] reason, at the same RIP the entry was published at or another, for
        /// user (CPL 3) or kernel context: index `reason * 4 + same * 2 + user`.
        pub pool_candidates: u64,
        pub pool_recheck: [u64; pool_recheck::COUNT * 4],
        /// Page-currency plan chunk 1, set by the host before the vCPU runs (`--page-currency`): [`PAGES_OFF`] (every fetch walk
        /// is a walk), [`PAGES_ON`] (the per-vCPU record of fetch-walk results answers them, [`crate::page_study`]),
        /// [`PAGES_CHECK`] (the record answers and the walk is made too, a difference counted) or [`PAGES_CHECK_HALT`] (and halts
        /// [`super::stop::PAGE_CHECK`]). Appended.
        pub pages: u64,
        /// Plain counters of the page record (all modes; `walks` only where the record did not answer): fetch walks made for a
        /// revalidation or a placement, record hits (a block revalidated from the record counts one per page), check-mode
        /// differences between the record's answer and the walk's, and 2 MiB leaves not recorded (not inside one RAM region).
        /// Appended.
        pub page_walks: u64,
        pub page_hits: u64,
        pub page_disagree: u64,
        pub page_split_2m: u64,
        /// Fast miss path (fast-miss plan chunks 1-2): dispatcher misses served from the exit's frame (`fast_taken`),
        /// and the ones it declined, by reason ([`fast_decline`]). Plain increments, in every build. Appended.
        pub fast_taken: u64,
        pub fast_declined: [u64; fast_decline::COUNT],
        /// Set by the host from `NATEMU_MISS_FAST=off` (for A/B measurement only; zero, the default, is on): the fast miss path is
        /// never tried (nothing counted). Appended.
        pub miss_fast_off: u64,
        /// Fault-around plan chunk 1, set by the host (`--writable-on-read`, `NATEMU_WRITABLE_ON_READ`; zero, the default, is on):
        /// nonzero turns off installing a shadow writable at a demand read (a read installs read-only, as before the chunk).
        /// Appended.
        pub writable_on_read_off: u64,
        /// PCID gain study ([`pcid_study`]; `pcid-study` resident builds only, zero otherwise). Appended.
        pub pcid_study: [u64; pcid_study::COUNT],
        /// The reverse map of writable shadows (`crate::writers`): its epochs (full, cr3, lossy) and counters
        /// (`crate::writers::count`).
        pub writer_epochs: [u64; 3],
        pub writers: [u64; crate::writers::count::COUNT],
        /// M2 task 4: firings of the stack alignment check ([`super::Cpu::stack_traps`] is the same count per address
        /// space). A plain counter in every build. Appended.
        pub stack_checks: u64,
        /// `perf` resident builds (zero otherwise): block records visited on linear chains while delivering a #PF (its page's
        /// blocks cut, [`Self::scanned`]'s share there), and, of all chain visits, those of instances (PIC study stage 3) and
        /// of blocks not current (dead ones not counted). Appended.
        pub page_fault_scanned: u64,
        pub scanned_instances: u64,
        pub scanned_stale: u64,
        /// `perf` resident builds (zero otherwise): (block, chain) pairs a linear chain's walk dropped ([`OFF0`], [`OFF1`]: dead
        /// or not current), and pushed back on their chain by a revalidation. Appended.
        pub chain_dropped: u64,
        pub relisted: u64,
        /// M2 Part 2, set by the host from `NATEMU_INTERPRETER=off` (tests only; zero, the default, is on): the boot-time
        /// interpreter is not run, and a vCPU reaching it stops as it did before there was one (`stop::UNSUPPORTED_MODE`,
        /// `stop::UNSUPPORTED_CODE_MODE`, at its entry): for the CPU start-up tests that observe each start state there
        /// (`tests/system` `initsipi` and `initsipi-1`, the entry regime). Appended.
        pub interpreter_off: u64,
        /// U4, set by the host from `NATEMU_L1_ARENA_CAP` (tests only; zero, the default, is [`L1_ARENA_ITEMS`]): the L1
        /// arena's capacity in items, so a few blocks fill it and its failed compaction runs (`tests/system`
        /// `k1-arena-full`). Appended.
        pub l1_arena_cap: u64,
        /// M2 Part 2, the firmware boot mode: the firmware image's size (`super::FIRMWARE_END` - size .. 4 GiB), set by the
        /// host at prepare; 0, the default, is none. Read only where a page is found outside guest RAM. Appended.
        pub firmware_bytes: u64,
        /// M2 checkpoint C: operand checks of 32-bit user code decided by the resident ([`crate::code_object::kind::SEGMENT`]
        /// stubs taken): an in-range operand under a writable expand-up FS or GS takes none. A plain counter in every
        /// build. Appended.
        pub segment_checks: u64,
        /// Platform-devices plan (SMBIOS): the read-only legacy ROM range `[start, end)` inside the legacy hole
        /// ([`super::LEGACY_HOLE`]: whole pages, [`super::legacy_rom_valid`]), its bytes in the hole's backing and read through
        /// the alias as the firmware image's are; `(0, 0)`, the default, is none. Set by the host before any vCPU runs
        /// (`Backing::write_legacy_rom`, a direct boot with SMBIOS); never with a firmware image. Appended.
        pub legacy_rom: (u64, u64),
        /// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): shadows installed onto a mapped region's
        /// pages (a plain counter in every build; zero in a VM without regions). Appended.
        pub mapped_installs: u64,
        /// Mapped device memory: remap shootdowns this vCPU ran (`cache::remap_shootdown`, after a port or device exit that
        /// spanned a publish of the region table). Appended.
        pub remaps: u64,
        /// Split-check plan step A: linker entries from a split block (one with a hot copy) at a link point whose trampoline
        /// is linked already: the exit ran in the block's cold code (a linked hot copy never reaches the `svc`), the trip a
        /// return into the cold code costs. A plain counter in every build. Appended.
        pub cold_exits: u64,
        /// The shadow-table pool's size, in pages, that this vCPU's spaces allocate from (`crate::shadow::pool_pages`),
        /// set by the host at prepare: the whole reservation ([`crate::shadow::POOL_MAX_PAGES`]) unless the launch's
        /// `machine.shadow_pool_pages` caps it, never below [`crate::shadow::POOL_MIN_PAGES`]
        /// ([`crate::shadow::pool_pages_valid`]; the resident does not start with another value). Appended.
        pub shadow_pool_pages: u64,
        /// Frame-keyed plan step 1a: templates found in the shared L2 (by [`crate::execution`]'s reuse path), and of
        /// them those the old hint table would not have given (its entry overwritten). Plain counters in every build.
        /// Appended.
        pub fkey_found: u64,
        pub fkey_lost: u64,
        /// S3: separate non-global (`l1_regions`, `l1_any`; cleared on `tlb(false)`/`tlb(true)`/`reset`) and global
        /// (`l1_global_regions`, `l1_global_any`; cleared only on `tlb(true)`/`reset`) 2 MiB region filters for active
        /// unguarded `L1_LARGE` entries; INVLPG and #PF scans of `L1_LISTS`, slots examined, and entries emptied.
        pub l1_regions: [u64; 16],
        pub l1_any: u64,
        pub l1_global_regions: [u64; 16],
        pub l1_global_any: u64,
        pub tl1_scans: u64,
        pub tl1_scanned: u64,
        pub tl1_emptied: u64,
        /// Whether [`CHECKED_AT`] holds a pair (it is emptied at a reset only then). Appended.
        pub checked_any: u64,
        /// Whether [`ENTERED_AT`] holds a RIP. Appended.
        pub entered_any: u64,
        /// Frame-keyed plan 8.2: guarded blocks off (the host's `NATEMU_GUARDS=off`, an A/B and fallback switch); the code
        /// TLB's listed slots ([`CTLB_LIST`]), the 2 MiB regions a large leaf filled a slot in (bit `r % 1024`, as
        /// [`Control::regions`]), and counters: slots filled, fills that replaced another page's entry (conflicts), whole
        /// clears, INVLPG/#PF slot clears. Appended.
        pub guards_off: u64,
        pub ctlb_listed: u64,
        pub ctlb_regions: [u64; 16],
        pub ctlb_fills: u64,
        pub ctlb_conflicts: u64,
        pub ctlb_clears: u64,
        pub ctlb_invalidated: u64,
        /// Guard stubs that missed (their exit at [`GUARD_MISS`]). Appended.
        pub guard_misses: u64,
        /// Fault-around plan chunk 2 (docs/restructure/fault-around-plan.md), set by the host before the vCPU runs
        /// (`--fault-around`, `NATEMU_FAULT_AROUND`): the window W in pages ([`crate::fault_around::WINDOWS`]; 0: off). At a
        /// demand shadow install the resident also installs the shadows of the window's other pages that the guest's leaf
        /// already justifies (present, A = 1; writable only with D = 1). Appended.
        pub fault_around: u64,
        /// Its counters ([`crate::fault_around::count`]; plain increments in every build). Appended.
        pub fault_around_counts: [u64; crate::fault_around::count::COUNT],
        /// K1's exact guard-stop fixture (`io-test-hooks` only): guest owner and trigger RIPs, then layout and word.
        pub guard_stop_test: [u64; 4],
        /// Native PC, original word and whether the fixture's breakpoint has rung the SGI. Zero PC when inactive.
        pub guard_stop_break: [u64; 3],
        /// Test only: code bytes placed in each region before the fill goes on to the next ([`region_limit`]; the host's
        /// `NATEMU_REGION_CAP`, at least [`MIN_REGION_CAP`]), so a small program places blocks in several regions; 0, the
        /// default: a region is filled whole. Appended.
        pub region_cap: u64,
        /// The store's regions ([`store::Layout::regions`]), set by the host at prepare. Appended.
        pub store_regions: u64,
        /// Test only (the host's `NATEMU_STORE_TEST`; 0, the default: off): the store's test hook. At start-up each vCPU
        /// writes its own tail slot ([`TAIL`]: `movk x0, #(vCPU + 1), lsl #48` and `b` to the dispatcher's miss), and
        /// the first to get there writes the trampoline (one `b` to the tail slot in its region's head alias) at the
        /// first code word of the store's last region ([`store::trampoline`]) through its writable alias, and publishes
        /// it ([`store::Header::test_ready`]); every other block entry then goes through it, interrupts masked, with the
        /// block's RIP in x0, and the miss it reaches is checked and counted ([`Control::store_entries`]). Appended.
        pub store_test: u64,
        /// The hook's entry in flight: the RIP x0 carried into the trampoline. Appended.
        pub store_test_rip: u64,
        /// The hook: 1 on the vCPU that wrote the trampoline. Appended.
        pub store_wrote: u64,
        /// The hook: misses that came from the store's last region's head alias with this vCPU's mark on the RIP (its own
        /// head ran), and those that did not (another place, another vCPU's mark, another RIP). Appended.
        pub store_entries: u64,
        pub store_foreign: u64,
        /// Store test hook watched RIPs (`NATEMU_STORE_TEST_WATCH`), hits on verified misses, and latched shared
        /// translation entry (`[guest_rip, template_rip, block_flags, hits]`). Appended.
        pub store_test_watch: [u64; 2],
        pub store_test_watch_hits: [u64; 2],
        pub store_test_shared: [u64; 4],
        pub store_test_in_shared: [u64; 3],
        /// I2 region-3 observability fields (`GUARD_MISS` ELR, region-3 linker traps & split completions, live samples). Appended.
        pub guard_miss_elr: u64,
        /// U6: the code-area offset of the dead guard stub the last guard miss came from (0: none, or a live one):
        /// the next code-TLB fill of a block of its RIP makes it forward there ([`Unified::guard_forwards`]).
        pub guard_dead_stub: u64,
        /// U6: the 2 MiB regions a large leaf filled a slot of the global-page code TLB in (as `ctlb_regions`), and
        /// whether it holds any entry.
        pub gtlb_regions: [u64; 16],
        pub gtlb_any: u64,
        /// U6: per vCPU, the `synced` value it had when this vCPU last kicked it for being behind a stamp (one kick
        /// for each stay of a peer in generated code, [`SYNCED_KICK_TICKS`]).
        pub synced_kicked: [u64; MAX_VCPUS],
        /// U6 (hypothesis C): the direct links this vCPU deferred for `synced` and has not made yet, each `[source id |
        /// target id << 32 (0: free), the address the source ran at, the exit's RIP, the flush generation, tries]`:
        /// made at its next linker trip or miss, whichever exit that is ([`LINK_QUEUE`] of them, the oldest replaced).
        pub link_queue: [[u64; 5]; LINK_QUEUE],
        pub link_queue_next: u64,
        /// U6: and the counter at that kick ([`SYNCED_STUCK_TICKS`] counts from it).
        pub synced_kick_at: [u64; MAX_VCPUS],
        pub r3_linker_traps: u64,
        pub r3_split_completions: u64,
        pub irq_dispatch_sample: [u64; 3],
        /// Shared-code plan chunk 3, the private tail: the record (its address) the tail ([`TAIL_RECORD`]) was copied
        /// from, whose sites it reads. Appended.
        pub tail_origin: u64,
        /// The stop tests (the host's `NATEMU_STOP_TEST`, set before the vCPU runs; 0: none): [`STOP_TEST_TAIL`],
        /// [`STOP_TEST_STEP`], [`STOP_TEST_X87`], [`STOP_TEST_FLUSH`]. Appended.
        pub stop_test: u64,
        /// A software step of generated code in flight ([`STEPPING_TEST`], [`STEPPING_CHECK`], [`STEPPING_STOP`]; 0:
        /// none), and for a test's, the steps left before its doorbell (the check's: before the second doorbell, 0: none).
        /// Appended.
        pub stepping: u64,
        pub step_left: u64,
        /// The stop tests' rounds so far (each block entry from the resident under a test is one). Appended.
        pub stop_rounds: u64,
        /// The tail's counters ([`tail`]). Appended.
        pub tails: [u64; tail::COUNTS],
        /// Native PC (`enter` sets it when `RF=1` and `mid_string=0`, preserved until retired) still owning `RFLAGS.RF`.
        pub rf_entry_pc: u64,
        /// Relocated PIC `(origin.number + 1, running_rip)` scheduled by `STOP_TEST_FLUSH`, verified by `aborted()`.
        pub flush_target: [u64; 2],
        /// Nonzero while `stop_wanted` came from a `STEP`-block IRQ or `STOP_TEST_FP`/`STOP_TEST_SPURIOUS`.
        pub step_stop_wanted: u64,
        /// `doorbell` merges taken in `is_dispatch_pc` while `step_stop_wanted != 0` (`Ring::Irq`).
        pub dispatch_merged: u64,
        /// First region-3 `PROBES` `into_tail` sample: `[elr, to, tail_va, tail_end, first_pc, stop_pc, block_rip]`.
        pub probe_return_sample: [u64; 7],
        /// Live entries in `INTERP_L2` (`<= INTERP_MAX`).
        pub interp_entries: u64,
        /// Live entries in `SYS_L2` (`<= SYS_L2_MAX`).
        pub sys_l2_entries: u64,
        /// Count of syscall-class decodes omitted after `SYS_L2` filled to `SYS_L2_MAX` (reported in `K1Systems::dropped` when nonzero).
        pub sys_l2_dropped: u64,
        /// `PAGE_GENS` values sampled after `mark`/`drop_writable` and before guest byte reads (`fetch_page`).
        pub fetch_gen: [u32; 2],
        /// Monotonic single-page invalidation serial bumped by `cache::invlpg` to invalidate carried walk caches.
        pub invlpg_serial: u64,
        /// S3b: bitmask of `AWAY_BARRIER` (1: startup, host exit, resident wait, halt) and `AWAY_HOST` (2: host exit, halt). Never cleared by `cache::reset()`.
        pub away: u64,
        /// S3b: incremented on shadow-only reset/drop (distinct from `State::generation` for code). Never cleared by `cache::reset()`.
        pub shadow_generation: u64,
        /// S3b: last VM-wide barrier epoch this vCPU initiated, acknowledged, or caught up to. Never cleared by `cache::reset()`.
        pub barrier_epoch: u64,
        /// S3b: number of VM-wide barriers initiated via `Barrier::ask`. Never cleared by `cache::reset()`.
        pub barrier_requests: u64,
        /// S3b: number of VM-wide barriers joined via `peer_flush` (active or `Barrier::back`). Never cleared by `cache::reset()`.
        pub barrier_joins: u64,
        /// S4a: store-full / contention / fallback counters (D14 & §5.2).
        pub store_full_retries: u64,
        pub store_contended_retries: u64,
        pub store_full_fallbacks: u64,
        /// S4a: lookups whose epoch was lost to a reclamation (`Flushed`) and retried, and those that then took the step
        /// slot (the per-instruction budget of `execution::handle_store_full`).
        pub store_lost_retries: u64,
        pub store_lost_fallbacks: u64,
        /// S4a: private `L1_ARENA` used count (cleared on reset) & overflow reset counter.
        pub l1_arena_used: u64,
        pub l1_arena_resets: u64,
        /// S4a: `record_id` of the most recently placed block (used by `guard_stop` in place of `Block::number`).
        pub last_placed_id: u32,
        pub _pad_placed: u32,
        /// S4a: store linear row end (`header.regions * REGION_BYTES`), active chunk/record cursors (cleared on `local_flush`).
        pub store_row_end: u64,
        pub store_code_chunk: u64,
        pub store_code_used: u64,
        pub store_code_end: u64,
        pub store_seg: SegFill,
        pub store_rec_used: u64,
        pub store_rec_end: u64,
        pub store_sys_rec_used: u64,
        pub store_sys_rec_end: u64,
        /// S4a: `TAIL_ORIGIN` epoch for safe cross-epoch host symbolization.
        pub tail_origin_epoch: u64,
        /// S4a: live entries in private `SYS_REC_CHUNKS`.
        pub sys_rec_chunks_used: u32,
        /// S4a: armed flag for one-shot `store_test` entry accounting.
        pub store_test_armed: u64,
        /// S4a test hook (`NATEMU_CHECK_BLOCK_AT=1`): verifies every `block_at` call against the independent oracle.
        pub check_block_at: u64,
        pub oracle_ids_used: u32,
        pub block_at_oracle_checks: u64,
        pub block_at_oracle_mismatches: u64,
        /// U2/U3 (docs/restructure/u2-u3-impl.md), appended. D10: 1 once every VM-wide dispatcher slot
        /// (`store::Header::slot_contexts`) was found taken, until this vCPU's next reset (no claim is tried again).
        pub slots_full: u64,
        /// Moves at every drain of a frame's items: `admit` checks none ran between its `kept` and its fill.
        pub drain_serial: u64,
        /// `link-check`: the record `admit` last admitted and [`Control::drain_serial`] then: an L1 fill is of that
        /// record, with no drain since.
        pub admitted_id: u64,
        pub admitted_serial: u64,
        /// 1 while this vCPU has an enabled instruction breakpoint (its share of `store::Header::armed`).
        pub bp_armed: u64,
        /// The shared L2 as this vCPU last read it from the header (refreshed at each epoch change).
        pub table_slots: u64,
        pub table_window: u64,
        pub table_epoch: u64,
        /// The counter at this vCPU's last cache reset ([`Unified::pool_calls_after_reset`]).
        pub reset_at: u64,
        /// U3: this vCPU's limits as it last published them (`store::limits_at`).
        pub limits: [[u64; 2]; store::LIMITS],
        /// U3: the address of this vCPU's `synced` word (`store::synced_at`), which the resident's `eret` path stores the
        /// counter in; 0 before the head is filled.
        pub synced_ptr: u64,
        /// Why this vCPU's next cache reset comes: [`unified::RESETS`]' index + 1, or 0, the host's request (nothing
        /// named another: a full span names its own, in [`Control::full`]'s order); 0 again after each reset.
        pub reset_cause: u64,
        /// U6: the system-instruction decodes this vCPU last validated ([`SYS_CURRENT`] entries, two a set from
        /// [`sys_current_slot`], the one used last first): `[RIP, code context, record id (0: empty), global (1) or not, TLB stamp, 0,
        /// drain serial, flush generation]`, the stamps as they were when the decode was looked up and admitted. The
        /// TLB stamp is `global_epoch` for a decode fetched through a global leaf (it outlives CR3 loads) and `epoch`
        /// otherwise. An entry whose three stamps are the current ones is a decode in use under a translation nothing
        /// has invalidated since: no flush, CR3 load (non-global) or drain of this vCPU's invalidations, and (U7) no
        /// INVLPG or #PF of its page, which empties the entries of the address's 2 MiB region (the page's own, and
        /// those fetched through a large leaf over it: the L1's rule, `lin_covers`).
        pub sys_current: [[u64; 8]; SYS_CURRENT],
        /// U7: a filter over the 2 MiB regions of [`Control::sys_current`]'s entries ([`sys_region_bit`]; a bit may
        /// outlive its entry until the next scan), so an INVLPG or #PF elsewhere reads no entry.
        pub sys_regions: u64,
        pub unified: Unified,
        /// U6 (docs/restructure/u6-locks.md): this vCPU's CR3 load rate ([`LowCr3`]). While it is low
        /// (`low_cr3.active`), the L1 entry of a user guarded block enters its body, listed and emptied as an
        /// unguarded block's entry is (a CR3 load, INVLPG, a kill of its frame), so a computed exit pays no guard
        /// stub; otherwise it enters the stub and outlives CR3 loads. Only this vCPU's own tables change with it.
        /// `low_cr3_off`: 1 (`debug.pcid.low_cr3=off`) keeps every such entry on the stub; 2 (`=always`, K1's cases)
        /// enters the body at every such fill, whatever the rate.
        pub low_cr3_off: u64,
        pub low_cr3: LowCr3,
        /// U6, test only (the host's `debug.translation.guard_far_test=true`; 0, the default: off): a dead guard stub's forward takes
        /// its live successor's stub as out of `b` reach wherever it is, so the dead stub is made checked
        /// ([`Unified::guard_checked`]) at every forward, not only when the store placed the successor in another
        /// region. Appended.
        pub guard_far_test: u64,
        /// Shadow-cost fix (docs/work/shadow-fault-cost.md): the IPA of guest-physical 0 through the guest-RAM alias,
        /// which the resident sets at start (`tables::init_ram_ipa`) when its AT S1E1R of the alias's RAM spans finds them
        /// IPA-linear (the host maps the whole backing at one IPA range, and the RAM spans at `ram_offset + gpa`): a RAM
        /// page's IPA is then this plus its address, with no AT. 0: every page through AT. Appended.
        pub ram_ipa: u64,
        /// Tests only, set by the host from `NATEMU_RAM_IPA` (`on`, the default: 0): [`RAM_IPA_OFF`] keeps `ram_ipa` 0 (every
        /// page through AT); [`RAM_IPA_CHECK`] also makes the AT for every page the arithmetic serves and stops
        /// (`stop::RAM_IPA`) on a mismatch. Appended.
        pub ram_ipa_mode: u64,
        /// PCID stage 1 (docs/restructure/pcid-design.md section 5): the counters of [`pcid`] (plain increments in every
        /// build), and the PCIDs (bit `p % 64` of word `p / 64`) this vCPU has made current since their last invalidation
        /// (`pcid_held`: what a resident that kept a PCID's entries would still hold, stage 2's slots without their count
        /// limit) and ever (`pcid_seen`). Appended.
        pub pcid: [u64; pcid::COUNT],
        pub pcid_held: [u64; 64],
        pub pcid_seen: [u64; 64],
        /// PCID stage 2, set by the host before the vCPU runs (`debug.pcid.slots`, [`PCID_SLOTS_DEFAULT`] unset): the
        /// shadow slots K ([`crate::shadow::Space::init_slots`]; 0 or 1: one, every CR3 load empties it). Appended.
        pub pcid_slots: u64,
        /// The writable-shadow map's epoch of each slot (`crate::writers::Epochs::cr3` is the current slot's). Appended.
        pub writer_slots: [u64; crate::shadow::SLOTS_MAX],
        /// PCID stage 2's counters ([`pcid_switch`]). Appended.
        pub pcid_switch: [u64; pcid_switch::COUNT],
        /// PCID stage 3: moves at every code-side reset of this vCPU (a cache reset, a rebuilt or dropped frame arena:
        /// `cache::ctlb_clear_all`), which a slot's saved code TLB must not outlive; and the code TLB's saves and
        /// restores ([`pcid_code`]). Appended.
        pub ctlb_gen: u64,
        pub pcid_code: [u64; pcid_code::COUNT],
        /// PCID stage 3: the 2 MiB regions (bit `(va >> 21) & 63`, the shadow slots' global filter's) of the user code
        /// TLB's entries filled through a global leaf, set by every such fill and cleared only with the code TLB's
        /// entries, so the filter of the slot it is saved with covers them even after the slot's own tables (and their
        /// filter) were emptied meanwhile (a capacity empty, a full reset). Appended.
        pub ctlb_globals: u64,
        /// PCID check mode (`NATEMU_PCID_CHECK=on`, tests only; 0 off): at every load that keeps or restores a slot, each
        /// of its shadows and restored code-TLB entries is compared with a walk of the guest's tables, the current slot's
        /// label with the loaded PCID, the writer epochs with their last values (none falls); the first difference is
        /// stop [`stop::PCID_CHECK`]. `pcid_checks`: loads checked, entries compared. `pcid_check_epochs`: the full
        /// writer epoch and each slot's at the last check. Appended.
        pub pcid_check: u64,
        pub pcid_checks: [u64; 2],
        /// Check mode: each slot's first difference at its last check, (linear page, what the slot held), not yet an
        /// error: another vCPU running the same tables may have changed them and not yet sent its flush (a fork on
        /// another CPU between its write-protect and its shootdown). The same difference at the slot's next check is.
        pub pcid_check_pending: [[u64; 2]; 8],
        pub pcid_check_epochs: [u64; 9],
        /// PCID small limits (tests only; 0: the built-in): the kept half's list length (`NATEMU_PCID_LIST_MAX`, at
        /// most its 64) and a slot's sub-pool in pages (`NATEMU_PCID_SUBPOOL`, at most the computed one), so that the
        /// overflow, capacity and eviction paths run all the time. Appended.
        pub pcid_list_max: u64,
        pub pcid_subpool: u64,
        /// Per-slot page-record epochs (non-zero; preserved across `NOFLUSH` PCID switches while kept/restored,
        /// bumped per dropped slot, and synced to `page_global_epoch` on global flushes).
        pub page_epoch_seq: u64,
        pub page_global_epoch: u64,
        pub page_slot_epochs: [u64; crate::shadow::SLOTS_MAX],
        /// Private dirty-group bitmaps for O(dirty) `clear_l1` and `gtlb_clear`.
        pub l1_dirty_any: u64,
        pub l1_dirty: [[u64; L1_DIRTY_WORDS]; L1_TABLES],
        pub gtlb_dirty: [u64; GTLB_DIRTY_WORDS],
        /// Monotonic counter incremented on MTRR writes so retained non-PCID slots detect stale MTRRs.
        pub mtrr_gen: u64,
        /// Non-PCID (`CR4.PCIDE == 0`) slot validation outcomes ([`root_cache_stat`]).
        pub root_cache_stats: [u64; root_cache_stat::COUNT],
        /// Synchronous EL1 Tier-0 compiler switch (`debug.translation.tier0`: 0 off, 1 on).
        pub tier0: u64,
        /// EL1 Tier-0 compilation, coverage, timing, and `stop_index` counters.
        pub tier0_stats: Tier0Stats,
        /// Variant C hot-page multiblock promotion switch (`debug.translation.promotion`: 0 off, 1 on).
        pub promotion: u64,
        /// Hot-page thresholds (`K_warm`, `K_hot`, `K_region`, fallback extra samples `F`).
        pub promotion_warm_threshold: u64,
        pub promotion_hot_threshold: u64,
        pub promotion_fallback_samples: u64,
        pub promotion_region_threshold: u64,
        /// Sample bell SPI INTID (`0`: none), set by the host before the vCPU runs.
        pub bell_intid: u64,
        /// Held non-bell INTID (`intid + 1`; `0`: none) captured by a wait's bell check for `acknowledge`.
        pub bell_held: u64,
        /// Non-zero once this vCPU's GIC/cache state is ready to accept sample bells.
        pub bell_ready: u64,
        /// Non-zero while EL0 profiling is active; gates `profile` sample ring writes so promotion bells
        /// during `--profile-start guest` or toggled-off windows do not emit profile records.
        pub profile_active: u64,
        /// Private hot-page deferred turnover buffer + fallback stop slot (cleared in `cache::reset`).
        pub hot_page_queue: HotPageQueue,
        /// Promotion counters (kept separate from `links_lost`).
        pub promotion_stats: PromotionStats,
        /// Private supervisor translations for descriptor tables, TSS and interrupt frames.
        /// Each entry holds [linear page | read (1) | write (2), physical page]. Every CR3
        /// load (including NOFLUSH) discards all entries, so no PCID or global tags are needed.
        system_tlb: [[u64; 2]; 8],
        /// Same-page cross-block flag lookahead kill switch (`debug.translation.flag_lookahead`: 0 on, 1 off).
        pub flag_lookahead_off: u64,
        /// Per-vCPU state and counters for the pure-integer EL1 fast `SYSCALL`/`SYSRET` gate (`gates.S`).
        pub fast_sys: FastSyscall,
    }
    /// Direct-mapped slot counts for `FastSyscall::syscall_sites` and `FastSyscall::sysret_sites`.
    pub const FAST_SYSCALL_SLOTS: usize = 16;
    pub const FAST_SYSRET_SLOTS: usize = 4;
    /// Per-vCPU state read/updated by `fast_sync_gate` in `gates.S` for zero-FP-save `SYSCALL`/`SYSRET`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FastSyscall {
        pub armed: u64,
        pub lstar_entry: u64,
        pub lstar: u64,
        pub fmask: u64,
        pub cs_cpl0_lo: u64,
        pub ss_cpl0_lo: u64,
        pub cs_cpl3_lo: u64,
        pub ss_cpl3_lo: u64,
        pub verw_gdt_base: u64,
        pub verw_gdt_limit: u64,
        pub ttbr0_cpl0: u64,
        pub ttbr1_cpl0: u64,
        pub ttbr0_cpl3: u64,
        pub ttbr1_cpl3: u64,
        pub tcr_epd1_off: u64,
        pub tcr_epd1_on: u64,
        pub l1_table_cpl0: u64,
        pub l1_table_cpl3: u64,
        pub dl1_cpl3: u64,
        pub dispatch_miss_va: u64,
        pub cr0_am: u64,
        pub stop_at: u64,
        pub deadline: u64,
        pub pending_ptr: u64,
        pub barrier_req_ptr: u64,
        pub events_ptr: u64,
        pub io_req_ptr: u64,
        pub io_ack_ptr: u64,
        pub lstar_context: u64,
        pub sysret_context: u64,
        pub syscall_context: u64,
        pub lstar_global: u64,
        /// Per-slot bitmask (bit `slot`) indicating whether `sysret_sites[slot]` came from a global kernel page.
        pub sysret_global_mask: u64,
        pub syscall_hits: u64,
        pub sysret_hits: u64,
        pub syscall_sites: [[u64; 2]; FAST_SYSCALL_SLOTS],
        pub sysret_sites: [[u64; 2]; FAST_SYSRET_SLOTS],
    }
    /// EL1 Tier-0 compiler counters, stage timings (raw `cntvct_el0` ticks), and fallback `stop_index` histogram.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Tier0Stats {
        pub blocks_compiled: u64,
        pub blocks_cut: u64,
        pub blocks_system: u64,
        pub blocks_cross_page: u64,
        pub blocks_full: u64,
        pub code_bytes: u64,
        pub guest_bytes: u64,
        pub guest_insns: u64,
        pub mark_ticks: u64,
        pub decode_ticks: u64,
        pub emit_ticks: u64,
        pub icache_ticks: u64,
        pub publish_ticks: u64,
        pub stop_index: [u64; 512],
    }
    impl Default for Tier0Stats {
        fn default() -> Self {
            Self {
                blocks_compiled: 0,
                blocks_cut: 0,
                blocks_system: 0,
                blocks_cross_page: 0,
                blocks_full: 0,
                code_bytes: 0,
                guest_bytes: 0,
                guest_insns: 0,
                mark_ticks: 0,
                decode_ticks: 0,
                emit_ticks: 0,
                icache_ticks: 0,
                publish_ticks: 0,
                stop_index: [0; 512],
            }
        }
    }
    /// One queued hot-page turnover entry `(store_epoch, frame, expected_gen)`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct HotPagePending {
        pub store_epoch: u64,
        pub frame: u64,
        pub expected_gen: u32,
        pub valid: u32,
    }
    /// Capacity of per-vCPU coalesced deferred hot-page turnover buffer.
    pub const HOT_PAGE_QUEUE_CAP: usize = 16;
    /// Per-vCPU bounded pending-turnover buffer plus fallback stop slot; cleared on `cache::reset`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct HotPageQueue {
        pub fallback: HotPagePending,
        pub count: u64,
        pub entries: [HotPagePending; HOT_PAGE_QUEUE_CAP],
    }
    /// Hot-page Variant C promotion counters.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PromotionStats {
        pub warm_pages: u64,
        pub turnover_attempts: u64,
        pub turnover_committed: u64,
        pub turnover_aborted: u64,
        pub fallback_stops: u64,
    }
    /// Non-PCID (`CR4.PCIDE == 0`) slot validation counters ([`Control::root_cache_stats`]).
    pub mod root_cache_stat {
        pub const KEPT: usize = 0;
        pub const CONTROLS: usize = 1;
        pub const UNRETAINABLE: usize = 2;
        pub const MIXED: usize = 3;
        pub const L4: usize = 4;
        pub const L3: usize = 5;
        pub const L2: usize = 6;
        pub const L1: usize = 7;
        pub const COUNT: usize = 8;
        pub const NAMES: [&str; COUNT] = [
            "kept", "controls", "unretainable", "mixed", "l4", "l3", "l2", "l1",
        ];
    }
    /// [`Control::pcid_code`]'s counters (PCID stage 3, the code TLB per slot): saves at a switch, saves refused (the list
    /// had overflowed), restores, entries restored, restores refused (a tag moved: the slot's shadows went, a code-side
    /// reset).
    pub mod pcid_code {
        pub const SAVES: usize = 0;
        pub const OVERFLOWED: usize = 1;
        pub const RESTORES: usize = 2;
        pub const ENTRIES: usize = 3;
        pub const STALE: usize = 4;
        /// Saved entries left out at a restore: their frame's code generation moved since (a kill while the slot
        /// waited drained the tables then current, not the saved copy), or this vCPU no longer marks the frame.
        pub const KILLED: usize = 5;
        pub const COUNT: usize = 6;
        pub const NAMES: [&str; COUNT] = ["saves", "overflowed", "restores", "entries", "stale", "killed"];
    }
    /// PCID stage 2: the shadow slots a launch gives each vCPU when `debug.pcid.slots` is unset.
    pub const PCID_SLOTS_DEFAULT: u64 = 8;
    /// [`Control::pcid_switch`]'s counters: CR3 loads by what the shadow slots did ([`crate::shadow::Switch`]: the PCID's
    /// slot kept current, another restored, the PCID's slot emptied, a new slot from a free one or by evicting the least
    /// recently used, everything reset), slots whose tables could not be saved (too many root entries), slots dropped by
    /// INVPCID (types 0, 1 and 3 for PCIDs not current), by a writable shadow of a frame turned code found in them, and by
    /// an INVLPG or #PF of a region holding global translations in slots.
    pub mod pcid_switch {
        pub const KEPT: usize = 0;
        pub const RESTORED: usize = 1;
        pub const EMPTIED: usize = 2;
        pub const NEW: usize = 3;
        pub const EVICTED: usize = 4;
        pub const RESET: usize = 5;
        pub const UNSAVED: usize = 6;
        pub const DROP_INVPCID: usize = 7;
        pub const DROP_WRITER: usize = 8;
        pub const DROP_GLOBAL: usize = 9;
        /// Installs that found the current slot's sub-pool full and emptied it (design 2.2's capacity rule).
        pub const CAPACITY: usize = 10;
        pub const COUNT: usize = 11;
        pub const NAMES: [&str; COUNT] = [
            "kept", "restored", "emptied", "new", "evicted", "reset", "unsaved", "drop_invpcid", "drop_writer", "drop_global",
            "capacity",
        ];
    }
    /// [`Control::pcid`]'s counters. CR3 loads by form ([`LOADS`] + form): `HELD` bit 63 set (PCIDE = 1) to a PCID held
    /// since its last invalidation ([`Control::pcid_held`]: made current since, with no INVPCID of type 1 naming it, of
    /// type 2 or 3, no global flush (a PCIDE or PGE change among them) or full shadow reset between), `COLD` bit 63 set to another, `FLUSH` bit 63 clear (or PCIDE = 0) with
    /// another value than CR3's, `SAME` bit 63 clear with CR3's value (Linux's full local flush). Demand shadow installs
    /// ([`INSTALLS`] + [`Control::pcid`]`[LAST]`), each charged to the form of the vCPU's last CR3 load (`LAST` holds form
    /// + 1; 0, before the first, is `INSTALLS`' own entry): what stage 2 would save after the no-flush loads. INVPCIDs by
    /// type ([`INVPCID`] + type, those that completed; types 1 and 3 run a CR3 load's flush, so `Control::cr3_loads`
    /// counts them too), and the distinct PCIDs this vCPU made current ([`DISTINCT`]).
    pub mod pcid {
        pub const HELD: usize = 0;
        pub const COLD: usize = 1;
        pub const FLUSH: usize = 2;
        pub const SAME: usize = 3;
        pub const LOADS: usize = 0;
        pub const INSTALLS: usize = 4;
        pub const INVPCID: usize = 9;
        pub const DISTINCT: usize = 13;
        pub const LAST: usize = 14;
        pub const COUNT: usize = 15;
        /// The forms' names, in their order.
        pub const FORMS: [&str; 4] = ["held", "cold", "flush", "same"];
    }
    /// U6 (docs/restructure/u6-locks.md): minimum non-global CR3 loads before a vCPU's low-CR3 period can begin (keeps
    /// bare-metal guard tests deterministic).
    pub const LOW_CR3_WARMUP: u64 = 8;
    /// Sliding-window bucket divisor of `cntfrq_el0` (`cntfrq_el0 / 5` = 200 ms at 24 MHz).
    pub const LOW_CR3_WINDOW_DIV: u64 = 5;
    /// Maximum weighted CR3 loads in one `200 ms` window to enter low-CR3 mode (`<= 3` = `<= 15 Hz`).
    pub const LOW_CR3_ENTER_MAX: u64 = 3;
    /// Minimum weighted CR3 loads in one `200 ms` window to exit low-CR3 mode (`>= 10` = `>= 50 Hz`).
    pub const LOW_CR3_EXIT_MIN: u64 = 10;
    /// Cap on per-bucket CR3 load counts so division-free `u64` numerator math never overflows.
    const LOW_CR3_CAP: u32 = 1024;
    /// Per-vCPU two-bucket sliding-window CR3 switch-rate classifier.
    ///
    /// Tracks recent `MOV CR3` rate over `[now - W, now]` with hysteresis (`LOW_CR3_ENTER_MAX` vs `LOW_CR3_EXIT_MIN`)
    /// so single-process workloads after boot get L1 entries that enter guarded blocks' bodies ([`Control::low_cr3`]) without
    /// flapping during high-switch workloads. Comparisons use exact division-free `u64` scaling by `W`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct LowCr3 {
        pub cntfrq_el0: u64,
        pub win_start: u64,
        pub win_cur: u32,
        pub win_prev: u32,
        pub active: u32,
        pub initialized: u32,
    }
    impl LowCr3 {
        fn window(&self) -> Option<u64> {
            let w = self.cntfrq_el0 / LOW_CR3_WINDOW_DIV;
            (w != 0).then_some(w)
        }
        fn advance(&mut self, now: u64, window: u64) -> u64 {
            if self.initialized == 0 || now < self.win_start {
                (self.win_start, self.win_cur, self.win_prev, self.initialized) = (now, 0, 0, 1);
                return 0;
            }
            let mut dt = now - self.win_start;
            if dt >= 2 * window {
                (self.win_start, self.win_cur, self.win_prev) = (now, 0, 0);
                return 0;
            }
            if dt >= window {
                self.win_prev = self.win_cur;
                self.win_cur = 0;
                self.win_start += window;
                dt -= window;
            }
            let cur = u64::from(self.win_cur.min(LOW_CR3_CAP));
            let prev = u64::from(self.win_prev.min(LOW_CR3_CAP));
            cur.saturating_mul(window)
                .saturating_add(prev.saturating_mul(window - dt))
        }
        fn update_active(
            &mut self,
            weighted_num: u64,
            window: u64,
            total_cr3_loads: u64,
            can_enter: bool,
        ) -> bool {
            if total_cr3_loads < LOW_CR3_WARMUP {
                self.active = 0;
                return false;
            }
            if self.active != 0 {
                if weighted_num >= LOW_CR3_EXIT_MIN.saturating_mul(window) {
                    self.active = 0;
                }
                return false;
            }
            if can_enter && weighted_num <= LOW_CR3_ENTER_MAX.saturating_mul(window) {
                self.active = 1;
                return true;
            }
            false
        }
        /// Shifts the active-time window forward by `elapsed` halted ticks so time spent parked in `HLT`
        /// does not decay the CR3-load rate and falsely trigger `enter_low_cr3` upon wakeup.
        pub fn pause(&mut self, elapsed: u64) {
            if self.initialized != 0 {
                self.win_start = self.win_start.saturating_add(elapsed);
            }
        }
        /// Records one CR3 load (`total_cr3_loads` already includes it), updates `active`, and returns whether
        /// `active` transitioned `0 -> 1`. Skips timer read (`now`) when `disabled` is true.
        pub fn on_cr3_load(
            &mut self,
            now: impl FnOnce() -> u64,
            total_cr3_loads: u64,
            disabled: bool,
            can_enter: bool,
        ) -> bool {
            if disabled {
                self.active = 0;
                return false;
            }
            let Some(window) = self.window() else {
                self.active = 0;
                return false;
            };
            let weighted_num = self.advance(now(), window).saturating_add(window);
            self.win_cur = self.win_cur.saturating_add(1).min(LOW_CR3_CAP);
            self.update_active(weighted_num, window, total_cr3_loads, can_enter)
        }
        /// Evaluates whether the low-CR3 period holds at `now` (advancing quiet periods too),
        /// returning `(active, entered_0_to_1)`. Skips timer read (`now`) when `disabled` is true.
        pub fn evaluate(
            &mut self,
            now: impl FnOnce() -> u64,
            total_cr3_loads: u64,
            disabled: bool,
            can_enter: bool,
        ) -> (bool, bool) {
            if disabled {
                self.active = 0;
                return (false, false);
            }
            let Some(window) = self.window() else {
                self.active = 0;
                return (false, false);
            };
            let weighted_num = self.advance(now(), window);
            let entered = self.update_active(weighted_num, window, total_cr3_loads, can_enter);
            (self.active != 0, entered)
        }
    }
    /// (32 sets, the set from the RIP's bits 0-4, 4-8 and 12-16: with 8 slots and bits 0-2 and 12-14, glibc's two futex
    /// system calls, `__lll_lock_wait`'s and `__lll_lock_wake`'s, 0x68 bytes apart, shared a slot and evicted each other.
    /// U7: two ways a set, the first the one used last: with one, two of bench `guest-mem`'s hot decodes (among its
    /// system calls' SYSCALLs, the kernel's SYSRET and its IRET) shared a slot, 1.6M of the run's 4.35M trips.)
    pub const SYS_CURRENT_SETS: usize = 32;
    pub const SYS_CURRENT: usize = 2 * SYS_CURRENT_SETS;
    /// The index of the first of the two entries of `rip`'s set.
    pub const fn sys_current_slot(rip: u64) -> usize {
        2 * (((rip ^ rip >> 4 ^ rip >> 12) as usize) & (SYS_CURRENT_SETS - 1))
    }
    /// U7: the bit of `address`'s 2 MiB region in [`Control::sys_regions`].
    pub const fn sys_region_bit(address: u64) -> u64 {
        let r = address >> 21;
        1 << ((r ^ r >> 6 ^ r >> 12 ^ r >> 18) & 63)
    }
    /// U2/U3's counters (docs/restructure/u2-u3-impl.md section 6), per vCPU; the host reports their sums under
    /// `unified`, every field always.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Unified {
        /// Blocks a peer placed that this vCPU took for the first time (each a request it did not make).
        pub adoptions: u64,
        pub lost_cases: u64,
        pub admit_stale: u64,
        pub admit_flushed: u64,
        pub refusals: u64,
        pub refusals_debug: u64,
        pub spec_misses: u64,
        pub kills: u64,
        pub kill_kicks: u64,
        pub drains: u64,
        pub drained_entries: u64,
        pub ctlb_drained: u64,
        /// Bumps this vCPU made that wrapped a generation's low 16 bits or saturated it.
        pub gen16_wraps: u64,
        /// [`unified::EMPTIED`].
        pub l1_emptied: [u64; 6],
        pub lin_walked: u64,
        /// [`unified::RESETS`].
        pub resets: [u64; 7],
        pub pool_calls: u64,
        pub pool_calls_after_reset: u64,
        pub link_trips: u64,
        pub links_local: u64,
        pub links_guarded: u64,
        pub links_checked: u64,
        pub links_deferred_synced: u64,
        pub links_armed: u64,
        pub links_lost: u64,
        pub links_far: u64,
        pub guard_misses: u64,
        pub guard_miss_dead: u64,
        /// [`unified::FORMS`], each `[supervisor, user]`, sampled at stops.
        pub transfers: [[u64; 2]; 5],
        /// L1 fills of a peer's block this vCPU had adopted before (its entry was emptied or evicted since).
        pub adoption_refills: u64,
        /// U6: linker trips that made no link and are in none of `links_deferred_synced`, `links_armed`, by cause
        /// ([`unified::NO_LINK`]).
        pub link_none: [u64; 6],
        /// U6: the checked links made, by why the exit is not direct ([`unified::CHECKED_BY`]).
        pub links_checked_by: [u64; 8],
        /// U6: the sampled checked transfers (`transfers[CHECKED]`) by what this vCPU's L1 held for the exit's
        /// target at the stop ([`unified::CHECKED_TO`]), each `[supervisor, user]`.
        pub transfers_checked: [[u64; 2]; 6],
        /// U6: those of them whose source is position-independent code, `[supervisor, user]`.
        pub transfers_checked_pic: [u64; 2],
        /// U6: `Control::cold_exits` by what the exit's `svc` word held when the linker looked
        /// ([`unified::COLD_EXITS`]).
        pub cold_exits_by: [u64; 2],
        /// U6: dead guard stubs made to forward to their page's live block of the same RIP (`nop` -> `b` its stub).
        pub guard_forwards: u64,
        /// U6: forwards not made, [`unified::NO_FORWARD`].
        pub forward_none: [u64; 5],
        /// U6: dead guard stubs whose successor is out of `b` reach made checked: their miss's `b GUARD_MISS` became
        /// `b` their context's dispatcher slot.
        pub guard_checked: u64,
        /// U6: guard misses at a global-page stub (among `guard_misses`); global-page code-TLB fills; fills not made
        /// because this vCPU's walk of the page found no global leaf; the table emptied (a global flush, a reset, the
        /// arena); INVLPG and #PF that emptied a slot of it; its slots emptied by kills; guarded links made from
        /// supervisor code (among `links_guarded`).
        pub guard_misses_global: u64,
        pub gtlb_fills: u64,
        pub gtlb_unfilled: u64,
        pub gtlb_clears: u64,
        pub gtlb_invalidated: u64,
        pub gtlb_drained: u64,
        pub links_guarded_sup: u64,
        /// U6: guarded links made into position-independent translations (among `links_guarded`), and guard misses
        /// at their stubs (among `guard_misses`).
        pub links_guarded_pic: u64,
        pub guard_misses_pic: u64,
        /// U6: kicks sent to a vCPU that had stayed in generated code past [`SYNCED_KICK_TICKS`] while a direct link
        /// (or a forward) waited for it.
        pub synced_kicks: u64,
        /// U6: the sampled checked transfers that leave an absolute source for a guarded block its L1 holds (a link
        /// that would be guarded but for `b` reach), `[supervisor, user]`.
        pub transfers_checked_far: [u64; 2],
        /// U6: deferred links queued, and those made from the queue at a later trip.
        pub links_queued: u64,
        pub links_queue_made: u64,
        /// U6 (docs/restructure/u6-locks.md): low-CR3 periods begun, and L1 fills of a user guarded block that enter
        /// its body (made in such a period).
        pub low_cr3_entries: u64,
        pub l1_direct_fills: u64,
        /// U6 (u6-locks): `sys_fast` trips whose decode [`Control::sys_current`] did not hold (a lookup and an
        /// `admit` instead).
        pub sys_current_misses: u64,
        /// U7 (docs/restructure/u7-io5.md): this vCPU's probes of the shared L2 and the records they read (a slot
        /// whose tag is the key's, or any slot on a publication's way), by [`unified::L2_PROBES`]. Records read per
        /// probe is the chain length a key's lookups pay.
        pub l2_finds: [u64; 3],
        pub l2_read: [u64; 3],
    }
    pub mod unified {
        /// [`super::Unified::l2_finds`]'s kinds: a lookup for a block to run (the dispatch miss, the fast paths'
        /// peeks), a lookup for a template or a translation to reuse, a publication.
        pub const L2_PROBES: [&str; 3] = ["lookup", "template", "publish"];
        pub const L2_LOOKUP: usize = 0;
        pub const L2_TEMPLATE: usize = 1;
        pub const L2_PUBLISH: usize = 2;
        /// [`super::Unified::link_none`]'s causes: the boundary moved before the link (a system instruction ran, an
        /// event was delivered, the cache was flushed); no source to link (the step block, a dead block); the target
        /// is not linked to (the step block, a breakpoint, an STI-first self-exit); a dead end or another context;
        /// no form (a REP self-exit, no dispatcher slot); every word held a link already (a peer made it).
        pub const NO_LINK: [&str; 6] = ["moved", "source", "target", "context", "form", "already"];
        pub const NO_MOVED: usize = 0;
        pub const NO_SOURCE: usize = 1;
        pub const NO_TARGET: usize = 2;
        pub const NO_DEAD: usize = 3;
        pub const NO_FORM: usize = 4;
        pub const NO_ALREADY: usize = 5;
        /// [`super::Unified::links_checked_by`]'s reasons: a supervisor context's exit to an absolute block on one
        /// page (what a global-page code TLB could guard) and its other exits; a user context's exit from
        /// position-independent code, from absolute code into position-independent code, into an absolute block
        /// with no guard stub, and across an x87 guess; and a direct link out of `b` reach.
        /// And a direct link given up on because a peer stayed behind its target's stamp past its kick
        /// ([`super::SYNCED_STUCK_TICKS`]).
        pub const CHECKED_BY: [&str; 8] = ["sup_abs1", "sup_other", "pic_source", "pic_target", "unguarded", "spec", "far", "stuck"];
        /// [`super::Unified::transfers_checked`]'s classes: the target's L1 entry enters an absolute block on one
        /// page through a global leaf, through a non-global one, an absolute block on two pages, a
        /// position-independent one, anything else; or the table holds no entry for it (the slot misses).
        pub const CHECKED_TO: [&str; 6] = ["abs1_global", "abs1", "abs2", "pic", "other", "miss"];
        /// [`super::Unified::cold_exits_by`]: the `svc` word was a link by then (a peer linked the exit after this
        /// vCPU passed its trampoline), or still the `svc`.
        pub const COLD_EXITS: [&str; 2] = ["raced", "svc_left"];
        /// [`super::Unified::forward_none`]: the block found is no successor of the dead stub's (another RIP or
        /// context, no stub, an x87 guess the stub's sources may lack); a vCPU has a breakpoint armed or a limit in
        /// the block; a peer is behind its stamp; the stub forwards already (or a peer's write won); the live block's
        /// stub is out of `b` reach (another region).
        pub const NO_FORWARD: [&str; 5] = ["other", "armed", "synced", "lost", "far"];
        /// [`super::Unified::l1_emptied`]'s causes, in order.
        pub const EMPTIED: [&str; 6] = ["cr3", "invlpg", "fault", "kill", "arena", "evicted"];
        pub const CR3: usize = 0;
        pub const INVLPG: usize = 1;
        pub const FAULT: usize = 2;
        pub const KILL: usize = 3;
        pub const ARENA: usize = 4;
        pub const EVICTED: usize = 5;
        /// [`super::Unified::resets`]'s causes: the store span that was full (code, records, the L2), a generation
        /// wrap, a breakpoint armed, the host's request, and a reset joined for another vCPU's.
        pub const RESETS: [&str; 7] = ["code", "records", "l2", "wrap", "breakpoint", "host", "peer"];
        pub const RESET_CODE: usize = 0;
        pub const RESET_RECORDS: usize = 1;
        pub const RESET_L2: usize = 2;
        pub const RESET_WRAP: usize = 3;
        pub const RESET_BREAKPOINT: usize = 4;
        pub const RESET_HOST: usize = 5;
        pub const RESET_PEER: usize = 6;
        /// [`super::Unified::transfers`]'s exit forms.
        pub const FORMS: [&str; 5] = ["local", "guarded", "checked", "computed", "unlinked"];
        pub const LOCAL: usize = 0;
        pub const GUARDED: usize = 1;
        pub const CHECKED: usize = 2;
        pub const COMPUTED: usize = 3;
        pub const UNLINKED: usize = 4;
    }
    /// [`Control::stop_test`]: at every block entry from the resident, generated code runs a few instructions by software
    /// step (1 to [`STOP_TEST_STEPS`], one more each round), then takes a doorbell there exactly as an IRQ (the resident's
    /// `doorbell`): at every word of the blocks, their probes and the dispatcher. After it every word is stepped and
    /// checked to be the tail's (or a probe's returning there) until the stop is taken (a stop lost halts `BAD_STOP`); on
    /// odd rounds a second doorbell a few steps later, in the tail; every eighth round the block is killed just before, as a
    /// peer's write to its page kills it here (`cache::invalidate`, its drain); in the fourth of every eight, the stop is
    /// left wanted outside a tail (the next resume mid-block builds one).
    pub const STOP_TEST_TAIL: u64 = 1;
    /// As [`STOP_TEST_TAIL`], with every tail refused: each stop is taken by the fallback, a software step to the block's
    /// next exit.
    pub const STOP_TEST_STEP: u64 = 2;
    /// Ring at the branch from the cold x87 run end back into a split block's hot body.
    pub const STOP_TEST_X87: u64 = 3;
    /// Ring at a site of a relocated PIC instance. Flush at the first abort in that tail.
    pub const STOP_TEST_FLUSH: u64 = 4;
    /// Ring at a full PIC entry of a block starting with REP, or inside the RIP move or at the SVC of an unlinked REP self-exit.
    pub const STOP_TEST_REP_ENTRY: u64 = 5;
    pub const STOP_TEST_REP_MOVE: u64 = 6;
    pub const STOP_TEST_REP_SVC: u64 = 7;
    /// Enter with a pending stop and refuse tail copies, including around an actual FP hardware re-run.
    pub const STOP_TEST_FP: u64 = 8;
    /// Enter with `stop_wanted = 1`; `io-test-hooks` routes SGIs through spurious `1023` -> `resume_interrupted`.
    pub const STOP_TEST_SPURIOUS: u64 = 9;
    /// Deterministic stop test for `d6/tail-x87-guess`: tail stepping without `% 8 == 0` random invalidations.
    pub const STOP_TEST_TAIL_X87: u64 = 10;
    pub const STOP_TEST_STEPS: u64 = 48;
    /// [`Control::stepping`]: a stop test's steps before its doorbell; a stop's fallback (no tail), a doorbell's check at
    /// every word until one is a boundary; a stop test's check of the tail after its doorbell.
    pub const STEPPING_TEST: u64 = 1;
    pub const STEPPING_STOP: u64 = 2;
    pub const STEPPING_CHECK: u64 = 3;
    /// [`Control::tails`]'s counters.
    pub mod tail {
        /// Tails built (at a doorbell or a resume), of which at a resume ([`super::Control::rearms`] counts those and the
        /// resumes already in the tail).
        pub const BUILT: usize = 0;
        pub const AT_RESUME: usize = 1;
        /// Built for a doorbell in a probe (its return address moved into the tail: x0 at the probe's first word, d0 after it).
        pub const PROBE: usize = 2;
        /// Built from a dead block (killed before or while it ran).
        pub const DEAD: usize = 3;
        /// Built from a block with a REP string's self-exit, a top test for an open x87 run, a link point linked in its
        /// `svc` word (L-s), a probing split stub.
        pub const REP: usize = 4;
        pub const RUN: usize = 5;
        pub const SVC_LINKED: usize = 6;
        pub const SPLIT: usize = 7;
        /// Stops taken at a tail's stop word.
        pub const STOPS: usize = 8;
        /// Doorbells that found the vCPU in the tail already (merged, nothing built).
        pub const IN_TAIL: usize = 9;
        /// Tails refused (a word with no moved form, [`super::super::tail_word`]; or the stop test's `step`): the stop
        /// is then taken by the software step.
        pub const REFUSED: usize = 10;
        /// Doorbells (or steps of the fallback) at an exit word: the stop is taken there, nothing built.
        pub const AT_EXIT: usize = 11;
        /// Stop-test doorbells.
        pub const TEST: usize = 12;
        /// Software steps of the fallback.
        pub const STEPS: usize = 13;
        pub const FLUSH_AT_ABORT: usize = 14;
        /// The selected REP schedule reached its deferred full entry or its precise self-exit boundary.
        pub const REP_SCHEDULE: usize = 15;
        /// A stop stayed pending across the FP handler's one-word re-run.
        pub const FP_RERUN: usize = 16;
        /// Of the targeted REP self-exits, those after the last element.
        pub const REP_LAST: usize = 17;
        /// Relocated tails that trapped on an `X87GUESS` stub and retired their origin.
        pub const X87_GUESS: usize = 18;
        pub const COUNTS: usize = 19;
    }
    /// A segment of the code area while splitting (hot/cold layout): its hot zone (the dense hot copies, from the segment's
    /// start) and then the whole code of its blocks, up to the segment's end; every word of one is within a `tbz`'s reach (32
    /// KiB) of every other. Blocks and hot copies are both placed upward (placement order is address order, which the
    /// resident's PC lookup searches by), so the cut between the zone and the code is fixed when the segment opens.
    ///
    /// A new segment opens at the code side's fill point as soon as either side cannot take the next block. Code left in the
    /// old segment's end is then not lost (the new segment's hot zone begins on it); only a hot zone the code side outran
    /// leaves its unused rest behind. So the zone is cut smaller than the mix of what was placed lately says
    /// ([`SegFill::zone`]), and the hot zone is the side that fills first.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct SegFill {
        /// The hot fill point, the end of the segment's hot zone and the segment's end (code-area offsets).
        pub hot_used: u64,
        pub hot_end: u64,
        pub seg_end: u64,
        /// Hot-copy bytes and code bytes placed lately (halved from time to time): the next zone's share.
        pub mix: [u64; 2],
        /// Segments opened, bytes of hot zones left unused when their segment was left, segments left because their code side
        /// ended (the zone was too big), and bytes placed (hot copies and code). Counters only; they survive flushes.
        pub stats: [u64; 4],
    }
    pub const SEG_BYTES: u64 = 32 * 1024;
    /// The hot zone of a segment opened before enough has been placed to know the mix.
    pub const HOT_ZONE: u64 = 12 * 1024;
    impl SegFill {
        /// A flush: the zone's unused rest is counted, and the next block opens a segment at the new fill point.
        pub fn reset(&mut self, head: u64) {
            self.stats[1] += self.hot_end.saturating_sub(self.hot_used);
            (self.hot_used, self.hot_end, self.seg_end) = (head, head, head);
        }
        /// The size of the hot zone of a segment opened for a block of `size` code bytes whose hot copy takes `hot`: half
        /// the share of hot-copy bytes in what was placed lately (so the code side, which has the segment's rest, seldom ends
        /// first; measured on a CPython build, three quarters left the code side ending 14% of the segments, half 6%), within what holds this block (`None`: none does, the block is placed whole).
        fn zone(&self, hot: u64, size: u64) -> Option<u64> {
            let lo = (hot + 4).next_multiple_of(16);
            let hi = SEG_BYTES.checked_sub(size)? & !15;
            let total = self.mix[0] + self.mix[1];
            let want = if total < 64 * 1024 { HOT_ZONE } else { (SEG_BYTES * self.mix[0] / total / 2) & !15 };
            (lo <= hi).then(|| want.clamp(lo, hi))
        }
        /// Where a block goes in the code area: when `hot != 0`, tries to place its cold tail (`cold_size` bytes, 16-byte
        /// aligned) and its hot copy (`hot` bytes) inside one `SEG_BYTES` segment; falls back to placing the whole unsplit
        /// block (`whole_size` bytes, `at = u64::MAX`) when the segment cannot hold both or the region end is reached.
        pub fn reserve_split(
            &mut self,
            code_used: &mut u64,
            code_bytes: u64,
            cap: u64,
            whole_size: u64,
            cold_size: u64,
            hot: u64,
        ) -> Option<(u64, u64)> {
            if hot != 0 {
                let mut code = fill_at(code_used.next_multiple_of(16), cold_size, cap);
                let limit = if code_bytes < region_limit(region(code), cap) {
                    code_bytes
                } else {
                    region_limit(region(code), cap)
                };
                let fits = |s: &Self, code: u64| s.hot_used + hot + 4 <= s.hot_end && code + cold_size <= s.seg_end;
                if !fits(self, code) && code + SEG_BYTES <= limit {
                    if let Some(z) = self.zone(hot, cold_size) {
                        self.stats[0] += 1;
                        self.stats[1] += self.hot_end.saturating_sub(self.hot_used);
                        self.stats[2] += u64::from(code + cold_size > self.seg_end && self.hot_used + hot + 4 <= self.hot_end);
                        (self.hot_used, self.hot_end, self.seg_end) = (code, code + z, code + SEG_BYTES);
                        code += z;
                        *code_used = code;
                    }
                }
                if fits(self, code) && code + cold_size <= code_bytes {
                    let at = self.hot_used;
                    (self.mix[0], self.mix[1]) = (self.mix[0] + hot, self.mix[1] + cold_size);
                    if self.mix[0] + self.mix[1] > 8 << 20 {
                        self.mix = [self.mix[0] / 2, self.mix[1] / 2];
                    }
                    self.stats[3] += cold_size + hot;
                    return Some((code, at));
                }
            }
            let code = fill_at(code_used.next_multiple_of(16), whole_size, cap);
            if code + whole_size > code_bytes {
                return None;
            }
            self.mix[1] += whole_size;
            if self.mix[0] + self.mix[1] > 8 << 20 {
                self.mix = [self.mix[0] / 2, self.mix[1] / 2];
            }
            self.stats[3] += whole_size;
            Some((code, u64::MAX))
        }
        /// Where a block of `size` bytes goes (its whole code, 16-byte aligned, from `*code_used` up) and, when its hot copy
        /// takes `hot` bytes (0: not split), that copy (`u64::MAX`: none). A new segment opens (`*code_used` moves to its code
        /// side) when this one's hot zone or its end is reached. `None`: the area (`code_bytes`) is full.
        /// Regions: the block lies in one region, after its head alias, and so does a segment ([`fill_at`], `cap`
        /// [`Control::region_cap`]): a block that would cross its region's end begins the next region's code, and a
        /// region's last bytes take whole blocks only, as the area's did.
        pub fn reserve(&mut self, code_used: &mut u64, code_bytes: u64, cap: u64, size: u64, hot: u64) -> Option<(u64, u64)> {
            self.reserve_split(code_used, code_bytes, cap, size, size, hot)
        }
    }
    /// Why the placement re-check of a pool entry refused ([`Control::pool_recheck`]).
    pub mod pool_recheck {
        /// The entry's link point is not an exit of its code as admitted ([`super::super::link_point`]).
        pub const LINK_POINT: usize = 0;
        /// The computed exit's word is not the dispatcher placeholder.
        pub const PLACEHOLDER: usize = 1;
        /// [`super::super::relocate_code`]: another half or page offset, or a non-canonical RIP or block end.
        pub const PLACE: usize = 2;
        /// A literal slot outside the code or a non-canonical new value.
        pub const LITERAL: usize = 3;
        /// A guest-RIP move relocate_move refuses (its form, value or word count) or outside the code.
        pub const MOVE: usize = 4;
        /// A link point no move rewrote, or one that is no link point after.
        pub const LINK: usize = 5;
        pub const COUNT: usize = 6;
        pub const NAMES: [&str; COUNT] = ["link_point", "placeholder", "place", "literal", "move", "link"];
    }
    /// [`Control::pool`].
    pub const POOL_OFF: u64 = 0;
    pub const POOL_ON: u64 = 1;
    /// Why a pool lookup served nothing ([`Control::pool_refused`]); each candidate entry counts once, a lookup that found no
    /// slot counts [`NO_SLOT`](pool_refusal::NO_SLOT) once.
    pub mod pool_refusal {
        /// No slot of any lead length had the key's tag.
        pub const NO_SLOT: usize = 0;
        /// An entry whose key is not the request's (a tag collision, or another context, half or page offset).
        pub const KEY: usize = 1;
        /// An entry whose prefix is not the guest's bytes now (or whose second page's walk failed).
        pub const BYTES: usize = 2;
        /// The entry was overwritten (below the ring's tail after the copy).
        pub const OVERWRITTEN: usize = 3;
        /// An instruction breakpoint is armed or the stop RIP or a host fence lies in the bytes the host would fetch.
        pub const FENCED: usize = 4;
        /// The re-check refused: the entry's link points, computed exit or relocations ([`super::super::relocate_code`]).
        pub const RECHECK: usize = 5;
        /// The copy decodes to no entry, or its header repeats another position, or its second page is not the block's.
        pub const MALFORMED: usize = 6;
        /// The pool's switch was off (the host's gating tripwire).
        pub const OFF: usize = 7;
        /// The cache was flushed meanwhile (pending invalidations taken at the lookup moved the generation). A write to the
        /// pages posted after their mark is not this: it is caught after the placement by `kept`'s check that the mark is
        /// still set.
        pub const STALE: usize = 8;
        pub const COUNT: usize = 9;
        pub const NAMES: [&str; COUNT] = [
            "no_slot",
            "key",
            "bytes",
            "overwritten",
            "fenced",
            "recheck",
            "malformed",
            "off",
            "stale",
        ];
    }
    /// [`Control::pages`].
    pub const PAGES_OFF: u64 = 0;
    pub const PAGES_ON: u64 = 1;
    pub const PAGES_CHECK: u64 = 2;
    pub const PAGES_CHECK_HALT: u64 = 3;
    /// Why the fast miss path declined a dispatcher miss ([`Control::fast_declined`]'s indices; the resident then serves it
    /// as it always did).
    pub mod fast_decline {
        /// A debug trap, TF or an armed breakpoint (DR7) is in play.
        pub const DEBUG: usize = 0;
        /// A MOV SS / STI shadow, a REP boundary, a plain step or a wanted stop (a boundary that owes work).
        pub const BOUNDARY: usize = 1;
        /// Posted invalidations, a flush or shadows request (`cache::pending` in the resident).
        pub const PENDING: usize = 2;
        /// An I/O window request this vCPU has not acknowledged.
        pub const IO: usize = 3;
        /// A LAPIC expiry due or a reinjection backlog.
        pub const LAPIC: usize = 4;
        /// An event this boundary may take.
        pub const EVENT: usize = 5;
        /// An uncached (UC) shadow awaiting its end-of-instruction barrier.
        pub const UNCACHED: usize = 6;
        /// A test mode (`pic_test`) or a study build that counts every miss.
        pub const STUDY: usize = 7;
        /// No block for the target (it needs a translation), or none current whose page records say it is mapped.
        pub const NO_BLOCK: usize = 8;
        /// A block of the target not current whose pages the page record does not all hold (a walk is owed).
        pub const UNKNOWN: usize = 9;
        /// The target is a kept system-instruction decode (the full path executes it).
        pub const SYSTEM: usize = 10;
        /// The target is the single-instruction step block.
        pub const STEP: usize = 11;
        pub const COUNT: usize = 12;
        pub const NAMES: [&str; COUNT] = [
            "debug", "boundary", "pending", "io", "lapic", "event", "uncached", "study", "no_block", "unknown", "system", "step",
        ];
    }
    /// [`Control::l1_counts`] (`perf` builds only: one increment per replacement): `fill_l1` replaced a way whose RIP
    /// differs from the filled RIP in bits 14:0: a conflict of the hashed index ([`l1_set_of`]) that the plain 15-bit
    /// index (RIP bits 14:0) did not have. Read from the victim's tag, a line the fill writes anyway.
    pub const L1_NEW_CONFLICT: usize = 6;
    pub const L1_COUNTS: usize = 7;
    pub const PIC_TEST_AND: u64 = 1;
    pub const PIC_TEST_STR: u64 = 2;
    pub const PIC_TEST_BODY: u64 = 3;
    pub const PIC_TEST_SVC: u64 = 4;
    pub const PIC_TEST_FORGE: u64 = 5;
    pub const PIC_FORGES: u64 = 4;
    /// [`Control::trip`]'s entries.
    pub const TRIP_ENTRIES: usize = 8;
    /// As [`PIC_TEST_FORGE`], the slot's bit 47 flipped (a non-canonical base).
    pub const PIC_TEST_FORGE_NONCANONICAL: u64 = 6;
    /// As [`PIC_TEST_FORGE`], bits 47-63 flipped (a base in the other half).
    pub const PIC_TEST_FORGE_HALF: u64 = 7;
    /// [`Control::pic`].
    pub const PIC_OFF: u64 = 0;
    pub const PIC_USER: u64 = 1;
    pub const PIC_ALL: u64 = 2;
    pub const PIC_USER64: u64 = 3;
    /// PIC study stage 3: whether templates of `context` are shared under [`Control::pic`] `pic`: user code, or every
    /// privilege level; 32-bit code too (fexc's one move form there, [`super::guest_rip_move32`], is rewritten to the
    /// 32-bit form of [`crate::pic::form`], whose adds wrap at 4 GiB as fexc's values do), except under [`PIC_USER64`].
    pub fn shares(pic: u64, context: u64) -> bool {
        match pic {
            PIC_USER => context & 3 == 3,
            PIC_USER64 => context & 3 == 3 && !super::context_bits32(context),
            PIC_ALL => true,
            _ => false,
        }
    }
    pub const CLAIMED_PAGES: usize = 8;
    impl Control {
        #[inline(always)]
        fn system_slot(&self, va: u64) -> usize {
            ((va >> 12 ^ va >> 21) as usize) & (self.system_tlb.len() - 1)
        }
        #[inline(always)]
        pub fn system_translation(&self, va: u64, write: bool) -> Option<u64> {
            let [tag, frame] = self.system_tlb[self.system_slot(va)];
            let required = if write { 2 } else { 1 };
            ((tag ^ va) >> 12 == 0 && tag & required != 0).then_some(frame | (va & 4095))
        }
        /// Only a successful supervisor write walk proves both write access and D set.
        #[inline(always)]
        pub fn remember_system_page(&mut self, va: u64, gpa: u64, write: bool) {
            let slot = self.system_slot(va);
            self.system_tlb[slot] = [(va & !4095) | if write { 3 } else { 1 }, gpa & !4095];
        }
        pub fn invalidate_system_page(&mut self, address: u64) {
            // A cached 4 KiB slice may have come from a 2 MiB leaf.
            for entry in &mut self.system_tlb {
                if (entry[0] ^ address) >> 21 == 0 {
                    entry[0] = 0;
                }
            }
        }
        pub fn invalidate_system_tlb(&mut self) {
            self.system_tlb.fill([0; 2]);
        }
        #[inline(always)]
        pub fn record_sys_fast_decline(&mut self, reason: super::perf::SysFastDecline) {
            self.sys_fast_declined[reason as usize] += 1;
        }
        /// The device page `page` is in [`Control::claimed_pages`].
        pub fn claimed(&self, page: u64) -> bool {
            page != 0 && self.claimed_pages.contains(&page)
        }
        /// Remember a claimed device page, replacing the oldest entry.
        pub fn remember_claim(&mut self, page: u64) {
            self.claimed_pages[self.claimed_next as usize % CLAIMED_PAGES] = page;
            self.claimed_next = self.claimed_next.wrapping_add(1);
        }
    }
    #[cfg(test)]
    #[test]
    fn system_tlb_tracks_write_walks_and_invalidates_large_leaf_slices() {
        // SAFETY: Control is plain integers, zeroed at prepare.
        let mut c: Control = unsafe { core::mem::zeroed() };
        assert_eq!(c.system_translation(0, false), None);
        c.remember_system_page(5, 0x4005, false);
        assert_eq!(c.system_translation(32, false), Some(0x4020));
        assert_eq!(c.system_translation(32, true), None);
        c.remember_system_page(0, 0, true);
        c.remember_system_page(0x1000, 0xa000, false);
        c.remember_system_page(0xffff_ffff_ffff_c000, 0xb000, false);
        assert_eq!(c.system_translation(1, true), Some(1));
        assert_eq!(c.system_translation(2, false), Some(2));
        assert_eq!(c.system_translation(0x8000, false), None);
        c.invalidate_system_page(0x1f_f000);
        assert_eq!(c.system_translation(0, false), None);
        assert_eq!(c.system_translation(0x1000, false), None);
        assert_eq!(c.system_translation(0xffff_ffff_ffff_cfff, false), Some(0xbfff));
        c.invalidate_system_tlb();
        assert_eq!(c.system_translation(0xffff_ffff_ffff_cfff, false), None);
    }
    #[cfg(test)]
    #[test]
    fn claimed_pages_hit_miss_and_replace_round_robin() {
        // SAFETY: Control is plain integers (the host zeroes it at prepare).
        let mut c: Control = unsafe { core::mem::zeroed() };
        assert!(
            !c.claimed(0xf000_0000) && !c.claimed(0),
            "empty table misses, page 0 never claimed"
        );
        c.remember_claim(0xf000_0000);
        assert!(c.claimed(0xf000_0000) && !c.claimed(0xf000_1000));
        for k in 1..=CLAIMED_PAGES as u64 {
            c.remember_claim(0xf000_0000 + k * 4096);
        }
        assert!(!c.claimed(0xf000_0000), "the oldest is replaced");
        assert!((1..=CLAIMED_PAGES as u64).all(|k| c.claimed(0xf000_0000 + k * 4096)));
    }
    pub const PC_HINTS: usize = 2048;
    /// [`Control::reuse`].
    pub const REUSE_OFF: u64 = 0;
    pub const REUSE_ON: u64 = 1;
    pub const REUSE_CHECK: u64 = 2;
    /// A block placed in the cache: its record in the metadata arena (at the offset `INDEX` lists), its access sites
    /// ([`crate::code_object::Site`]) right after it.
    #[repr(C, align(16))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Block {
        pub rip: u64,
        /// [`super::Cpu::code_context`] it was translated under (K1: not CR3; the source pages below say which bytes).
        pub context: u64,
        /// Guest-physical source pages (`u64::MAX` = unused).
        pub source_gpa: [u64; 2],
        /// Offset of the FEX block (its 4-byte `JITCodeHeader` first) in the code area (the step block's: [`SLOT`]), and
        /// its size.
        pub code: u32,
        pub code_size: u32,
        pub sites_count: u32,
        pub guest_bytes: u32,
        /// The vCPU that placed it (in its own chunk: the per-chunk PC ownership, `store::ChunkTable::owner`).
        pub owner: u32,
        /// [`DEAD`], [`STEP`].
        pub flags: u32,
        /// Native offset of its computed exit's `b` to the dispatcher (0: none).
        pub dispatch_exit: u32,
        /// Bit i: link point i is the self-exit of the REP string instruction that ends the block (X2, the host's
        /// [`super::State::rep_exits`]): a stop there is between two iterations, with some elements done.
        pub rep_exits: u32,
        /// Its literal exits as admitted (`offset` 0 = unused).
        pub links: [super::LinkPoint; super::MAX_LINK_POINTS],
        /// PIC study stage 3: an [`INSTANCE`]'s translation (`record_id`), whose code it runs; 0 otherwise.
        pub shared: u32,
        /// Hot/cold layout: when `hot_size` is not 0, a copy of its words
        /// `[ENTRY_OFFSET, hot_size)` at code-area offset `hot + ENTRY_OFFSET` (branches out of them re-encoded to the code
        /// at `code`), then one trampoline word standing for its word at `hot_size` (its first exit), is where it is entered.
        /// `hot` is the code area's hot fill point at its placement otherwise (records stay in hot address order).
        pub hot: u32,
        pub hot_size: u32,
        /// Hot/cold, a split block: the code-area offset its words' offsets are from in its hot copy ([`Block::hot_body`]),
        /// and per link point the trampoline its links patch (0: none, its own word).
        pub hot_body: u32,
        pub patch: [u32; super::MAX_LINK_POINTS],
        /// S1 R7 readiness/lifecycle word accessed via `AtomicU32::from_ptr` ([`BLOCK_UNREADY`], [`BLOCK_READY`], [`BLOCK_DEAD`]).
        pub state: u32,
        /// `PAGE_GENS` values sampled before guest bytes were read for `source_gpa[0]` and `source_gpa[1]`.
        pub page_generations: [u32; 2],
        /// U2 (D11): 1 when its code was compiled for one x87 stack top and tag byte ([`super::State::x87_guess`]: it has
        /// an `X87GUESS` site, whose test fires under any other); 0: right under any x87 state. A vCPU on which that
        /// test fired at its RIP ([`Control::x87_varied`]) never uses it again: it places a copy without a guess, and both
        /// stay in the L2 under one key.
        pub spec: u32,
        /// Stage 2 Variant C (`REGION`): lowest guest page offset (`0..4096`) covered by the region; 0 otherwise.
        pub span_lo: u16,
        /// Stage 2 Variant C (`REGION`): count of [`crate::code_object::RegionStop`] entries stored right after `Site[]`
        /// (mutually exclusive with `RELOCATABLE` `Reloc[]`); 0 otherwise.
        pub region_stops: u16,
        /// U3: the counter read after its code's synchronization completed (shared-code plan section 4): a direct link
        /// into it is written only when every other vCPU's `synced` is beyond it.
        pub stamp: u64,
        /// U2: the vCPUs (bits) other than its placer that have adopted it (an `AtomicU64`, set once a vCPU): what tells a
        /// first adoption, a host or pool request saved, from a later L1 refill of the same block.
        pub adopters: u64,
        /// Hot/cold, a split block: bit `i` (`0..MAX_LINK_POINTS + 1`) is set when exit `i` of [`Block::exits`]
        /// (with `e[i] > hot_size`) has a pre-body trampoline in the hot zone (directly targeted by a branch in
        /// `[ENTRY_OFFSET, hot_size)`).
        pub tramp_mask: u16,
        pub _pad_tramp: [u8; 6],
    }
    pub const BLOCK_UNREADY: u32 = 0;
    pub const BLOCK_READY: u32 = 1 << 0;
    pub const BLOCK_DEAD: u32 = 1 << 1;
    pub const BLOCK_UNSHAREABLE: u32 = 1 << 2;
    /// Live guard stub whose miss branch (`b GUARD_MISS`) has been redirected to its context's
    /// dispatcher slot after observing a wrong-frame or incompatible-walk miss on a still-live
    /// block. `fill_l1` never inserts a guard-stub entry for a block with this bit set (it fills
    /// a listed body entry instead) so `dispatch_slot -> stub -> dispatch_slot` cannot loop.
    pub const BLOCK_GUARD_CHECKED: u32 = 1 << 3;
    const _: () = assert!(
        (BLOCK_READY & BLOCK_DEAD) == 0
            && ((BLOCK_READY | BLOCK_DEAD) & BLOCK_UNSHAREABLE) == 0
            && ((BLOCK_READY | BLOCK_DEAD | BLOCK_UNSHAREABLE) & BLOCK_GUARD_CHECKED) == 0
    );
    /// `Block::flags`: invalidated (a source page was written): out of L1 and L2, no link into or out of it, never run
    /// again; its space is reclaimed at the next flush.
    pub const DEAD: u32 = 1;
    /// The tail's record ([`TAIL_RECORD`], shared-code plan section 5): a copy of a block's record with its code in
    /// [`TAIL`], no hot copy, no guard stub and no relocations; never in the index, L1 or L2, never linked.
    pub const TAIL_FLAG: u32 = 1 << 25;
    /// The uncached single-step block, in the slot [`SLOT`] (not in `INDEX`, L1 or L2; never linked; no source page marked).
    pub const STEP: u32 = 2;
    /// K2: a system instruction's decode ([`super::System`], the host's, kept right after the record where a block's sites
    /// are): no code (`code_size` 0, `code` the code area's fill point when placed), never in L1, never entered or linked;
    /// in L2 and invalidated exactly as a block of the same source pages and guest bytes.
    pub const SYSTEM: u32 = 4;
    /// Walk/lookup-only leaf flags (never stored in [`Block::flags`]): effective global (masked by `CR4.PGE`), 2 MiB
    /// leaf, and whether `CR4.PGE` was enabled during the walk.
    pub const WALK_GLOBAL: u32 = 8;
    pub const WALK_LARGE: u32 = 32;
    pub const WALK_PGE: u32 = 64;
    /// Retired per-block flags (`WALK_GLOBAL` = 8, former `INBOUND` = 16, `WALK_LARGE` = 32, former `OFF0`/`OFF1` = 8192/16384):
    /// always zero in `Block::flags`.
    pub const BLOCK_UNUSED_FLAGS: u32 = WALK_GLOBAL | 16 | WALK_LARGE | 8192 | 16384;
    /// A fetch walk's leaf flag, never a block's (DEAD's value; the resident's `leaves` drops it from a translation's flags):
    /// the leaf's D bit, in [`Control::fetched`] and the page record (`crate::page_study::DIRTY`) next to [`WALK_GLOBAL`] and
    /// [`WALK_LARGE`]. The page was written through this mapping since its leaf was made: run-time-generated code (a JIT
    /// writes its pages before running them; file-backed code, mapped by read faults, keeps D clear), which the host keeps
    /// out of the persistent cache. Only that decision reads it: a wrong guess costs time, never a result. A record keeps
    /// the D its walk saw, as a TLB entry does, so the page record's check mode does not compare it. Edge cases where D
    /// says nothing about how the code was made: a writable shared file mapping the guest wrote, and kernels with user
    /// shadow stacks, whose non-writable pages carry D (Linux moves a non-writable page's D to its software SavedDirty
    /// bit); neither is code a run makes again.
    pub const LEAF_DIRTY: u32 = 1;
    /// Perf chunk 10: the block may be copied to another RIP of its half and page offset (the host's template rule, kept
    /// for its copies): its packed relocations ([`crate::execution::RELOC_MOVE`]) follow its sites, as many as its flags
    /// hold at [`RELOCS_SHIFT`].
    pub const RELOCATABLE: u32 = 128;
    /// Perf chunk 25: its first instruction is a translated STI (the host's [`super::State::sti_first`]; kept by its
    /// copies): where its slow path would exit to its own start the resident runs the STI itself, and that exit (a link
    /// from the block to itself) is never linked.
    pub const STI_FIRST: u32 = 256;
    /// PIC study: the block's code is position-independent ([`crate::pic`]): a shared translation (stage 3: a template
    /// rewritten the first time its code was needed at a second address, [`TRANSLATION`]). Its code is placed
    /// [`PIC_LEAD`] bytes past a 64-byte boundary, the full entry's `and` in the word before `code` and its `str` in the
    /// code header's word ([`Block::full_entry`]); its link points' first words are the rewritten moves' `ldr x0`.
    pub const PIC: u32 = 512;
    /// PIC study stage 3: a template found, the first time a second address needed its code, to have no
    /// position-independent form ([`crate::pic::eligible`]) or a global mapping: never shared, copied instead (copies
    /// keep the bit).
    pub const UNSHAREABLE: u32 = 1024;
    /// PIC study stage 3: a shared translation: code and record of a [`PIC`] template, run at every address an
    /// [`INSTANCE`] names; never in L2 or on the linear chains (only its instances are current anywhere), on its frames'
    /// chains (a write kills it with its instances); the hint table names it.
    pub const TRANSLATION: u32 = 2048;
    /// [`Control::reuse`] / [`Block::shared`] instance records.
    pub const INSTANCE: u32 = 4096;
    /// M2 Part 2: the boot-time interpreter's record of an instruction (its `natemu_abi::interp::Insn` right after the
    /// record), keyed by its linear address and an [`super::interpreted_key`], validated by its bytes at every execution
    /// instead of by write-watching: no source page (on no page chain, no code-write mark), currency never looked at.
    /// Always with [`SYSTEM`] (no code, never in L1, never entered or linked). No code context equals its key (bit 63,
    /// [`super::INTERPRETED_CONTEXT`]): the resident's lookups in translatable state never find one, and the interpreter's
    /// own (the runtime's `cache::interpreted_at`) finds only these.
    pub const INTERPRETED: u32 = 32768;
    /// Frame-keyed plan 8.2 / U6 / MODE 72: a single-page block (lower-half user, non-global upper-half supervisor,
    /// global upper-half supervisor with [`GUARDED_GLOBAL`], or lower-half `PIC` translation) placed with a guard stub
    /// [`Block::guard_lead`] bytes before its code ([`Block::guard_entry`]): links from other pages and non-global L1
    /// entries enter there, and it enters the block only if [`CTLB`] (or [`GTLB`] when [`GUARDED_GLOBAL`] is set) holds
    /// the block's page, frame, and generation, so they outlive CR3 loads. (Bits 16-23 hold the relocations' count,
    /// [`RELOCS_SHIFT`].)
    pub const GUARDED: u32 = 1 << 24;
    /// Block compiled synchronously by the EL1 Tier-0 template compiler (diagnostic/stats flag).
    pub const TIER0: u32 = 1 << 26;
    /// Set alongside [`GUARDED`] when an upper-half supervisor block's guard stub checks [`GTLB`] (global page);
    /// clear when a [`GUARDED`] block's stub checks per-slot [`CTLB`] (lower-half user or non-global upper-half supervisor).
    pub const GUARDED_GLOBAL: u32 = 1 << 27;
    /// Variant C single-page multiblock region (`RegionStop[]` follows `Site[]`; may carry `RELOCATABLE`, `TRANSLATION`, and `PIC`, with `Reloc[]` after `RegionStop[]`).
    pub const REGION: u32 = 1 << 29;
    const _: () = assert!(
        TAIL_FLAG & (GUARDED | TIER0 | GUARDED_GLOBAL | REGION | (MAX_RELOCS << RELOCS_SHIFT) | 0xffff) == 0
            && GUARDED_GLOBAL & (GUARDED | TAIL_FLAG | TIER0 | REGION | (MAX_RELOCS << RELOCS_SHIFT) | 0xffff) == 0
            && REGION & (GUARDED | TAIL_FLAG | TIER0 | GUARDED_GLOBAL | (MAX_RELOCS << RELOCS_SHIFT) | 0xffff) == 0
    );
    /// The guard stub's bytes (12 words), before a [`GUARDED`] block's code, keeping it 16-byte aligned.
    pub const GUARD_LEAD: u32 = 64;
    /// Bytes before a position-independent block's `code`: three words left zero (`udf`) and the `and`, keeping FEX's
    /// code 16-byte aligned as placed blocks are (its literal slots; x86 AC runs generated code with SCTLR_EL1.A): the
    /// design's 16-byte shift of FEX's body.
    pub const PIC_LEAD: u32 = 16;
    pub const RELOCS_SHIFT: u32 = 16;
    pub const MAX_RELOCS: u32 = 0xff;
    impl Block {
        /// Its `JITCodeHeader` in an executable code base (`base` is private `CODE_VA` or `store::CODE_VA`).
        pub fn code_va_at(&self, base: u64) -> u64 {
            base + u64::from(self.code)
        }
        /// Its `JITCodeHeader` in the private executable alias.
        pub fn code_va(&self) -> u64 {
            self.code_va_at(CODE_VA)
        }
        /// Its body entry in executable code base `base`.
        pub fn entry_at(&self, base: u64) -> u64 {
            if self.hot_size != 0 {
                base + self.hot_body() + u64::from(super::ENTRY_OFFSET)
            } else {
                self.code_va_at(base) + u64::from(super::ENTRY_OFFSET)
            }
        }
        /// Its body entry: after the code header (a [`PIC`] block: after its full entry's two words, the page base
        /// already in the guest-state page).
        pub fn entry(&self) -> u64 {
            self.entry_at(CODE_VA)
        }
        /// Where an entry with x0 = its RIP enters in executable code base `base`.
        pub fn full_entry_at(&self, base: u64) -> u64 {
            if self.flags & PIC != 0 {
                if self.hot_size != 0 {
                    base + self.hot_body() - 4
                } else {
                    self.code_va_at(base) - 4
                }
            } else if self.flags & GUARDED != 0 {
                self.guard_entry_at(base)
            } else {
                self.entry_at(base)
            }
        }
        /// Where a [`PIC`] block's `STORE_BASE` (`str x0, [x28, #PAGE_BASE]`) sits in executable code base `base`
        /// (`hot_body` when split, else `code`); equals `code_va_at(base)` for non-PIC blocks.
        pub fn store_base_at(&self, base: u64) -> u64 {
            if self.flags & PIC != 0 && self.hot_size != 0 {
                base + self.hot_body()
            } else {
                self.code_va_at(base)
            }
        }
        /// Where an entry with x0 = its RIP enters (an L1 entry, an `svc`-word link): a [`PIC`] block's `and x0, x0,
        /// #!0xfff` (then `str x0, [x28, #PAGE_BASE]`, then the body); otherwise [`Block::entry`].
        pub fn full_entry(&self) -> u64 {
            self.full_entry_at(CODE_VA)
        }
        /// Code-area offset of the block's placed cold region start: `code + hot_size` for a split (deduplicated) block
        /// whose `[0, hot_size)` lives only in the hot zone, or `code` for an unsplit block.
        pub fn cold_start(&self) -> u32 {
            if self.hot_size != 0 { self.code + self.hot_size } else { self.code }
        }
        /// Frame-keyed plan 8.2: a [`GUARDED`] block's guard stub in executable code base `base`.
        pub fn guard_entry_at(&self, base: u64) -> u64 {
            base + u64::from(self.cold_start()) - u64::from(self.guard_lead())
        }
        /// U6: the bytes from a [`GUARDED`] block's stub to its cold code start: [`GUARD_LEAD`], plus [`PIC_LEAD`] for
        /// unsplit [`PIC`] translations (split [`PIC`] blocks place `AND_PAGE`/`STORE_BASE` in the hot zone).
        pub fn guard_lead(&self) -> u32 {
            GUARD_LEAD + if self.flags & PIC != 0 && self.hot_size == 0 { PIC_LEAD } else { 0 }
        }
        /// U6: the stub's word whose `adr` names it at a miss ([`GUARD_MISS_ADR`], [`GUARD_MISS_ADR_PIC`]).
        pub fn guard_miss_adr(&self) -> u64 {
            if self.flags & PIC != 0 { GUARD_MISS_ADR_PIC } else { GUARD_MISS_ADR }
        }
        /// U6: its stub's words as its record makes them ([`guard_words`], [`guard_words_pic`]), for the guest-state
        /// alias `guest_state_va`.
        pub fn guard_stub(&self, guest_state_va: u64) -> [u32; 16] {
            let at = self.guard_entry_at(0);
            if self.flags & PIC != 0 {
                let target = if self.hot_size != 0 {
                    self.hot_body() - 4
                } else {
                    self.code as u64 - 4
                };
                guard_words_pic(at, target, self.source_gpa[0], self.page_generations[0], guest_state_va)
            } else {
                guard_words(
                    at,
                    self.entry() - CODE_VA,
                    self.rip,
                    self.source_gpa[0],
                    self.page_generations[0],
                    guest_state_va,
                    self.flags & GUARDED_GLOBAL != 0,
                )
            }
        }
        /// Frame-keyed plan 8.2: a [`GUARDED`] block's guard stub, the [`GUARD_LEAD`] bytes before its code: where links
        /// from other pages and its L1 entries enter it.
        pub fn guard_entry(&self) -> u64 {
            self.guard_entry_at(CODE_VA)
        }
        /// Hot/cold: its exit words ([`super::exit_offsets`]); `hot_size` is its body's end ([`super::body_end`]).
        pub fn exits(&self) -> ([u32; super::MAX_LINK_POINTS + 1], usize) {
            super::exit_offsets(&self.links, self.dispatch_exit)
        }
        /// Hot/cold, a split block: the code-area offset its words' offsets are from in its hot copy. The trampolines of its
        /// hot-referenced exits after `hot_size` come first (`hot + 4 * slot`), then its words `[ENTRY_OFFSET, hot_size)`,
        /// then the exit trampoline at `hot_size` if one stands there (`hot_body + hot_size`).
        pub fn hot_body(&self) -> u64 {
            u64::from(self.hot_body)
        }
        /// The value [`Block::hot_body`] holds for a block split at `hot_size` with its hot copy at `hot`.
        /// Aligns the hot entry PC (`hot_body + ENTRY_OFFSET`) to an 8-byte boundary (0 or 4 bytes of padding).
        pub fn hot_body_for(&self) -> u32 {
            let (e, n) = self.exits();
            let pic_pad = if self.flags & PIC != 0 { 8 } else { 0 };
            let pre = (0..n)
                .filter(|&i| e[i] > self.hot_size && (self.tramp_mask >> i) & 1 != 0)
                .count() as u32;
            let base = self.hot + 4 * pre + pic_pad;
            if (base + super::ENTRY_OFFSET) & 7 != 0 { base + 4 } else { base }
        }
        /// Code-area offset of the last word occupied by a split block's hot copy (`hot_body + hot_size` when an exit
        /// trampoline stands at `hot_size`, else `hot_body + hot_size - 4`).
        pub fn hot_end(&self) -> u64 {
            if self.hot_size == 0 {
                return u64::from(self.hot);
            }
            let (e, n) = self.exits();
            let h = u64::from(self.hot_size);
            if e[..n].contains(&self.hot_size) {
                self.hot_body() + h
            } else {
                self.hot_body() + h - 4
            }
        }
        /// Code-area offset `x` lies inside `self`'s hot copy (pre-body trampolines, PIC prologue/NOP, body, tail trampoline).
        pub fn in_hot(&self, x: u64) -> bool {
            self.hot_size != 0 && u64::from(self.hot) + 4 <= x && x <= self.hot_end()
        }
        /// Hot/cold, a split block: each exit word's code-area offset and its trampoline's: in place for an exit at or
        /// before `hot_size` (`hot_body + offset`), or a pre-body slot (`hot + 4 * slot`) for exits `> hot_size` whose
        /// bit is set in [`Block::tramp_mask`].
        pub fn trampolines(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
            let (e, n) = self.exits();
            let (code, hot, body, h, mask) = (
                u64::from(self.code),
                u64::from(self.hot),
                self.hot_body(),
                self.hot_size,
                self.tramp_mask,
            );
            let mut slot = 0u64;
            (0..if h != 0 { n } else { 0 }).filter_map(move |i| {
                if e[i] <= h {
                    Some((code + u64::from(e[i]), body + u64::from(e[i])))
                } else if (mask >> i) & 1 != 0 {
                    slot += 1;
                    Some((code + u64::from(e[i]), hot + 4 * slot))
                } else {
                    None
                }
            })
        }
        /// Split-check plan step A: the hot copy's word (a code-area offset) standing for code offset `o` of a split block:
        /// its body's copy for ENTRY_OFFSET <= o < `hot_size`, or at `hot_size` the first exit's trampoline when it stands
        /// there in place (a store that is the last word before that exit resumes at it). `None`: not split, or no hot word
        /// stands for `o`. The one rule for the resident's rewrite and resume, its admitted form and the host's audit.
        pub fn hot_word(&self, o: u64) -> Option<u64> {
            let (h, body) = (u64::from(self.hot_size), self.hot_body());
            if h == 0 || o < u64::from(super::ENTRY_OFFSET) || o > h {
                return None;
            }
            (o < h || self.trampolines().any(|(e, at)| e == u64::from(self.code) + h && at == body + h)).then_some(body + o)
        }
        /// Code-area offset where execution should resume for logical native offset `o`: its hot word when `o` lives in
        /// the hot copy, else `code + o` in the cold region.
        pub fn resume_offset(&self, o: u64) -> u64 {
            self.hot_word(o).unwrap_or_else(|| u64::from(self.code) + o)
        }
        /// Reconstructs the logical code word at native offset `o` (`0 <= o < self.code_size`), reading placed code-area
        /// words via `raw`. For split (deduplicated) blocks, words in `[ENTRY_OFFSET, hot_size)` are read from the hot
        /// copy and unmapped back to logical offsets, and offset `0` is reconstructed from `flags`/`code_size`.
        pub fn logical_word(&self, o: u64, raw: impl Fn(u64) -> u32) -> u32 {
            if self.hot_size == 0 || o >= u64::from(self.hot_size) {
                return raw(u64::from(self.code) + o);
            }
            if o == 0 {
                return if self.flags & PIC != 0 {
                    crate::pic::STORE_BASE
                } else if self.flags & TIER0 != 0 {
                    0
                } else {
                    self.code_size
                };
            }
            let body = self.hot_body();
            let code = u64::from(self.code);
            let h = u64::from(self.hot_size);
            let hw = raw(body + o);
            let unmap = |t: u64| {
                if let Some((e, _)) = self.trampolines().find(|&(_, at)| at == t) {
                    e
                } else if t >= body + u64::from(super::ENTRY_OFFSET) && t <= body + h {
                    code + (t - body)
                } else {
                    t
                }
            };
            super::moved_word(hw, body + o, code + o, unmap).unwrap_or(hw)
        }
        /// Split-check plan step A: the code-area offset a probing split stub's `adr x0` target `t` (a code-area offset)
        /// stands for: a hot word [`Block::hot_word`] gives maps back to its code word, code + (t - hot_body); any other
        /// target is itself.
        pub fn probe_return_admitted(&self, t: u64) -> u64 {
            let body = self.hot_body();
            if t >= body && self.hot_word(t - body) == Some(t) { u64::from(self.code) + (t - body) } else { t }
        }
        /// Hot/cold: the code-area offset of the word a link at native offset `offset` patches (and a stop arms): a split
        /// block's exit word's trampoline (its code's word then stays as admitted), else the word itself.
        pub fn link_at(&self, offset: u32) -> u64 {
            let at = u64::from(self.code) + u64::from(offset);
            if self.hot_size == 0 {
                return at;
            }
            match self.links.iter().position(|p| p.offset != 0 && p.offset == offset) {
                Some(k) if self.patch[k] != 0 => u64::from(self.patch[k]),
                _ => self.trampolines().find(|&(e, _)| e == at).map_or(at, |(_, t)| t),
            }
        }
        /// Hot/cold: the word at [`Block::link_at`] of link point `p` as admitted: its first word, or (a trampoline) `b` to it.
        pub fn admitted_at(&self, p: &super::LinkPoint) -> u32 {
            let (at, own) = (self.link_at(p.offset), u64::from(self.code) + u64::from(p.offset));
            if at == own { p.word } else { 0x1400_0000 | (own.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff }
        }
        /// The code-area offset of its first placed cold word (`guard_entry` if [`GUARDED`], `AND_PAGE` if unsplit [`PIC`],
        /// else [`Block::cold_start`]). Strictly monotonic in placement order inside a chunk.
        pub fn start(&self) -> u32 {
            self.cold_start()
                - if self.flags & GUARDED != 0 {
                    self.guard_lead()
                } else if self.flags & PIC != 0 && self.hot_size == 0 {
                    4
                } else {
                    0
                }
        }
        /// Link point `offset` (a native offset in the block, 0 = none) is the self-exit of the REP string instruction
        /// that ends the block (X2, [`Block::rep_exits`]).
        pub fn rep_exit(&self, offset: u64) -> bool {
            self.links.iter().enumerate().any(|(k, p)| {
                self.rep_exits >> k & 1 != 0 && p.offset != 0 && u64::from(p.offset) == offset
            })
        }
        /// The block starts with a REP string instruction (X2): one of its self-exits goes to its own RIP.
        pub fn starts_with_rep(&self) -> bool {
            self.links
                .iter()
                .enumerate()
                .any(|(k, p)| self.rep_exits >> k & 1 != 0 && p.offset != 0 && p.target == self.rip)
        }
    }
    /// Invalidation requests to one vCPU, drained at each of its resident entries. Producers only set bits (atomic
    /// OR), the page's `stale` bit, then its word's `summary` bit, before `pending`; the consumer swaps `pending` to 0, then
    /// each `summary` word and the `stale` words it names, so no entry is lost, nothing overflows and a drain visits only
    /// the words posted to (M1).
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Record {
        /// [`PAGES`], [`FLUSH`], [`SHADOWS`], [`DROPS`].
        pub pending: u64,
        /// docs/writable-drop.md: pages whose writable shadows peers ask this vCPU to drop ([`DROPS`]): guest page number
        /// + 1 (0: free). A peer claims a free slot by compare-and-swap; this vCPU empties a slot (compare-and-swap) once it
        /// holds no writable shadow of the page (a targeted drop or a full reset).
        pub drops: [u64; DROP_SLOTS],
        /// Bit i % 64 of word i / 64: `stale` word i may be nonzero.
        pub summary: [u64; super::MAX_GUEST_PAGES / 64 / 64],
        /// Guest-physical pages whose translations are stale (bit p % 64 of word p / 64).
        pub stale: [u64; super::MAX_GUEST_PAGES / 64],
    }
    /// `Record::pending`: `stale` lists pages; drop the whole cache; reset all shadows (and writable bits).
    pub const PAGES: u64 = 1;
    pub const FLUSH: u64 = 2;
    pub const SHADOWS: u64 = 4;
    /// `Record::drops` holds pages to drop writable shadows of.
    pub const DROPS: u64 = 8;
    pub const HV_TLB: u64 = 16;
    pub const DROP_SLOTS: usize = 8;
    /// One vCPU's pending asynchronous x86 events (X2), shared: producers (peers' local APICs, X3; the host's event
    /// sources) set bits with an atomic OR and then ring the vCPU's doorbell; its resident takes them at precise stops
    /// and resident entries (an atomic AND of the bit it accepts). `vectors` is the local APIC's IRR (X3: delivered by
    /// its priority rules, [`crate::lapic::deliverable`]).
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Events {
        /// The IRR: pending interrupt vectors (bit v % 64 of word v / 64).
        pub vectors: [u64; 4],
        /// The pending word ([`pending`]): an NMI pending (one bit: NMIs posted while one is pending merge, SDM Vol.3 7.7.2 /
        /// M64) and, M2 Part 2, an INIT pending, the wait-for-SIPI state and a latched SIPI with its vector, so that the
        /// no-event test at every boundary stays one load and every INIT and SIPI decision is one atomic update.
        pub pending: u64,
        /// 1: the host ends the vCPU's run if it is halted with no event it can take ([`crate::execution::stop::HALTED`]),
        /// or waiting for a SIPI ([`crate::execution::stop::WAIT_FOR_SIPI`]).
        pub end: u64,
        /// While the vCPU is halted (HLT, parked in `wfi` in the VM; the host's watchdog treats it as idle), or waits on the
        /// ACPI mailbox or for a SIPI: bits 7:0 are 1, or 2 when its own LAPIC timer can interrupt it (X3: it wakes
        /// itself; HLT only); bits 63:8 hold the `posts` count it read before it last found no event to take
        /// ([`HALTED_SEEN_SHIFT`]). 0 while it runs.
        pub halted: u64,
        /// X3: what senders match an IPI's destination against, written by the owner only ([`crate::lapic::published`]).
        pub apic: u64,
        /// X3: events posted to this vCPU so far (every sender adds 1 after setting its bit, before ringing). A halted vCPU
        /// whose `halted` carries the current count has looked at every event posted to it: with the state 1, nothing
        /// can wake it but a new post (the host's rule for ending halted vCPUs).
        pub posts: u64,
        /// L4a: the TMR (SDM Vol.3 11.8.4): the trigger mode of each vector as last accepted into the IRR, written by the
        /// sender with the IRR bit (set for a level-triggered interrupt, cleared for an edge one, before the IRR bit).
        pub tmr: [u64; 4],
        /// L4a: the level of the LINT0 input (1: the 8259's INT output is asserted), kept current by the host's chipset;
        /// the resident applies its LVT LINT0 entry (ExtINT: the vector from the PIC's INTA cycle, `REQUEST_IRQ`).
        pub lint0: u64,
        /// Perf chunk 14: the CNTVCT of the first post since a `perf` resident cleared it as it parked (senders set it only
        /// while 0; the wake latency of [`crate::execution::perf::Wakes`]). No semantics: nothing but the accounting reads it.
        pub rung: u64,
    }
    /// `Events::halted`: the shift of the `posts` count the vCPU had seen.
    pub const HALTED_SEEN_SHIFT: u32 = 8;
    /// [`Events::pending`]'s bits (M2 Part 2: INIT and SIPI, boot-interpreter plan section 6; the protocol is natemu's in
    /// `tools/models/initsipi_model.py`, its updates [`crate::lapic::startup`]'s, each one atomic read-modify-write).
    /// On a running vCPU the word is 0, [`NMI`](pending::NMI), or holds [`INIT`](pending::INIT) (with a latched SIPI
    /// perhaps): [`WAIT`](pending::WAIT) is set only while it waits for a SIPI, and [`SIPI`](pending::SIPI) only with INIT
    /// or WAIT.
    pub mod pending {
        /// N: an NMI is pending (senders and the host's NMI input set it; the resident clears it as it takes the NMI;
        /// an INIT discards it).
        pub const NMI: u64 = 1;
        /// I: an INIT is pending (senders set it; the resident clears it as it takes the INIT).
        pub const INIT: u64 = 2;
        /// W: the vCPU is in the wait-for-SIPI state (set by its resident as it takes an INIT, or by the host before an AP
        /// first runs; cleared by its resident as a SIPI starts it).
        pub const WAIT: u64 = 4;
        /// S: a SIPI is latched (with its vector in [`VECTOR`]): sent while INIT was pending or the vCPU waited.
        pub const SIPI: u64 = 8;
        /// The latched SIPI's vector (bits 15:8).
        pub const VECTOR_SHIFT: u32 = 8;
        pub const VECTOR: u64 = 0xff << VECTOR_SHIFT;
    }

    // The window's 2 MiB, the text block and the shadow pool precede the areas in a vCPU's block, in that order.
    const _: () = assert!(
        2 * crate::RAM_SIZE <= crate::resident::TEXT_OFFSET
            && crate::resident::TEXT_END <= crate::shadow::POOL_OFFSET
            && crate::shadow::POOL_END <= LOOKUP_OFFSET
            && LOOKUP_OFFSET % BLOCK == 0
    );
    // Every per-vCPU area but the code lies in PRIVATE..PRIVATE + 1 GiB; the shared global area and pool above it. All
    // are 2 MiB aligned and below the guest RAM alias (its own GiBs).
    const _: () = assert!(crate::execution::GUEST_RAM_VA == PRIVATE + (2 << 30));
    const _: () = assert!(META_VA + META_BYTES as u64 <= LOOKUP_VA);
    // The region row: both aliases above the private window, whole GiBs of the window's level-1 table (entry 1 + g
    // maps PRIVATE + g GiB; 512 entries), the executable one first; and x86-noncanonical (bit 47 set, bits 63:48
    // clear), so no guest access forms an address in them.
    const _: () = assert!(
        CODE_VA >= PRIVATE + super::PRIVATE_BYTES
            && (CODE_VA - PRIVATE) % (1 << 30) == 0
            && (CODE_WRITE_VA - PRIVATE) % (1 << 30) == 0
            && CODE_VA + ((ROW_GIBS as u64) << 30) <= CODE_WRITE_VA
            && 1 + ((CODE_WRITE_VA - PRIVATE) >> 30) as usize + ROW_GIBS <= 512
    );
    const _: () = assert!(CODE_VA >> 47 == 1 && (CODE_WRITE_VA + ((ROW_GIBS as u64) << 30) - 1) >> 47 == 1);
    const _: () = assert!(ROW_BYTES <= 1 << 32 && 2 * ROW_GIBS * 4096 <= REGION_TABLES_BYTES);
    const _: () = assert!(
        REGION_BYTES % BLOCK as u64 == 0
            && (HEAD_BYTES as u64) <= REGION_HEAD
            && MIN_REGION_CAP >= (SEG_BYTES + MAX_BLOCK_BYTES as u64 + PIC_LEAD as u64).next_multiple_of(64)
    );
    const _: () = assert!(LOOKUP_VA + LOOKUP_BYTES as u64 <= GLOBAL_VA);
    const _: () = assert!(GLOBAL_VA + GLOBAL_BYTES as u64 <= POOL_VA);
    const _: () = assert!(POOL_VA + POOL_BYTES as u64 <= super::GUEST_RAM_VA);
    const _: () = assert!(POOL_VA % BLOCK as u64 == 0 && POOL_BYTES % BLOCK == 0);
    const _: () = assert!(HEAD_BYTES + CODE_BYTES <= CODE_BYTES_MAX && CODE_BYTES % BLOCK == 0);
    const _: () = assert!(MAX_BLOCK_BYTES <= SLOT_BYTES && MAX_BLOCK_BYTES <= TAIL_BYTES && HEAD_BYTES % 64 == 0);
    const _: () =
        assert!((CODE_VA | CODE_WRITE_VA | META_VA | LOOKUP_VA | GLOBAL_VA) % BLOCK as u64 == 0);
    const _: () = assert!(CODE_OFFSET % BLOCK == 0 && META_BYTES % BLOCK == 0);
    const _: () = assert!(
        core::mem::size_of::<Control>() <= L1_OWNERS
            && L1_LISTS + 4 * L1_ENTRIES * L1_TABLES <= INTERP_L2
            && core::mem::size_of::<Block>() % 16 == 0
            && core::mem::align_of::<Block>() == 16
            && (META_BYTES >> 4) < (1 << crate::shared::RECORD_BITS)
            && (META_BYTES >> 4) < (1 << 30)
            && FIRST_RECORD_OFFSET % RECORD_ALIGN == 0
    );
    // `Control::legacy_rom` is the struct's only tuple, and Rust gives tuples no layout guarantee. Control is shared by two
    // binaries compiled separately (the host and the resident), so its layout is pinned here: 16 bytes, aligned to 8,
    // directly after `segment_checks`, with element 0 first.
    const _: () = assert!(
        core::mem::size_of::<(u64, u64)>() == 16
            && core::mem::align_of::<(u64, u64)>() == 8
            && core::mem::offset_of!(Control, legacy_rom)
                == (core::mem::offset_of!(Control, segment_checks) + core::mem::size_of::<u64>()).next_multiple_of(8)
    );
    const _: () = {
        // SAFETY: both are 16 bytes of plain integers (the size is asserted above).
        let words: [u64; 2] = unsafe { core::mem::transmute::<(u64, u64), [u64; 2]>((1, 2)) };
        assert!(words[0] == 1 && words[1] == 2, "Control::legacy_rom: (start, end) in that order");
    };
    const _: () = assert!(
        (META_BYTES >> 4) < L1_GLOBAL as usize
            && L1_GLOBAL as usize == (1 << crate::shared::RECORD_BITS)
            && (L1_ID_MASK ^ L1_FLAGS) == u32::MAX
            && L1_META_FLAGS == (L1_LISTED | L1_NEXT)
            && core::mem::size_of::<Block>().is_multiple_of(16)
    );
    const _: () = assert!(
        WRITABLE_SUMMARY + SUMMARY_BYTES <= PAGE_L1_HEADS
            && PAGE_L1_HEADS + 4 * super::MAX_GUEST_PAGES <= HINTS
            && HINTS + 4 * HINT_ENTRIES <= PAGE_STAMPS
            && PAGE_STAMPS % 64 == 0
            && PAGE_STAMPS + crate::page_study::BYTES <= L1_PAGES
            && L1_PAGES + L1_FILTER_BYTES <= L1_GLOBAL_PAGES
            && L1_GLOBAL_PAGES + L1_FILTER_BYTES <= CHECKED_AT
            && CHECKED_AT + 16 * CHECKED_ENTRIES <= ENTERED_AT
            && ENTERED_AT + 32 * ENTERED_ENTRIES <= PCID_STUDY
            && WRITERS + crate::writers::BYTES <= SYS_L2
            && SYS_L2 + 16 * SYS_L2_ENTRIES <= REMAP_INDEX
            && REMAP_INDEX + 8 * REMAP_INDEX_ENTRIES <= REMAP_OVERFLOW
            && REMAP_OVERFLOW + REMAP_OVERFLOW_BYTES <= L1_ARENA
            && L1_ARENA + L1_ARENA_ITEMS * core::mem::size_of::<L1FrameItem>() <= LIN_LOCAL
            && LIN_GLOBAL + 8 * LIN_BUCKETS <= SYS_REC_CHUNKS
            && core::mem::size_of::<L1FrameItem>() == 16
            && SYS_REC_CHUNKS
                + store::MAX_SYSTEM_CHUNKS * core::mem::size_of::<SysRecChunk>()
                <= PC_HINTS_TABLE
            && PC_HINTS_TABLE + PC_HINTS_SETS * PC_HINTS_WAYS * 4 <= DL1
            && DL1 + DL1_BYTES <= CTLB
            && CTLB + CTLB_BYTES <= ROOT_CACHE
            && ROOT_CACHE + crate::root_cache::BYTES <= LOOKUP_BYTES
            && LOOKUP_BYTES <= 128 * MIB
    );
    // The dispatcher's form: its `and` takes the mask as a logical immediate.
    const _: () = assert!(
        L1_SET_MASK == (1 << L1_SET_BITS) - 1
            && L1_WAYS == 2
            && L1_ENTRIES == L1_SETS * L1_WAYS
            && L1_SET_BITS <= 16
    );
    const _: () =
        assert!(HEAD_BYTES % 4096 == 0 && HEAD_BYTES < 1 << 27);
    const _: () = assert!(
        STEP_RECORD + STEP_RECORD_BYTES <= TAIL_RECORD
            && TAIL_RECORD + TAIL_RECORD_BYTES <= CODE_SUMMARY
            && STEP_RECORD % core::mem::align_of::<Block>() == 0
            && TAIL_RECORD % core::mem::align_of::<Block>() == 0
            && core::mem::size_of::<Block>() <= TAIL_RECORD_BYTES
    );
    // The largest step record: its Block and a sites table, which lies inside one staged object (admission).
    const _: () = assert!(
        core::mem::size_of::<Block>() + crate::execution::STAGING_BYTES <= STEP_RECORD_BYTES
    );
    const _: () = assert!(
        WRITABLE_SUMMARY + SUMMARY_BYTES <= LOOKUP_BYTES && SUMMARY_BYTES * 64 == MASK_BYTES
    );
    const _: () = assert!(MAX_VCPUS <= 64 && 64 % MASK_BITS == 0);
    const _: () = assert!(
        EVENTS + MAX_VCPUS * core::mem::size_of::<Events>() <= CODE_PAGES && CODE_PAGES % 8 == 0
    );
    const _: () =
        assert!(IO_WINDOW + core::mem::size_of::<IoWindow>() <= CODE_PAGES && IO_WINDOW % 64 == 0);
    const _: () = assert!(MASK_BYTES % 8 == 0);
    const _: () = assert!(
        RESETS + MAX_VCPUS * 8 <= SPLIT
            && SPLIT + (3 + MAX_VCPUS) * 8 <= HOST_AWAY
            && HOST_AWAY + MAX_VCPUS * 8 <= SPLIT_GEN
            && SPLIT_GEN + SPLIT_GEN_LEN * 8 <= EVENTS
            && EVENTS % 64 == 0
    );
    const _: () = assert!(EVENTS + MAX_VCPUS * core::mem::size_of::<Events>() <= GLOBAL_BYTES);
}

/// Bytes of a vCPU's block of the backing before its code area: its window, the text block, the shadow pool and the
/// cache's fixed areas.
pub const BACKING_BYTES: usize = cache::CODE_OFFSET;
// Every vCPU's window starts below IPA + 1 GiB: `_start` runs with the MMU just enabled through the host's temporary
// identity alias, one 1 GiB block at [IPA, IPA + 1 GiB) (host `memory::private_space`). Perf chunk 6: a 256 MiB arena put
// vCPU 3's window past it, and that vCPU faulted at its first instruction (an AP that never comes up at N = 4).
// (Each vCPU's private code is its head alone, `cache::PRIVATE_CODE_BYTES`; the store follows the last vCPU's block.)
const _: () = assert!(
    crate::IPA
        + ((cache::MAX_VCPUS - 1) * (BACKING_BYTES + cache::PRIVATE_CODE_BYTES) + 2 * crate::RAM_SIZE)
            as u64
        <= 1 << 39
);

/// FEX `CpuStateFrame` fields admitted code may access (pinned FEX build).
pub mod frame {
    /// FEX's RFLAGS bytes (`State.flags[]`): the flag of RFLAGS bit `b` is the byte at `FLAGS + b`. FEX keeps the
    /// arithmetic flags in NZCV/x26/x27; the bytes of TF (8), IF (9), DF (10), IOPL (12, the two-bit value), NT (14),
    /// RF (16), VM (17), AC (18), VIF (19), VIP (20) and ID (21) are what `pushf` reads, and DF is what `cld`/`std` write
    /// (FEX: 1 = clear, -1 = set).
    pub const FLAGS: u32 = 0x3f0;
    pub const DF: u32 = FLAGS + 10;
    /// IF's byte (0/1). Perf chunk 15: a CPL-0 translation's inline CLI and STI write it (admission allows that store only
    /// in such a block and in those instructions); the resident banks it at every exit, as DF.
    pub const IF: u32 = FLAGS + 9;
    /// Perf chunk 15: a byte of FEX's flag array FEX's code never uses (flags[22]), the resident's: 1 when an interrupt would
    /// be taken were IF set (written at every entry into generated code, every resume and after every doorbell). An inline STI
    /// reads it and, when set, exits to its own RIP so the resident runs the STI (its shadow and the delivery after it).
    pub const EVENT_PENDING: u32 = FLAGS + 22;
    /// Perf chunk 26: a byte of FEX's flag array FEX's code never uses (flags[23]), the resident's: IA32_MISC_ENABLE's
    /// fast-string bit (bit 0), written at every entry. A bulk REP STOS reads it and stores element by element while it is 0
    /// (SDM Vol.1 7.3.9.3: fast-string operation, which groups iterations, only with that bit set).
    pub const FAST_STRINGS: u32 = FLAGS + 23;
    /// Perf chunk 15: the vCPU's TSC offset (its TSC MSR slot, `runtime::tsc`), 8 bytes in FEX's `_pad1` (no FEX code uses
    /// it), written by the resident at every entry; a CPL-0 translation's inline RDTSC adds it to the scaled count.
    pub const TSC_OFFSET: u32 = 0xb8;
    /// FEX's `gs_cached` and `fs_cached` (`CPUState`, right before the flag bytes): the GS and FS bases FEX adds to every
    /// GS-/FS-prefixed address in 64-bit mode (`OpDispatchBuilder::GetSegment`), 8 bytes each, written by the resident
    /// from the bank at every block entry (I7); the GS base is read back after CPL-0 code (perf chunk 17: an inline SWAPGS
    /// writes it, [`KERNEL_GS_BASE`]).
    pub const GS_BASE: u32 = FLAGS - 16;
    pub const FS_BASE: u32 = FLAGS - 8;
    /// M2: FEX's `es_cached`, `cs_cached`, `ss_cached` and `ds_cached` (4 bytes each, in that order, right before
    /// [`GS_BASE`]): the bases FEX adds in 32-bit code to an address that names the segment, and ES's to every string
    /// destination. Admission lets 32-bit code load them. Nothing writes them: they are 0 with the rest of the page, which
    /// is right while 32-bit code runs with flat segments only (a non-flat one does not reach translated code).
    pub const LEGACY_BASES: (u32, u32) = (GS_BASE - 16, 16);
    /// Perf chunk 17: IA32_KERNEL_GS_BASE while a CPL-0 block runs, 8 bytes in FEX's `L1Pointer` (no generated code uses it),
    /// written by the resident at every entry (0 at CPL > 0, so CPL 3 never reads the kernel's value there). A CPL-0
    /// translation's inline SWAPGS exchanges it with [`GS_BASE`] (admission allows those loads and stores only in a CPL-0
    /// block, with the code shape only inside a SWAPGS), and the resident banks both after every CPL-0 exit and fault.
    pub const KERNEL_GS_BASE: u32 = 0xa0;
    /// Perf chunk 26: CR2 while a CPL-0 block runs, 8 bytes in FEX's `L1Mask` (no generated code uses it), written by the
    /// resident at every entry (0 at CPL > 0, so CPL 3 never finds the kernel's value there) and never read back: CR2 changes
    /// only in the resident (a #PF delivery, MOV to CR2), each followed by an entry. A CPL-0 translation's inline MOV r64, CR2
    /// loads it (admission allows that load only in a CPL-0 block, with the code shape only inside that instruction).
    pub const CR2: u32 = 0xa8;
    /// Perf P2: the GDT a CPL-0 block's inline VERW reads (FEX's `segment_arrays[0]` and `[1]`, which no 64-bit code
    /// uses), 8 bytes each, written by the resident at every entry: the GDTR base, and the GDTR limit less 7 (the offset
    /// of the last whole descriptor) when the base is 8-aligned (no descriptor crosses a page), [base, base + limit] is
    /// canonical and the limit is at least 8; else, and at CPL > 0, both 0 (the inline VERW then exits for every selector:
    /// the resident decides). Never read back. A CPL-0 translation's inline VERW loads them (admission allows those loads
    /// only in a CPL-0 block, with the code shape only inside a VERW).
    pub const VERW_GDT_BASE: u32 = 0x4a0;
    pub const VERW_GDT_LIMIT: u32 = 0x4a8;
    /// PIC study: the page base of the position-independent block running (`crate::pic`), 8 bytes in FEX's `rip` (no
    /// generated code uses it: admission refuses x28 accesses outside the guest-state fields). Written by such a block's
    /// full entry and by the resident's entry into one; read by its rewritten guest-RIP moves. Guest-writable, as the rest
    /// of the page: the resident never trusts it.
    pub const PAGE_BASE: u32 = 0x18;
    /// Perf chunk 25: MXCSR at the block's entry (the bank's: its controls and the exception flags banked so far), 4 bytes in
    /// FEX's `CPUState::mxcsr` (no generated code but STMXCSR's reads it), written by the resident at every entry and never read
    /// back. A translated STMXCSR/VSTMXCSR stores it with the flags FPSR and [`SIMD_FLAGS`] gathered since, as the bank would.
    pub const MXCSR: u32 = 0x3cc;
    /// x87 (I6, FEX's reduced-precision mode): FEX's flag bytes for FSW.IE (only FEX's own IE: its other exception flags
    /// are in [`X87_EXCEPTIONS`]), C0, C1, C2, C3 (each 0/1) and TOP (0..7); ST(i) as a double in the low 8 bytes of the
    /// 16-byte `mm[(TOP + i) & 7]` (the high 8 are unused); FCW (written from the bank at every block entry, never read back);
    /// the abridged tag word (bit i set: physical register i is not empty); and the x87 exception word, a 4-byte field in
    /// FEX's padding after the tag word, which generated code ORs FPSR into after each x87 floating-point op: bit 0 IE,
    /// 1 ZE, 2 OE, 3 UE, 4 PE, 7 DE (FPSR's IOC DZC OFC UFC IXC IDC), and 6 SF (the resident's stack fault).
    pub const X87_IE: u32 = FLAGS + 32;
    /// FEX's PE flag byte, which FIST/FISTP m16/m32 set (patch 0019: their PE is computed, not FPSR's).
    pub const X87_PE: u32 = FLAGS + 37;
    /// FEX's SF flag byte: generated code's stack faults (patch 0019: IE and SF with the masked response).
    pub const X87_SF: u32 = FLAGS + 38;
    pub const X87_C0: u32 = FLAGS + 40;
    pub const X87_C1: u32 = FLAGS + 41;
    pub const X87_C2: u32 = FLAGS + 42;
    pub const X87_TOP: u32 = FLAGS + 43;
    pub const X87_C3: u32 = FLAGS + 46;
    pub const X87_MM: u32 = FLAGS + 48;
    pub const X87_FCW: u32 = 0x4b0;
    pub const X87_FTW: u32 = 0x4b2;
    pub const X87_EXCEPTIONS: u32 = 0x4b4;
    /// M2 task 4, 64-bit integers through the x87 (FEX's `gregs[0..2]`, which slice1 code never uses otherwise): what the
    /// resident keeps when the store of a FISTP m64 faults that was storing the integer its block's FILD m64 loaded
    /// ([`crate::code_object::X87_INT64`]): the instruction's RIP, the integer, and ST(0)'s bits then. The FISTP m64 that
    /// starts the next unit at that RIP stores the integer when ST(0) is still that double (the instruction run again after
    /// the fault), and clears the RIP after its store. A stale entry can only give an integer that converts to exactly the
    /// double in ST(0), as the conversion it replaces does.
    /// The entry belongs to one address space: 32-bit processes share their addresses, so another process may run a FISTP
    /// m64 at the same RIP with an equal double. The resident keeps the entry's CR3 and RIP beside it ([`X87_INT_CR3`],
    /// [`X87_INT_KEPT_RIP`]: generated code never reads these two) and holds [`X87_INT_RIP`] at 0 while CR3 is another
    /// ([`x87_int_live`], at every load of CR3); it drops the entry whenever it writes an x87 register or runs an x87
    /// transaction (FNINIT, FLDENV, FRSTOR, FXRSTOR, XRSTOR: the register file is replaced). It lives through a
    /// page fault and the IRET back, and through a save and restore of the registers between them (a context switch, a
    /// signal): the save image holds ST(0) as the integer and the restore makes the entry again ([`X87_INT_UNBOUND`]).
    pub const X87_INT_RIP: u32 = 0x20;
    pub const X87_INT: u32 = 0x28;
    pub const X87_INT_ST0: u32 = 0x30;
    pub const X87_INT_CR3: u32 = 0x38;
    pub const X87_INT_KEPT_RIP: u32 = 0x40;
    /// Perf: low 32 bits of `MSR_TSC_AUX` in unused `gregs[5]`, written at every block entry for inline RDTSCP.
    pub const TSC_AUX: u32 = 0x48;
    /// Fix 2 (trap-once sticky FP flags): FEX's unused `gregs[6..7]` hold three contiguous `u32` FPCR shadows:
    /// - `X87_FPCR_TARGET` (`0x50`): desired hardware FPCR inside an x87 run (`RMode` + trap enables for clear FSW sticky bits);
    /// - `CUR_FPCR` (`0x54`): shadow of hardware `FPCR` (checked by `FexcX87RunStart`/`FexcX87RunEnd` to skip `msr fpcr` when equal);
    /// - `SSE_FPCR_TARGET` (`0x58`, read-only to EL0): desired hardware FPCR outside an x87 run (`RMode` + trap enables for clear MXCSR sticky bits).
    pub const X87_FPCR_TARGET: u32 = 0x50;
    pub const CUR_FPCR: u32 = 0x54;
    pub const SSE_FPCR_TARGET: u32 = 0x58;
    /// What [`X87_INT_RIP`] holds under `cr3`: the kept RIP in the entry's own address space, else 0 (no entry).
    pub const fn x87_int_live(kept_rip: u64, kept_cr3: u64, cr3: u64) -> u64 {
        if kept_cr3 == cr3 { kept_rip } else { 0 }
    }
    /// Whether the resident's entry (`kept_rip`, `kept_cr3`) still is one under `cr3`, [`X87_INT_RIP`] holding `int_rip`:
    /// generated code clears only `X87_INT_RIP` when a FISTP m64 that starts a unit uses the entry or finds it another's, so
    /// a 0 there in the entry's own address space is an entry gone (the review of the kept integer: without this rule the
    /// next load of CR3 made it live again). In another address space the 0 is the resident's ([`x87_int_live`]).
    pub const fn x87_int_kept(kept_rip: u64, kept_cr3: u64, int_rip: u64, cr3: u64) -> bool {
        kept_rip != 0 && !(int_rip == 0 && kept_cr3 == cr3)
    }
    /// An entry made by a restore of the x87 registers ([`X87_INT_KEPT_RIP`] and [`X87_INT_CR3`] both this): the RIP and
    /// address space it is for are those of the next return to CPL 3 (no CR3 is all ones).
    pub const X87_INT_UNBOUND: u64 = u64::MAX;
    /// I5c (unmasked floating-point exceptions), two bytes of FEX's flag array FEX's code never uses (its X87FLAG_DE_LOC and
    /// X87FLAG_ZE_LOC), both in FPSR's flag order: the MXCSR flags SIMD-checked instructions raised since the last resident
    /// entry (generated code folds each checked instruction's FPSR into it; the resident ORs it into MXCSR and clears it at
    /// every entry), and the flags the x87 ops of the current x87 instruction raised so far (folded into
    /// [`X87_EXCEPTIONS`] at the instruction's end; anything left there at a resident entry belongs to an instruction that did
    /// not complete and is dropped). Both are 0 while every exception is masked.
    /// M2 task 4, x87 runs (tools/fexc/shim/fexc_hook.h): 1 while generated code is inside a run of x87 instructions that
    /// switched FPSR (and the x87 FPCR) once for all of them, in FEX's X87FLAG_UE_LOC byte (no FEX code uses it): FPSR then
    /// holds x87's flags, not MXCSR's ([`SIMD_FLAGS`] took those at the run's start), so a bank inside a run leaves FPSR
    /// out. Generated code sets and clears it; the resident clears it at every entry. [`X87_FPCR`]: the FPCR a run under
    /// its own x87 FPCR started with (4 bytes in FEX's `callret_sp`, unused in slice1), which the run's end loads back.
    /// Lazy flags (M2 task 4): inside a run the x87 instructions' flags stay in FPSR; generated code ors them into
    /// [`X87_EXCEPTIONS`] where it reads the word (FNSTSW) and at the run's end, the resident at a bank inside a run. An
    /// instruction that may have to drop its own flags (a store that converts before its fault site; in a one-instruction
    /// unit, one with a stack check) first saves FPSR's flag byte with bit 5 set in [`X87_PENDING`] and clears the byte at
    /// its end: at a bank the resident takes the saved byte when bit 5 is set, else FPSR.
    /// Guest-writable like the rest of the page: a forged value changes only the guest's own floating-point state.
    pub const X87_RUN: u32 = FLAGS + 36;
    pub const X87_FPCR: u32 = 0xb0;
    /// M2 task 4, page-crossing stores: 1 while DR7 arms a breakpoint (the byte after [`X87_FPCR`] in FEX's `callret_sp`),
    /// the resident's, written before generated code runs ([`EVENT_PENDING`]'s times). A split stub reads it and takes its
    /// `brk` instead of probing: a store that crossed a page and then met a watchpoint might have written part.
    pub const WATCH_ARMED: u32 = X87_FPCR + 4;
    /// CPL-0 cached TPR (`s.cpu.cr8 as u8`; 0 at CPL > 0) for inline MOV CR8; banked back after CPL-0 code.
    pub const CR8: u32 = WATCH_ARMED + 1;
    /// Nonzero at CPL 0 when any LAPIC IRR or PIC LINT0 vector bit is pending (`events::irr_any`; 0 at CPL > 0);
    /// inline MOV CR8, r64 branches to its stub if lowering TPR while set.
    pub const IRR_ANY: u32 = WATCH_ARMED + 2;
    pub const SIMD_FLAGS: u32 = FLAGS + 33;
    pub const X87_PENDING: u32 = FLAGS + 34;
    /// FEX's X87FLAG_OE_LOC byte (no FEX code uses it): 1 when the resident's FP trap handler (accurate mode without AFP, DAZ and FTZ
    /// clear) wrote a result that may be a denormal, since an admitted `DENORM` check last tested it (generated code only reads it; the
    /// resident clears it at the check's stub). Not cleared at entries: a stale 1 costs one spurious exit to the dispatcher.
    pub const DE_PENDING: u32 = FLAGS + 35;
    /// The upper 128 bits of YMM0..YMM15 (I5b; XSAVE state component 2, YMM_Hi128): FEX's `avx_high[16][2]`, where FEX keeps
    /// them without SVE256, two little-endian quadwords per register. Generated code reads and writes them (I8: the VEX forms,
    /// each instruction storing the halves it wrote before the next starts); XSAVE and XRSTOR use the same copy. Zero at
    /// reset with the rest of the page.
    pub const AVX_HIGH: u32 = 0xc0;
    /// Guest-state fields `(offset, bytes)` admitted code may read through x28: the segment bases, the RFLAGS bytes
    /// above, the x87 state (I6) and the YMM upper halves (I8). MXCSR is the bank's (perf chunk 25: its entry value readable,
    /// [`MXCSR`]). Every other x28 access is refused.
    pub const GUEST_STATE: [(u32, u32); 25] = [
        (X87_INT_RIP, 40),
        (TSC_AUX, 4),
        (X87_FPCR_TARGET, 12),
        (X87_FPCR, 4),
        (WATCH_ARMED, 1),
        (X87_RUN, 1),
        (TSC_OFFSET, 8),
        (AVX_HIGH, 256),
        (MXCSR, 4),
        (GS_BASE, 8),
        (FS_BASE, 8),
        (FLAGS + 8, 3),
        (FLAGS + 12, 1),
        (FLAGS + 14, 1),
        (FLAGS + 16, 6),
        (EVENT_PENDING, 1),
        (FAST_STRINGS, 1),
        (X87_IE, 1),
        (SIMD_FLAGS, 2),
        (DE_PENDING, 1),
        (X87_PE, 2),
        (X87_C0, 4),
        (X87_C3, 1),
        (X87_MM, 128),
        (X87_FCW, 8),
    ];
    /// The fields admitted code may also write: DF, the x87 state, and the YMM upper halves. TF, IOPL, NT, AC, VIF,
    /// VIP and ID are the resident's. FCW (M2 task 4): a translated FLDCW stores a word that keeps the exception masks, and the
    /// resident reads the rounding and precision controls back at every bank (FNINIT, FLDENV, FRSTOR and a FLDCW changing the
    /// masks are transactions); IF too but in a CPL-0
    /// block's CLI and STI ([`IF`]).
    pub const GUEST_STATE_WRITABLE: [(u32, u32); 14] = [
        (X87_INT_RIP, 8),
        (X87_FPCR_TARGET, 8),
        (X87_FCW, 2),
        (X87_FPCR, 4),
        (X87_RUN, 1),
        (AVX_HIGH, 256),
        (DF, 1),
        (X87_IE, 1),
        (SIMD_FLAGS, 2),
        (X87_PE, 2),
        (X87_C0, 4),
        (X87_C3, 1),
        (X87_MM, 128),
        (X87_FTW, 6),
    ];
    pub const BYTES: usize = 4096;
    /// Publish each flag at a fixed offset so full entry needs no temporary array or loop.
    /// FEX encodes DF as 1/-1. PUSHF clears RF and VM in its image.
    #[inline(always)]
    pub fn flag_bytes(rflags: u64, mut write: impl FnMut(u32, u8)) {
        let bit = |b: u32| (rflags >> b & 1) as u8;
        write(FLAGS + 8, bit(8));
        write(IF, bit(9));
        write(DF, if bit(10) == 0 { 1 } else { 0xff });
        write(FLAGS + 12, (rflags >> 12 & 3) as u8);
        write(FLAGS + 14, bit(14));
        write(FLAGS + 16, 0);
        write(FLAGS + 17, 0);
        write(FLAGS + 18, bit(18));
        write(FLAGS + 19, bit(19));
        write(FLAGS + 20, bit(20));
        write(FLAGS + 21, bit(21));
    }
    /// RFLAGS.DF from FEX's DF byte.
    pub fn df(byte: u8) -> bool {
        (byte as i8) < 0
    }
}
/// Native offset of a FEX block's entry: after its 4-byte `JITCodeHeader`.
pub const ENTRY_OFFSET: u32 = 4;

/// A literal exit of an admitted block, exactly a move of a proven guest RIP (the block end or its branch's decoded
/// target) into x0 (`movz|movn|orr` then `movk`s) and `svc #LINK`: the native offset of its first word, the only word
/// the resident's linker rewrites (to `b` the entry of the block cached for `target`), that word as admitted, and
/// `target`. Offset 0 (the code header) marks an unused entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkPoint {
    pub offset: u32,
    pub word: u32,
    pub target: u64,
}
impl LinkPoint {
    pub const NONE: Self = Self {
        offset: 0,
        word: 0,
        target: 0,
    };
}
/// The value of a logical-immediate word's bitmask (DecodeBitMasks), `None` if reserved.
pub fn bitmask(w: u32) -> Option<u64> {
    let (n, immr, imms) = (w >> 22 & 1, w >> 16 & 63, w >> 10 & 63);
    // N = 0 with imms = 0b111111 has no element size (reserved): no set bit, so `checked_sub` (a debug build overflowed).
    let len = 31u32.checked_sub((n << 6 | (!imms & 63)).leading_zeros())?;
    let esize = 1u32
        .checked_shl(len)
        .filter(|&e| e >= 2 && (w >> 31 == 1 || e <= 32))?;
    let (s, r) = (imms & (esize - 1), immr & (esize - 1));
    if s == esize - 1 {
        return None;
    }
    let ones = (1u64 << (s + 1)) - 1;
    let emask = if esize == 64 {
        u64::MAX
    } else {
        (1 << esize) - 1
    };
    let elem = (ones >> r | ones << (esize - r) % esize) & emask;
    Some((0..64 / esize).fold(0, |v, i| v | elem << (i * esize)))
}
/// The constant the move at the start of `words` builds in register `reg` (`movz`, `movn` or `orr #bitmask` from the
/// zero register, then `movk`s of the same width), and its length in words; `None` if the first word is none of those.
pub fn move_value(words: &[u32], reg: u32) -> Option<(usize, u64)> {
    let w = *words.first()?;
    let sf = w >> 31;
    let mask = if sf == 1 { u64::MAX } else { 0xffff_ffff };
    let part = |w: u32| (u64::from(w >> 5 & 0xffff), 16 * (w >> 21 & 3));
    let (imm, sh) = part(w);
    let mut value = match w & 0x7f80_0000 {
        _ if w & 31 != reg => return None,
        0x1280_0000 => !(imm << sh) & mask, // movn
        0x5280_0000 => (imm << sh) & mask,  // movz
        0x3200_0000 if w >> 5 & 31 == 31 => bitmask(w)? & mask, // orr xD, xzr, #bitmask
        _ => return None,
    };
    let n = 1 + words[1..]
        .iter()
        .take_while(|&&k| k & 0xff80_001f == (0x7280_0000 | sf << 31 | reg))
        .count();
    for &k in &words[1..n] {
        let (imm, sh) = part(k);
        value = (value & !(0xffff << sh) | imm << sh) & mask;
    }
    Some((n, value))
}

/// A canonical linear address (48 bits).
pub fn canonical(a: u64) -> bool {
    a >> 47 == 0 || a >> 47 == 0x1ffff
}
/// The logical-immediate fields (N, immr, imms) of `v` as a `width`-bit bitmask, if it is one.
pub fn logical_immediate(v: u64, width: u32) -> Option<(u32, u32, u32)> {
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1 << width) - 1
    };
    if v & !mask != 0 || v == 0 || v == mask {
        return None;
    }
    let mut e = width;
    while e > 2 && (v ^ v >> (e / 2)) & ((1 << (e / 2)) - 1) == 0 {
        e /= 2;
    }
    let emask = if e == 64 { u64::MAX } else { (1 << e) - 1 };
    let elem = v & emask;
    let ones = elem.count_ones();
    let run = if ones == 64 {
        u64::MAX
    } else {
        (1 << ones) - 1
    };
    // elem = ROR(run, r): find r by rotating elem left until it is the run at the bottom.
    let r = (0..e).find(|&r| (elem << r | elem >> ((e - r) % e)) & emask == run)?;
    let n = u32::from(e == 64);
    Some((n, r, (!(2 * e - 1) & 0x3f) | (ones - 1)))
}
/// FEX's `Arm64Emitter::LoadConstant(i64, reg, c, NOPAD)` (series48-lean): the words that build `c` in `reg`, and how many.
pub fn load_constant(c: u64, reg: u8) -> ([u32; 4], usize) {
    let rd = u32::from(reg);
    let mov = |op: u32, sf: u32, imm: u64, hw: u32| {
        op | sf << 31 | hw << 21 | ((imm & 0xffff) as u32) << 5 | rd
    };
    const MOVN: u32 = 0x1280_0000;
    const MOVZ: u32 = 0x5280_0000;
    const MOVK: u32 = 0x7280_0000;
    if !c >> 16 == 0 {
        return ([mov(MOVN, 1, !c, 0), 0, 0, 0], 1);
    }
    let (sf, segments) = if c >> 32 == 0 { (0, 2) } else { (1, 4) };
    if sf == 0 && !c & 0xffff_0000 == 0 {
        return ([mov(MOVN, 0, !c, 0), 0, 0, 0], 1);
    }
    let part = |i: u32| c >> (16 * i) & 0xffff;
    if (0..segments).filter(|&i| part(i) != 0).count() > 1 {
        if let Some((n, immr, imms)) = logical_immediate(c, if sf == 1 { 64 } else { 32 }) {
            return (
                [
                    0x3200_0000 | sf << 31 | n << 22 | immr << 16 | imms << 10 | 31 << 5 | rd,
                    0,
                    0,
                    0,
                ],
                1,
            );
        }
    }
    if sf == 1 && !c >> 32 == 0 {
        return ([mov(MOVN, 1, !c, 0), mov(MOVK, 1, c >> 16, 1), 0, 0], 2);
    }
    let (mut words, mut n) = ([0; 4], 0);
    for i in (0..segments).filter(|&i| part(i) != 0) {
        words[n] = mov(if n == 0 { MOVZ } else { MOVK }, sf, part(i), i);
        n += 1;
    }
    if n == 0 {
        (words[0], n) = (mov(MOVZ, sf, 0, 0), 1);
    }
    (words, n)
}
/// 32-bit code's one guest-RIP move (fexc: FEX's `InsertGuestRIPMove` under `fexc_bits32`): `movz wR, #lo; movk wR, #hi,
/// lsl #16` for the value's low 32 bits, then a `nop` (the third word the position-independent rewrite needs, [`crate::pic`]).
pub const fn guest_rip_move32(v: u64, reg: u32) -> [u32; 2] {
    [0x5280_0000 | (v as u32 & 0xffff) << 5 | reg, 0x72a0_0000 | (v as u32 >> 16) << 5 | reg]
}
/// `nop`.
pub const NOP: u32 = 0xd503_201f;
/// The value of the move of 32-bit code into `reg` (at most x30) at the start of `words`: exactly its three words,
/// [`guest_rip_move32`]'s then `nop` (decoded apart from the encoder).
pub fn move32_value(words: &[u32], reg: u32) -> Option<u64> {
    let &[z, k, n, ..] = words else {
        return None;
    };
    (reg <= 30 && z & 0xffe0_001f == 0x5280_0000 | reg && k & 0xffe0_001f == 0x72a0_0000 | reg && n == NOP)
        .then_some(u64::from(z >> 5 & 0xffff | (k >> 5 & 0xffff) << 16))
}
/// Reuse across load addresses (perf chunks 4 and 10), the one rule the host's relocator and the resident's copies share
/// for a guest-RIP move: the 64-bit move into `reg` at the start of `words` (its first word, then the word after it, which
/// must not join it) re-encoded by FEX's rules for its value plus `d`. Returns the new words (as many as before), their
/// count and the old value; `None` when fexc's answer at the new RIP would not be these words: a 32-bit form before or
/// after (conservative: slice1 is 64-bit only), a non-canonical new value, another word count, or a decode of the new
/// words that is not the new value in as many words (an encoder fault caught here).
pub fn relocate_move(words: &[u32], reg: u32, d: u64) -> Option<([u32; 4], usize, u64)> {
    relocate_move_mode(words, reg, d, false)
}
/// [`relocate_move`] for the code mode of the block. 32-bit code (`bits32`; M2 reuse): fexc masks every guest-EIP constant
/// to 32 bits and loads it in its one form ([`guest_rip_move32`] and `nop`: three words, the `nop` returned unchanged), so
/// that form alone is accepted, and the new value is the old plus `d` only where it does not wrap at 4 GiB (exact, but
/// rare: fexc's to compile).
pub fn relocate_move_mode(words: &[u32], reg: u32, d: u64, bits32: bool) -> Option<([u32; 4], usize, u64)> {
    if bits32 {
        let old = move32_value(words, reg)?;
        let value = old.wrapping_add(d);
        let [z, k] = guest_rip_move32(value, reg);
        return (value >> 32 == 0).then_some(([z, k, NOP, 0], 3, old));
    }
    let (n, old) = move_value(words, reg)?;
    let value = old.wrapping_add(d);
    // (A 32-bit form's old value is below 4 GiB by its decode.)
    let wide = !bits32;
    if (words[0] >> 31 == 1) != wide || !canonical(value) || (bits32 && value >> 32 != 0) || reg > 30 {
        return None;
    }
    let (new, k) = load_constant(value, reg as u8);
    if k != n || (new[0] >> 31 == 1) != wide {
        return None;
    }
    let mut check = [0; 5];
    check[..n].copy_from_slice(&new[..n]);
    let len = match words.get(n) {
        Some(&next) => {
            check[n] = next;
            n + 1
        }
        None => n,
    };
    (move_value(&check[..len], reg) == Some((n, value))).then_some((new, n, old))
}
/// `p` names an exit of the code whose words `word` reads (`code_size` bytes) as admission returns it: its word is in the
/// code and is `p.word`, the first of a move (`movz|movn|orr` from the zero register, then `movk`s; at most four words)
/// building `p.target` in x0, and an `svc #LINK` follows the move (inside the code). 32-bit code (`bits32`): the move is
/// its one form ([`move32_value`]: `movz w0; movk w0; nop`), `svc #LINK` after the `nop`.
pub fn link_point(word: impl Fn(u64) -> u32, code_size: u32, p: &LinkPoint, bits32: bool) -> bool {
    let at = u64::from(p.offset);
    let svc_link = 0xd400_0001 | u32::from(svc::LINK) << 5;
    if at % 4 != 0
        || at < u64::from(ENTRY_OFFSET)
        || at + 8 > u64::from(code_size)
        || word(at) != p.word
    {
        return false;
    }
    let mut words = [0u32; 5];
    let n = ((u64::from(code_size) - at) / 4).min(5) as usize;
    for (k, w) in words[..n].iter_mut().enumerate() {
        *w = word(at + 4 * k as u64);
    }
    if bits32 {
        return n >= 4 && move32_value(&words[..n], 0) == Some(p.target) && words[3] == svc_link;
    }
    matches!(move_value(&words[..n], 0), Some((k, value)) if k <= 4 && k < n && words[k] == svc_link && value == p.target)
}

/// Perf chunk 10, reuse inside the resident: a placed block keeps its admitted object's guest-RIP relocations after its
/// sites, one u32 each: the code offset / 4 above [`RELOC_MOVE`], a move's register below it (literal slots have 0), in
/// increasing order (so by offset: [`relocate_code`] refuses any other order, and any overlap).
pub const RELOC_MOVE: u32 = 1 << 5;
/// The packed form of `r` (a guest-RIP literal or move of a block of `code_size` bytes); `Some(None)` for a kind no RIP
/// is in (named symbol, dispatch branch); `None` for one that cannot be packed (it is then no template).
pub fn pack_reloc(r: &crate::code_object::Reloc, code_size: u32) -> Option<Option<u32>> {
    use crate::code_object as o;
    let fits = |bytes: u32| {
        r.offset % 4 == 0 && r.offset.checked_add(bytes).is_some_and(|e| e <= code_size)
    };
    match r.kind {
        o::RELOC_GUEST_RIP_LITERAL if fits(8) => Some(Some(r.offset / 4 << 6)),
        o::RELOC_GUEST_RIP_MOVE if fits(4) && r.register < 31 => {
            Some(Some(r.offset / 4 << 6 | RELOC_MOVE | u32::from(r.register)))
        }
        o::RELOC_NAMED_SYMBOL_LITERAL | o::RELOC_DISPATCH_BRANCH | o::RELOC_PROBE_BRANCH => Some(None),
        _ => None,
    }
}
/// `w`, a word moved from `from` to `to`: a branch re-encoded to reach `map` of its target (where the word it went to is
/// now); `None` when out of reach, or a form that would read or name its own address (`bl`, `adr`, `adrp`, literal loads;
/// admission admits none of them).
pub fn moved_word(w: u32, from: u64, to: u64, map: impl Fn(u64) -> u64) -> Option<u32> {
    let (shift, bits) = match w {
        w if w & 0xfc00_0000 == 0x1400_0000 => (0, 26),
        w if w & 0xff00_0000 == 0x5400_0000 => (5, 19),
        w if w & 0x7e00_0000 == 0x3400_0000 => (5, 19),
        w if w & 0x7e00_0000 == 0x3600_0000 => (5, 14),
        w if w & 0x7c00_0000 == 0x1400_0000 || w & 0x3b00_0000 == 0x1800_0000 || w & 0x1f00_0000 == 0x1000_0000 => {
            return None;
        }
        w => return Some(w),
    };
    let mask = (1u32 << bits) - 1;
    let imm = ((w >> shift & mask) << (32 - bits)) as i32 >> (32 - bits);
    let t = map(from.wrapping_add((i64::from(imm) * 4) as u64));
    let d = (t.wrapping_sub(to) as i64) >> 2;
    if d < -(1 << (bits - 1)) || d >= 1 << (bits - 1) {
        return None;
    }
    Some(w & !(mask << shift) | (d as u32 & mask) << shift)
}
/// Move a word into the private tail. Only a split probe's recorded `adr x0` may compute a native address:
/// the doorbell knows where that address is live. Other PC-valued instructions, literal loads and indirect
/// branches use the in-place software-step fallback. Direct branches use the hot-copy encoder.
pub fn tail_word(w: u32, from: u64, to: u64, map: impl Fn(u64) -> u64, probe_return: impl FnOnce() -> bool) -> Option<u32> {
    if let Some(target) = probe::adr_x0_target(w, from) {
        return if probe_return() { probe::adr_x0(to, map(target)) } else { None };
    }
    if w & 0xfe00_0000 == 0xd600_0000 {
        return None;
    }
    moved_word(w, from, to, map)
}
/// M2 task 4: the end of an x87 run (fexc `FexcX87RunEnd`): the run's flags from FPSR into the x87 exception word, FPCR back,
/// FPSR and the run byte cleared.
pub const RUN_END: [u32; 9] =
    [0xd53b_4420, 0x1200_1c00, 0xb944_b781, 0x2a00_0021, 0xb904_b781, 0xb940_b380, 0xd51b_4400, 0xd51b_443f, 0x3910_539f];
const _: () = assert!(RUN_END[8] == 0x3900_039f | frame::X87_RUN << 10);
/// Fix 2 (trap-once sticky FP flags): `FexcX87RunEnd` under `--fp-trap-flags`: clears `X87_RUN`, checks `CUR_FPCR` vs
/// `SSE_FPCR_TARGET`, and only writes hardware `FPCR` (plus `CUR_FPCR`) when they differ (never touching NZCV).
pub const RUN_END_TRAP: [u32; 6] = [
    0x3900_039f | frame::X87_RUN << 10,        // strb wzr, [x28, #X87_RUN]
    0x2940_0780 | (frame::CUR_FPCR / 4) << 15, // ldp w0, w1, [x28, #CUR_FPCR]
    0x4a01_0000,                               // eor w0, w0, w1
    0x3400_0060,                               // cbz w0, +12
    0xd51b_4401,                               // msr fpcr, x1
    0xb900_0381 | (frame::CUR_FPCR / 4) << 10, // str w1, [x28, #CUR_FPCR]
];
/// M2 task 4, the second entry: a block's top test for an open x87 run (`ldrb w0, [x28, #X87_RUN]; cbnz w0, E`), at E either
/// [`RUN_END`] (9 words + `b`) or [`RUN_END_TRAP`] (6 words + `b`) and the `b` return word at `ret`. Returns `(e, ret)`.
pub fn run_test_info(word: impl Fn(u64) -> u32, size: u64) -> Option<(u64, u64)> {
    let entry = u64::from(ENTRY_OFFSET);
    if size < entry + 12 {
        return None;
    }
    let cbnz = word(entry + 4);
    if word(entry) != 0x3940_0380 | frame::X87_RUN << 10 || cbnz & 0xff80_001f != 0x3500_0000 {
        return None;
    }
    let e = entry + 4 + u64::from(cbnz >> 5 & 0x7_ffff) * 4;
    if e <= entry + 8 {
        return None;
    }
    for end_words in [RUN_END.as_slice(), RUN_END_TRAP.as_slice()] {
        let ret = e + 4 * end_words.len() as u64;
        if ret + 4 <= size
            && end_words.iter().enumerate().all(|(k, &w)| word(e + 4 * k as u64) == w)
            && word(ret) >> 26 == 5
        {
            return Some((e, ret));
        }
    }
    None
}
/// Convenience wrapper returning `e` from [`run_test_info`].
pub fn run_test_end(word: impl Fn(u64) -> u32, size: u64) -> Option<u64> {
    run_test_info(word, size).map(|(e, _)| e)
}
/// M2 task 4: the return `b` word placed at `ret` (from [`run_test_info`]) to jump back to the block's third word.
pub fn run_return_word_at(ret: u64) -> u32 {
    0x1400_0000 | ((u64::from(ENTRY_OFFSET) + 8).wrapping_sub(ret) >> 2) as u32 & 0x03ff_ffff
}
/// M2 task 4: the last word of [`RUN_END`] at `e` as fexc emits it: `b` to the block's third word.
pub fn run_return_word(e: u64) -> u32 {
    run_return_word_at(e + 4 * RUN_END.len() as u64)
}
/// Hot/cold layout: the word `w` can be followed by the next (not `b`, `brk` or a zero word: [`body_end`]'s rule).
pub fn falls_through(w: u32) -> bool {
    !(w & 0xfc00_0000 == 0x1400_0000 || w & 0xffe0_001f == 0xd420_0000 || w >> 16 == 0)
}
/// Hot/cold layout: the end of a block's body (`size` bytes of code, words read by `word`): past the last word reached
/// from its entry by falling through or branching (branches go forward, admission; a back edge's target was reached already)
/// without passing a `stop` word (an exit word or a check stub's first word, which stay cold or become trampolines). `None`
/// when it has more than 64 forward targets pending at once.
pub fn body_end(word: impl Fn(u64) -> u32, size: u64, stop: impl Fn(u64) -> bool) -> Option<u64> {
    let mut pending = [0u64; 64];
    let (mut n, mut live, mut end, mut o) = (0usize, true, u64::from(ENTRY_OFFSET), u64::from(ENTRY_OFFSET));
    while o < size {
        let mut reached = live;
        while n > 0 && pending[0] <= o {
            reached |= pending[0] == o;
            pending.copy_within(1..n, 0);
            n -= 1;
        }
        live = false;
        if reached && !stop(o) {
            end = o + 4;
            let w = word(o);
            let field = |shift: u32, bits: u32| {
                let imm = ((w >> shift & ((1 << bits) - 1)) << (32 - bits)) as i32 >> (32 - bits);
                o.wrapping_add((i64::from(imm) * 4) as u64)
            };
            let (target, falls) = match w {
                w if w & 0xfc00_0000 == 0x1400_0000 => (Some(field(0, 26)), false),
                w if w & 0xff00_0000 == 0x5400_0000 || w & 0x7e00_0000 == 0x3400_0000 => (Some(field(5, 19)), true),
                w if w & 0x7e00_0000 == 0x3600_0000 => (Some(field(5, 14)), true),
                w if w & 0xffe0_001f == 0xd420_0000 || w >> 16 == 0 => (None, false),
                _ => (None, true),
            };
            live = falls;
            if let Some(t) = target.filter(|&t| t > o && t < size) {
                if n == pending.len() {
                    return None;
                }
                let mut j = n;
                while j > 0 && pending[j - 1] > t {
                    pending[j] = pending[j - 1];
                    j -= 1;
                }
                pending[j] = t;
                n += 1;
            }
        }
        o += 4;
    }
    Some(end)
}
/// Hot/cold layout: the target offset of a direct AArch64 branch instruction `w` at offset `o`, or `None`.
pub fn branch_target(w: u32, o: u64) -> Option<u64> {
    let (shift, bits) = match w {
        w if w & 0xfc00_0000 == 0x1400_0000 => (0, 26),
        w if w & 0xff00_0000 == 0x5400_0000 || w & 0x7e00_0000 == 0x3400_0000 => (5, 19),
        w if w & 0x7e00_0000 == 0x3600_0000 => (5, 14),
        _ => return None,
    };
    let mask = (1u32 << bits) - 1;
    let imm = ((w >> shift & mask) << (32 - bits)) as i32 >> (32 - bits);
    Some(o.wrapping_add((i64::from(imm) * 4) as u64))
}
/// Hot/cold layout: validates that `[ENTRY_OFFSET, h)` can be cleanly hot/cold split and deduplicated (every exit and
/// optional x87 `RUN_END` sits at `>= h`, every hot word is movable, no fallthrough into a non-exit at `h`, no branch
/// targeting a non-exit at `h`), and returns `(tramp_mask, want_hot_bytes)` where `tramp_mask` has bit `i` set iff
/// exit `i` of [`exit_offsets`] (`> h`) is directly targeted by a branch in `[ENTRY_OFFSET, h)`.
pub fn plan_split(
    word: impl Fn(u64) -> u32,
    h: u32,
    size: u32,
    links: &[LinkPoint; MAX_LINK_POINTS],
    dispatch_exit: u32,
    is_pic: bool,
    run_info: Option<(u64, u64)>,
) -> Option<(u16, u64)> {
    if h < ENTRY_OFFSET || h >= size || h % 4 != 0 {
        return None;
    }
    let (e, n) = exit_offsets(links, dispatch_exit);
    if n == 0 || e[..n].iter().any(|&x| x < h) {
        return None;
    }
    if let Some((re, ret)) = run_info
        && (re < u64::from(h) || ret < u64::from(h) || word(ret) != run_return_word_at(ret))
    {
        return None;
    }
    let exit_at_h = e[..n].contains(&h);
    if !exit_at_h && (h == ENTRY_OFFSET || falls_through(word(u64::from(h) - 4))) {
        return None;
    }
    let mut mask = 0u16;
    for o in (u64::from(ENTRY_OFFSET)..u64::from(h)).step_by(4) {
        let w = word(o);
        if (w & 0x7c00_0000 == 0x1400_0000 && w & 0xfc00_0000 != 0x1400_0000)
            || w & 0x3b00_0000 == 0x1800_0000
            || w & 0x1f00_0000 == 0x1000_0000
        {
            return None;
        }
        if let Some(t) = branch_target(w, o) {
            if t == u64::from(h) && !exit_at_h {
                return None;
            }
            if t < u64::from(ENTRY_OFFSET) || t >= u64::from(size) {
                return None;
            }
            if t > u64::from(h)
                && let Some(i) = e[..n].iter().position(|&x| u64::from(x) == t)
            {
                mask |= 1u16 << i;
            }
        }
    }
    let pre = u64::from(mask.count_ones());
    let pic_pad = if is_pic { 8 } else { 0 };
    // +4 headroom for 8-byte alignment of `hot_body + ENTRY_OFFSET` (and +4 if `exit_at_h` occupies `hot_body + h`).
    let want = 4 * pre + pic_pad + u64::from(h) + if exit_at_h { 4 } else { 0 };
    Some((mask, want))
}
/// Hot/cold layout: a block's exit words (each link point's first word and the computed exit's `b`), ascending, and
/// how many.
pub fn exit_offsets(links: &[LinkPoint; MAX_LINK_POINTS], dispatch_exit: u32) -> ([u32; MAX_LINK_POINTS + 1], usize) {
    let mut e = [0u32; MAX_LINK_POINTS + 1];
    let mut n = 0;
    for o in links.iter().map(|p| p.offset).chain([dispatch_exit]).filter(|&o| o != 0) {
        let mut j = n;
        while j > 0 && e[j - 1] > o {
            e[j] = e[j - 1];
            j -= 1;
        }
        e[j] = o;
        n += 1;
    }
    (e, n)
}
/// Hot/cold layout: the trampoline word at code-area offset `at` standing for the word `w` at offset `from` (a split
/// block's first exit word): `w` re-encoded when it is a `b` (`nop` when that enters the very next word, the target's hot
/// copy following), else `b` to `from`.
pub fn trampoline_word(w: u32, from: u64, at: u64) -> u32 {
    // (Any trampoline: `nop` is right whenever the target is the next word.)
    let branch = |to: u64| 0x1400_0000 | (to.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff;
    if w & 0xfc00_0000 != 0x1400_0000 {
        return branch(from);
    }
    let t = from.wrapping_add((i64::from((w << 6) as i32 >> 6) * 4) as u64);
    if t == at + 4 { 0xd503_201f } else { branch(t) }
}
/// Whether an AArch64 instruction word is a plain SIMD&FP store with no base-register writeback
/// (`STR`/`STUR`/`STP`/`STNP` for `B`/`H`/`S`/`D`/`Q` registers).
pub const fn is_plain_store(word: u32) -> bool {
    let str_unsigned = (word & 0x3fc0_0000) == 0x3d00_0000
        || (word & 0xffc0_0000) == 0x3d80_0000;
    let stur = (word & 0x3fe0_0c00) == 0x3c00_0000
        || (word & 0xffe0_0c00) == 0x3c80_0000;
    let str_reg = (word & 0x3fe0_0c00) == 0x3c20_0800
        || (word & 0xffe0_0c00) == 0x3ca0_0800;
    let stp_plain = ((word & 0x3fc0_0000) == 0x2d00_0000 && (word >> 30) != 3)
        || ((word & 0x3fc0_0000) == 0x2c00_0000 && (word >> 30) != 3);
    str_unsigned || stur || str_reg || stp_plain
}
/// Perf chunk 10: whether the host's limit range `[start, stop)` (a hook's RIP or range, the stop RIP) lies in the bytes the
/// host would fetch for a block at `rip` (to its page's end, through the next page's when the block `crosses`): the host
/// would cut there, so no copy is made. A limit at the next page's first byte reaches only a crossing block (the host cuts
/// a page's bytes at a limit at its end too, `execution::fetched`); `last` is the last byte, so nothing wraps at the top of
/// the address space.
pub fn reuse_fenced(rip: u64, crosses: bool, [start, stop]: [u64; 2]) -> bool {
    let last = (rip & !4095).wrapping_add(if crosses { 8191 } else { 4095 });
    start <= last && rip < stop
}
/// Why [`relocate_code`] refused (the index of `Control::reuse_refused`; 0 is the resident's own: a fence, a second page
/// whose frame differs, a template that died).
pub mod refusal {
    /// Another half or page offset, or a non-canonical new RIP or block end.
    pub const PLACE: usize = 1;
    /// A literal slot outside the code or a non-canonical new value.
    pub const LITERAL: usize = 2;
    /// A move [`super::relocate_move`] refuses (its form, value, word count) or outside the code.
    pub const MOVE: usize = 3;
    /// A link point no move of x0 rewrote, or one that is not one after ([`super::link_point`]).
    pub const LINK: usize = 4;
}
/// Perf chunk 10: rewrites `code`, the copied code of a block placed for `from` (its link points `links`, admitted for
/// `from`; packed relocations `relocs`; `guest_bytes` long), into the block admission gives for the same bytes at `to`
/// (same half and page offset), and `links` into its link points there. Under the relocation proof (perf plan chunk 3)
/// only these change with the RIP: each literal slot's value and each move's words by `to - from`, and each link point's
/// first word and target. Every rule of admission that reads the RIP is checked again here, the rest move with it
/// (design study, "Which admission checks depend on the RIP"): the block's place, the relocations in offset order and
/// none overlapping, each new value canonical, each move
/// re-encoded in as many 64-bit words ([`relocate_move`]), each link point still a move of its new target into x0 and
/// `svc #LINK` ([`link_point`]). Link points are first restored to their admitted words (a copy may be linked). `Err`:
/// the [`refusal`] kind (nothing else may be assumed of `code` then).
pub fn relocate_code(
    code: &mut [u8],
    relocs: &[u32],
    links: &mut [LinkPoint; MAX_LINK_POINTS],
    from: u64,
    to: u64,
    guest_bytes: u32,
) -> Result<(), usize> {
    relocate_code_mode(code, relocs, links, from, to, guest_bytes, false)
}
/// M2 reuse: the code context ([`Cpu::code_context`]) is 32-bit code's (its mode field, bits 4:2).
pub fn context_bits32(context: u64) -> bool {
    context >> 2 & 7 == CodeMode::Compat32 as u64
}
/// Whether every signed 32-bit RIP-relative displacement (`[-2^31, 2^31 - 1]`) from any instruction on the 4 KiB
/// page starting at `base` stays strictly canonical, making region discovery and relocation VA-invariant.
pub const fn safe_32bit_window(base: u64) -> bool {
    const W: u64 = 1u64 << 31;
    // Lower canonical half: [2 GiB, 2^47 - 2 GiB - 4 KiB)
    (base >= W && base.saturating_add(W + 4096) < (1u64 << 47))
        // Upper canonical half: [0xffff_8000_8000_0000, 0xffff_ffff_7fff_f000]
        || (base >= 0xffff_8000_0000_0000u64 + W && base <= u64::MAX - W - 4096)
}
/// A guest address range of 32-bit code that relocation moves: `[at, at + guest_bytes]` below 4 GiB (the block's end may
/// be 4 GiB itself only as a wrapped 0, which fexc decides: refused).
pub fn in_32_bits(at: u64, guest_bytes: u32) -> bool {
    at.checked_add(guest_bytes.into()).is_some_and(|end| end >> 32 == 0)
}
/// [`relocate_code`] for the block's code mode (`bits32`: M2 reuse, the host's kept forms of 32-bit code; the resident's
/// own copies are 64-bit code's). 32-bit code: both RIPs and block ends, every literal's old and new value below 4 GiB,
/// and every move by [`relocate_move_mode`]'s 32-bit rule.
#[allow(clippy::too_many_arguments)]
pub fn relocate_code_mode(
    code: &mut [u8],
    relocs: &[u32],
    links: &mut [LinkPoint; MAX_LINK_POINTS],
    from: u64,
    to: u64,
    guest_bytes: u32,
    bits32: bool,
) -> Result<(), usize> {
    relocate_code_span(code, relocs, links, from, to, guest_bytes, 0, false, bits32)
}
/// Word-based core of [`relocate_code_span`], operating through `read_word(byte_offset)` / `write_word(byte_offset, w)`
/// so both contiguous slices and split (hot/cold deduplicated) placements share the exact same logic with zero scratch buffer.
#[allow(clippy::too_many_arguments)]
pub fn relocate_code_span_words(
    size: usize,
    read_word: impl Fn(usize) -> u32,
    mut write_word: impl FnMut(usize, u32),
    relocs: &[u32],
    links: &mut [LinkPoint; MAX_LINK_POINTS],
    from: u64,
    to: u64,
    guest_bytes: u32,
    span_lo: u16,
    is_region: bool,
    bits32: bool,
) -> Result<(), usize> {
    let d = to.wrapping_sub(from);
    let span_ok = if is_region {
        !bits32
            && guest_bytes > 0
            && u64::from(span_lo) <= (to & 0xfff)
            && usize::from(span_lo) + guest_bytes as usize <= 4096
            && {
                let first = (to & !0xfff) + u64::from(span_lo);
                let last = first.saturating_add(u64::from(guest_bytes - 1));
                canonical(first) && canonical(last)
            }
    } else {
        to.checked_add(guest_bytes.into()).is_some_and(canonical)
    };
    if (from ^ to) & (1 << 63 | 0xfff) != 0
        || !canonical(to)
        || !span_ok
        || (bits32 && !(in_32_bits(from, guest_bytes) && in_32_bits(to, guest_bytes)))
    {
        return Err(refusal::PLACE);
    }
    for p in links.iter().filter(|p| p.offset != 0) {
        let at = p.offset as usize;
        if at % 4 != 0 || at + 4 > size {
            return Err(refusal::LINK);
        }
        write_word(at, p.word);
    }
    if d == 0 {
        let size = size as u32;
        return if links
            .iter()
            .filter(|p| p.offset != 0)
            .all(|p| link_point(|at| read_word(at as usize), size, p, bits32))
        {
            Ok(())
        } else {
            Err(refusal::LINK)
        };
    }
    let mut moved = [false; MAX_LINK_POINTS];
    let mut free = 0;
    for &r in relocs {
        let at = (r >> 6) as usize * 4;
        if r & RELOC_MOVE == 0 {
            if at < free || at + 8 > size {
                return Err(refusal::LITERAL);
            }
            free = at + 8;
            let lo = read_word(at);
            let hi = read_word(at + 4);
            let old = u64::from(lo) | (u64::from(hi) << 32);
            let value = old.wrapping_add(d);
            if !canonical(value) || (bits32 && (old | value) >> 32 != 0) {
                return Err(refusal::LITERAL);
            }
            write_word(at, value as u32);
            write_word(at + 4, (value >> 32) as u32);
            continue;
        }
        if at < free || at + 4 > size {
            return Err(refusal::MOVE);
        }
        let mut words = [0; 5];
        let n = ((size - at) / 4).min(5);
        for (k, w) in words[..n].iter_mut().enumerate() {
            *w = read_word(at + 4 * k);
        }
        let reg = r & 31;
        let Some((new, k, _)) = relocate_move_mode(&words[..n], reg, d, bits32) else {
            return Err(refusal::MOVE);
        };
        free = at + 4 * k;
        for (j, w) in new[..k].iter().enumerate() {
            write_word(at + 4 * j, *w);
        }
        for (i, p) in links
            .iter_mut()
            .enumerate()
            .filter(|(_, p)| p.offset != 0 && p.offset as usize == at)
        {
            if reg != 0 || moved[i] {
                return Err(refusal::LINK);
            }
            (p.word, p.target, moved[i]) = (new[0], p.target.wrapping_add(d), true);
        }
    }
    let size = size as u32;
    for (i, p) in links.iter().enumerate().filter(|(_, p)| p.offset != 0) {
        if !moved[i] || !link_point(|at| read_word(at as usize), size, p, bits32) {
            return Err(refusal::LINK);
        }
    }
    Ok(())
}
/// [`relocate_code_mode`] with single-page `SETTING_REGION` span bounds (`span_lo`, `is_region`).
#[allow(clippy::too_many_arguments)]
pub fn relocate_code_span(
    code: &mut [u8],
    relocs: &[u32],
    links: &mut [LinkPoint; MAX_LINK_POINTS],
    from: u64,
    to: u64,
    guest_bytes: u32,
    span_lo: u16,
    is_region: bool,
    bits32: bool,
) -> Result<(), usize> {
    let len = code.len();
    let ptr = code.as_mut_ptr();
    // SAFETY: `read_word` and `write_word` only access 4-byte-aligned in-bounds offsets `< len` inside `code`.
    relocate_code_span_words(
        len,
        |at| unsafe {
            let p = ptr.add(at);
            u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)])
        },
        |at, w| unsafe {
            let b = w.to_le_bytes();
            let p = ptr.add(at);
            *p = b[0];
            *p.add(1) = b[1];
            *p.add(2) = b[2];
            *p.add(3) = b[3];
        },
        relocs,
        links,
        from,
        to,
        guest_bytes,
        span_lo,
        is_region,
        bits32,
    )
}
/// The placeholder fexc emits for the resident to relocate when it places a block: a computed exit's branch (`b .`,
/// becomes `b` to [`cache::DISPATCH`]).
pub const DISPATCH_PLACEHOLDER: u32 = 0x1400_0000;

/// Page-crossing stores through shared probes (the two-word split stub). A store wider than a byte that crosses a 4 KiB
/// page branches from its split check to its stub, `adr x0, R; b P`: R the word after the check, P the shared probe of
/// (bitness, the store's address register A, its width w) in the code area's head ([`cache::PROBES`]). fexc emits the `b` as
/// a placeholder `b .` with a `probe_branch` relocation whose value is P's [`index`]; the resident points it at P wherever
/// it places the block ([`branch_word`]). P ([`words`]): `fmov d0, x0; ldrb w0, [x28, #WATCH_ARMED]; cbnz w0, brk; add x0,
/// xA, #w-1; bic x0, xA, x0 (32-bit code: orr x0, x0, xA); lsr x0, x0, #63 (#32); cbnz x0, brk; staddb wzr, [xA]; add x0,
/// xA, #w-1; staddb wzr, [x0]; fmov x0, d0; br x0; brk: brk #2`: an armed breakpoint, a store that wraps at 2^64 or (32-bit
/// code) one above 4 GiB takes the `brk`; else one byte of each page is written (an atomic add of zero), and the store runs.
/// R travels in x0, then in d0 (FEX's VTMP1, dead between ops as x0 and x1 are), so at a probe's fault or the `brk` the
/// resident finds the stub from d0 ([`stub_of`]). A is never x0 (the check's scratch register).
pub mod probe {
    /// The widths with a shared probe; a store of another width keeps its `brk` stub.
    pub const WIDTHS: [u32; 5] = [2, 4, 8, 16, 32];
    pub const THUNK_BYTES: u64 = 64;
    /// 32 register slots per (bitness, width); slots of x0, x28 and 31 hold no probe (zero words).
    pub const THUNKS: usize = 2 * WIDTHS.len() * 32;
    /// Offsets in a probe: the probes, the `brk`.
    pub const FIRST: u64 = 28;
    pub const SECOND: u64 = 36;
    pub const BRK: u64 = 48;
    /// `brk #2`, the split stub's.
    pub const BRK2: u32 = 0xd420_0040;
    /// The probe of a store of `width` bytes at `reg` in 32-bit (`bits32`) or 64-bit code, if there is one.
    pub const fn index(bits32: bool, reg: u8, width: u32) -> Option<u32> {
        let w = match width {
            2 => 0,
            4 => 1,
            8 => 2,
            16 => 3,
            32 => 4,
            _ => return None,
        };
        if reg == 0 || reg == 28 || reg >= 31 {
            return None;
        }
        Some(if bits32 { 160 } else { 0 } + 32 * w + reg as u32)
    }
    /// (bitness, register, width) of probe `index`, if it is one.
    pub const fn decode(index: u32) -> Option<(bool, u8, u32)> {
        if index as usize >= THUNKS {
            return None;
        }
        let (bits32, reg, width) = (index >= 160, (index % 32) as u8, WIDTHS[(index % 160 / 32) as usize]);
        match self::index(bits32, reg, width) {
            Some(_) => Some((bits32, reg, width)),
            None => None,
        }
    }
    /// Probe `index`'s words (all zero for a slot that holds none).
    pub const fn words(index: u32) -> [u32; THUNK_BYTES as usize / 4] {
        let mut w = [0; THUNK_BYTES as usize / 4];
        let Some((bits32, reg, width)) = decode(index) else {
            return w;
        };
        let (a, add) = (reg as u32, 0x9100_0000 | (width - 1) << 10 | (reg as u32) << 5);
        w[0] = 0x9e67_0000; // fmov d0, x0
        w[1] = 0x3940_0380 | super::frame::WATCH_ARMED << 10; // ldrb w0, [x28, #WATCH_ARMED]
        w[2] = 0x3500_0000 | (((BRK - 8) / 4) as u32) << 5; // cbnz w0, brk
        w[3] = add;
        w[4] = if bits32 { 0xaa00_0000 | a << 16 } else { 0x8a20_0000 | a << 5 }; // orr x0, x0, xA | bic x0, xA, x0
        w[5] = if bits32 { 0xd360_fc00 } else { 0xd37f_fc00 }; // lsr x0, x0, #32 | #63
        w[6] = 0xb500_0000 | (((BRK - 24) / 4) as u32) << 5; // cbnz x0, brk
        w[7] = 0x383f_001f | a << 5; // staddb wzr, [xA]
        w[8] = add;
        w[9] = 0x383f_001f; // staddb wzr, [x0]
        w[10] = 0x9e66_0000; // fmov x0, d0
        w[11] = 0xd61f_0000; // br x0
        w[12] = BRK2;
        w
    }
    /// The code-area offset of probe `index`.
    pub const fn offset(index: u32) -> u64 {
        super::cache::PROBES as u64 + THUNK_BYTES * index as u64
    }
    /// The probe at native address `pc` (in the code area's executable alias) and `pc`'s offset in it.
    /// (Any region's alias of the head: a probe runs at its block's, [`super::cache::head_pc`].)
    pub fn at(pc: u64) -> Option<(u32, u64)> {
        let o = super::cache::head_pc(pc).checked_sub(super::cache::PROBES_VA)?;
        let index = (o / THUNK_BYTES) as u32;
        decode(index).map(|_| (index, o % THUNK_BYTES))
    }
    /// The word generated code interrupted at `pc` runs on to in its block: `pc` itself, or for a `pc` in a shared probe the
    /// word after its store's split check, where the probe returns (in x0 at the probe's first word, in d0 after it: its
    /// `fmov d0, x0`). An interrupt that resumes generated code arms a wanted stop in that word's block.
    pub fn returns_to(pc: u64, x0: u64, d0: u64) -> u64 {
        match at(pc) {
            Some((_, 0)) => x0,
            Some(_) => d0,
            None => pc,
        }
    }
    /// The resume after an interrupt that asks nothing of generated code (a spurious INTID, a sample bell; the resident's
    /// `resume_interrupted`): with a stop wanted, the word whose block the tail is built from ([`returns_to`]: never a
    /// probe, where no block is); `None` when no stop is wanted.
    pub fn rearm_at(stop_wanted: bool, pc: u64, x0: u64, d0: u64) -> Option<u64> {
        stop_wanted.then(|| returns_to(pc, x0, d0))
    }
    /// The stub's first word: `adr x0, to` at `at`, if `to` is within reach.
    pub const fn adr_x0(at: u64, to: u64) -> Option<u32> {
        let d = to.wrapping_sub(at) as i64;
        if d < -(1 << 20) || d >= 1 << 20 {
            return None;
        }
        let d = d as u32;
        Some(0x1000_0000 | (d & 3) << 29 | (d >> 2 & 0x7_ffff) << 5)
    }
    /// The target of `w` at `at` if it is `adr x0, target`.
    pub const fn adr_x0_target(w: u32, at: u64) -> Option<u64> {
        if w & 0x9f00_001f != 0x1000_0000 {
            return None;
        }
        let imm = ((w >> 5 & 0x7_ffff) << 2 | w >> 29 & 3) as i32;
        Some(at.wrapping_add(((imm << 11) >> 11) as i64 as u64))
    }
    /// The stub's second word placed at code-area offset `at`: `b` to probe `index`, in the head alias of `at`'s region.
    pub const fn branch_word(at: u64, index: u32) -> u32 {
        0x1400_0000 | (offset(index).wrapping_sub(super::cache::in_region(at)) >> 2) as u32 & 0x3ff_ffff
    }
    /// The probing split stub among `sites` (the block's, whose code `word` reads by offset) that a probe left for with `r`
    /// in x0 (the stub's `adr`): its index. `r`'s offset in the block's code is `ret`.
    pub fn stub_of(sites: &[crate::code_object::Site], word: impl Fn(u64) -> u32, ret: u64) -> Option<usize> {
        sites.iter().position(|s| {
            s.kind == crate::code_object::kind::SPLIT
                && adr_x0_target(word(u64::from(s.native_offset)), u64::from(s.native_offset)) == Some(ret)
        })
    }
}
/// Link points per block: up to 8 literal exits (Variant C regions use up to 8 direct `svc #LINK` slots); admission refuses more.
pub const MAX_LINK_POINTS: usize = 8;
/// The static-register map (FEX `x64::SRA`) admission pins for every block: native registers of RAX..R15, then PF
/// and AF. Guest state is in these registers at every block entry and exit.
pub const SRA: [u8; 18] = [
    4, 7, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 19, 29, 26, 27,
];
/// M2: the static-register map of 32-bit code (FEX `x32::SRA`, its compact plan): EAX..EDI, then PF and AF. The native
/// registers [`SRA`] gives R8..R15 (x12..x17, x19, x29) and XMM8..XMM15 (v24..v31) are scratch registers there.
pub const SRA32: [u8; 10] = [4, 7, 5, 6, 8, 9, 10, 11, 26, 27];
/// The native frame a block is entered with (`Shared::initial`) is built in place: at every entry the resident writes
/// the static registers ([`SRA`]: GPRs, PF, AF), x28, SP, v16..v31, FPCR and FPSR, and nothing writes the rest, which
/// the host zeroes and the resident's start zeroes again. Whether that rest is zero (the host checks it at every stop).
pub fn entry_frame_rest_zero(f: &crate::NativeFrame) -> bool {
    let mut rest = *f;
    for &r in &SRA {
        rest.x[r as usize] = 0;
    }
    (rest.x[28], rest.sp, rest.fpcr, rest.fpsr) = (0, 0, 0, 0);
    rest.q[XMM_VREG..].fill([0; 16]);
    rest == crate::NativeFrame::ZERO
}

/// Guest RFLAGS bits slice-1 code computes (CF PF AF ZF SF OF).
pub const ARITHMETIC_FLAGS: u64 = 0x8d5;

/// The vCPU's x86 architectural state; authoritative while no code runs.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpu {
    /// RAX RCX RDX RBX RSP RBP RSI RDI R8..R15.
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    /// Current privilege level (CS.RPL in a full segment model).
    pub cpl: u64,
    /// CR2 (the page-fault linear address: any 64-bit value; #PF delivery writes it, X1) and, in the field `cr8`, the
    /// local APIC's whole TPR (bits 7:0, X3): CR8 reads and writes its bits 7:4 (SDM Vol.3 11.8.6.1).
    pub cr2: u64,
    pub cr8: u64,
    /// DR0..DR3, DR6, DR7 (MOV DR4/DR5 reach DR6/DR7 while CR4.DE = 0). State only: no breakpoint is armed (S4).
    pub dr: [u64; 6],
    /// ES, CS, SS, DS, FS, GS in the x86 Sreg order ([`SREG_ES`] ..): selector and hidden attributes, limit and base,
    /// as every load leaves them (M2 task 1: the real base and limit of all six). 64-bit mode ignores the bases and
    /// limits but FS's and GS's (flat 64-bit only, plan D1); translated code uses no other base yet. FS.base and
    /// GS.base are the one value x86 keeps (I7): the IA32_FS_BASE/IA32_GS_BASE MSRs, WRFSBASE/WRGSBASE and SWAPGS read
    /// and write `seg[SREG_FS].base`/`seg[SREG_GS].base`, as a segment load does. Authoritative here: the resident
    /// writes them into the guest-state page ([`frame::FS_BASE`], [`frame::GS_BASE`]) at every block entry and never
    /// reads them back (but GS's after CPL-0 code, whose inline SWAPGS exchanges it), so a guest store into the page
    /// changes what that vCPU's prefixed accesses use only until the next `enter`; only the resident changes them (S3).
    /// CS.RPL is [`Cpu::cpl`]; CS's mode is [`Cpu::code_mode`].
    pub seg: [Segment; 6],
    /// LDTR and TR: selector and the hidden base, limit and attributes LLDT/LTR loaded (from 16-byte descriptors).
    pub ldtr: Segment,
    pub tr: Segment,
    pub gdtr: Table,
    pub idtr: Table,
    /// 1 after a MOV SS (its interrupt and debug shadow, SDM Vol.2 MOV); the next system transaction clears it. X2 owns
    /// its effect and its end at the next instruction boundary inside generated code.
    pub mov_ss: u64,
    /// XMM0..XMM15 (I5a), each as two little-endian quadwords (low, high). In FEX's static vector registers v16..v31 while
    /// generated code runs ([`XMM_VREG`]); banked here at every resident entry, so precise faults hold them too.
    pub xmm: [[u64; 2]; 16],
    /// MXCSR (I5a; SDM Vol.1 10.2.3): authoritative here. Its rounding control, FTZ and DAZ become FPCR at every block entry
    /// ([`fpcr`]); the exception flags FEX's code raises accumulate in FPSR and are or-ed in at the next resident entry
    /// ([`mxcsr_flags`]). LDMXCSR/STMXCSR are the resident's transactions.
    pub mxcsr: u64,
    /// The x87 FPU control word (I6; SDM Vol.1 8.1.5): authoritative here, written into the guest-state page
    /// ([`frame::X87_FCW`]) at every block entry; FLDCW, FNINIT, FLDENV and FRSTOR are the resident's transactions. Its
    /// exception masks key the code (I5c: unmasked x87 exceptions, #MF). The rest of the x87 state lives in the page.
    pub fcw: u64,
    /// XCR0 (I5b; SDM Vol.1 13.3): written by XSETBV (one of the profile's [`crate::cpu_profile::XCR0_VALID`]), read by XGETBV and
    /// CPUID.0DH.0:EBX, and the requested-feature bitmap's mask for XSAVE/XRSTOR. Reset 1 (x87 only).
    pub xcr0: u64,
    /// AFP fallback chunk 1: 1 when the host's floating point is that of a host without FEAT_AFP (the real one, or an M4
    /// emulating it under `NATEMU_FEXC_FEATURE_OFF=afp`), 0 as on every AFP host (and for every `Cpu` built before the probe
    /// ran: the loader, `ap_wake`, the drivers' programs). Set once per vCPU by the host, from the `supported` value fexc is
    /// told, before the first lookup (`execution::run`); [`fpcr`], [`x87_fpcr`] and the host's `x87_args` read it. The resident
    /// never writes it, and every copy of the bank (`s.cpu = c`) carries it. Plan section 1.
    pub no_afp: u64,
    /// AFP accurate plan chunk 1: 1 when the process runs in accurate floating-point mode (`--fp accurate`, `NATEMU_FP`), on
    /// every host: the mode itself, 0 in fast mode and for every `Cpu` built before the probe ran. Set once per vCPU from the
    /// compiler's mode in `execution::run`, beside [`Self::no_afp`]; never written by the resident, carried by every copy of the
    /// bank. The code differs only where the mode meets a host without AFP ([`accurate_key`], `code_context` bit 32), and the
    /// program driver reports it as `fp`.
    pub accurate_fp: u64,
    /// Times a block's stack alignment check (fexc `--push-run`: one `and x0, xS, #7; cbnz` for a run of stack stores) found
    /// the guest's stack pointer misaligned: each costs a host-sized round trip (the instruction runs alone in a step block).
    /// From [`STACK_TRAP_LIMIT`] on the vCPU's code is requested without the check (every store checked on its own, which
    /// takes a misaligned stack in line): [`Cpu::code_context`] bit 33 and the host's `--push-run`. Written only by the
    /// resident (cleared by a guest CR3 load); 0 for every `Cpu` built by the host.
    pub stack_traps: u64,
}
/// Stack alignment check firings after which a vCPU's code is translated without the run check (a guest that keeps a
/// misaligned stack pointer pays about 12 us a push per run otherwise; ponytail: per vCPU and address space, not per block:
/// the count clears at every guest CR3 load, so the next space starts with the shared check; a guest that reloads CR3 at
/// every syscall, as with page-table isolation, trips it again after each).
pub const STACK_TRAP_LIMIT: u64 = 16;
/// The first native vector register of XMM0 (FEX's x64 `SRAFPR`: XMM0..XMM15 in v16..v31).
pub const XMM_VREG: usize = 16;
/// MXCSR at reset and as Linux sets it (SDM Vol.1 10.2.3.4: all exceptions masked, round to nearest).
pub const MXCSR_RESET: u64 = 0x1f80;
/// MXCSR bits LDMXCSR may set (MXCSR_MASK of a processor with DAZ, SDM Vol.1 11.6.6): a 1 above is #GP(0).
pub const MXCSR_MASK: u64 = 0xffff;
/// FPCR for generated code under `mxcsr` (FEX compiles with FEAT_AFP, DDI0487 FPCR): AH (x86 NaN and min/max rules) and NEP
/// (scalar results keep the vector's upper lanes) always; FIZ = DAZ, FZ = FTZ (with AH, an output flush only) unless the
/// underflow exception is unmasked (I5c: "If the underflow exception is not masked, the flush-to-zero bit is ignored", SDM
/// Vol.1 10.2.3.3), RMode from RC (x86 00 nearest, 01 down, 10 up, 11 toward zero; Arm RN 00, RP 01, RM 10, RZ 11). With
/// `no_afp` ([`Cpu::no_afp`]) AH, NEP and FIZ stay clear: they are RES0 without FEAT_AFP, and every AFP behaviour in Arm's
/// pseudocode depends on one of them (AFP inventory 0), so an M4 running so is a host without AFP (plan section 1). There FZ
/// flushes inputs and outputs both, so it is set only with DAZ and effective FTZ both (the hardware flush of rows 3 and 6);
/// DAZ alone and FTZ alone flush in software, in code keyed on them ([`daz_key`], [`ftz_key`]; rows 4 and 5).
pub const fn fpcr(mxcsr: u64, no_afp: bool) -> u64 {
    let rmode = [0, 2, 1, 3][(mxcsr >> 13 & 3) as usize];
    let ftz = mxcsr >> 15 & mxcsr >> 11 & 1;
    if no_afp {
        return (mxcsr >> 6 & ftz) << 24 | rmode << 22;
    }
    (1 << 1 | 1 << 2 | (mxcsr >> 6 & 1)) | ftz << 24 | rmode << 22
}
/// FPCR.UFE: trapped underflow (a result tiny before rounding, exact ones too, raises a synchronous exception, EC 0x2C, with
/// the destination and FPSR unchanged). Never trapped while FZ = 1 (the hardware flush of DAZ + FTZ), which accurate mode never runs with.
pub const FPCR_UFE: u64 = 1 << 11;
/// FPCR.IOE: trapped invalid operation (every IOC case raises EC 0x2C with the destination and FPSR unchanged).
pub const FPCR_IOE: u64 = 1 << 8;
/// Trap-once sticky FP flag tracking: active for 32-bit masked fast-mode code without FEAT_AFP, DAZ, or effective FTZ.
pub fn trap_flags_mode(c: &Cpu) -> bool {
    matches!(c.code_mode(), Some(CodeMode::Compat32))
        && c.no_afp != 0
        && c.accurate_fp == 0
        && x87_unmasked(c.fcw) == 0
        && simd_unmasked(c.mxcsr) == 0
        && daz_key(c.mxcsr, true) == 0
        && ftz_key(c.mxcsr, true) == 0
}
/// Whether SSE sticky precision (`MXCSR.PE`, bit 5) is already set and masked (`MXCSR.PM`, bit 12) outside
/// [`trap_flags_mode`]. Part of [`Cpu::code_context`] (bit 37) and fexc's `--pe-set`: explicit-mode `(V)ROUND*`
/// emits `frint{n,m,p,z}` directly without `FPCR` switches, `(V)RCP*`/`(V)RSQRT*` bypasses `mrs/msr FPSR` on
/// safe finite normal lanes, and inline `(V)LDMXCSR` traps if bit 5 (`PE`) is cleared.
pub fn sse_pe_set(c: &Cpu) -> bool {
    c.mxcsr & ((1 << 12) | (1 << 5)) == ((1 << 12) | (1 << 5)) && !trap_flags_mode(c)
}
/// Desired hardware FPCR inside an x87 run for trap-once sticky flag tracking: RMode from `fcw`, plus trap enables for
/// whichever of IOC/DZC/OFC/UFC/IXC (FPSR bits 4:0) are currently clear in `x87_flags_fpsr`.
pub const fn x87_fpcr_trap(fcw: u64, x87_flags_fpsr: u64) -> u32 {
    let rmode = [0u32, 2, 1, 3][(fcw >> 10 & 3) as usize];
    (rmode << 22) | (((!x87_flags_fpsr as u32) & 0x1f) << 8)
}
/// Desired hardware FPCR outside an x87 run for trap-once sticky flag tracking: RMode from `mxcsr`, plus trap enables for
/// whichever of IE/ZE/OE/UE/PE (`mxcsr` bits 0, 2..5 -> FPSR bits 0, 1..4) are currently clear.
pub const fn sse_fpcr_trap(mxcsr: u64) -> u32 {
    let rmode = [0u32, 2, 1, 3][(mxcsr >> 13 & 3) as usize];
    let set = ((mxcsr & 1) | ((mxcsr >> 2 & 0xf) << 1)) as u32;
    (rmode << 22) | (((!set) & 0x1f) << 8)
}
/// AFP accurate plan chunk 3: [`fpcr`] plus the trap enables the mode wants, which the resident's lower-EL vector handles (`fptrap`):
/// UFE in accurate mode without AFP (`accurate` is [`accurate_key`]) wherever FZ = 0, so the masked UE flag of the MIN_NORMAL band is
/// decided per operation, and (chunk 4) IOE everywhere in it, so every NaN result is decided per operation (x86's choice, the default NaN's
/// sign, D); and (chunk 5) never FZ = 1: under DAZ + FTZ the flush is the handler's (UFE traps every tiny result) and row 4's software input
/// flush, so FZ = 0 there. Every other case is [`fpcr`] exactly, so fast mode and every AFP host run as before. x87 never traps:
/// [`x87_fpcr`] is explicit and trap-free wherever this word has a trap bit.
pub const fn fpcr_run(mxcsr: u64, no_afp: bool, mode: u64) -> u64 {
    let base = fpcr(mxcsr, no_afp);
    if !no_afp {
        base
    } else if mode & 1 != 0 {
        base & !(1 << 24) | FPCR_IOE | FPCR_UFE
    } else {
        // Chunk 6 measurement (`NATEMU_FP_TRAPS`): fast mode with the trap enables the gate asks about. UFE wherever FZ = 0 (the hardware flush
        // of DAZ + FTZ keeps FZ = 1, fast mode's contract); the handler patches by fast mode's rule (`fp::stepped`).
        base | if mode & FP_FAST_UFE != 0 && base >> 24 & 1 == 0 { FPCR_UFE } else { 0 } | if mode & FP_FAST_IOE != 0 { FPCR_IOE } else { 0 }
    }
}
/// Bits of [`Cpu::accurate_fp`] above the mode (bit 0): chunk 6's measurement-only fast-mode trap enables (UFE, IOE) on a host without AFP.
/// They change no code but x87's FPCR word ([`x87_fpcr`], keyed by `code_context` bits 14-16), so a winner becomes the default by
/// making these the fast mode's value of `Cpu::accurate_fp`.
pub const FP_FAST_UFE: u64 = 2;
pub const FP_FAST_IOE: u64 = 4;
/// AFP accurate plan chunk 1: 1 when the mode is accurate and the host lacks AFP, else 0: [`Cpu::code_context`] bit 32, and fexc's
/// `--accurate` is sent exactly then. The one place the two inputs meet.
pub const fn accurate_key(accurate_fp: u64, no_afp: u64) -> u64 {
    (accurate_fp & 1 != 0 && no_afp != 0) as u64
}
/// AFP fallback chunk 3a: 1 when `no_afp` and MXCSR.DAZ is set, else 0. Part of [`Cpu::code_context`] (bit 30) and fexc's `--daz`:
/// without AFP, code for DAZ flushes its FP source operands in software.
pub const fn daz_key(mxcsr: u64, no_afp: bool) -> u64 {
    no_afp as u64 & mxcsr >> 6 & 1
}
/// AFP fallback chunk 3a: 1 when `no_afp` and FTZ is effective (MXCSR.FTZ with the underflow mask set, the condition [`fpcr`] and
/// [`mxcsr_flags`] use), else 0. Part of [`Cpu::code_context`] (bit 31) and fexc's `--ftz`.
pub const fn ftz_key(mxcsr: u64, no_afp: bool) -> u64 {
    no_afp as u64 & mxcsr >> 15 & mxcsr >> 11 & 1
}
/// I5c: the MXCSR exceptions whose mask is clear, in flag order (bit 0 IE .. 5 PE); DE left out under DAZ, which never raises
/// it (SDM Vol.1 10.2.3.4). 0 as Linux runs: fexc's `--simd-unmasked`, part of [`Cpu::code_context`].
pub const fn simd_unmasked(mxcsr: u64) -> u64 {
    !(mxcsr >> 7) & 0x3f & if mxcsr & MXCSR_DAZ != 0 { !2 } else { !0 }
}
/// I5c: the FCW exceptions whose mask is clear, in flag order (fexc's `--x87-unmasked`, part of [`Cpu::code_context`]).
pub const fn x87_unmasked(fcw: u64) -> u64 {
    !fcw & FCW_MASKS
}
/// I5c: the FPSR cumulative-flag bits (IOC 0, DZC 1, OFC 2, UFC 3, IXC 4, IDC 7) of x86 exception flags in flag order (IE
/// DE ZE OE UE PE), the order generated code's checks compare in.
pub const fn fpsr_bits(x86: u64) -> u64 {
    (x86 & 1) | (x86 >> 1 & 1) << 7 | (x86 >> 2 & 0xf) << 1
}
/// FPSR's pre-computation flags (IOC, DZC, IDC: invalid, divide-by-zero, denormal; SDM Vol.1 4.9.2, 11.5.3).
pub const FPSR_PRE: u64 = 1 | 2 | 0x80;
/// FPSR.UFC (underflow, tiny before rounding and inexact: Arm's judgement without FEAT_AFP; x86 judges after rounding: [`crate::tiny`]).
pub const FPSR_UFC: u64 = 8;
/// I5c: the FPSR flags an SSE/AVX instruction that raised an unmasked SIMD exception sets in MXCSR (SDM Vol.1 11.5.3.2,
/// 11.5.3.3), from `raised`, its operation's FPSR flags (every element's): with an unmasked pre-computation exception the
/// pre-computation flags only (post-computation conditions are not looked for), else all of them, masked ones included.
/// Without AFP under effective FTZ the check also tests UFC when PE is unmasked (fexc's `SimdCheckMask`: a flush sets UFC and no IXC
/// there), and the UFC kept here becomes UE and PE in [`mxcsr_flags`] (`no_afp`), so a flush with PE unmasked delivers #XM with both set.
pub const fn simd_fault_flags(raised: u64, mxcsr: u64) -> u64 {
    let pre = raised & FPSR_PRE;
    if pre & fpsr_bits(simd_unmasked(mxcsr)) != 0 {
        pre
    } else {
        raised & (FPSR_PRE | 0x1c)
    }
}
/// I5c: what an x87 instruction whose check found an unmasked exception that leaves its operands unaltered sets in FSW, from
/// its check word `w` (its FPSR flags in 7:0, then its stack fault (8), stack overflow (9), invalid operand (10: FIST's NaN or
/// out-of-range source, FST m64's SNaN) and exact tiny result (11: FST m64)) under `fcw`: the exception-word bits (FPSR order,
/// SF in bit 6) and C1 when it is written. By the SDM's precedence (Vol.1 4.9.2, 8.5): a stack fault with IE unmasked is IE
/// and SF, C1 = 1 for an overflow, 0 for an underflow (8.5.1.1); else the unmasked pre-computation exceptions (IE, DE, ZE) set
/// the pre-computation flags only; else an unmasked OE or UE of a store to memory sets that flag alone (no PE) and clears C1
/// (8.5.4, 8.5.5, 4.9.1.6). Nothing else of the instruction is done (TOP and the operands unchanged).
pub const fn x87_fault_flags(w: u64, fcw: u64) -> (u64, Option<bool>) {
    let unmasked = fpsr_bits(x87_unmasked(fcw));
    if w >> 8 & 1 != 0 && unmasked & 1 != 0 {
        return (1 | 0x40, Some(w >> 9 & 1 != 0));
    }
    let pre = w & FPSR_PRE | w >> 10 & 1;
    if pre & unmasked != 0 {
        return (pre, None);
    }
    (w & 4 | (w | w >> 8) & 8, Some(false))
}
/// FSW.ES (error summary) and B (busy): set while an exception flag (FSW 5:0) whose FCW mask is clear is set (SDM Vol.1
/// 8.1.3.1, 8.1.3.3: B reflects ES).
pub const fn fsw_summary(fsw: u64, fcw: u64) -> u64 {
    if fsw & x87_unmasked(fcw) != 0 {
        1 << 7 | 1 << 15
    } else {
        0
    }
}
/// MXCSR exception flags for the FPSR cumulative flags generated code raised under `mxcsr`: IOC -> IE, DZC -> ZE, OFC -> OE,
/// UFC -> UE, IXC -> PE, and IDC -> DE unless DAZ. With FPCR.AH = 1 and FIZ = 0 the M4 sets IDC for a denormal input it
/// does not flush, with x86's precedence (none beside an IE or ZE of the same operation or a NaN operand; not for FP to
/// integer conversions, FRINT* or the reciprocal estimates; the I5a review's measurements, `tests/faults/run_i5a_de.py`). Under DAZ
/// (FIZ = 1) IDC marks a flushed input, where x86 sets no DE. With `no_afp` ([`Cpu::no_afp`]) an FZ flush sets UFC without IXC
/// (inventory 1.7, 1.8), so under effective FTZ (FZ with UM masked, the condition [`fpcr`] uses) UFC also sets PE, as x86 does
/// for a flushed result; without FTZ a UFC comes with IXC already.
pub const fn mxcsr_flags(fpsr: u64, mxcsr: u64, no_afp: bool) -> u64 {
    let ftz = ftz_key(mxcsr, no_afp);
    let pe = fpsr >> 4 | (fpsr >> 3 & ftz);
    let de = if mxcsr & MXCSR_DAZ == 0 {
        fpsr >> 7 & 1
    } else {
        0
    };
    (fpsr & 1)
        | de << 1
        | (fpsr >> 1 & 1) << 2
        | (fpsr >> 2 & 1) << 3
        | (fpsr >> 3 & 1) << 4
        | (pe & 1) << 5
}
/// MXCSR.DAZ (denormal source operands are zeros: no DE).
pub const MXCSR_DAZ: u64 = 1 << 6;
/// FCW after FNINIT (SDM Vol.1 8.1.5): every exception masked, 64-bit precision, round to nearest. A driver-started vCPU
/// has the FNINIT state (FCW 037FH, FSW 0, every tag empty), as QEMU's and FEX's start; RESET's 0040H/5555H is not built.
pub const FCW_INIT: u64 = 0x37f;
/// FCW's exception masks (IM DM ZM OM UM PM, bits 5:0).
pub const FCW_MASKS: u64 = 0x3f;
/// Bit 32 of fexc's `--x87-fpcr` value: without AFP the x87 FPCR can be 0 (nearest rounding, no AH/NEP), which `--x87-fpcr`
/// would read as "none". [`x87_fpcr`] sets it then (only with `no_afp`); the shim loads the low 32 bits.
pub const X87_FPCR_EXPLICIT: u64 = 1 << 32;
/// The FPCR x87 arithmetic runs under for `fcw` (I6): AH and NEP as for SSE (clear with `no_afp`), RMode from FCW.RC (bits
/// 11:10, the same encoding as MXCSR.RC), no flush to zero; 0 when it equals MXCSR's ([`fpcr`]), which blocks are entered
/// with. With `no_afp` a word that differs carries [`X87_FPCR_EXPLICIT`], so it is never 0 (a bare 0 would be that "equal").
/// M2 task 4: 0 too on a host with AFP while every x87 exception is masked: translated code then switches FPCR once per run of
/// x87 instructions and makes the word from FCW.RC as it is when the run starts (tools/fexc/shim/fexc_hook.h, "x87 runs"), so
/// neither the rounding control nor MXCSR's flush bits key the code, and FLDCW is translated. Fast x87 without AFP: the same
/// on a host without AFP in fast mode (fexc's `FexcX87Exact`: only accurate mode keeps the per-operation wrapper there).
pub const fn x87_fpcr(fcw: u64, mxcsr: u64, no_afp: bool, mode: u64) -> u64 {
    if accurate_key(mode, no_afp as u64) == 0 && x87_unmasked(fcw) == 0 {
        return 0;
    }
    let afp = if no_afp { 0 } else { 1 << 1 | 1 << 2 };
    let x87 = afp | [0, 2, 1, 3][(fcw >> 10 & 3) as usize] << 22;
    if x87 == fpcr_run(mxcsr, no_afp, mode) {
        0
    } else if no_afp {
        x87 | X87_FPCR_EXPLICIT
    } else {
        x87
    }
}

/// A segment register's visible selector and hidden part. `attributes` are descriptor bits 47:40 (type, S, DPL, P) in
/// 7:0 and bits 55:52 (AVL, L, D/B, G) in 15:12; a null load leaves 0 (P = 0: unusable). `limit` is byte-granular.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub selector: u16,
    pub attributes: u16,
    pub limit: u32,
    pub base: u64,
}
/// GDTR or IDTR.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub base: u64,
    pub limit: u64,
}
pub const SREG_ES: usize = 0;
pub const SREG_CS: usize = 1;
pub const SREG_SS: usize = 2;
pub const SREG_DS: usize = 3;
pub const SREG_FS: usize = 4;
pub const SREG_GS: usize = 5;
pub const ATTR_P: u16 = 0x80;
pub const ATTR_L: u16 = 1 << 13;
pub const ATTR_D: u16 = 1 << 14;
/// M2 task 3a: the segment registers whose null selector is a code identity bit in 32-bit code (bits 5 to 8, in this
/// order; fexc's `--fs-null`, `--gs-null`, `--ds-null`, `--es-null`). CS and SS cannot be null at CPL 3.
pub const NULL_SREGS: [usize; 4] = [SREG_FS, SREG_GS, SREG_DS, SREG_ES];
/// M2 checkpoint C: the segments whose limits 32-bit user code's translations check ([`Cpu::limited_segment`]).
pub const LIMITED_SREGS: [usize; 2] = [SREG_FS, SREG_GS];
impl Segment {
    pub const NULL: Self = Self {
        selector: 0,
        attributes: 0,
        limit: 0,
        base: 0,
    };
    /// Whether this operand fits the loaded descriptor before adding the base (SDM Vol.3A 5.3).
    /// Real mode checks only the cached expand-up limit. Protected mode also checks the type and B bit.
    pub fn allows(&self, offset: u64, bytes: u64, write: bool, protected: bool) -> bool {
        let a = self.attributes;
        if protected && (a & ATTR_P == 0 || if write { a & 0xa != 2 } else { a & 0xa == 8 }) {
            return false;
        }
        let limit = u64::from(self.limit);
        let (first, last) = if protected && a & 0x1c == 0x14 {
            (limit + 1, if a & ATTR_D != 0 { u64::from(u32::MAX) } else { 0xffff })
        } else {
            (0, limit)
        };
        offset >= first && offset <= last && bytes != 0 && bytes - 1 <= last - offset
    }
    /// `selector` loaded from the 8-byte descriptor `raw` (SDM Vol.3 3.4.5): its attributes, its limit scaled by G, and
    /// the 32-bit base (the low half of a 16-byte system descriptor's).
    pub const fn loaded(selector: u16, raw: u64) -> Self {
        let limit = (raw & 0xffff | (raw >> 32) & 0xf_0000) as u32;
        let g = raw & 1 << 55 != 0;
        Self {
            selector,
            attributes: (raw >> 40) as u16 & 0xf0ff,
            limit: if g { limit << 12 | 0xfff } else { limit },
            base: (raw >> 16) & 0xff_ffff | (raw >> 56) << 24,
        }
    }
}
/// The segments of a driver-started vCPU at `cpl`, as the pinned QEMU stub (`tools/bench/smp/stub_smp.asm`) enters its
/// bodies: CPL 0 CS 0x08 (64-bit code), SS = DS = ES = 0x10 (data), FS = GS null; CPL 3 CS 0x23, SS 0x1b and the rest
/// null (its IRETQ nulls DS/ES). Flat descriptors, accessed bit set.
pub const fn flat_segments(cpl: u64) -> [Segment; 6] {
    let (code, data) = if cpl == 3 {
        (
            Segment::loaded(0x23, 0x00af_fb00_0000_ffff),
            Segment::loaded(0x1b, 0x00cf_f300_0000_ffff),
        )
    } else {
        (
            Segment::loaded(0x08, 0x00af_9b00_0000_ffff),
            Segment::loaded(0x10, 0x00cf_9300_0000_ffff),
        )
    };
    let other = if cpl == 3 { Segment::NULL } else { data };
    [other, code, data, other, Segment::NULL, Segment::NULL]
}
/// GDTR and IDTR at reset (SDM Vol.3 Table 10-1: base 0, limit FFFFH).
pub const TABLE_RESET: Table = Table {
    base: 0,
    limit: 0xffff,
};
/// LDTR and TR at reset (SDM Vol.3 Table 10-1: selector 0, base 0, limit FFFFH, present; an LDT and a busy TSS). The
/// QEMU stub never loads LDTR, so a TI = 1 selector reaches this LDT there too.
pub const LDTR_RESET: Segment = Segment {
    selector: 0,
    attributes: 0x82,
    limit: 0xffff,
    base: 0,
};
pub const TR_RESET: Segment = Segment {
    selector: 0,
    attributes: 0x8b,
    limit: 0xffff,
    base: 0,
};

pub const CR0_PE: u64 = 1;
/// MP, EM, TS (SDM Vol.3 2.5, Table 2-2): recorded; they gate x87/MMX/SSE (#NM, #UD), which no admitted form is yet (I5, I6).
pub const CR0_MP: u64 = 1 << 1;
pub const CR0_EM: u64 = 1 << 2;
pub const CR0_TS: u64 = 1 << 3;
/// CR0.NE (I5c): x87 errors through #MF (native mode); clear, through the FERR# pin (MS-DOS compatibility), which this board
/// does not wire (SDM Vol.1 8.7.2; a pending x87 exception there stops `unsupported_ferr`).
pub const CR0_NE: u64 = 1 << 5;
/// Alignment mask: with RFLAGS.AC at CPL 3, alignment checking (#AC, X2: [`Cpu::alignment_check`]).
pub const CR0_AM: u64 = 1 << 18;
pub const RFLAGS_AC: u64 = 1 << 18;
/// Hard-wired to 1 (SDM vol. 3 §2.5); writes are ignored.
pub const CR0_ET: u64 = 1 << 4;
pub const CR0_WP: u64 = 1 << 16;
pub const CR0_PG: u64 = 1 << 31;
pub const CR4_PAE: u64 = 1 << 5;
pub const CR4_SMEP: u64 = 1 << 20;
pub const CR4_SMAP: u64 = 1 << 21;
pub const CR4_LA57: u64 = 1 << 12;
pub const CR4_PGE: u64 = 1 << 7;
pub const CR4_PCIDE: u64 = 1 << 17;
/// User-mode instruction prevention: SGDT, SIDT, SLDT, SMSW and STR raise #GP(0) at CPL > 0 (SDM Vol.3 2.5).
pub const CR4_UMIP: u64 = 1 << 11;
/// Time stamp disable: RDTSC and RDTSCP raise #GP(0) at CPL > 0 (SDM Vol.3 2.5).
pub const CR4_TSD: u64 = 1 << 2;
/// Debug extensions: MOV DR4/DR5 raise #UD instead of aliasing DR6/DR7 (SDM Vol.3 17.2.2).
pub const CR4_DE: u64 = 1 << 3;
/// RDPMC allowed at CPL > 0.
pub const CR4_PCE: u64 = 1 << 8;
/// SSE enabled (FXSAVE/FXRSTOR save XMM, SSE forms run; else #UD) and unmasked SIMD exceptions as #XM (else #UD).
pub const CR4_OSFXSR: u64 = 1 << 9;
pub const CR4_OSXMMEXCPT: u64 = 1 << 10;
/// CR4.OSXSAVE (I5b): XSAVE/XRSTOR, XGETBV and XSETBV are #UD without it; CPUID.1:ECX.OSXSAVE reads it.
pub const CR4_OSXSAVE: u64 = 1 << 18;
/// DR6 and DR7 in 64-bit mode (SDM Vol.3 17.2.3, 17.2.4; no RTM or bus-lock detection in the profile): bits 63:32
/// reserved (#GP on a write of 1); DR6 writable B0..B3, BD, BS, BT, the rest fixed (1 in 31:16 and 11:4, 0 in 12); DR7
/// writable L0..G3, LE, GE, GD and the R/W, LEN fields, bit 10 fixed 1, bits 11, 12, 14, 15 fixed 0.
pub const DR6_FIXED: u64 = 0xffff_0ff0;
pub const DR6_WRITABLE: u64 = 0xe00f;
pub const DR6_BD: u64 = 1 << 13;
/// DR6.BS (S4): the #DB is a single-step trap (RFLAGS.TF at the start of the instruction that completed).
pub const DR6_BS: u64 = 1 << 14;
pub const DR7_FIXED: u64 = 0x400;
pub const DR7_WRITABLE: u64 = 0xffff_23ff;
pub const DR7_GD: u64 = 1 << 13;
/// DR7 L0..L3, G0..G3: a set bit arms a breakpoint (S4).
pub const DR7_ENABLES: u64 = 0xff;
/// S4: whether DR7 arms breakpoint `n` (L or G: no task switches in IA-32e mode, so both mean the same) and its R/W field
/// (00 execute, 01 write, 10 I/O with CR4.DE, 11 read/write; SDM Vol.3 18.2.4).
pub fn dr7_enabled(dr7: u64, n: usize) -> bool {
    dr7 >> (2 * n) & 3 != 0
}
pub fn dr7_rw(dr7: u64, n: usize) -> u64 {
    dr7 >> (16 + 4 * n) & 3
}
/// S4: the bytes breakpoint `n` covers for a data or I/O breakpoint (SDM Vol.3 18.2.5): LEN 00, 01, 11, 10 = 1, 2, 4, 8
/// bytes, the address's low bits masked by the length (a range is aligned to its length).
pub fn dr_range(dr: &[u64; 6], n: usize) -> (u64, u64) {
    let len = [1, 2, 8, 4][(dr[5] >> (18 + 4 * n) & 3) as usize];
    (dr[n] & !(len - 1), len)
}
/// S4: the DR6 B bits of the armed data breakpoints an access of `width` bytes at linear `va` meets: any byte of the
/// access inside the breakpoint's range, R/W 01 for a write, 11 for a read or a write (SDM Vol.3 18.2.4, 18.2.5). LE and
/// GE are ignored (breakpoints are exact on these processors).
pub fn data_hits(dr: &[u64; 6], va: u64, width: u64, write: bool) -> u64 {
    (0..4)
        .filter(|&n| {
            dr7_enabled(dr[5], n) && matches!((dr7_rw(dr[5], n), write), (1, true) | (3, _))
        })
        .fold(0, |m, n| {
            let (base, len) = dr_range(dr, n);
            m | u64::from(base.wrapping_sub(va) < width || va.wrapping_sub(base) < len) << n
        })
}
/// [`Cpu::dr`] at reset (SDM Vol.3 Table 10-1: DR0..DR3 0, DR6 FFFF0FF0H, DR7 400H).
pub const DR_RESET: [u64; 6] = [0, 0, 0, 0, DR6_FIXED, DR7_FIXED];
/// CR3 bits that do not change a 4-level walk without PCIDE (kept in CR3): 2:0 and 11:5 are ignored; PWT/PCD (4:3)
/// select the PAT entry for the PML4 table's read (SDM Vol.3 5.9.2), which reads coherent guest RAM like every table (M2).
pub const CR3_IGNORED: u64 = 0xfff;
/// PCID stage 1 (docs/restructure/pcid-design.md section 5): with CR4.PCIDE = 1, bits 11:0 of CR3 are the current PCID
/// (SDM Vol.3A 5.5.2, Table 5-13), and bit 63 of a MOV to CR3's source asks for no invalidation (5.10.4.1); bit 63 is never
/// written to CR3 (Vol.2B MOV CR: it reads 0).
pub const CR3_PCID: u64 = 0xfff;
pub const CR3_NOFLUSH: u64 = 1 << 63;
/// MOV to CR3 := `v` under `cr4` (SDM Vol.2B MOV CR, Vol.3A 5.5.2 and 5.10.4.1): `None` for #GP(0), a reserved bit set
/// (bits 63:MAXPHYADDR; bit 63 with PCIDE = 0 among them; with PCIDE = 1 it is the no-flush bit, not reserved); else
/// the value CR3 holds afterwards (bit 63 clear) and whether bit 63 asked for no invalidation (PCIDE = 1 only). Bits
/// 11:0 are not checked: ignored (PWT/PCD among them) without PCIDE, the PCID with it. The 64-bit transaction and the
/// boot-time interpreter both load CR3 through this rule.
pub const fn cr3_write(cr4: u64, v: u64) -> Option<(u64, bool)> {
    let noflush = cr4 & CR4_PCIDE != 0 && v & CR3_NOFLUSH != 0;
    let v = if noflush { v & !CR3_NOFLUSH } else { v };
    if v & !(paging::PA_MASK | CR3_IGNORED) != 0 {
        return None;
    }
    Some((v, noflush))
}
/// The current PCID (SDM Vol.3A 5.10.1): CR3[11:0] with CR4.PCIDE = 1, else 0.
pub const fn current_pcid(cr3: u64, cr4: u64) -> u64 {
    if cr4 & CR4_PCIDE != 0 { cr3 & CR3_PCID } else { 0 }
}
/// MOV to CR4 := `v` (SDM Vol.2B MOV CR, Vol.3A 2.5 and 5.10.1), the checks of every mode: #GP(0) (`false`) for a bit
/// the presented CPU does not support ([`crate::cpu_profile::CR4_VALID`]), for a change of PAE or LA57 while IA-32e mode
/// is active, and for setting PCIDE (0 to 1) while IA-32e mode is not active or CR3[11:0] is not 0. The 64-bit
/// transaction and the boot-time interpreter both check CR4 through this rule.
pub const fn cr4_write_ok(cr3: u64, cr4: u64, efer: u64, v: u64) -> bool {
    let lma = efer & EFER_LMA != 0;
    v & !crate::cpu_profile::CR4_VALID == 0
        && !(lma && (v ^ cr4) & (CR4_PAE | CR4_LA57) != 0)
        && !(v & !cr4 & CR4_PCIDE != 0 && (!lma || cr3 & CR3_PCID != 0))
}
pub const EFER_SCE: u64 = 1;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;

/// The mode the code segment runs in (SDM Vol.3 5.2.1, 3.4.5.1: CS.L and CS.D in IA-32e mode), [`Cpu::code_mode`]. Its
/// value is the code identity's field in bits 4:2 ([`Cpu::code_context`]): 64-bit keeps the 1 that bit 2 always held.
/// Values 4-7 are free for the modes outside IA-32e mode that M2 Part 2 may add (protected, real, virtual-8086); none
/// is built.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeMode {
    /// 64-bit mode: CS.L = 1, CS.D = 0.
    Bits64 = 1,
    /// Compatibility mode, CS.L = 0, with CS.D = 1 (32-bit) or 0 (16-bit). 32-bit code runs at CPL 3 with flat segments
    /// (M2 task 3a, [`Cpu::compat_refused`]); at CPL 0 either stops `unsupported_code_mode`
    /// ([`stop::UNSUPPORTED_CODE_MODE`]).
    Compat32 = 2,
    Compat16 = 3,
}

/// M2 Part 2: the modes the boot-time interpreter runs ([`Cpu::interpreted_mode`]), the plan's R, P16, P32, C16 and C32.
/// Nonzero, so a byte can hold one with 0 for none. Translated code runs none of them: 64-bit code, and compatibility-mode
/// code at CPL 3 (32-bit user code under a 64-bit OS, M2 Part 1), are [`Cpu::code_mode`]'s.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpretedMode {
    /// Real mode (CR0.PE = 0): segment bases and limits from the hidden descriptor cache, CPL 0.
    Real = 1,
    /// Protected mode outside IA-32e mode (CR0.PE = 1, EFER.LMA = 0) with a 16-bit code segment (CS.D = 0; CS.L is
    /// ignored outside IA-32e mode, SDM Vol.3 3.4.5).
    Protected16 = 2,
    /// The same with a 32-bit code segment (CS.D = 1).
    Protected32 = 3,
    /// Compatibility mode (EFER.LMA = 1, CS.L = 0) at CPL 0 with a 16-bit code segment (CS.D = 0).
    Compat16 = 4,
    /// The same with a 32-bit code segment (CS.D = 1).
    Compat32 = 5,
}

/// [`Cpu::code_context`] uses bits 0 to 37 only ([`CODE_CONTEXT_BITS`]; its code mode field, bits 4:2, holds 0 to 3).
pub const CODE_CONTEXT_BITS: u32 = 38;
/// M2 Part 2: the bit every context of a boot-time interpreter record has and no [`Cpu::code_context`] has, so a lookup in
/// translatable state never finds one ([`interpreted_context`]).
pub const INTERPRETED_CONTEXT: u64 = 1 << 63;
const _: () = assert!(INTERPRETED_CONTEXT >> CODE_CONTEXT_BITS != 0);
/// M2 Part 2: the context an interpreter record is cached under ([`cache::INTERPRETED`]): [`INTERPRETED_CONTEXT`], the
/// interpreted mode in bits 4:2 and the CPL in bits 1:0. Never [`cache::NO_CONTEXT`].
pub const fn interpreted_context(mode: InterpretedMode, cpl: u64) -> u64 {
    INTERPRETED_CONTEXT | (mode as u64) << 2 | cpl & 3
}
const _: () = assert!(interpreted_context(InterpretedMode::Compat32, 3) != cache::NO_CONTEXT);
/// M2 Part 2: the key an interpreter record of `cpu`'s code is cached under: [`interpreted_context`] and CS.D in bit 5,
/// which decides the decode and which real mode's classification does not hold (a 32-bit code segment loaded before PE
/// was cleared); `None` when the state is not interpreted.
pub fn interpreted_key(cpu: &Cpu) -> Option<u64> {
    let d = u64::from(cpu.seg[SREG_CS].attributes & ATTR_D != 0);
    Some(interpreted_context(cpu.interpreted_mode()?, cpu.cpl) | d << 5)
}

impl Cpu {
    /// M2 Part 2: the mode the boot-time interpreter runs this state in, from CR0.PE, EFER.LMA, the hidden CS.L and CS.D
    /// and the CPL; `None` for a state the translator runs or none runs. Interpretable exactly when EFER.LMA = 0, or at CPL
    /// 0 with a code segment that is not a 64-bit one (CS.L = 0): never for CPL 3 code under a 64-bit OS (whose 32-bit user
    /// code is translated), so every rule the interpreter widens is gated on this, never on "not 64-bit code" (which the
    /// resident reads as 32-bit user code: `same_mode`, `far_return`, the address helpers). Outside IA-32e mode the CPL
    /// is not looked at (in real mode it is 0; other CPLs are the interpreter's to refuse), nor is CS.L (ignored there,
    /// so L = D = 1 is a 32-bit segment), nor are paging, RFLAGS.VM or CR4. EFER.LMA = 1 implies CR0.PE = CR0.PG = 1
    /// (IA-32e mode is active only with paging on, SDM Vol.3 "Initializing IA-32e Mode"); a state against that is
    /// classified by LMA alone.
    pub fn interpreted_mode(&self) -> Option<InterpretedMode> {
        let cs = self.seg[SREG_CS].attributes;
        let d = cs & ATTR_D != 0;
        if self.efer & EFER_LMA == 0 {
            Some(if self.cr0 & CR0_PE == 0 {
                InterpretedMode::Real
            } else if d {
                InterpretedMode::Protected32
            } else {
                InterpretedMode::Protected16
            })
        } else if self.cpl == 0 && cs & ATTR_L == 0 {
            Some(if d {
                InterpretedMode::Compat32
            } else {
                InterpretedMode::Compat16
            })
        } else {
            None
        }
    }
    /// Walk controls for 4-level long-mode paging at CPL 0 or 3; `None` for any other paging mode (paging off,
    /// legacy/PAE, LA57, SMAP: not supported by this slice), CPL 1 or 2, and for a CR3 with bits above the
    /// physical-address width set. [`CR3_IGNORED`] bits are ignored. The code segment's mode is [`Self::code_mode`] (M2
    /// task 1 split the two; no caller runs other than 64-bit code yet). Alignment checking (CR0.AM, RFLAGS.AC, CPL 3;
    /// SDM Vol.3 7.15 #AC) runs since X2: generated code then runs with SCTLR_EL1.A, and the resident's explicit CPL 3
    /// accesses check it.
    pub fn paging(&self) -> Option<Control> {
        let long = self.cr0 & (CR0_PE | CR0_PG) == CR0_PE | CR0_PG
            && self.cr4 & CR4_PAE != 0
            && self.cr4 & (CR4_LA57 | CR4_SMAP) == 0
            && self.efer & (EFER_LME | EFER_LMA) == EFER_LME | EFER_LMA;
        (long && matches!(self.cpl, 0 | 3) && self.cr3 & !(paging::PA_MASK | CR3_IGNORED) == 0)
            .then_some(Control {
                cr3: self.cr3 & paging::PA_MASK,
                cpl: self.cpl,
                wp: u64::from(self.cr0 & CR0_WP != 0),
                nxe: u64::from(self.efer & EFER_NXE != 0),
                smep: u64::from(self.cr4 & CR4_SMEP != 0),
            })
    }
    /// The code segment's mode from CS.L and CS.D; `None` for L = D = 1 (reserved: a load of it is #GP, SDM Vol.3
    /// 5.2.1). IA-32e mode is taken as given: every place that runs code requires [`Self::paging`] (EFER.LMA) too, and
    /// the modes outside it (M2 Part 2, not built) would be told apart here.
    /// A table, not a `match`: the resident (built without jump tables) made the match a chain of branches in
    /// [`Self::code_context`], which every block lookup computes.
    pub fn code_mode(&self) -> Option<CodeMode> {
        const _: () = assert!(ATTR_L == 1 << 13 && ATTR_D == 1 << 14);
        // Indexed by L (bit 0) and D (bit 1).
        const MODES: [Option<CodeMode>; 4] = [Some(CodeMode::Compat16), Some(CodeMode::Bits64), Some(CodeMode::Compat32), None];
        MODES[usize::from(self.seg[SREG_CS].attributes >> 13 & 3)]
    }
    /// M2 task 3a: why compatibility-mode code at CPL 3 cannot run under the bank's segments, as the selector to name in
    /// the #GP that ends it (a recorded deviation: x86 runs such code, translated code would run it wrongly without a
    /// sign), or `None` when it can (and in 64-bit mode, which ignores these fields). Translated 32-bit code adds no
    /// CS/DS/ES/SS base and checks no limit or access right, so it runs only 32-bit code (CS.D = 1) on a 32-bit stack
    /// (SS.B = 1) with all four flat: base 0, limit 4 GiB, and for SS/DS/ES a writable, expand-up data segment. A null
    /// DS or ES runs: x86 faults at its first use, which is a code identity bit ([`Self::null_segment`]). Checked where
    /// the code identity is chosen (the resident's `find`), not at segment loads: a based DS loaded in 64-bit code is
    /// legal.
    pub fn compat_refused(&self) -> Option<u16> {
        // (At CPL 0 compatibility-mode code is the resident's stop, not a guest fault.)
        if self.cpl != 3 || self.code_mode() == Some(CodeMode::Bits64) {
            return None;
        }
        let flat = |s: &Segment| s.base == 0 && s.limit == u32::MAX;
        let data = |s: &Segment| flat(s) && s.attributes & 0x9e == 0x92;
        let (cs, ss) = (&self.seg[SREG_CS], &self.seg[SREG_SS]);
        if self.code_mode() != Some(CodeMode::Compat32) || !flat(cs) {
            return Some(cs.selector);
        }
        if !data(ss) || ss.attributes & ATTR_D == 0 {
            return Some(ss.selector);
        }
        [SREG_DS, SREG_ES]
            .into_iter()
            .map(|r| &self.seg[r])
            .find(|s| s.attributes & ATTR_P != 0 && !data(s))
            .map(|s| s.selector)
    }
    /// x86 alignment checking is on (SDM Vol.3 7.15 #AC: CR0.AM, RFLAGS.AC and CPL 3; X2).
    pub fn alignment_check(&self) -> bool {
        self.cr0 & CR0_AM != 0 && self.rflags & RFLAGS_AC != 0 && self.cpl == 3
    }
    /// S4: whether DR7 arms a data breakpoint (R/W 01 or 11).
    pub fn data_breakpoints(&self) -> bool {
        (0..4).any(|n| dr7_enabled(self.dr[5], n) && dr7_rw(self.dr[5], n) & 1 != 0)
    }
    /// Whether BT/BTS/BTR/BTC memory forms are cut as system instructions (`--alignment-gated`): under alignment checking
    /// (X2), and while a data breakpoint is armed (S4: FEX accesses only the byte holding the bit, x86 the operand-sized
    /// unit, which the resident checks).
    pub fn bit_tests_cut(&self) -> bool {
        self.alignment_check() || self.data_breakpoints()
    }
    /// S4: the linear addresses of the armed instruction breakpoints (DR7 Ln/Gn with R/W = 00; DRn, matched against RIP:
    /// CS.base is 0 in 64-bit mode). LEN is ignored: the SDM requires 00 for them and leaves other values undefined
    /// (Vol.3 18.2.5); this matches the address exactly, as pinned QEMU does. The host ends every block before each
    /// one, so each is the first instruction of whatever runs it, and the resident checks it there.
    pub fn code_breakpoints(&self) -> impl Iterator<Item = u64> + '_ {
        (0..4)
            .filter(|&n| dr7_enabled(self.dr[5], n) && dr7_rw(self.dr[5], n) == 0)
            .map(|n| self.dr[n])
    }
    /// What code at a RIP is compiled and cached under besides the RIP and its source bytes (K1: not CR3; a block's
    /// guest-physical source pages are checked against the current tables instead): a word of the CPL, the code mode
    /// (bits 4:2, [`CodeMode`]: 64-bit is 1, the bit 2 every identity had before the field; 0 when there is none), in
    /// 32-bit code a null FS, GS, DS and ES (bits 5 to 8, [`NULL_SREGS`]; M2 task 3a: an access through a null segment
    /// is #GP(0) there, SDM Vol.3 3.4.4, so a translation cuts every access through one of them; 64-bit mode uses a
    /// null FS's or GS's base and ignores DS and ES, so no bit), and
    /// the SSE gating bits (I5a: CR0.EM, CR0.TS, CR4.OSFXSR; a translation cuts every SSE form when they gate it, so a
    /// block is never entered under other gating than it was made for, even should a control change ever keep the
    /// code), CR0.MP (I6: WAIT's gating with TS), the x87 rounding when it differs from MXCSR's (bit 14 and FCW.RC in
    /// 16:15: a translation runs x87 arithmetic under that FPCR), and alignment checking (X2: a translation under it
    /// cuts every BT* memory form, and RFLAGS.AC changes without dropping code).
    /// I8: the VEX AVX forms run (SDM Vol.1 13.2, Vol.2 2.8: no #UD) only with CR4.OSXSAVE and XCR0[2:1] = 11b; CR0.TS still
    /// makes them #NM. Part of [`Self::code_context`] (XSETBV changes XCR0 without a flush).
    pub fn avx_enabled(&self) -> bool {
        self.cr4 & CR4_OSXSAVE != 0 && self.xcr0 & 6 == 6
    }
    /// M2 task 3a: `sreg` (one of [`NULL_SREGS`]) holds a null selector while 32-bit code runs ([`Self::code_context`]
    /// bits 5 to 8).
    pub fn null_segment(&self, sreg: usize) -> bool {
        self.code_mode() == Some(CodeMode::Compat32) && self.seg[sreg].attributes & ATTR_P == 0
    }
    /// M2 checkpoint C: `sreg` (FS or GS, [`LIMITED_SREGS`]) is loaded while 32-bit user code runs and is not a writable
    /// expand-up data segment with a 4 GiB limit ([`Self::code_context`] bits 34 and 35). Under such a segment an offset
    /// can be out of range or the access of the wrong kind, so a translation checks each instruction's operand through it
    /// ([`Self::compat_segment_records`]); under any other the code has no check. A null segment is the null bit's.
    pub fn limited_segment(&self, sreg: usize) -> bool {
        let seg = &self.seg[sreg];
        self.cpl == 3
            && self.code_mode() == Some(CodeMode::Compat32)
            && seg.attributes & ATTR_P != 0
            && !(seg.attributes & 0x9e == 0x92 && seg.limit == u32::MAX)
    }
    /// The two FS/GS records the inline operand check of 32-bit user code reads: `(limit + 1) << 32 | base` for a present,
    /// writable, expand-up data segment whose limit is below 4 GiB, else 0. The check passes when
    /// `(limit + 1) - width - offset >= 0`, so the record 0 passes nothing (no width is 0) and the resident decides every
    /// access through such a segment (read-only, expand-down and code segments; outside 32-bit user code).
    pub fn compat_segment_records(&self) -> [u64; 2] {
        if self.cpl != 3 || self.efer & EFER_LMA == 0 || self.code_mode() != Some(CodeMode::Compat32) {
            return [0; 2];
        }
        LIMITED_SREGS.map(|r| {
            let seg = &self.seg[r];
            if seg.attributes & 0x9e == 0x92 && seg.limit != u32::MAX {
                (u64::from(seg.limit) + 1) << 32 | u64::from(seg.base as u32)
            } else {
                0
            }
        })
    }
    pub fn code_context(&self) -> u64 {
        let bit = |on: bool, n: u32| u64::from(on) << n;
        let word = self.cpl & 3
            | self.code_mode().map_or(0, |m| m as u64) << 2
            | NULL_SREGS.iter().enumerate().fold(0, |w, (k, &r)| w | bit(self.null_segment(r), 5 + k as u32))
            // (Bits 3-8 held CR0.PG/WP, CR4.PGE/PCIDE/SMEP and EFER.NXE before K1: a change of one is
            // a global TLB flush, after which a block's fetch is walked again under the new controls before it runs.)
            | bit(self.cr0 & CR0_EM != 0, 9)
            | bit(self.cr0 & CR0_TS != 0, 10)
            | bit(self.cr4 & CR4_OSFXSR != 0, 11)
            | bit(self.bit_tests_cut(), 12)
            | bit(self.cr0 & CR0_MP != 0, 13)
            | (x87_fpcr(self.fcw, self.mxcsr, self.no_afp != 0, self.accurate_fp) != 0) as u64 * (1 | (self.fcw >> 10 & 3) << 1) << 14
            | bit(self.avx_enabled(), 17)
            // I5c: the unmasked MXCSR and FCW exceptions (0 with every exception masked): a translation checks each
            // floating-point instruction for them.
            | simd_unmasked(self.mxcsr) << 18
            | x87_unmasked(self.fcw) << 24
            // AFP fallback chunk 3a: without AFP, the code of DAZ and of effective FTZ differs (0 with AFP).
            | daz_key(self.mxcsr, self.no_afp != 0) << 30
            | ftz_key(self.mxcsr, self.no_afp != 0) << 31
            // AFP accurate plan chunk 1: accurate mode without AFP only; on an AFP host accurate mode changes no code, so no bit.
            | accurate_key(self.accurate_fp, self.no_afp) << 32
            // Misaligned stack pointers keep tripping the run check: code without it (`--push-run` not asked).
            | u64::from(self.stack_traps >= STACK_TRAP_LIMIT) << 33
            // M2 checkpoint C: FS, GS not a flat-limit segment in 32-bit user code: code that checks operands through it.
            | bit(self.limited_segment(SREG_FS), 34)
            | bit(self.limited_segment(SREG_GS), 35)
            // CPL-3 inline RDTSC: keyed on CR4.TSD at CPL 3 so RDTSC raises #GP(0) when TSD = 1.
            | bit(self.cpl == 3 && self.cr4 & CR4_TSD != 0, 36)
            // SSE sticky PE already set and masked outside trap_flags_mode (`--pe-set`).
            | bit(sse_pe_set(self), 37);
        word
    }
}

/// FEX's flag registers for guest `rflags`: (NZCV with C = !CF, PF register, AF register).
/// FEX keeps PF as a byte whose parity is the flag (PF = parity((pf & 0xff) ^ 1)) and
/// AF as bit 4 of `af ^ pf`.
pub fn native_flags(rflags: u64) -> (u64, u64, u64) {
    let bit = |n: u32| (rflags >> n) & 1;
    let nzcv = bit(7) << 31 | bit(6) << 30 | (bit(0) ^ 1) << 29 | bit(11) << 28;
    let pf = bit(2) ^ 1;
    (nzcv, pf, (bit(4) << 4) ^ pf)
}
/// Guest RFLAGS after code ran: `rflags` with its arithmetic flags replaced from
/// FEX's registers; `cf_inverted` as recorded for the location (block exits: true).
pub fn guest_flags(rflags: u64, nzcv: u64, pf: u64, af: u64, cf_inverted: bool) -> u64 {
    let flags = (((nzcv >> 29) & 1) ^ u64::from(cf_inverted))
        | u64::from((pf as u8 ^ 1).count_ones() & 1) << 2
        | ((af ^ pf) & 16)
        | ((nzcv >> 30) & 1) << 6
        | ((nzcv >> 31) & 1) << 7
        | ((nzcv >> 28) & 1) << 11;
    (rflags & !ARITHMETIC_FLAGS) | flags
}

/// `State::request` / `State::reply`.
pub const NONE: u64 = 0;
pub const REQUEST_TRANSLATE: u64 = 1;
/// Translate only the instruction at `cpu.rip` (`max_instructions = 1`) for the single-step slot.
pub const REQUEST_STEP: u64 = 2;
/// `REUSE_CHECK` verification translation request: identical payload and reply contract to [`REQUEST_TRANSLATE`],
/// excluded from ordinary request counts (`ordinary_requests`) and `requests.mappings`.
pub const REQUEST_CHECK_TRANSLATE: u64 = 3;
pub const REPLY_ADMITTED: u64 = 1;
/// The host ends the vCPU's run at this request (its stop is the host's: `stop_at` reached, a fetch fault, no code):
/// the resident halts with [`stop::PARKED`].
pub const REPLY_PARK: u64 = 2;
/// The instruction at `cpu.rip` is a system instruction, decoded by the host into `State::system` from the bytes it
/// was asked to translate; nothing is staged. The resident executes it as a transaction ([`system`]); for a translate
/// request it first keeps the decode in its code cache as a block without code ([`cache::SYSTEM`], K2), so the
/// instruction is decoded once per translation, like a block, and later runs need no host exit.
pub const REPLY_SYSTEM: u64 = 3;
/// The bytes of `cpu.rip`'s page ran out before the block (or the instruction) ended: the resident walks the next page
/// for an instruction fetch (marking it, for a translate request) and asks again with its result in `State::fetch` /
/// `State::fetch_fault`.
pub const REPLY_NEXT_PAGE: u64 = 4;
/// The instruction fetch at `cpu.rip` faults (`State::fetch_fault`: RIP's page, or the next one an instruction crossing
/// into it needs): nothing is staged; the resident delivers the exception (X1a).
pub const REPLY_FETCH_FAULT: u64 = 5;
/// M3 (numbered apart from the other chunks' kinds): complete the device access described by the [`Mmio`] record; the
/// host answers [`REPLY_DEVICE`] with the record's reply half.
pub const REQUEST_DEVICE: u64 = 0x30;
pub const REPLY_DEVICE: u64 = 0x30;
/// K2: the vCPU's entropy pool ([`Entropy`]) is empty at an RDRAND: the host tops it up (as at every exit) and answers
/// [`REPLY_ENTROPY`].
pub const REQUEST_ENTROPY: u64 = 0x31;
pub const REPLY_ENTROPY: u64 = 0x31;
/// L3: one I/O port access described by the [`Mmio`] record (`gpa` holds the port, 0..=0xffff); the host performs it on
/// its port bus (devices, or the unassigned-port rule) and answers [`REPLY_PORT`] with the record's reply half.
pub const REQUEST_PORT: u64 = 0x32;
pub const REPLY_PORT: u64 = 0x32;
/// L3 (amendment): a read touched the guest-physical page `Mmio::gpa` that is not RAM and that no resident device claims:
/// the host answers [`REPLY_PAGE`] with `Mmio::status` [`mmio::DONE`] (unassigned: the resident shadows it read-only onto
/// the shared all-ones page, `crate::ALL_ONES_IPA`; the host counts the fill), [`mmio::CLAIMED`] (a device's: the device
/// path) or [`mmio::UNASSIGNED`] (unassigned under the strict switch: refused).
pub const REQUEST_PAGE: u64 = 0x33;
pub const REPLY_PAGE: u64 = 0x33;
/// L4a: the interrupt controllers, through the [`Mmio`] record: `write` 1, the EOI broadcast of the level-triggered
/// vector in `value` (a LAPIC's EOI of a vector whose TMR bit is set); `write` 0, the INTA cycle of an ExtINT taken from
/// LINT0, the 8259's vector returned in `value`. The host answers [`REPLY_IRQ`] with `status` [`mmio::DONE`].
pub const REQUEST_IRQ: u64 = 0x34;
pub const REPLY_IRQ: u64 = 0x34;
/// Poll the host-owned operation accepted by the preceding device request. No token or second
/// access is supplied by the resident. While pending, the resident can acknowledge RAM windows.
pub const REQUEST_DEVICE_POLL: u64 = 0x35;
pub const REPLY_DEVICE_POLL: u64 = 0x35;
/// Port access completed; commit its architectural effects, then cooperate with device draining.
pub const REPLY_PORT_POWER: u64 = 0x36;
/// No guest continuation: the resident services copy windows between nonblocking drain polls.
pub const REQUEST_POWER_POLL: u64 = 0x36;
pub const REPLY_POWER_POLL: u64 = 0x36;

/// A request's instruction fetch, walked by the resident (`State::fetch_fault`): why the walk of the last page it walked
/// failed — kind, then the #PF address and error code for [`fetch::PAGE`].
pub mod fetch {
    use crate::paging::Fault;
    pub const NONE: u64 = 0;
    pub const PAGE: u64 = 1;
    pub const NONCANONICAL: u64 = 2;
    pub const UNSUPPORTED: u64 = 3;
    /// The page lies outside guest RAM (a device page: code is fetched only from guest RAM, of any memory type).
    pub const NOT_RAM: u64 = 4;
    pub fn encode(f: Fault) -> [u64; 3] {
        match f {
            Fault::Page { address, error } => [PAGE, address, error],
            Fault::Noncanonical => [NONCANONICAL, 0, 0],
            Fault::Unsupported | Fault::Contended => [UNSUPPORTED, 0, 0],
        }
    }
    /// The walk's fault ([`NOT_RAM`] and [`NONE`] have none).
    pub fn decode([kind, address, error]: [u64; 3]) -> Option<Fault> {
        match kind {
            PAGE => Some(Fault::Page { address, error }),
            NONCANONICAL => Some(Fault::Noncanonical),
            UNSUPPORTED => Some(Fault::Unsupported),
            _ => None,
        }
    }
}

/// A system instruction (FEX cuts every block before one) as the host decoded it, for the resident to execute with
/// x86 semantics: privilege, prefix and operand checks, the architectural effect, RIP past the instruction (`length`
/// bytes) and the invalidation its semantics require. RFLAGS are unchanged. Register numbers are x86 (RAX = 0 .. R15).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct System {
    /// [`system::MOV_TO_CR`] ..
    pub kind: u32,
    pub length: u32,
    /// The instruction has a LOCK prefix (#UD).
    pub lock: u32,
    /// MOV CR/DR: the control or debug register number (0..15, REX.R included) and the general register. MOV to/from
    /// Sreg: the segment register (ModRM.reg, 0..7; 6, 7 and MOV to CS are #UD). An r/m operand that is a register
    /// (`memory` = 0): `reg`.
    pub cr: u32,
    pub reg: u32,
    /// A memory operand (INVLPG, descriptor-table and segment forms, far JMP/CALL): base register ([`system::RIP`] for
    /// RIP-relative, [`system::NO_REG`] for none), index register ([`system::NO_REG`]: none), scale (a shift, 0..3) and
    /// displacement, sign-extended; the address size in `prefixes` (16-bit forms name BX, BP, SI and DI as base and
    /// index). RET far: `disp` is the imm16 released.
    pub base: u32,
    pub index: u32,
    pub scale: u32,
    pub disp: i64,
    /// 1: the r/m operand is the memory operand above.
    pub memory: u32,
    /// Operand size in bytes where the form has one: a register written by MOV r, Sreg / SLDT / STR (2: its low 16 bits;
    /// 4, 8: the selector zero-extended), the offset of a far pointer and the width of RET far / IRET pops (4 or 8).
    pub size: u32,
    /// The memory operand's segment register ([`SREG_ES`] ..): its override, else its default (SS for an rSP or rBP base,
    /// else DS), which decides #SS(0) or #GP(0) for a non-canonical address; INS's is ES, OUTS's its source's. In 64-bit
    /// mode CS/DS/ES/SS prefixes are ignored (owner decision of November 3, the reference AMD machine) and only FS and GS
    /// add a base (the last FS/GS prefix). 0 without a memory operand.
    pub segment: u32,
    /// [`system::REP`] (INS/OUTS: an F3 prefix) and the address size of a memory operand or of INS/OUTS
    /// ([`system::ADDRESS32`], [`system::ADDRESS16`]: rSI/rDI and rCX for INS/OUTS); else 0.
    pub prefixes: u32,
}
pub mod system {
    /// CR `cr` := GPR `reg`; GPR `reg` := CR `cr`.
    pub const MOV_TO_CR: u32 = 1;
    pub const MOV_FROM_CR: u32 = 2;
    pub const INVLPG: u32 = 3;
    /// EDX:EAX := MSR ECX; MSR ECX := EDX:EAX (the profile's MSRs, [`crate::cpu`]).
    pub const RDMSR: u32 = 4;
    pub const WRMSR: u32 = 5;
    /// Test drivers only (no x86 instruction; the host's decoder never yields it): the `length`-byte instruction at RIP
    /// is replaced by a change of the CPL to `cr` (0 or 3) at any CPL, through the resident's general CPL change.
    pub const SET_CPL: u32 = 6;
    /// CPUID (any CPL, serialising), RDTSC and RDTSCP (#GP at CPL > 0 with CR4.TSD).
    pub const CPUID: u32 = 7;
    pub const RDTSC: u32 = 8;
    pub const RDTSCP: u32 = 9;
    /// DR `cr` := GPR `reg`; GPR `reg` := DR `cr`.
    pub const MOV_TO_DR: u32 = 10;
    pub const MOV_FROM_DR: u32 = 11;
    /// RDPMC (the profile has no performance counters: always #GP(0) or #UD).
    pub const RDPMC: u32 = 12;
    /// LGDT/LIDT m16&64, SGDT/SIDT m (memory operand); `size` the operand size: 8 in 64-bit mode (a 10-byte image), else 4
    /// or 2 (a 6-byte image: LGDT/LIDT keep 24 bits of the base at 2, SGDT/SIDT store 32). The resident dispatches these
    /// by ranges of kinds (the runtime may not use jump tables, `tests/static/check_resident_stack.py`): keep each group
    /// contiguous.
    pub const LGDT: u32 = 13;
    pub const LIDT: u32 = 14;
    pub const SGDT: u32 = 15;
    pub const SIDT: u32 = 16;
    /// SLDT/STR r/m and MOV r/m := Sreg `cr` (`size` for a register destination).
    pub const SLDT: u32 = 17;
    pub const STR: u32 = 18;
    pub const MOV_FROM_SREG: u32 = 19;
    /// LLDT/LTR r/m16 and MOV Sreg `cr` := r/m16.
    pub const LLDT: u32 = 20;
    pub const LTR: u32 = 21;
    pub const MOV_TO_SREG: u32 = 22;
    /// JMP/CALL far through a memory m16:`size` pointer; M2 task 3b, 32- and 16-bit code: through an immediate pointer
    /// (`ea`, `9a`; `memory` 0) whose offset is `disp` and selector `cr`.
    pub const JMP_FAR: u32 = 23;
    pub const CALL_FAR: u32 = 24;
    /// RET far (`size`-byte pops, `disp` released) and IRET (`size`-byte pops).
    pub const RET_FAR: u32 = 25;
    pub const IRET: u32 = 26;
    /// A LOCK prefix on an instruction that is not lockable (I3; SDM Vol.2 "LOCK"): #UD, whatever the instruction (fexc
    /// cuts it as a system instruction; `lock` is 1, `length` is not used: the fault leaves RIP at the instruction).
    pub const LOCK_UD: u32 = 0xf0;
    /// Software interrupts and #UD instructions (X1a), delivered through the IDT by the resident: INT n (`cr` = n,
    /// `length` past the immediate), INT3 (`cc`), INTO (`ce`, 32- and 16-bit code: #OF when OF = 1, M2 task 3b) and UD0/UD1/UD2 (`0f ff`, `0f b9`,
    /// `0f 0b`: #UD; their ModRM is not decoded, `length` is not used: the fault leaves RIP at the instruction).
    pub const INT: u32 = 27;
    pub const INT3: u32 = 28;
    pub const INTO: u32 = 29;
    pub const UD: u32 = 30;
    /// LDMXCSR/STMXCSR m32 (I5a; `0f ae /2`, `/3`): MXCSR from or to the memory operand, gated like any SSE form.
    pub const LDMXCSR: u32 = 31;
    pub const STMXCSR: u32 = 32;
    /// An SSE instruction under CR0.EM, CR0.TS or without CR4.OSFXSR (I5a; fexc cut it, `--sse-gated`): #UD or #NM from the
    /// bank's controls (`length` is not used: the fault leaves RIP at the instruction).
    pub const SSE_GATED: u32 = 33;
    /// A VEX-encoded AVX/AVX2/FMA/F16C instruction without CR4.OSXSAVE, with XCR0[2:1] != 11b, or under CR0.TS (I8; fexc cut
    /// it, `--avx-gated`): #UD, else #NM, from the bank's controls (SDM Vol.2 2.8; `length` is not used).
    pub const AVX_GATED: u32 = 49;
    /// VLDMXCSR/VSTMXCSR m32 (I8; `VEX.L0.0F.WIG ae /2`, `/3`): LDMXCSR/STMXCSR's transaction without their CR0.EM/CR4.OSFXSR
    /// gating (fexc cut them under the AVX gating, `--avx-gated`, which the resident raises as [`AVX_GATED`]).
    pub const VLDMXCSR: u32 = 50;
    pub const VSTMXCSR: u32 = 51;
    /// An MMX instruction (EMMS included; I9: fexc cut it, `--x87-gated`) under CR0.EM (#UD) or CR0.TS (#NM), from the bank's
    /// controls (SDM Vol.3 Table 12-1; CR4.OSFXSR does not gate MMX forms; `length` is not used).
    pub const MMX_GATED: u32 = 52;
    /// PCID stage 1: INVPCID r, m128 (`66 0f 38 82 /r`, a memory operand only: the register form is #UD; SDM Vol.2A
    /// INVPCID): `reg` the type register, `size` its width (8 in 64-bit mode, else 4); the 16-byte descriptor (bits 11:0
    /// the PCID, 63:12 reserved, 127:64 the linear address) is the memory operand.
    pub const INVPCID: u32 = 53;
    /// S3: SWAPGS (`0f 01 f8`), SYSCALL (`0f 05`), SYSRET (`0f 07`, `size` 8 with REX.W, else 4: compatibility mode).
    pub const SWAPGS: u32 = 34;
    pub const SYSCALL: u32 = 35;
    pub const SYSRET: u32 = 36;
    /// RDFSBASE/RDGSBASE/WRFSBASE/WRGSBASE `reg` (`f3 0f ae /0../3`, register; `size` 4 or 8).
    pub const RDFSBASE: u32 = 37;
    pub const RDGSBASE: u32 = 38;
    pub const WRFSBASE: u32 = 39;
    pub const WRGSBASE: u32 = 40;
    /// LAR/LSL GPR `cr` := r/m16 (`0f 02`, `0f 03`; `size` of the destination); VERR/VERW r/m16 (`0f 00 /4`, `/5`).
    pub const LAR: u32 = 41;
    pub const LSL: u32 = 42;
    pub const VERR: u32 = 43;
    pub const VERW: u32 = 44;
    /// RDRAND `reg` (`0f c7 /6`, register; `size` 2, 4 or 8): a value of the entropy service ([`super::Entropy`]).
    pub const RDRAND: u32 = 45;
    /// WBINVD, INVD and WBNOINVD (`0f 09`, `0f 08`, `f3 0f 09`): cache maintenance without an architectural memory effect.
    pub const WBINVD: u32 = 46;
    /// CLFLUSH m8 (`0f ae /7`, memory).
    pub const CLFLUSH: u32 = 47;
    /// An instruction that needs a 16th byte (fexc `instruction_too_long`): #GP(0) at it (SDM Vol.3 Interrupt 13,
    /// "Exceeding the instruction length limit of 15 bytes"; `length` is not used). A fetch fault within its first 15 bytes
    /// comes first (fexc reports `partial_decode` there); the 16th byte is never fetched (natemu policy).
    pub const TOO_LONG: u32 = 48;
    /// RDSEED `reg` (`0f c7 /7`, register; `size` 2, 4 or 8): a value of the entropy service ([`super::Entropy`]).
    pub const RDSEED: u32 = 54;
    /// RDPID `reg` (`f3 0f c7 /7`, register; `size` 4 or 8): `IA32_TSC_AUX[31:0]` zero-extended (no CR4.TSD check).
    pub const RDPID: u32 = 55;
    /// M2 task 3a: an access through FS, GS, DS or ES while it holds a null selector, in 32-bit code (fexc cut it,
    /// `--fs-null` .. `--es-null`): #GP(0) (SDM Vol.3 3.4.4). `cr` 1: a REP string instruction of `length` bytes, which
    /// makes no access and completes when ECX is 0; else `cr` is 0 and `length` is not used.
    pub const NULL_SEGMENT: u32 = 0x52;
    /// M2 task 3b, 32- and 16-bit code only (numbered apart: 0x53..=0x58). LDS/LES/LSS/LFS/LGS r, m16:16/32 (`c5`, `c4`,
    /// `0f b2`, `0f b4`, `0f b5`): `cr` the segment register, `reg` the destination, `size` the offset width (2, 4).
    pub const LOAD_FAR: u32 = 0x53;
    /// ARPL r/m16, r16 (`63`): `cr` the source register, `reg` a register destination (16 bits whatever the operand size).
    pub const ARPL: u32 = 0x54;
    /// BOUND r, m16&16/m32&32 (`62`, memory): `cr` the index register, `size` 2 or 4; #BR when out of bounds.
    pub const BOUND: u32 = 0x55;
    /// PUSHA/PUSHAD, POPA/POPAD (`60`, `61`): `size` 2 or 4, eight slots at ESP.
    pub const PUSHA: u32 = 0x56;
    pub const POPA: u32 = 0x57;
    /// AAM imm8 (`d4`): `cr` the immediate; #DE for 0.
    pub const AAM: u32 = 0x58;
    // One element of a compatibility string with an FS/GS source. CMPS.cr = 1 means REPNE.
    pub const MOVS: u32 = 0x59;
    pub const CMPS: u32 = 0x5a;
    pub const LODS: u32 = 0x5b;
    /// `System::base` of a RIP-relative operand (relative to the next instruction).
    pub const RIP: u32 = 16;
    pub const NO_REG: u32 = 0xff;
    /// X2 (numbered apart from the other chunks' kinds): CLI (`fa`), STI (`fb`), POPF (`9d`; `size` 8, or 2 with a 66
    /// prefix: 64-bit mode has no 32-bit form; 4 from 32- and 16-bit code) and HLT (`f4`).
    pub const CLI: u32 = 0x40;
    pub const STI: u32 = 0x41;
    pub const POPF: u32 = 0x42;
    pub const HLT: u32 = 0x43;
    /// A test driver's event source (never decoded from x86): the one-byte instruction at RIP, a `nop`, where the host
    /// posted an event into the vCPU's [`super::cache::Events`] and rang its doorbell before answering; the transaction
    /// only moves RIP past it.
    pub const EVENT_HOOK: u32 = 0x44;
    /// BT/BTS/BTR/BTC with a memory operand (`0f a3/ab/b3/bb /r`, `0f ba /4../7 ib`) under alignment checking (X2: fexc cut
    /// it, `--alignment-gated`): `cr` 0..3 = BT, BTS, BTR, BTC; `reg` the bit-offset register, or [`NO_REG`] for the imm8
    /// form; `size` the operand size (2, 4, 8). The resident checks the operand's alignment (#AC(0)), then steps it.
    pub const BT_ALIGNED: u32 = 0x45;
    /// S4: INT1 (`f1`, ICEBP): #DB delivered as a trap (RIP past it) with EXT = 1 and no gate DPL check (a privileged
    /// software exception, SDM Vol.2 INT n/INTO/INT3/INT1); DR6 unchanged.
    pub const INT1: u32 = 0x46;
    /// VCVTPS2PH memory destination: `reg` source XMM/YMM, `size` destination bytes (8/16), `cr` the immediate byte.
    pub const CVTPS2PH: u32 = 0x47;
    /// x87 (I6, numbered apart): an x87 instruction under CR0.EM or CR0.TS, or WAIT under CR0.TS and CR0.MP (fexc cut it,
    /// `--x87-gated`/`--wait-gated`): #NM (`length` is not used). FNINIT (`db e3`), FNCLEX (`db e2`), FLDCW m16 (`d9 /5`),
    /// FLDENV/FNSTENV m (`d9 /4`, `/6`; `size` 2 with a 66 prefix: the 14-byte image, else 4: 28 bytes), FRSTOR/FNSAVE m
    /// (`dd /4`, `/6`; 94 or 108 bytes), FLD/FSTP m80 (`db /5`, `/7`).
    pub const X87_GATED: u32 = 0x48;
    pub const FNINIT: u32 = 0x49;
    pub const FNCLEX: u32 = 0x4a;
    pub const FLDCW: u32 = 0x4b;
    pub const FLDENV: u32 = 0x4c;
    pub const FNSTENV: u32 = 0x4d;
    pub const FRSTOR: u32 = 0x4e;
    pub const FNSAVE: u32 = 0x4f;
    pub const FLD80: u32 = 0x50;
    pub const FSTP80: u32 = 0x51;
    /// I5b (numbered apart: 0x68..=0x6f): FXSAVE/FXRSTOR m512 (`0f ae /0`, `/1`; REX.W's FXSAVE64 image is the same here:
    /// the x87 pointers are 0), XSAVE/XRSTOR m (`0f ae /4`, `/5`, standard format; EDX:EAX the instruction mask), XGETBV and
    /// XSETBV (`0f 01 d0`, `d1`; ECX the XCR). The memory forms have a 64-bit address and no 66/F2/F3.
    pub const FXSAVE: u32 = 0x68;
    pub const FXRSTOR: u32 = 0x69;
    pub const XSAVE: u32 = 0x6a;
    pub const XRSTOR: u32 = 0x6b;
    pub const XGETBV: u32 = 0x6c;
    pub const XSETBV: u32 = 0x6d;
    /// XSAVEC m (`0f c7 /4`, NP; REX.W's XSAVEC64 the same here; advertised since November 3: CPUID.(EAX=0DH,ECX=1):EAX[1]),
    /// the compacted format; EDX:EAX the instruction mask. XSAVEOPT (`0f ae /6`, NP) is decoded as [`XSAVE`]: with XINUSE
    /// and XMODIFIED all ones it stores what XSAVE does (SDM Vol.1 13.9).
    pub const XSAVEC: u32 = 0x6e;
    /// Port I/O (L3, numbered apart; SDM Vol.2 IN, OUT, INS, OUTS; Vol.1 19): `size` 1, 2 or 4 (66: 2; REX.W does not
    /// promote); IN/OUT name their port by DX (`reg` 2) or an imm8 (`reg` [`NO_REG`], the port in `cr`); INS/OUTS move one
    /// element per transaction between DX's port and ES:RDI (INS) or DS:RSI (OUTS; `segment` an FS/GS override), with
    /// [`super::System::prefixes`].
    pub const IN: u32 = 0x60;
    pub const OUT: u32 = 0x61;
    pub const INS: u32 = 0x62;
    pub const OUTS: u32 = 0x63;
    /// X1c (numbered apart: 0x70..): CLTS (`0f 06`), SMSW r/m (`0f 01 /4`; `size` of a register destination, 2, 4 or 8; a
    /// memory destination takes 16 bits), LMSW r/m16 (`0f 01 /6`), SYSENTER (`0f 34`) and SYSEXIT (`0f 35`; `size` 8 with
    /// REX.W: to 64-bit mode, else 4: to compatibility mode).
    pub const CLTS: u32 = 0x70;
    pub const SMSW: u32 = 0x71;
    pub const LMSW: u32 = 0x72;
    pub const SYSENTER: u32 = 0x73;
    pub const SYSEXIT: u32 = 0x74;
    /// X1c: a direct near branch to a non-canonical target (host `system::branch`; fexc refuses it): `cr` the condition
    /// (0..15 Jcc's tttn, 16 JMP, 17 CALL, 18 LOOPNE, 19 LOOPE, 20 LOOP, 21 JrCXZ), `size` the width of the count for 18..21
    /// (8: RCX, 4: ECX with 0x67), `disp` the displacement. Taken: #GP(0), nothing changed (SDM Vol.2 JMP/CALL/Jcc/LOOPcc/
    /// JrCXZ, 64-bit mode; Vol.3 7.5: a fault restores the state before the instruction, so LOOP's count is not
    /// decremented; CALL checks before its push); not taken: RIP past it, LOOPcc's count decremented.
    pub const BRANCH: u32 = 0x75;
    /// X1c: PUSH FS/GS and POP FS/GS (`0f a0`, `0f a8`, `0f a1`, `0f a9`): `cr` the segment register ([`super::SREG_FS`],
    /// [`super::SREG_GS`]; ES, CS, SS and DS from 32- and 16-bit code), `size` the operand size (8, or 2 with 66; REX.W
    /// wins; 4 or 2 from 32- and 16-bit code). PUSH stores the selector zero-extended
    /// (SDM Vol.2 PUSH: "a zero-extended value"); POP loads the popped selector as MOV Sreg does, then releases the slot.
    pub const PUSH_SREG: u32 = 0x76;
    pub const POP_SREG: u32 = 0x77;
    /// X1c (owner decision, November 2): a Reserved-NOP cell (`0f 0d` m other than NP /1, `0f 18` other than /0../3 m without
    /// F2/F3, `0f 19..1d` other than NP `0f 1c /0` m; any 66/F2/F3/REX/segment prefix): a NOP, as on the modelled processor
    /// (SDM Vol.2 A.1 "may behave as NOP on certain processors"; pinned QEMU agrees). Its ModRM is decoded for `length`;
    /// the memory operand is never accessed.
    pub const RESERVED_NOP: u32 = 0x78;
    /// Perf chunk 12: a run of no-operation instructions that fexc translated as a block ending before a system instruction
    /// (host `system::nops`: NOP `90`, `66 90`, NOP r/m `0f 1f /0` with 66, segment and REX prefixes, ENDBR64/ENDBR32
    /// `f3 0f 1e fa`/`fb`, which the profile's CPU executes as NOPs: no CET), `length` its bytes (at most
    /// [`MAX_NOP_RUN`]): committed as one transaction (RIP past them, RF ends), so the system instruction after it runs in
    /// the same resident entry. Never run as a single-instruction step (the resident asks the host for one instruction
    /// then); a translate request only.
    pub const NOP_RUN: u32 = 0x79;
    pub const MAX_NOP_RUN: u32 = 4096;
    /// The AVX2 gathers (VEX.66.0F38 90..93 with a VSIB operand: VPGATHERDD/DQ, VPGATHERQD/QQ, VGATHERDPS/DPD,
    /// VGATHERQPS/QPD; SDM Vol.2 each, exceptions Type 12), element by element: `reg` the destination, `cr` bits 3:0 the
    /// mask register, bit 4 VEX.L, bit 5 qword indices (opcodes 91, 93); `index` the vector index register (VSIB, not a
    /// general register), `base`/`scale`/`disp`/`segment`/`prefixes` the rest of the address as for any memory operand
    /// (never RIP-relative); `size` the element width (4: VEX.W 0, 8: VEX.W 1). The three registers differ (the overlap is
    /// fexc's #UD cut).
    pub const GATHER: u32 = 0x7a;
    /// A form natemu cannot run yet (fexc refused it at the first instruction of a block and x86 gives it no exception the
    /// host decodes): #UD at the instruction, a recorded guest-visible deviation (owner rule, November 6: no instruction a
    /// guest program can execute stops the machine). The host logs the first ones (`execution::Compiler`).
    pub const REFUSED: u32 = 0x7b;
    /// The masked moves (SDM Vol.2 MASKMOVDQU, VMASKMOVDQU, VMASKMOVPS/PD (VEX.66.0F38 2C..2F), VPMASKMOVD/Q (8C, 8E)),
    /// element by element: `reg` the data register (the load's destination, the store's source), `cr` bits 3:0 the mask
    /// register (VEX.vvvv; ModRM.rm for MASKMOVDQU), bit 4 VEX.L, bit 5 a store, bit 6 a VEX form (AVX gating; else SSE's);
    /// bit 7 MASKMOVQ (MMX gating, registers 0..7, size 1, store set, VEX/L clear, eight bytes);
    /// `size` the element width (1: the byte masks of MASKMOVDQU, 4, 8); the memory operand as for any (MASKMOVDQU: DS:RDI,
    /// EDI with 0x67, an FS/GS override applies).
    pub const MASKMOV: u32 = 0x7c;
    /// Memory RCL/RCR whose count is CL (`reg`=1) or an immediate (`reg`=NO_REG, `cr` bits8:1).
    /// `cr` bit0 is RCR; `size` is 1/2/4/8. Even a zero count accesses the destination for write.
    pub const ROTATE: u32 = 0x7d;
    /// SHLD/SHRD r/m16, r16, CL: `cr` bits3:0 source, bit4 SHRD; `reg` is the destination for a register operand.
    /// Defined masked counts0..16 execute; larger counts retain the profile's undefined-result refusal.
    pub const DOUBLE_SHIFT16: u32 = 0x7e;
    /// ENTER: `size` the pushed operand width (2 or 8; 4 from 32- and 16-bit code), `cr` the nesting level modulo 32,
    /// `disp` the unsigned 16-bit allocation. Stack addresses are 64-bit, or wrap at 4 GiB in 32-bit code (M2 task 3b).
    pub const ENTER: u32 = 0x7f;
    /// x87 80-bit packed BCD load and store-and-pop (`df /4`, `df /6`; SDM Vol.2 `FBLD`, `FBSTP`).
    pub const FBLD: u32 = 0x80;
    pub const FBSTP: u32 = 0x81;
    /// Non-waiting 8087/287 x87 no-ops (`db e0` FNENI, `db e1` FNDISI, `db e4` FNSETPM): CR0.EM/TS gated, otherwise NOP.
    pub const X87_NOP: u32 = 0x82;
    /// [`super::System::prefixes`] bits. I10: [`ADDRESS32`] on any memory operand of 32-bit address size (0x67 in 64-bit
    /// mode): the effective address is truncated to 32 bits and zero-extended before the segment base; [`ADDRESS16`]
    /// likewise to 16 bits (16-bit address size: 32-bit code with 0x67, 16-bit code).
    pub const REP: u32 = 1;
    pub const ADDRESS32: u32 = 2;
    pub const ADDRESS16: u32 = 4;
    /// rSI, rDI or rCX as INS/OUTS write them at the address size of `prefixes`: 16 bits merged into `old`, 32 bits
    /// zero-extended (a 32-bit register write), 64 bits whole.
    pub fn address_register(prefixes: u32, old: u64, new: u64) -> u64 {
        match prefixes & (ADDRESS32 | ADDRESS16) {
            ADDRESS16 => old & !0xffff | new & 0xffff,
            ADDRESS32 => new & 0xffff_ffff,
            _ => new,
        }
    }
    impl super::System {
        pub const NONE: Self = Self {
            kind: 0,
            length: 0,
            lock: 0,
            cr: 0,
            reg: 0,
            base: NO_REG,
            index: NO_REG,
            scale: 0,
            disp: 0,
            memory: 0,
            size: 0,
            segment: 0,
            prefixes: 0,
        };
        /// Field ranges the resident relies on (it checks every reply).
        pub fn well_formed(&self) -> bool {
            let reg = |r: u32| r < 16;
            let address = (reg(self.base) || self.base == RIP || self.base == NO_REG)
                && (reg(self.index) || self.index == NO_REG)
                && self.scale <= 3
                && (self.base != RIP || self.index == NO_REG)
                && self.segment as usize <= super::SREG_GS;
            let rm = if self.memory == 1 {
                address
            } else {
                self.memory == 0 && reg(self.reg) && self.segment == 0
            };
            ((1..=15).contains(&self.length)
                || (self.kind == NOP_RUN && (1..=MAX_NOP_RUN).contains(&self.length)))
                && self.lock <= 1
                && (self.prefixes == 0
                    || matches!(self.kind, INS | OUTS | MOVS | CMPS | LODS)
                    || (self.memory == 1 && matches!(self.prefixes, ADDRESS32 | ADDRESS16)))
                && match self.kind {
                    MOV_TO_CR | MOV_FROM_CR | MOV_TO_DR | MOV_FROM_DR => {
                        reg(self.cr) && reg(self.reg)
                    }
                    INVLPG => {
                        address && !matches!(self.segment as usize, super::SREG_FS | super::SREG_GS)
                    }
                    INVPCID => self.memory == 1 && address && reg(self.reg) && matches!(self.size, 4 | 8),
                    RDMSR | WRMSR | CPUID | RDTSC | RDTSCP | RDPMC => true,
                    SET_CPL => matches!(self.cr, 0 | 3),
                    LGDT..=SIDT => self.memory == 1 && address && matches!(self.size, 2 | 4 | 8),
                    SLDT..=MOV_FROM_SREG => rm && self.cr < 8 && matches!(self.size, 2 | 4 | 8),
                    LLDT..=MOV_TO_SREG => rm && self.cr < 8,
                    JMP_FAR..=CALL_FAR => {
                        (self.memory == 1 && address && matches!(self.size, 2 | 4 | 8))
                            || (rm
                                && self.memory == 0
                                && self.cr <= 0xffff
                                && (0..=0xffff_ffff).contains(&self.disp)
                                && matches!(self.size, 2 | 4))
                    }
                    LOAD_FAR => {
                        self.memory == 1
                            && address
                            && reg(self.reg)
                            && self.cr as usize <= super::SREG_GS
                            && self.cr as usize != super::SREG_CS
                            && matches!(self.size, 2 | 4)
                    }
                    ARPL => rm && reg(self.cr),
                    BOUND => self.memory == 1 && address && reg(self.cr) && matches!(self.size, 2 | 4),
                    PUSHA | POPA => matches!(self.size, 2 | 4),
                    AAM => self.cr < 256,
                    RET_FAR..=IRET => {
                        matches!(self.size, 2 | 4 | 8)
                            && (self.kind == IRET || (0..=0xffff).contains(&self.disp))
                    }
                    LOCK_UD => self.lock == 1,
                    LDMXCSR | STMXCSR | VLDMXCSR | VSTMXCSR => self.memory == 1 && address,
                    SSE_GATED | AVX_GATED | MMX_GATED => true,
                    GATHER => {
                        let mask = self.cr & 15;
                        self.memory == 1
                            && address
                            && self.base != RIP
                            && reg(self.reg)
                            && reg(self.index)
                            && self.cr < 64
                            && matches!(self.size, 4 | 8)
                            && self.reg != mask
                            && self.reg != self.index
                            && mask != self.index
                    }
                    MASKMOV => {
                        self.memory == 1
                            && address
                            && if self.cr & 128 != 0 {
                                self.reg < 8 && self.cr & !7 == 160 && self.size == 1
                            } else {
                                reg(self.reg) && self.cr < 128 && matches!(self.size, 1 | 4 | 8)
                            }
                    }
                    CVTPS2PH => {
                        self.memory == 1
                            && address
                            && reg(self.reg)
                            && self.cr < 256
                            && matches!(self.size, 8 | 16)
                    }
                    ROTATE => {
                        self.memory == 1
                            && address
                            && matches!(self.reg, 1 | NO_REG)
                            && self.cr < 512
                            && matches!(self.size, 1 | 2 | 4 | 8)
                    }
                    DOUBLE_SHIFT16 => rm && self.cr < 32 && self.size == 2,
                    ENTER => {
                        self.memory == 0
                            && matches!(self.size, 2 | 4 | 8)
                            && self.cr < 32
                            && (0..=0xffff).contains(&self.disp)
                    }
                    INT => self.cr < 256,
                    INT3 | INT1 | INTO | UD | TOO_LONG | REFUSED => true,
                    NULL_SEGMENT => self.cr <= 1,
                    SWAPGS | SYSCALL | WBINVD | CLTS | SYSENTER => true,
                    SMSW => rm && matches!(self.size, 2 | 4 | 8),
                    LMSW => rm,
                    SYSEXIT => matches!(self.size, 4 | 8),
                    BRANCH => self.cr <= 21 && matches!(self.size, 4 | 8),
                    RESERVED_NOP => true,
                    NOP_RUN => self.lock == 0,
                    // ES, CS, SS and DS from 32- and 16-bit code only (no POP CS).
                    PUSH_SREG | POP_SREG => {
                        self.cr as usize <= super::SREG_GS
                            && (self.kind == PUSH_SREG || self.cr as usize != super::SREG_CS)
                            && matches!(self.size, 2 | 4 | 8)
                    }
                    SYSRET => matches!(self.size, 4 | 8),
                    RDFSBASE..=WRGSBASE => {
                        self.memory == 0
                            && reg(self.reg)
                            && self.segment == 0
                            && matches!(self.size, 4 | 8)
                    }
                    LAR | LSL => rm && reg(self.cr) && matches!(self.size, 2 | 4 | 8),
                    VERR | VERW => rm,
                    RDRAND | RDSEED => {
                        self.memory == 0
                            && reg(self.reg)
                            && self.segment == 0
                            && matches!(self.size, 2 | 4 | 8)
                    }
                    RDPID => {
                        self.memory == 0
                            && reg(self.reg)
                            && self.segment == 0
                            && matches!(self.size, 4 | 8)
                    }
                    CLFLUSH => self.memory == 1 && address,
                    CLI | STI | HLT => true,
                    POPF => matches!(self.size, 2 | 4 | 8),
                    EVENT_HOOK => self.length == 1,
                    BT_ALIGNED => {
                        self.memory == 1
                            && address
                            && self.cr < 4
                            && (reg(self.reg) || self.reg == NO_REG)
                            && matches!(self.size, 2 | 4 | 8)
                    }
                    X87_GATED | FNINIT | FNCLEX | X87_NOP => true,
                    FLDCW | FLD80 | FSTP80 | FBLD | FBSTP => self.memory == 1 && address,
                    FLDENV..=FNSAVE => self.memory == 1 && address && matches!(self.size, 2 | 4),
                    FXSAVE..=XRSTOR | XSAVEC => self.memory == 1 && address,
                    XGETBV | XSETBV => self.memory == 0,
                    IN | OUT => {
                        self.memory == 0
                            && matches!(self.size, 1 | 2 | 4)
                            && (self.reg == 2 || (self.reg == NO_REG && self.cr < 256))
                    }
                    MOVS | CMPS | LODS => {
                        self.lock == 0 && self.memory == 0
                            && matches!(self.size, 1 | 2 | 4)
                            && matches!(self.segment as usize, super::SREG_FS | super::SREG_GS)
                            && (self.prefixes == ADDRESS32 || self.prefixes == (ADDRESS32 | REP))
                            && (self.cr == 0 || (self.kind == CMPS && self.cr == 1 && self.prefixes & REP != 0))
                    }
                    INS => {
                        self.memory == 0
                            && matches!(self.size, 1 | 2 | 4)
                            && self.prefixes < 8
                            && self.prefixes & (ADDRESS32 | ADDRESS16) != ADDRESS32 | ADDRESS16
                            && self.segment as usize == super::SREG_ES
                    }
                    OUTS => {
                        self.memory == 0
                            && matches!(self.size, 1 | 2 | 4)
                            && self.prefixes < 8
                            && self.prefixes & (ADDRESS32 | ADDRESS16) != ADDRESS32 | ADDRESS16
                            && self.segment as usize <= super::SREG_GS
                    }
                    _ => false,
                }
        }
    }
}

/// `State::stop`: why the resident stopped the VM (`hvc #0x49`).
pub mod stop {
    /// The bank does not describe a supported paging mode or CPL ([`super::Cpu::paging`] is `None`). When a
    /// transaction's change caused it, the record holds the new control registers or CPL and the old RIP (the
    /// instruction that made the change). M2 Part 2: a state the boot-time interpreter runs
    /// ([`super::Cpu::interpreted_mode`]) is not this stop; with the interpreter off (`cache::Control::interpreter_off`,
    /// tests only) it stops so at the interpreter's entry instead: after the transaction that made it completed (RIP past
    /// the instruction, or the far transfer's target), or at the vCPU's start.
    pub const UNSUPPORTED_MODE: u64 = 1;
    /// The host reply or staged object is unusable.
    pub const BAD_REPLY: u64 = 2;
    /// A native abort at a PC that is no access site of the current block.
    pub const UNKNOWN_ABORT: u64 = 3;
    /// A site's abort does not match its record (ESR class/direction, FAR).
    pub const SITE_MISMATCH: u64 = 4;
    /// (Retired by X1a: an x86 exception is delivered through the IDT, never a stop; a shutdown is [`SHUTDOWN`].)
    /// The number stays reserved.
    pub const GUEST_FAULT: u64 = 5;
    /// Shadow installation failed (capacity after eviction, memory outside guest RAM).
    pub const SHADOW: u64 = 7;
    /// The same abort recurred after its shadow was installed and left unchanged.
    pub const NO_PROGRESS: u64 = 8;
    /// A linker exit whose `InlineJITBlockHeader` names no live cache block (or a block without a link point to the
    /// exit's RIP), or a link point holding neither its original word nor a branch to a live block it may link to.
    pub const BAD_LINK: u64 = 9;
    /// The host parked the vCPU ([`super::REPLY_PARK`]).
    pub const PARKED: u64 = 10;
    /// A stop that is not one: an IRQ outside generated code, or a [`super::STOP_WORD`] trap outside the tail or at a word
    /// of it that is no exit.
    pub const BAD_STOP: u64 = 11;
    /// A system instruction whose form or operand value the resident does not implement; nothing of it was executed.
    pub const UNSUPPORTED_SYSTEM: u64 = 12;
    /// A locked access the resident does not complete: a memory XCHG or LOCK read-modify-write (or an unlocked CMPXCHG8B,
    /// which is lowered to the same `caspal`) whose operand crosses a 16-byte boundary: an alignment fault at its atomic
    /// word, before any effect (owner decision: LOCKed accesses crossing 16 bytes stop; slice-3 contract §2).
    pub const UNSUPPORTED_ATOMIC: u64 = 13;
    /// Generated code (EL0) touched the resident's private window (`PRIVATE..PRIVATE + 1 GiB`): a data or instruction
    /// abort there (its pages are EL1-only, or EL0 execute-only code) at no access site of the block (a guest access to the
    /// window is #GP/#SS at its site): only code the code-shape check refuses, or forged code, reaches it.
    /// `State::native` holds the abort (ESR, FAR, ELR as an offset in its block when ELR is in one, else absolute).
    pub const PRIVATE_ACCESS: u64 = 14;
    /// Generated code ran an instruction the hardware refuses at EL0 (a system register, cache or TLB maintenance,
    /// `eret`, `hvc`, `wfi`, `udf`, the debug channel, counters and timers: ESR classes 0x00, 0x01, 0x18; also an illegal
    /// execution state, SME, and PC or SP misalignment: 0x0e, 0x1d, 0x22, 0x26); admission never admits one.
    pub const TRAPPED: u64 = 15;
    /// Shutdown (X1a; SDM Vol.3 7.15 interrupt 8): a contributory or page fault while delivering #DF, i.e. a triple fault.
    /// `State::fault` holds the last exception detected (vector, CR2, error code, RIP of the original event); the bank
    /// holds the state at the original event (CR2 as written by any #PF detected on the way); nothing was delivered.
    pub const SHUTDOWN: u64 = 16;
    /// (I5c.) An x87 exception was due at a waiting x87, WAIT or MMX instruction with CR0.NE clear: MS-DOS compatibility mode,
    /// whose report is the FERR# pin, wired by the board through IRQ13 and port F0H and IGNNE# (SDM Vol.1 8.7.2, Appendix D;
    /// whether FERR# asserts at the faulting or the waiting instruction is processor-specific). The board has neither, so the
    /// processor would freeze there for ever: a precise stop with the state at the waiting instruction instead.
    pub const UNSUPPORTED_FERR: u64 = 17;
    /// (M2 task 1.) The code segment is not a 64-bit one ([`super::Cpu::code_mode`] is not `Bits64`: compatibility
    /// mode, or L = D = 1), where only 64-bit code runs yet; paging and CPL are supported ([`UNSUPPORTED_MODE`]
    /// otherwise, which is checked first). The record is as for [`UNSUPPORTED_MODE`]: the CS that caused it, RIP at the
    /// instruction (M2 Part 2: for compatibility-mode code at CPL 0 reached by a completed transaction, as there); with
    /// `State::native[0]` = [`code_mode::PAST_LIMIT`], the state after the far transfer that made it.
    pub const UNSUPPORTED_CODE_MODE: u64 = 18;
    /// The cases of an [`UNSUPPORTED_CODE_MODE`] stop that `State::native[0]` names (M2 Part 2); a stop with any other
    /// value there is the plain one.
    pub mod code_mode {
        /// A far JMP, CALL or RET of 64-bit kernel code into compatibility-mode code at CPL 0 (the boot-time
        /// interpreter's) completed with RIP above the new CS limit (4 GiB at most): x86 raises #GP(0) at the instruction,
        /// natemu stops once the transfer has completed (its recorded deviation; no known code does this). The bank is
        /// the state after the transfer (CS the new one, RIP the target, not cut to 32 bits); `native[1]` the limit,
        /// `native[2]` RIP. (No ESR, which `native[0]` holds at a native abort, has bits above 31.)
        pub const PAST_LIMIT: u64 = 0xc0de_0000_0000_0001;
    }
    /// (X2, numbered apart from the other chunks' reasons.) The vCPU was halted (HLT) with no event it could take, and the
    /// host ended its run ([`super::cache::Events::end`]: no source could wake it). The bank holds the state after the
    /// HLT.
    pub const HALTED: u64 = 32;
    /// (M2 Part 2.) The vCPU waited for a start-up IPI (the wait-for-SIPI state: after an INIT, or as an AP the host left
    /// there, never started) with none latched, and the host ended its run as for [`HALTED`]. The bank holds the INIT
    /// state; the vCPU is reported as waiting for a SIPI, never as halted.
    pub const WAIT_FOR_SIPI: u64 = 33;
    /// (M3, numbered apart.) A device access the resident does not complete ([`super::Mmio`]: its `status` says why):
    /// a precise stop with the state at the instruction, nothing of it done (the device untouched).
    pub const UNSUPPORTED_MMIO: u64 = 48;
    /// (L3.) A port access the host refused ([`super::Mmio`] holds the port in `gpa`, `status` why: `unassigned` under the
    /// strict switch, or `device`): a precise stop with the state at the instruction (for a REP INS/OUTS, after the elements
    /// it completed), the access not made.
    pub const UNSUPPORTED_PORT: u64 = 49;
    /// (Perf chunk 10, numbered apart.) Under the host's check of reuse inside the resident ([`super::cache::REUSE_CHECK`]),
    /// a block copied from a template is not the host's answer at its RIP (code, sites, link points, exits or pages).
    pub const REUSE_MISMATCH: u64 = 64;
    /// (Chunk 1b, `link-check` resident builds only.) A block's inbound list holds a record it must not: after an INVLPG
    /// cut, a non-local record; after a block's death, any. `State::native` holds the halting line, the record's index
    /// (+ 1) and the block's number.
    pub const LINK_CHECK: u64 = 65;
    /// (Page-currency plan chunk 1, `--page-currency check-halt`.) A fetch translation answered by the page record differs from a
    /// walk's (`State::native` holds the linear address, the record's page and the walk's, `u64::MAX` for a fault).
    pub const PAGE_CHECK: u64 = 66;
    /// (AFP accurate plan chunk 3, numbered apart.) A trapped floating-point exception (ESR class 0x2C) where none is legitimate: taken
    /// at EL1 (the resident runs with FPCR = 0, so it never traps), or from EL0 at a PC inside no admitted block or the step block.
    /// `State::native` holds ESR, the word at ELR (0 when it was not read) and ELR.
    pub const FP_TRAP: u64 = 67;
    /// (AFP accurate plan chunk 3.) An FP trap in admitted code at an Arm word the handler's table does not know (`fptrap::classify`):
    /// the guest stops rather than being patched wrongly. `State::native` holds ESR, the word and ELR (as an offset in its block).
    pub const FP_WORD: u64 = 68;
    /// (M2 Part 2, numbered apart: the boot-time interpreter's typed stops, [`super::Cpu::interpreted_mode`].) Each is
    /// precise: the bank is the state at the instruction, nothing of it committed (RIP at it). `State::native[0]` holds the
    /// interpreted mode (bits 7:0, [`super::InterpretedMode`]), the record's operation (15:8, `natemu_abi::interp::op`,
    /// 0xff for none: a fetch or a boundary's stop), the count of instruction bytes known (23:16) and the stop's detail
    /// (31:24, each code's own); `native[1]` and `native[2]` those bytes (the record's, or those fetched), little endian.
    /// `State::fault` as each code says.
    ///
    /// An exception the instruction raises (fetch faults included): `fault` = [vector, CR2 (#PF; else 0), error code, RIP].
    /// Interpreted modes deliver nothing (plan section 6).
    pub const INTERP_FAULT: u64 = 80;
    /// An instruction decoded but not in the first version (`op` `OTHER`, detail 0), or a first-version form at what the
    /// first version does not do (detail [`interp::GATE`]: a far JMP through a call gate, a task gate or an available TSS;
    /// [`interp::OUTER`]: a far RET to an outer privilege level; [`interp::TABLE`]: a descriptor-table entry above 4 GiB in
    /// compatibility mode).
    pub const INTERP_UNSUPPORTED: u64 = 81;
    /// A device page (detail [`interp::DEVICE`]: the local APIC's, or one the host's registry claims), an unassigned page
    /// under the strict switch ([`interp::UNASSIGNED`]), or a fetch from a page that is not guest RAM
    /// ([`interp::FETCH`]): `fault` = [0, the linear address, the guest-physical page, RIP].
    pub const INTERP_MEMORY: u64 = 82;
    /// An event the boundary would deliver (detail [`interp::NMI`], [`interp::INTERRUPT`], [`interp::EXTINT`]): `fault` =
    /// [the vector (2 for an NMI, the PIC's for an ExtINT: 0, not yet asked), 0, 0, RIP]. It stays pending.
    pub const INTERP_EVENT: u64 = 83;
    /// RFLAGS.TF set, a breakpoint armed in DR7, or a trap-class #DB pending (detail [`interp::TRAP`], `fault[0]` its DR6
    /// bits).
    pub const INTERP_DEBUG: u64 = 84;
    /// A state the interpreter does not run: protected mode at CPL > 0, paging without IA-32e mode, or paging controls
    /// the walker has none for (`super::Cpu::paging`), found at a boundary (detail 0); or the MOV to CR0 that would
    /// enable paging without IA-32e mode, legacy or PAE paging (detail [`interp::PAGING`], at that instruction).
    pub const INTERP_MODE: u64 = 85;
    /// (Not a typed stop: no record.) The interpreter found its own invariant broken (an access its checks did not cover,
    /// a record it cannot key): a bug of natemu's, never the guest's.
    pub const INTERP_BUG: u64 = 86;
    /// The K1 guard-stop fixture banked state at the requested exact SGI (`io-test-hooks` only).
    pub const GUARD_TEST: u64 = 87;
    /// `NATEMU_RAM_IPA=check` (tests only, `cache::Control::ram_ipa_mode`): a guest-RAM page's arithmetic IPA differed from
    /// its AT S1E1R. `native`: the alias address, the arithmetic IPA, AT's (0 when it faulted).
    pub const RAM_IPA: u64 = 88;
    /// `NATEMU_PCID_CHECK=on` (tests only, `cache::Control::pcid_check`): a kept or restored shadow slot disagreed with
    /// the guest's tables at two of its checks in a row (the first may be a peer's change whose flush is on its way),
    /// or its label with the loaded PCID, or a writer epoch fell. `native`: the linear page (or 0),
    /// what the slot held, the kind in bits 7:0 (1 a shadow of a page the walk finds not present, 2 of another frame
    /// (the walk's frame in bits 63:12), 3 writable where the walk is not, 4 a code-TLB entry of another frame or of an
    /// unmapped page, 5 the label, 6 an epoch).
    pub const PCID_CHECK: u64 = 89;
    /// The details of the interpreter's stops (`State::native[0]` bits 31:24).
    pub mod interp {
        pub const GATE: u64 = 6;
        pub const OUTER: u64 = 7;
        pub const TABLE: u64 = 8;
        pub const PAGING: u64 = 1;
        pub const DEVICE: u64 = 1;
        pub const UNASSIGNED: u64 = 2;
        pub const FETCH: u64 = 3;
        pub const NMI: u64 = 1;
        pub const INTERRUPT: u64 = 2;
        pub const EXTINT: u64 = 3;
        pub const TRAP: u64 = 1;
        pub const TF: u64 = 2;
        pub const BREAKPOINT: u64 = 3;
        /// The value of `State::native[0]`.
        pub const fn word(mode: u8, op: u8, bytes: u8, detail: u64) -> u64 {
            mode as u64 | (op as u64) << 8 | (bytes as u64) << 16 | (detail & 0xff) << 24
        }
    }

    pub fn name(code: u64) -> &'static str {
        match code {
            UNSUPPORTED_MODE => "unsupported_mode",
            BAD_REPLY => "bad_reply",
            UNKNOWN_ABORT => "unknown_abort",
            SITE_MISMATCH => "site_mismatch",
            SHADOW => "shadow",
            NO_PROGRESS => "no_progress",
            BAD_LINK => "bad_link",
            PARKED => "parked",
            BAD_STOP => "bad_stop",
            UNSUPPORTED_SYSTEM => "unsupported_system",
            UNSUPPORTED_ATOMIC => "unsupported_atomic",
            PRIVATE_ACCESS => "private_access",
            TRAPPED => "trapped",
            SHUTDOWN => "shutdown",
            UNSUPPORTED_FERR => "unsupported_ferr",
            UNSUPPORTED_CODE_MODE => "unsupported_code_mode",
            HALTED => "halted",
            WAIT_FOR_SIPI => "wait_for_sipi",
            UNSUPPORTED_MMIO => "unsupported_mmio",
            UNSUPPORTED_PORT => "unsupported_port",
            REUSE_MISMATCH => "reuse_mismatch",
            LINK_CHECK => "link_check",
            PAGE_CHECK => "page_check",
            FP_TRAP => "fp_trap",
            FP_WORD => "fp_word",
            INTERP_FAULT => "interp_fault",
            INTERP_UNSUPPORTED => "interp_unsupported",
            INTERP_MEMORY => "interp_memory",
            INTERP_EVENT => "interp_event",
            INTERP_DEBUG => "interp_debug",
            INTERP_MODE => "interp_mode",
            INTERP_BUG => "interp_bug",
            GUARD_TEST => "guard_test",
            RAM_IPA => "ram_ipa",
            PCID_CHECK => "pcid_check",
            _ => "none",
        }
    }
}

/// Exchange and diagnostics record of the execution mode.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub cpu: Cpu,
    /// This vCPU's number (0..`cache::MAX_VCPUS`): its bit in the global masks, its record and counter.
    pub vcpu: u64,
    pub request: u64,
    pub reply: u64,
    /// The cache's flush generation (flushes so far), sent with each request: the host never needs to resend an
    /// object the resident holds.
    pub generation: u64,
    /// With a reply: the guest-physical pages the staged block's bytes came from (`u64::MAX` = unused; the resident
    /// derives them from `fetch` and the block's length), and its link points (the host's).
    pub source_gpa: [u64; 2],
    pub link_points: [LinkPoint; MAX_LINK_POINTS],
    /// With a reply: the native offset of the staged block's computed exit `b` ([`DISPATCH_PLACEHOLDER`]), 0 for none.
    pub dispatch_exit: u64,
    /// With a request: the guest-physical pages of the instruction fetch at `cpu.rip`, walked by the resident (its page,
    /// then the next one if the host asked, [`REPLY_NEXT_PAGE`]; `u64::MAX` = not walked or the walk failed), and the
    /// failure of the last walk ([`fetch`]). The host copies the bytes from these pages only.
    pub fetch: [u64; 2],
    pub fetch_fault: [u64; 3],
    /// The host's stop RIP (`u64::MAX`: none): a miss there is not fetched (the host ends the run at it).
    pub stop_at: u64,
    pub stop: u64,
    /// Guest exception due at a stop: vector, CR2 (#PF; else 0), error code, RIP.
    pub fault: [u64; 4],
    /// Native abort at a stop: ESR, FAR, ELR (offset in its block; the address itself when no block holds it).
    pub native: [u64; 3],
    /// The last retry: native PC, FAR, the shadow descriptor then installed at FAR and the shadow generation.
    pub last_retry: [u64; 4],
    /// Bumped by every shadow reset (eviction, protection reset) and cache flush: an abort that repeats the last
    /// retry across one is progress, not a loop.
    pub shadow_generation: u64,
    /// Block entries through the resident (slow path); slow-path L2 hits; host translation requests answered.
    /// (Dispatcher L1 hits are not counted: generated code writes no emulator data.)
    pub blocks: u64,
    pub l2_hits: u64,
    pub requests: u64,
    /// Shadow-miss retries, of which read-only → writable upgrades,
    /// shadow evictions on capacity, page-crossing stores completed by the split service.
    pub retries: u64,
    pub upgrades: u64,
    pub evictions: u64,
    pub splits: u64,
    /// Linker entries (literal exits not yet linked); link points patched; linker entries that did not link because the
    /// cache was flushed while the target was found or requested (`full_links`: none since perf chunk 11).
    pub linker: u64,
    pub links: u64,
    pub stale_links: u64,
    pub full_links: u64,
    /// Writes to pages holding translations that invalidated the page's blocks (stores, split stores, walker A/D
    /// updates), plus one per drain of this vCPU's record that carried `PAGES` (however many pages it listed);
    /// instructions single-stepped because they wrote a page their own block came from.
    pub invalidations: u64,
    pub steps: u64,
    /// Peers asked to drop their writable shadows of a page this vCPU marked for a block (and waited for).
    pub shootdowns: u64,
    /// A doorbell asked for a stop that is not yet taken (the vCPU runs in the tail, whose exits stop; [`super::STOP_WORD`]).
    pub stop_wanted: u64,
    /// Stops taken, and where: at once (interrupted at a block's first word; in the dispatcher; in L1), at an exit (a
    /// tail's stop word, or a doorbell at an exit word), or at a resident entry made at a block boundary while one is
    /// wanted (linker, dispatcher miss, step, halt).
    pub stops: u64,
    pub stops_entry: u64,
    pub stops_dispatch: u64,
    /// Stops inside the L1 code tables, which are gone (always 0; kept for the record's layout).
    pub stops_l1: u64,
    pub stops_exit: u64,
    pub stops_resident: u64,
    /// Stops a doorbell asked for inside a block (a tail built, or the step block or the fallback step left to take it);
    /// doorbells that found a stop already wanted (merged into it); doorbells that interrupted the step block.
    pub arms: u64,
    pub merged: u64,
    pub irqs_step: u64,
    /// CNTVCT when the last stop was taken.
    pub stop_ticks: u64,
    /// With a [`REPLY_SYSTEM`] reply: the decoded instruction.
    pub system: System,
    /// System instructions the resident began executing as transactions: counted on entry, so those refused
    /// (`unsupported_system`) are included along with the committed and faulted.
    pub systems: u64,
    /// The VM's vCPU count (CPUID's topology fields; set by the host, 1 by default).
    pub vcpus: u64,
    /// NMI blocking (SDM Vol.3 7.7.2): set by NMI delivery (X2), released by every IRET even when it faults (X1a).
    pub nmi_blocked: u64,
    /// Delivery attempts through the IDT (X1a): one per exception or software interrupt, plus one per fault detected while
    /// delivering (the nested fault or #DF that follows); attempts that fault are counted too.
    pub deliveries: u64,
    /// The last event delivered (X1a): its vector and the error code its frame holds, `u64::MAX` when it holds none (INT n
    /// and INT3 to any vector, and exceptions without one). The test driver's logging IDT reads its frame by it.
    pub delivered: [u64; 2],
    /// With a reply (X2): bit i set when link point i is the self-exit of a REP string instruction that ends the block
    /// (admission proves it from the guest bytes); the resident keeps it in the block ([`cache::Block::rep_exits`]).
    pub rep_exits: u64,
    /// 1 after an STI that set IF (SDM Vol.3 7.8.1, Vol.2 STI): maskable interrupts and NMIs are blocked until the next
    /// instruction completes (`Cpu::mov_ss` is the MOV SS shadow). Both end where the resident sees an instruction complete.
    pub sti_shadow: u64,
    /// Nonzero between REP elements: an interrupt or NMI delivered there pushes RF = 1. A resident REP CMPS
    /// stores bit 1 plus its initial arithmetic flags, which a subsequent iteration restores if it faults.
    pub mid_string: u64,
    /// The entry of the block entered right after a shadow-setting instruction with no event pending (X2), else 0: the
    /// shadow is cleared at that entry (the next resident entry follows a completed instruction), and a doorbell at that
    /// block's first word arms a stop instead of stopping there, so no boundary later than the shadow's sees it.
    pub shadow_entry: u64,
    /// With a step request (X2): 1 = compile the instruction without `--alignment-gated` (a BT* form the resident has just
    /// found aligned under alignment checking, [`system::BT_ALIGNED`]).
    pub plain_step: u64,
    /// X2 counters: external interrupts and NMIs delivered, HLTs that parked the vCPU, single steps taken to end a shadow
    /// with an event pending.
    pub interrupts: u64,
    pub nmis: u64,
    pub halts: u64,
    pub shadow_steps: u64,
    /// X4: the guest-physical address of the ACPI multiprocessor wakeup mailbox (ACPI 6.5 5.2.12.19, [`mailbox`]) this
    /// vCPU waits on before it runs (an AP in the firmware's waiting state, its bank the firmware's wake state), else 0.
    /// The resident clears it when the mailbox wakes the vCPU.
    pub mailbox: u64,
    /// X4: the times the waiting vCPU slept (`wfi`) before its wakeup command (stores to the mailbox page that land before
    /// it marks the page again coalesce into one doorbell), the CNTVCT of its acknowledgement, and the CNTVCT ticks it
    /// spent marking the page (waiting for writers to drop their writable shadows of it).
    pub mailbox_wakes: u64,
    pub mailbox_acked: u64,
    pub mailbox_mark_ticks: u64,
    /// S4, one word (the state record is copied at every resident entry, so it stays small; [`debug`]): the DR6 bits of
    /// a trap-class #DB pending at the next boundary (BS, B0..B3; taken first there, SDM Vol.3 Table 7-2 class 4, but a MOV
    /// SS shadow discards a single-step trap and holds a data breakpoint's, delivery_model A9); the B bits the instruction
    /// in progress met with a data or I/O access (added to the trap when it completes, dropped by a delivery); and the
    /// step mark, set while the instruction at RIP runs alone because RFLAGS.TF was 1 at its start (SDM Vol.3 18.3.1.4;
    /// SYSCALL and SYSRET set it from the TF they leave).
    pub debug: u64,
    /// With a block reply (perf chunk 10): 1 when the host found the block a template for reuse inside the resident (not a
    /// step; no breakpoint, hook or stop cut its bytes and no halving retry; fexc's answer read neither to its bytes' end
    /// nor beyond the block's pages; not `unsupported_form`), else 0.
    pub relocatable: u64,
    /// With a block reply (perf chunk 25): 1 when the block's first instruction is a translated STI (admission proves it
    /// from the guest bytes); the resident keeps it in the block ([`cache::STI_FIRST`]).
    pub sti_first: u64,
    /// Halt polling: before a halted vCPU sleeps in `wfi` it spins for a short window, looking for a pending interrupt,
    /// so that a wake that is about to come (a disk completion at queue depth 1) does not pay for waking a blocked
    /// vCPU thread. The longest window in microseconds, set by the host before the vCPU first runs (0: never poll;
    /// [`HALT_POLL_MAX_US`] unless `NATEMU_HALT_POLL_US` says otherwise), and the current window in CNTVCT ticks, the
    /// resident's own ([`halt_poll::next`]).
    pub halt_poll_max_us: u64,
    pub halt_poll: u64,
    /// M2 task 4, with a translate request for 32-bit code: 0x1000 | TOP << 8 | the abridged tag byte, as the guest-state page
    /// holds them (the x87 stack the block is about to run on), or 0: no guess (a RIP whose unit met another pair before,
    /// [`cache::Control::x87_varied`]). fexc compiles the unit for that pair (`--x87-guess`), with a test at its first x87
    /// instruction ([`crate::code_object::kind::X87GUESS`]).
    pub x87_guess: u64,
    /// Fix 2 (trap-once sticky FP flags): 1 while running a 32-bit masked fast-mode block entered under `--fp-trap-flags`.
    pub fp_trap_flags: u64,
    /// Stage 2 Variant C: set to 1 on `REQUEST_TRANSLATE` when a hot 64-bit page prefers single-page region compilation
    /// (host reads the 4 KiB page directly from `Area::ram` at `fetch[0]` without staging copies).
    pub region_request: u64,
}
/// The default of [`State::halt_poll_max_us`]. Measured on an M2 Max (November 14, 2026; depth-1 4 KiB direct reads over
/// virtio-PCI, host CPU per request in brackets). At 2 vCPUs, without polling: 68-70 MB/s (68-70 us). 15 us: 74-85 MB/s
/// (63-75 us, four runs); 25 us: 89 MB/s (96-98 us); 40 us: 97 MB/s (85 us); 100 us with the disk owner's spin at 100 us: 124-129
/// MB/s (93-99 us). Above 15 us both vCPUs (the reader's and the interrupt's) spin through every request, about a
/// core each, which is past the 20% bound on host CPU per I/O (`virtio::block`); so the default is the largest cap
/// inside it. At 1 vCPU 25 us costs nothing (100 -> 108 MB/s, 48 -> 46 us). The larger gain at 2 or more vCPUs is not
/// polling's to give: the same read pinned to the vCPU that takes the disk's interrupt runs at 104-110 MB/s.
pub const HALT_POLL_MAX_US: u64 = 15;
/// How a poll window follows what the waits show (after KVM's halt polling, `virt/kvm/kvm_main.c` `kvm_vcpu_halt`):
/// a wait that ends inside the window leaves it; one that had to sleep but lasted no more than [`halt_poll::IDLE`]
/// times the longest window is a wake that was about to come, so the window doubles (from `min`, up to `max`); a
/// longer one means the vCPU is idle, and the window halves, to 0 below `min`. An idle vCPU therefore stops polling
/// after a few halts (the whole halt is timed, whatever ends it: a periodic timer's ticks close the window too). The
/// idle bound is wider than the longest window because a wait that slept includes the cost of waking a blocked
/// thread: measured against the window itself, a short cap never opens (25 us: no gain at all).
/// The disk device's owner thread uses the same rule for its spin (`virtio::block`).
pub mod halt_poll {
    /// A wait longer than this many longest windows shows an idle vCPU.
    pub const IDLE: u64 = 2;
    /// The window after a wait that took `waited` (0 when it ended inside `window`), all in one unit.
    pub const fn next(window: u64, waited: u64, min: u64, max: u64) -> u64 {
        if max == 0 {
            0
        } else if waited == 0 {
            if window > max { max } else { window }
        } else if waited <= max.saturating_mul(IDLE) {
            let w = window.saturating_mul(2);
            if w < min {
                if min > max { max } else { min }
            } else if w > max {
                max
            } else {
                w
            }
        } else if window / 2 < min {
            0
        } else {
            window / 2
        }
    }
}
/// S4: [`State::debug`]'s fields.
pub mod debug {
    /// The pending trap's DR6 bits (B0..B3 and BS), and [`INTERPRET`].
    pub const TRAP: u64 = 0xffff;
    /// M2 Part 2: a system transaction left the vCPU in a state only the boot-time interpreter runs
    /// ([`super::Cpu::interpreted_mode`]; set where the end of a transaction, the resident's `commit` or `set_cpl`, halted
    /// before). The interpreter is entered at the next boundary, before its trap-class #DB (the resident's `trap_due`, which
    /// clears it). A DR6 bit no trap sets (bit 12, reserved), inside [`TRAP`], so the tests every boundary and the fast
    /// system-call path already make (`State::debug` nonzero, or its trap bits) send the vCPU there with no test of their own.
    pub const INTERPRET: u64 = 1 << 12;
    const _: () = assert!(INTERPRET & TRAP != 0 && INTERPRET & (0xf | super::DR6_BS) == 0);
    /// B0..B3 the instruction in progress met, at this shift.
    pub const HITS: u32 = 16;
    pub const STEP: u64 = 1 << 20;
}
/// X4: the ACPI multiprocessor wakeup mailbox, version 0 (ACPI 6.5 Table 5.44; the 6.6 snapshot's Table 5.46, whose
/// Test command and reset vector belong to version 1): little endian, `command` (u16) at 0, reserved (u16) at 2,
/// `apic_id` (u32) at 4, `wakeup_vector` (u64) at 8, then 2032 bytes for the OS and 2048 for the firmware.
pub mod mailbox {
    /// Command 1, Wakeup: the AP whose APIC ID matches jumps to the wakeup vector. 0 is Noop (and the acknowledgement);
    /// every other value is reserved in version 0 (ignored, not acknowledged).
    pub const WAKEUP: u64 = 1;
    /// Command 2, Test (version 1): the OS asks whether the firmware holds the AP; acknowledged like a Wakeup, the AP
    /// staying where it waits.
    pub const TEST: u64 = 2;
    pub const VECTOR: u64 = 8;
}
impl State {
    pub const fn new(vcpu: u64, cpu: Cpu) -> Self {
        Self {
            cpu,
            vcpu,
            request: NONE,
            reply: NONE,
            generation: 0,
            source_gpa: [u64::MAX; 2],
            link_points: [LinkPoint::NONE; MAX_LINK_POINTS],
            dispatch_exit: 0,
            fetch: [u64::MAX; 2],
            fetch_fault: [0; 3],
            stop_at: u64::MAX,
            stop: 0,
            fault: [0; 4],
            native: [0; 3],
            last_retry: [0; 4],
            shadow_generation: 0,
            blocks: 0,
            l2_hits: 0,
            requests: 0,
            retries: 0,
            upgrades: 0,
            evictions: 0,
            splits: 0,
            linker: 0,
            links: 0,
            stale_links: 0,
            full_links: 0,
            invalidations: 0,
            steps: 0,
            shootdowns: 0,
            stop_wanted: 0,
            stops: 0,
            stops_entry: 0,
            stops_dispatch: 0,
            stops_l1: 0,
            stops_exit: 0,
            stops_resident: 0,
            arms: 0,
            merged: 0,
            irqs_step: 0,
            stop_ticks: 0,
            system: System::NONE,
            systems: 0,
            vcpus: 1,
            nmi_blocked: 0,
            deliveries: 0,
            delivered: [0, u64::MAX],
            rep_exits: 0,
            sti_shadow: 0,
            mid_string: 0,
            shadow_entry: 0,
            plain_step: 0,
            interrupts: 0,
            nmis: 0,
            halts: 0,
            shadow_steps: 0,
            mailbox: 0,
            mailbox_wakes: 0,
            mailbox_acked: 0,
            mailbox_mark_ticks: 0,
            debug: 0,
            relocatable: 0,
            sti_first: 0,
            halt_poll_max_us: HALT_POLL_MAX_US,
            halt_poll: 0,
            x87_guess: 0,
            fp_trap_flags: 0,
            region_request: 0,
        }
    }
}
/// The vCPU's MSRs ([`crate::cpu::Msrs`]): a record of their own after [`State`] in its page, so the resident never copies
/// them with the state. The host writes [`crate::cpu::reset_msrs`] before the vCPU first runs; the resident owns them.
pub const MSRS_OFFSET: usize = STATE_OFFSET + 0x800;
pub const MSRS_VA: u64 = PRIVATE + MSRS_OFFSET as u64;
const _: () = assert!(core::mem::size_of::<State>() <= MSRS_OFFSET - STATE_OFFSET);
const _: () = assert!(MSRS_OFFSET + core::mem::size_of::<crate::cpu::Msrs>() <= LAPIC_OFFSET);
/// X3: the vCPU's local APIC ([`crate::lapic::Lapic`]), a record of its own in the state page; the host writes
/// [`crate::lapic::RESET`] before the vCPU first runs, the resident owns it.
pub const LAPIC_OFFSET: usize = STATE_OFFSET + 0xa00;
pub const LAPIC_VA: u64 = PRIVATE + LAPIC_OFFSET as u64;
/// The re-armable ACPI mailbox (docs/restructure/distro-boot-design.md 2.2): one record per vCPU in a page of its own
/// (never copied with the state), written by the host before the vCPU first runs, read and counted by its resident.
/// `mailbox` is the mailbox's guest-physical address (0: none) and `cpu` the firmware's wake state the AP had when the
/// mailbox first woke it (RIP aside). An AP halted with IF = 0 in translated code watches the mailbox, whether the mailbox
/// or a SIPI started it: a Test for its APIC ID is acknowledged; a Wakeup is noted in `vector` and taken at the next
/// boundary (INIT's reset, then `cpu` at the vector, then the acknowledgement). `rearms` and `tests` count them.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Wake {
    pub mailbox: u64,
    pub vector: u64,
    pub rearms: u64,
    pub tests: u64,
    pub cpu: Cpu,
}
pub const WAKE_OFFSET: usize = FRAME_OFFSET + frame::BYTES;
pub const WAKE_VA: u64 = PRIVATE + WAKE_OFFSET as u64;
const _: () = assert!(WAKE_OFFSET + 4096 <= RAM_TABLES_OFFSET && core::mem::size_of::<Wake>() <= 4096);
const _: () = assert!(LAPIC_OFFSET + core::mem::size_of::<crate::lapic::Lapic>() <= ENTROPY_OFFSET);
/// The vCPU's entropy service (S3, RDRAND): a pool of random words the host fills and the resident consumes, a record of
/// its own in the state page. The host writes the record only while the vCPU is in the host (at reset and at each of its
/// exits it tops the pool up: [`Entropy::taken`] words are replaced, `taken` returns to 0); the resident only while the
/// vCPU runs (each RDRAND takes `words[taken]` and counts it). An RDRAND that finds the pool empty (`taken` = [`ENTROPY_WORDS`])
/// asks the host for a refill once ([`REQUEST_ENTROPY`], K2: RDRAND itself makes no host exit) and takes the next word;
/// a pool still empty after it (the host's entropy source failed) is RDRAND's architectural failure, CF = 0 (SDM Vol.2
/// RDRAND: "a value of zero ... and CF = 0 indicates the random number was not available"), which software retries.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entropy {
    pub taken: u64,
    pub words: [u64; ENTROPY_WORDS],
}
/// (30 since chunk 3 of the cross-vCPU reuse plan: the state page had no room for the perf bucket `pool`; the host tops the
/// pool up at every exit, so 30 words cover any burst of RDRANDs the 32 did.)
pub const ENTROPY_WORDS: usize = 30;
pub const ENTROPY_OFFSET: usize = STATE_OFFSET + 0xc00;
pub const ENTROPY_VA: u64 = PRIVATE + ENTROPY_OFFSET as u64;
const _: () = assert!(ENTROPY_OFFSET + core::mem::size_of::<Entropy>() <= STATE_OFFSET + 4096);
/// M3: a guest access by translated code to a guest-physical page that is not RAM (a device page: shadows never map
/// one, so the access aborts at its site). The resident walks it first (every #GP/#SS/#AC/#PF the access owes comes
/// before; the walk's A/D updates stay, as on x86, also when the access is then refused), and completes the instruction
/// from its site's completion record (`code_object::completion`: fexc's decode of the instruction it translated): one
/// device access through the host ([`REQUEST_DEVICE`]: the host performs exactly that read or write and replies
/// [`REPLY_DEVICE`]), then the load's register and RIP committed; the instruction never runs again. A record of its own
/// in the state page, written by the resident before the request and by the host before the reply.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mmio {
    /// Request: the device byte (guest-physical), the width (1, 2, 4, 8), the direction (1: a store) and a store's data.
    pub gpa: u64,
    pub width: u64,
    pub write: u64,
    /// A store's data (request); a load's value, in its low `width` bytes (reply).
    pub value: u64,
    /// Reply: [`mmio::DONE`], [`mmio::PENDING`], or a failure/refusal ([`mmio`]).
    pub status: u64,
    /// Device accesses this vCPU completed (resident).
    pub completed: u64,
}
pub mod mmio {
    /// [`super::Mmio::status`]: completed.
    pub const DONE: u64 = 1;
    /// Refusals (the vCPU stops [`super::stop::UNSUPPORTED_MMIO`] at the instruction, nothing of it done, the device untouched):
    /// a LOCK read-modify-write, memory XCHG or other atomic site; a pair, push or pop site; an access crossing a page with a
    /// device page on either side; a site without a completion record (every x86 form but MOV loads and stores of 1, 2, 4,
    /// 8 bytes, MOV of an immediate, moffs, MOVZX, MOVSX, MOVSXD); a page no device claims, only under the host's strict
    /// switch (L3, owner decision of October 29 and its amendment: otherwise a read shadows the page onto the all-ones page
    /// and runs natively, and a MOV store is completed as ignored, counted per access, status [`DONE`]); a device refusing the access (e.g. a width it does
    /// not implement); a system instruction's or a delivery's own access to a device page. Port accesses (L3,
    /// [`super::REQUEST_PORT`]) use [`DONE`], [`UNASSIGNED`] and [`DEVICE`] alike.
    pub const ATOMIC: u64 = 2;
    pub const SITE: u64 = 3;
    pub const CROSSING: u64 = 4;
    pub const FORM: u64 = 5;
    pub const UNASSIGNED: u64 = 6;
    pub const DEVICE: u64 = 7;
    pub const SYSTEM: u64 = 8;
    /// [`super::REQUEST_PAGE`]'s reply for a page a device claims.
    pub const CLAIMED: u64 = 9;
    /// Accepted once, completion deferred. The resident retains its decoded completion and polls;
    /// it must not issue the access again. The host retains the endpoint, token and original identity.
    pub const PENDING: u64 = 10;
    /// An already accepted operation failed. It may have device effects and must never be replayed.
    pub const FAILED: u64 = 11;
    pub fn name(status: u64) -> &'static str {
        match status {
            DONE => "done",
            ATOMIC => "atomic",
            SITE => "site",
            CROSSING => "crossing",
            FORM => "form",
            UNASSIGNED => "unassigned",
            DEVICE => "device",
            SYSTEM => "system",
            CLAIMED => "claimed",
            PENDING => "pending",
            FAILED => "failed",
            _ => "none",
        }
    }
}
pub const MMIO_OFFSET: usize = STATE_OFFSET + 0xde8;
pub const MMIO_VA: u64 = PRIVATE + MMIO_OFFSET as u64;
const _: () = assert!(ENTROPY_OFFSET + core::mem::size_of::<Entropy>() <= MMIO_OFFSET);
const _: () = assert!(MMIO_OFFSET + core::mem::size_of::<Mmio>() <= STATE_OFFSET + 4096);
const _: () = assert!(STATE_OFFSET + 4096 <= FRAME_OFFSET);
const _: () = assert!(STAGING_OFFSET + STAGING_BYTES <= crate::resident::TEXT_OFFSET);

/// Performance phase, first chunk (`docs/restructure/perf-plan.md` §2): where a vCPU's time goes inside the VM, kept by
/// a resident built with its `perf` feature (the default build has none of it: no code, no record writes). Every
/// moment from the resident's start belongs to one bucket: `current` is charged CNTVCT ticks up to each switch, so the
/// buckets add up to the time since `since` was first set. A switch to an entry kind counts it. The host reads the
/// record after the run (all zero from a default resident). A record of its own in the state page.
pub mod perf {
    /// Reasons a kept SYSCALL/SYSRET did not finish the resident fast path; never system instruction kinds.
    #[repr(usize)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SysFastDecline {
        NotCurrent,
        Boundary,
        Other,
        After,
    }
    pub const SYS_FAST_DECLINE_NAMES: [&str; 4] = ["not_current", "boundary", "other", "after"];
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct Perf {
        /// [`MAGIC`] once a `perf` resident started.
        pub magic: u64,
        /// CNTVCT of the last switch and the bucket charged since.
        pub since: u64,
        pub current: u64,
        pub ticks: [u64; BUCKETS],
        pub count: [u64; BUCKETS],
    }
    pub const MAGIC: u64 = 0x7065_7266_0001;
    pub const BUCKETS: usize = 27;
    pub const OFFSET: usize = super::STATE_OFFSET + 0xe18;
    pub const VA: u64 = crate::PRIVATE + OFFSET as u64;
    const _: () = assert!(super::MMIO_OFFSET + size_of::<super::Mmio>() <= OFFSET);
    const _: () = assert!(OFFSET + size_of::<Perf>() <= super::STATE_OFFSET + 4096);
    /// The resident's start to its first block; generated code (EL0); a host exit (`hvc` to the next instruction after
    /// it: HVF's exit and entry and the host's work); HLT parked (`wfi` and its wake-up loop); an AP's mailbox wait.
    pub const START: u64 = 0;
    pub const GUEST: u64 = 1;
    pub const HOST: u64 = 2;
    pub const HALTED: u64 = 3;
    pub const MAILBOX: u64 = 4;
    /// Resident entries from generated code, by kind (`returned`): a literal exit (linker), a dispatcher miss, a 128/64
    /// division, an x87 or string helper, a patched-exit stop, a doorbell, an abort (shadow misses, faults, traps).
    pub const LINK: u64 = 5;
    pub const MISS: u64 = 6;
    pub const DIVISION: u64 = 7;
    pub const HELPER: u64 = 8;
    pub const STOP: u64 = 9;
    pub const IRQ: u64 = 10;
    pub const ABORT: u64 = 11;
    /// Work inside those (each charged alone, not to the entry around it): placing a block or decode; a system
    /// instruction's transaction; a TLB flush (CR3 load, global flush: shadow reset and blocks no longer current); an
    /// event's delivery through the IDT (#PF and every other); a revalidation walk of a block no longer current; a
    /// shadow-miss walk; a fetch walk for a request (with its page mark); waiting for peers' shadow resets at a mark.
    pub const PLACE: u64 = 12;
    pub const SYSTEM: u64 = 13;
    pub const TLB: u64 = 14;
    pub const DELIVERY: u64 = 15;
    pub const REVALIDATE: u64 = 16;
    pub const SHADOW: u64 = 17;
    pub const FETCH: u64 = 18;
    pub const SHOOTDOWN: u64 = 19;
    /// The block search of a miss or exit (`cache::lookup`, revalidation walks not included); patching an exit to its
    /// target (`cache::link`, cache maintenance included); entering a block from the bank (`enter`: flag bytes, frame,
    /// state record, shadow-space selection).
    pub const LOOKUP: u64 = 20;
    pub const PATCH: u64 = 21;
    pub const ENTER: u64 = 22;
    /// Switching the dispatcher's L1 table when the code context changes (`select_l1`; a table cleared for a context that
    /// had none included).
    pub const L1: u64 = 23;
    /// Inside `enter`: the copies (the state record into its page, the native frame it is entered with: zeroing, building
    /// and copying, as far as they are copies); `enter` is the rest.
    pub const ENTER_COPY: u64 = 24;
    /// Perf chunk 10: reuse inside the resident (a template's checks, its copy and the re-check; the second page's walk is
    /// `fetch`, the host's answer under the check `host`).
    pub const REUSE: u64 = 25;
    /// Cross-vCPU reuse (chunk 3): a lookup in the template pool (probes, copy of an entry, its checks and its placement; the
    /// second page's walk is `fetch`).
    pub const POOL: u64 = 26;
    /// Perf chunk 14: a `perf` resident's halt wake-ups (`events::park`), each kind's count, summed and largest CNTVCT ticks
    /// and a histogram by microseconds (bins `< 1, < 4, < 16, < 64, < 256, < 1024, >= 1024`). Kinds: [`POST_WAKE`] a post
    /// (IPI or host interrupt, from `Events::rung`) to the first return from the wait after it; [`POST_RUN`] the same post to
    /// the park's end (the event is taken next); [`TIMER_RUN`] the vCPU's own LAPIC timer expiry to the park's end, when no
    /// post came.
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct Wakes {
        pub count: [u64; WAKE_KINDS],
        pub ticks: [u64; WAKE_KINDS],
        pub max: [u64; WAKE_KINDS],
        pub bins: [[u64; WAKE_BINS]; WAKE_KINDS],
    }
    pub const WAKE_KINDS: usize = 3;
    pub const WAKE_BINS: usize = 7;
    pub const POST_WAKE: usize = 0;
    pub const POST_RUN: usize = 1;
    pub const TIMER_RUN: usize = 2;
    pub const WAKE_NAMES: [&str; WAKE_KINDS] = ["post_wake", "post_run", "timer_run"];
    pub const WAKES_OFFSET: usize = super::STATE_OFFSET + 0xcf8;
    pub const WAKES_VA: u64 = crate::PRIVATE + WAKES_OFFSET as u64;
    const _: () = assert!(super::ENTROPY_OFFSET + size_of::<super::Entropy>() <= WAKES_OFFSET);
    const _: () = assert!(WAKES_OFFSET + size_of::<Wakes>() <= super::MMIO_OFFSET);
    pub const NAMES: [&str; BUCKETS] = [
        "start",
        "guest",
        "host",
        "halted",
        "mailbox",
        "link",
        "miss",
        "division",
        "helper",
        "stop",
        "irq",
        "abort",
        "place",
        "system",
        "tlb",
        "delivery",
        "revalidate",
        "shadow",
        "fetch",
        "shootdown",
        "lookup",
        "patch",
        "enter",
        "l1",
        "enter_copy",
        "reuse",
        "pool",
    ];
    /// `Control::system_from`'s slots past the buckets (a `perf` resident writes them; 0 otherwise): the system calls'
    /// SYSCALLs and SYSRETs the resident's fast path ran to the end (perf chunk 22, reported as `"?"`), and the trip-cost
    /// plan's step 0 split of the `helper` bucket's entries by kind: `svc #X87` (x87 transcendental, remainder, scale and
    /// extract) and `svc #STRING` (the PCMPxSTRx intermediate result).
    pub const FROM_SYS_FAST: usize = BUCKETS;
    pub const FROM_X87: usize = BUCKETS + 1;
    pub const FROM_STRING: usize = BUCKETS + 2;
    /// The report's name of `system_from`'s slot `b`: a bucket's, or the extra slots' above (`"?"` for any other).
    pub fn from_name(b: usize) -> &'static str {
        match b {
            FROM_X87 => "x87",
            FROM_STRING => "string",
            _ => NAMES.get(b).copied().unwrap_or("?"),
        }
    }
    const _: () = assert!(FROM_STRING < 32);
}

#[cfg(test)]
mod tests {
    /// The region table's seqlock: a reader racing a writer that publishes whole entries derived from one counter never
    /// gets a mix of two publications (every field of an entry it returns comes from the same one), and `seq` is even.
    #[test]
    fn seqlock_reader_never_sees_a_half_entry() {
        extern crate std;
        use super::cache::{MappedRegion, MappedRegions};
        use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};
        let entry = |k: u64| MappedRegion { base: k << 21, len: !k, alias: k.rotate_left(17), enabled: k as u32 | 1 };
        // SAFETY: plain atomics; all-zero is the empty table.
        let table: std::boxed::Box<MappedRegions> = std::boxed::Box::new(unsafe { core::mem::zeroed() });
        // A fixed number of writes, each followed by a short pause of varying length: a writer that never pauses would
        // starve the reader (every read retried), and the varying pauses put reads across every point of a write.
        const WRITES: u64 = 100_000;
        let done = AtomicBool::new(false);
        let mut seen = 0u64;
        std::thread::scope(|t| {
            t.spawn(|| {
                for k in 1..=WRITES {
                    table.publish(3, entry(k));
                    for _ in 0..k % 64 {
                        core::hint::spin_loop();
                    }
                }
                done.store(true, Release);
            });
            // At least one read after the writer finished (seeing its last entry), so `seen` counts one even if this
            // thread did not run while it wrote.
            loop {
                let finished = done.load(Acquire);
                let (seq, regions) = table.read();
                assert_eq!(seq & 1, 0);
                let e = regions[3];
                if e != MappedRegion::default() {
                    assert_eq!(e, entry(e.base >> 21), "a half entry under seq {seq}");
                    seen += 1;
                }
                assert!(regions.iter().enumerate().all(|(i, r)| i == 3 || *r == MappedRegion::default()));
                if finished {
                    break;
                }
            }
        });
        assert!(seen > 0);
        assert_eq!(table.read(), (2 * WRITES, {
            let mut r = [MappedRegion::default(); super::MAX_MAPPED_REGIONS];
            r[3] = entry(WRITES);
            r
        }));
    }
    #[test]
    fn a_probe_return_maps_back_from_the_hot_copy_only_where_hot_word_stands() {
        // Split-check plan step A: body words [ENTRY_OFFSET, hot_size) map back; hot_size only with an exit's
        // trampoline in place there; the words before ENTRY_OFFSET, past hot_size and the cold code stay.
        let mut b: super::cache::Block = unsafe { core::mem::zeroed() };
        (b.code, b.code_size, b.hot, b.hot_size) = (0x2_0000, 0x80, 0x1000, 0x40);
        b.links[0] = super::LinkPoint { offset: 0x60, word: 0, target: 1 };
        b.tramp_mask = 1;
        b.hot_body = b.hot_body_for();
        let body = b.hot_body();
        let e = u64::from(super::ENTRY_OFFSET);
        assert_eq!(b.probe_return_admitted(body + e), 0x2_0000 + e);
        assert_eq!(b.probe_return_admitted(body + 0x3c), 0x2_003c);
        assert_eq!(b.probe_return_admitted(body + 0x40), body + 0x40, "no exit at hot_size: no hot word there");
        assert_eq!(b.probe_return_admitted(body + e - 4), body + e - 4);
        assert_eq!(b.probe_return_admitted(0x2_0010), 0x2_0010);
        b.links[1] = super::LinkPoint { offset: 0x40, word: 0, target: 2 };
        b.tramp_mask = 1 << 1;
        b.hot_body = b.hot_body_for();
        let body = b.hot_body();
        assert_eq!(b.probe_return_admitted(body + 0x40), 0x2_0040, "an exit's trampoline in place at hot_size");
        assert_eq!(b.probe_return_admitted(body + 0x44), body + 0x44);
        // 8-byte hot entry alignment across both hot % 8 parities and 0..=4 trailing exits.
        for hot in [0x1000u32, 0x1004] {
            for after in 0..=4usize {
                let mut a: super::cache::Block = unsafe { core::mem::zeroed() };
                (a.code, a.code_size, a.hot, a.hot_size) = (0x2_0000, 0x80, hot, 0x40);
                for k in 0..after {
                    a.links[k] = super::LinkPoint { offset: 0x50 + 4 * k as u32, word: 0, target: 1 + k as u64 };
                }
                a.tramp_mask = (1u16 << after) - 1;
                a.hot_body = a.hot_body_for();
                assert_eq!((a.hot_body + super::ENTRY_OFFSET) & 7, 0, "hot={hot:#x} after={after}");
                assert!(a.hot_body >= hot + 4 * after as u32 && a.hot_body <= hot + 4 * after as u32 + 4);
            }
        }
    }
    /// Every shared probe of a page-crossing store ([`super::probe`]), decoded field by field: for each (bitness, address
    /// register, width) the probe saves the return in d0, sends an armed breakpoint and (64-bit) a wrapping store or (32-bit)
    /// one above 4 GiB to its `brk`, probes exactly the store's first and last byte through its register, and returns through
    /// x0 restored from d0; slots without a probe are zero; the index, the stub's `adr` and its `b` round-trip.
    /// A PC in a shared probe runs on to its store's block: x0 at the probe's first word, d0 at every later one (the empty
    /// slot of x0 and every PC outside the probes are themselves).
    #[test]
    fn a_probe_pc_returns_to_its_store() {
        use super::probe::*;
        let (x0, d0) = (0x1111, 0x2222);
        let p = super::cache::CODE_VA + offset(index(false, 3, 8).unwrap());
        assert_eq!(returns_to(p, x0, d0), x0);
        for w in 1..THUNK_BYTES / 4 {
            assert_eq!(returns_to(p + 4 * w, x0, d0), d0, "word {w}");
        }
        let empty = super::cache::CODE_VA + offset(0);
        assert_eq!(returns_to(empty + 4, x0, d0), empty + 4);
        let block = super::cache::CODE_VA + super::cache::HEAD_BYTES as u64 + 0x40;
        assert_eq!(returns_to(block, x0, d0), block);
        assert_eq!(returns_to(super::cache::PROBES_VA - 4, x0, d0), super::cache::PROBES_VA - 4);
    }
    #[test]
    fn every_shared_probe_is_its_store_s() {
        use super::probe::*;
        let field = |w: u32, at: u32, bits: u32| w >> at & ((1 << bits) - 1);
        let cond_target = |w: u32, pos: u64| pos.wrapping_add(((field(w, 5, 19) << 13) as i32 >> 11) as i64 as u64);
        let mut seen = 0;
        for bits32 in [false, true] {
            for &width in &WIDTHS {
                for reg in 0..32u8 {
                    let Some(i) = index(bits32, reg, width) else {
                        assert!(reg == 0 || reg == 28 || reg == 31, "{reg}");
                        continue;
                    };
                    seen += 1;
                    assert_eq!(decode(i), Some((bits32, reg, width)));
                    assert_eq!(at(super::cache::PROBES_VA + offset(i) - super::cache::PROBES as u64 + SECOND), Some((i, SECOND)));
                    let w = words(i);
                    let a = u32::from(reg);
                    // fmov d0, x0 (FMOV general to double: sf=1, type=01, rmode=00, opcode=111).
                    assert_eq!((w[0] >> 10, field(w[0], 5, 5), field(w[0], 0, 5)), (0x9e670000 >> 10, 0, 0));
                    // ldrb w0, [x28, #WATCH_ARMED]; cbnz w0, brk
                    assert_eq!((w[1] >> 22, field(w[1], 10, 12), field(w[1], 5, 5), field(w[1], 0, 5)), (0xe5, super::frame::WATCH_ARMED, 28, 0));
                    assert_eq!((w[2] >> 24, field(w[2], 0, 5), cond_target(w[2], 8)), (0x35, 0, BRK));
                    // add x0, xA, #w-1 (twice); the range test; cbnz x0, brk
                    for k in [3, 8] {
                        assert_eq!((w[k] >> 22, field(w[k], 10, 12), field(w[k], 5, 5), field(w[k], 0, 5)), (0x244, width - 1, a, 0));
                    }
                    if bits32 {
                        // orr x0, x0, xA; lsr x0, x0, #32 (ubfm x0, x0, #32, #63)
                        assert_eq!((w[4] >> 21, field(w[4], 16, 5), field(w[4], 10, 6), field(w[4], 5, 5), field(w[4], 0, 5)), (0x550, a, 0, 0, 0));
                        assert_eq!((w[5] >> 22, field(w[5], 16, 6), field(w[5], 10, 6)), (0x34d, 32, 63));
                    } else {
                        // bic x0, xA, x0 (and x0, xA, ~x0); lsr x0, x0, #63
                        assert_eq!((w[4] >> 21, field(w[4], 16, 5), field(w[4], 10, 6), field(w[4], 5, 5), field(w[4], 0, 5)), (0x451, 0, 0, a, 0));
                        assert_eq!((w[5] >> 22, field(w[5], 16, 6), field(w[5], 10, 6)), (0x34d, 63, 63));
                    }
                    assert_eq!((w[6] >> 24, field(w[6], 0, 5), cond_target(w[6], 24)), (0xb5, 0, BRK));
                    // staddb wzr, [xA] at FIRST; staddb wzr, [x0] at SECOND
                    assert_eq!((w[FIRST as usize / 4] & !0x3e0, field(w[FIRST as usize / 4], 5, 5)), (0x383f_001f, a));
                    assert_eq!(w[SECOND as usize / 4], 0x383f_001f);
                    // fmov x0, d0; br x0; brk #2; then nothing
                    assert_eq!((w[10], w[11], w[BRK as usize / 4]), (0x9e66_0000, 0xd61f_0000, BRK2));
                    assert!(w[13..].iter().all(|&x| x == 0));
                    // The stub's words placed at code-area offset `at`.
                    for stub in [super::cache::HEAD_BYTES as u64, 0x7ff_fff8] {
                        let b = branch_word(stub + 4, i);
                        assert_eq!(b >> 26, 5);
                        assert_eq!((stub + 4).wrapping_add(((b << 6) as i32 >> 4) as i64 as u64), offset(i));
                        let back = stub - 0x40;
                        assert_eq!(adr_x0_target(adr_x0(stub, back).unwrap(), stub), Some(back));
                    }
                }
            }
        }
        assert_eq!(seen, 2 * WIDTHS.len() * 29);
        assert!((0..THUNKS as u32).filter(|&i| decode(i).is_none()).all(|i| words(i) == [0; 16]));
        assert_eq!((index(false, 1, 10), index(false, 0, 8), index(true, 28, 4), decode(THUNKS as u32)), (None, None, None, None));
        assert_eq!(adr_x0(0, 1 << 20), None);
        assert_eq!(adr_x0_target(adr_x0(0, 4).unwrap() | 1, 0), None); // adr x1
        // `stub_of`: the probing split stub whose `adr` names the return, of the block's sites.
        let site = |kind, native_offset| crate::code_object::Site { kind, native_offset, ..unsafe { core::mem::zeroed() } };
        let sites = [site(crate::code_object::kind::STORE, 0x14), site(crate::code_object::kind::SPLIT, 0x24), site(crate::code_object::kind::SPLIT, 0x2c)];
        let code = |o: u64| match o {
            0x24 => adr_x0(0x24, 0x14).unwrap(),
            0x2c => BRK2,
            _ => 0,
        };
        assert_eq!((stub_of(&sites, code, 0x14), stub_of(&sites, code, 0x18)), (Some(1), None));
    }
    /// Segments of the hot/cold layout leave little unused whatever the hot:code mix ([`cache::SegFill`]): blocks of varying
    /// sizes (hot copy bytes : code bytes of 1:2, 2:1, and a third of the blocks placed whole) fill an area; the bytes the
    /// code side passed that no hot copy or code holds stay under 3% of what was placed.
    #[test]
    fn segments_leave_little_unused_whatever_the_mix() {
        use super::cache::{SegFill, SEG_BYTES};
        const HEAD: u64 = super::cache::HEAD_BYTES as u64;
        for (name, code, hot, whole_every) in [("1:2", 192u64, 96u64, 0u64), ("2:1", 96, 192, 0), ("whole", 160, 64, 3)] {
            let (mut f, mut used, bytes) = (SegFill::default(), HEAD, 64 << 20);
            f.reset(HEAD);
            let mut x = 12345u64;
            let mut n = 0u64;
            loop {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                // Sizes vary by a factor of about two around the mean.
                let k = 64 + (x >> 33) % 128;
                let (size, h) = ((code * k / 128 + 15) & !15, hot * k / 128 & !3);
                n += 1;
                let whole = whole_every != 0 && n % whole_every == 0;
                let Some((at, hot_at)) = f.reserve(&mut used, bytes, 0, size, if whole { 0 } else { h }) else { break };
                assert!(at % 16 == 0 && at >= HEAD && at + size <= bytes);
                // (A hot copy lies inside the segment's hot zone, below the code; a block with none is placed whole.)
                if hot_at != u64::MAX {
                    assert!(!whole && hot_at >= f.seg_end - SEG_BYTES && hot_at + h + 4 <= f.hot_end && f.hot_end <= at);
                    f.hot_used = hot_at + h;
                }
                used = at + size;
            }
            // (The code side's fill point has passed every zone and block: what it passed and nothing held is the waste.)
            let (lost, placed) = (used - HEAD - f.stats[3], f.stats[3]);
            assert!(lost * 100 < placed * 3, "{name}: {lost} bytes unused of {placed} placed in {} segments", f.stats[0]);
        }
    }
    /// Regions: a code-area offset is linear over the row; the head is every region's first bytes and one memory; a
    /// later region's own code follows its head alias in the backing, in order, with no byte shared and none skipped.
    #[test]
    fn region_offsets_split_alias_the_head_and_back_each_region_once() {
        use super::cache::*;
        let (r, each) = (REGION_BYTES, REGION_BYTES - REGION_HEAD);
        assert_eq!((region(0), region(r - 4), region(r), region(3 * r + 8)), (0, 0, 1, 3));
        assert_eq!((in_region(r - 4), in_region(r), in_region(3 * r + 8)), (r - 4, 0, 8));
        // A head word as the code at `at` reaches it, and what that offset reduces to.
        let miss = DISPATCH_MISS as u64;
        for at in [HEAD_BYTES as u64, r - 4, r + REGION_HEAD, 30 * r + 0x123450] {
            let h = head_at(at, miss);
            assert_eq!((region(h), in_region(h)), (region(at), miss));
            assert_eq!(head_offset(h), miss);
            assert_eq!(head_pc(CODE_VA + h), CODE_VA + miss);
            assert!(h.abs_diff(at) < 1 << 27, "within one `b`");
        }
        // Only a head alias reduces: region 0's blocks seen through a later region's alias, a block, the row's end.
        for o in [HEAD_BYTES as u64, r + HEAD_BYTES as u64, r + REGION_HEAD, 2 * r - 4, ROW_BYTES, ROW_BYTES + 8] {
            assert_eq!(head_offset(o), o);
            assert_eq!(head_pc(CODE_VA + o), CODE_VA + o);
        }
        assert_eq!(head_pc(CODE_VA - 4), CODE_VA - 4);
        assert_eq!(head_pc(CODE_WRITE_VA + 8), CODE_WRITE_VA + 8, "the writable alias holds no PC");
        // The backing: the head once, then region 0's code, then each later region's 126 MiB.
        assert_eq!((backing(0), backing(r - 1)), (0, r as usize - 1));
        for k in 1..MAX_REGIONS as u64 {
            assert_eq!(backing(k * r + 0x40), 0x40, "region {k}'s head alias");
            assert_eq!(backing(k * r + REGION_HEAD - 1), REGION_HEAD as usize - 1);
            assert_eq!(backing(k * r + REGION_HEAD), (r + (k - 1) * each) as usize, "its code follows the region before");
            assert_eq!(backing((k + 1) * r - 1), (r + k * each) as usize - 1);
        }
        assert_eq!(code_at(r + REGION_HEAD + 8), CODE_OFFSET + r as usize + 8);
        // Both aliases: bit 47 set and nothing above it, so no x86 address (canonical ones repeat bit 47 upward).
        for va in [CODE_VA, CODE_VA + ROW_BYTES - 1, CODE_WRITE_VA, CODE_WRITE_VA + ROW_BYTES - 1] {
            assert!(va >> 47 == 1 && !crate::paging::canonical(va), "{va:#x}");
        }
    }
    /// Regions, the fill rule: whatever is placed lies in one region, after its head alias (region 0: after the head);
    /// the fill moves to the next region's code when a block would cross the end of its region's fill; a segment lies in
    /// one region too; the row's end is the area's. With one region the placements are the ones the rule before
    /// regions made.
    #[test]
    fn the_fill_skips_head_aliases_and_never_straddles_a_region() {
        use super::cache::*;
        // (Before regions: `SegFill::reserve` as it was.)
        fn old(f: &mut SegFill, code_used: &mut u64, code_bytes: u64, size: u64, hot: u64) -> Option<(u64, u64)> {
            let mut code = code_used.next_multiple_of(16);
            let mut at = u64::MAX;
            if hot != 0 {
                let fits = |s: &SegFill, code: u64| s.hot_used + hot + 4 <= s.hot_end && code + size <= s.seg_end;
                if !fits(f, code) && code + SEG_BYTES <= code_bytes {
                    let (lo, hi) = ((hot + 4).next_multiple_of(16), (SEG_BYTES - size) & !15);
                    let total = f.mix[0] + f.mix[1];
                    let want = if total < 64 * 1024 { HOT_ZONE } else { (SEG_BYTES * f.mix[0] / total / 2) & !15 };
                    if lo <= hi {
                        let z = want.clamp(lo, hi);
                        (f.hot_used, f.hot_end, f.seg_end) = (code, code + z, code + SEG_BYTES);
                        code += z;
                        *code_used = code;
                    }
                }
                if fits(f, code) {
                    at = f.hot_used;
                }
            }
            if code + size > code_bytes {
                return None;
            }
            let h = if at == u64::MAX { 0 } else { hot };
            (f.mix[0], f.mix[1]) = (f.mix[0] + h, f.mix[1] + size);
            if f.mix[0] + f.mix[1] > 8 << 20 {
                f.mix = [f.mix[0] / 2, f.mix[1] / 2];
            }
            Some((code, at))
        }
        let sizes = |x: &mut u64| {
            *x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let k = 64 + (*x >> 33) % 128;
            ((300 * k / 128 + 15) & !15, if *x >> 20 & 3 == 0 { 0 } else { 120 * k / 128 & !3 })
        };
        // One region, whole and small: placement by placement as before regions, to the same end.
        for bytes in [HEAD_BYTES as u64 + (1 << 20), REGION_BYTES] {
            let (mut f, mut g, mut used, mut used_old, mut x) = (SegFill::default(), SegFill::default(), HEAD_BYTES as u64, HEAD_BYTES as u64, 7);
            f.reset(used);
            g.reset(used_old);
            loop {
                let (size, hot) = sizes(&mut x);
                let (new, was) = (f.reserve(&mut used, bytes, 0, size, hot), old(&mut g, &mut used_old, bytes, size, hot));
                assert_eq!(new, was);
                let Some((at, hot_at)) = new else { break };
                if hot_at != u64::MAX {
                    (f.hot_used, g.hot_used) = (hot_at + hot, hot_at + hot);
                }
                (used, used_old) = (at + size, at + size);
            }
            assert!(bytes - used < 1024, "filled to the end");
        }
        // A row of three regions, each taking `cap` bytes (the test hook), and of two whole ones.
        for (bytes, cap) in [(2 * REGION_BYTES + REGION_HEAD + (1 << 20), MIN_REGION_CAP), (2 * REGION_BYTES, 0)] {
            let (mut f, mut used, mut x) = (SegFill::default(), HEAD_BYTES as u64, 99);
            f.reset(used);
            let mut placed = [0u64; 3];
            let mut last = 0;
            loop {
                let (size, hot) = sizes(&mut x);
                let Some((at, hot_at)) = f.reserve(&mut used, bytes, cap, size, hot) else { break };
                let r = region(at);
                // In one region, in its own code, inside its fill, below the row's end, in address order.
                assert!(region(at + size - 1) == r && in_region(at) >= region_start(r), "{at:#x}");
                assert!(at + size <= region_limit(r, cap) && at + size <= bytes && at >= last, "{at:#x}");
                if hot_at != u64::MAX {
                    // The hot copy in the block's region and segment, in that region's own code.
                    assert!(region(hot_at) == r && in_region(hot_at) >= region_start(r), "{hot_at:#x} {at:#x}");
                    assert!(hot_at + hot + 4 <= at && at + size - hot_at <= SEG_BYTES, "{hot_at:#x} {at:#x}");
                    assert!(region(f.seg_end - 1) == r && f.seg_end <= region_limit(r, cap), "a segment in one region");
                    f.hot_used = hot_at + hot;
                }
                placed[r as usize] += size;
                (used, last) = (at + size, at);
            }
            let room = |r: u64| region_limit(r, cap).min(bytes).saturating_sub(r * REGION_BYTES + region_start(r));
            for r in 0..bytes.div_ceil(REGION_BYTES) {
                // (Hot zones take the rest; a region is left when a block does not fit its last bytes.)
                assert!(placed[r as usize] * 2 > room(r) && placed[r as usize] <= room(r), "region {r}: {} of {}", placed[r as usize], room(r));
            }
            assert_eq!(placed[bytes.div_ceil(REGION_BYTES) as usize..].iter().sum::<u64>(), 0);
        }
        // The rule alone: a fill point in a head alias moves to the region's code; a block that would cross the end of
        // the region's fill begins the next region's code; one that ends exactly there stays.
        let r = REGION_BYTES;
        assert_eq!(fill_at(0, 64, 0), HEAD_BYTES as u64);
        assert_eq!(fill_at(r, 64, 0), r + REGION_HEAD);
        assert_eq!(fill_at(r + 16, 64, 0), r + REGION_HEAD);
        assert_eq!(fill_at(r - 64, 64, 0), r - 64);
        assert_eq!(fill_at(r - 48, 64, 0), r + REGION_HEAD);
        assert_eq!(fill_at(2 * r - 16, 32, 0), 2 * r + REGION_HEAD);
        let cap = MIN_REGION_CAP;
        assert_eq!(region_limit(0, cap), HEAD_BYTES as u64 + cap);
        assert_eq!(region_limit(1, cap), r + REGION_HEAD + cap);
        assert_eq!((region_limit(0, 0), region_limit(1, 0), region_limit(1, cap - 16)), (r, 2 * r, 2 * r), "no cap, or one too small to be one");
        assert_eq!(fill_at(HEAD_BYTES as u64 + cap - 32, 64, cap), r + REGION_HEAD);
        assert_eq!(fill_at(r + REGION_HEAD + cap - 64, 64, cap), r + REGION_HEAD + cap - 64);
    }
    /// Regions: a probing stub's branch goes to its probe in the head alias of the stub's own region, and a PC there is
    /// that probe's, whichever region's alias it is; so is the return the resident arms a stop at.
    #[test]
    fn a_probe_is_reached_and_recognised_at_every_region_alias() {
        use super::cache::{CODE_VA, HEAD_BYTES, MAX_REGIONS, REGION_BYTES, REGION_HEAD, head_at};
        use super::probe::*;
        let i = index(false, 3, 8).unwrap();
        for r in 0..MAX_REGIONS as u64 {
            for stub in [if r == 0 { HEAD_BYTES as u64 } else { REGION_HEAD }, REGION_BYTES - 8] {
                let at = r * REGION_BYTES + stub;
                let w = branch_word(at, i);
                let to = at.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
                assert_eq!(to, head_at(at, offset(i)), "region {r}");
                assert_eq!(super::probe::at(CODE_VA + to + SECOND), Some((i, SECOND)));
                assert_eq!(returns_to(CODE_VA + to, 0x111, 0x222), 0x111);
                assert_eq!(returns_to(CODE_VA + to + FIRST, 0x111, 0x222), 0x222);
                assert_eq!(rearm_at(true, CODE_VA + to + BRK, 0x111, 0x222), Some(0x222));
            }
        }
        // (A block's word at a probe's offset in a later region's own code is no probe.)
        assert_eq!(super::probe::at(CODE_VA + REGION_BYTES + REGION_HEAD + offset(i)), None);
    }
    /// The store (shared-code plan section 3): the budget rule's table (the plan's rows, by host and guest), the
    /// override in whole regions, the spans' sizes from the code, and row offsets: every region begins with the head's
    /// alias, its code follows in the code span in order, and a PC in any of its head aliases is the head's.
    #[test]
    fn the_store_is_sized_by_the_budget_rule_and_aliases_the_head_in_every_region() {
        use super::cache::store::*;
        use super::cache::{CODE_VA as PRIVATE_ROW, DISPATCH_MISS, HEAD_BYTES, REGION_BYTES, REGION_HEAD, TAIL};
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        // The override: MiB in whole regions, rounded up; none for nothing or more than the most.
        assert_eq!((regions_for_mib(1), regions_for_mib(126), regions_for_mib(127), regions_for_mib(252)), (Some(1), Some(1), Some(2), Some(2)));
        assert_eq!((regions_for_mib(0), regions_for_mib(16 * 126), regions_for_mib(16 * 126 + 1)), (None, Some(16), None));
        // The spans from the code: one region is the plan's 126, 252 and 24 MiB.
        let one = Layout::new(1, 4 * GIB);
        assert_eq!((one.code_bytes(), one.records_bytes(), one.l2_bytes() + one.chunks_bytes()), (126 * MIB, 252 * MIB, 16 * MIB + 8 * MIB));
        assert_eq!((Layout::new(4, 0).l2_bytes(), Layout::new(8, 0).l2_bytes(), Layout::new(8, 0).chunks_bytes()), (64 * MIB, 128 * MIB, 64 * MIB));
        assert_eq!((one.guest_pages, Layout::new(1, 36 * GIB).guest_pages, Layout::new(1, 36 * GIB).generations_bytes()), (1 << 20, 9 << 20, 36 * MIB));
        let l = Layout::new(3, 8 * GIB);
        assert!(l.valid() && l.l2_offset() >= core::mem::size_of::<Header>() as u64);
        assert_eq!((l.records_at(), l.lookup_at(), l.backing_bytes()), (l.code_bytes(), l.code_bytes() + l.records_span(), l.lookup_at() + l.lookup_span()));
        assert!(l.chunks_offset() == l.records_bytes() && l.generations_offset() == l.l2_offset() + l.l2_bytes());
        // Row offsets: the head alias, then the region's code, back to back in the code span; the trampoline is the last
        // region's first code word, and a PC in any region's head alias of the store is the private row's head's.
        for r in 0..MAX_REGIONS {
            assert_eq!((region(code_start(r)), in_region(code_start(r))), (r, REGION_HEAD));
            assert_eq!(backing(code_start(r)), r * REGION_CODE);
            assert_eq!(backing((r + 1) * REGION_BYTES - 4), (r + 1) * REGION_CODE - 4);
            let at = code_start(r) + 0x40;
            assert_eq!(head_at(at, TAIL as u64), r * REGION_BYTES + TAIL as u64);
            assert!(head_at(at, TAIL as u64).abs_diff(at) < 1 << 27, "within one `b`");
            for h in [0, DISPATCH_MISS as u64, TAIL as u64, HEAD_BYTES as u64 - 4] {
                assert_eq!(head_pc(CODE_VA + r * REGION_BYTES + h), PRIVATE_ROW + h);
            }
            for o in [HEAD_BYTES as u64, REGION_HEAD, REGION_BYTES - 4] {
                assert_eq!(head_pc(CODE_VA + r * REGION_BYTES + o), CODE_VA + r * REGION_BYTES + o, "code is no head");
            }
        }
        assert_eq!(trampoline(2), REGION_BYTES + REGION_HEAD);
        assert_eq!(head_pc(CODE_VA + ROW_BYTES), CODE_VA + ROW_BYTES);
        assert_eq!(head_pc(CODE_WRITE_VA + DISPATCH_MISS as u64), CODE_WRITE_VA + DISPATCH_MISS as u64, "the writable alias holds no PC");
        // Every part of the window: bit 47 set and nothing above it, so no x86 address.
        for va in [CODE_VA, CODE_WRITE_VA, RECORDS_VA, LOOKUP_VA, END_VA - 1] {
            assert!(va >> 47 == 1 && !crate::paging::canonical(va), "{va:#x}");
        }
        assert_eq!((table(CODE_VA), table(END_VA - 1)), (table(CODE_VA), table(CODE_VA) + (GIBS - 1) * 4096));
    }
    /// S4a perf plan (1) and D9 after U1: the store is the only code path. The budget wants at least
    /// `ceil(n × code / REGION_CODE)` regions (at most [`MAX_REGIONS`]); a host that cannot fit them gets a smaller store,
    /// down to one region, over budget only when even that does not fit at the answer floor.
    #[test]
    fn budget_store_floor_shrinks_to_what_fits() {
        use super::cache::store::*;
        use super::cache::{CODE_BYTES_MAX, HEAD_BYTES};
        const GIB: u64 = 1 << 30;
        let pool = crate::pool::PRODUCTION.mapped_bytes() as u64;
        let shadow = crate::shadow::POOL_MAX_PAGES as u64;
        let code_1reg = (CODE_BYTES_MAX - HEAD_BYTES) as u64;
        // The M4 desktop: 16 GiB host, 8 GiB guest, 4 vCPUs, the default code per vCPU.
        let m4 = budget(8 * GIB, 16 * GIB, 4, code_1reg, shadow, pool, 2 * GIB, GIB);
        assert!(m4.store_regions >= 5 && !m4.over_budget, "{m4:?}");
        // Each vCPU's private span: its head-only code row and an interpreter-only metadata arena.
        assert_eq!(
            m4.per_vcpu,
            (crate::resident::TEXT_END
                + super::cache::LOOKUP_BYTES
                + super::cache::META_BYTES
                + super::cache::REGION_TABLES_BYTES
                + super::cache::PRIVATE_CODE_BYTES) as u64
                + shadow * 4096
        );
        for host in [8 * GIB, 12 * GIB, 16 * GIB, 24 * GIB, 32 * GIB, 64 * GIB, 128 * GIB] {
            for ram in [GIB, 2 * GIB, 4 * GIB, 8 * GIB, 16 * GIB, 32 * GIB] {
                for n in [1u64, 2, 4, 8] {
                    for code in [code_1reg / 4, code_1reg, 2 * code_1reg, 8 * code_1reg] {
                        let min_ans = GIB.min(host / 16);
                        let desired = (ram / 4).min(host.saturating_sub(ram).saturating_sub(3 * GIB)).max(min_ans);
                        let b = budget(ram, host, n, code, shadow, pool, desired, min_ans);
                        let at = |r: u64| Layout::new(r, crate::execution::ram_end(ram)).backing_bytes();
                        let floor = (n * code).div_ceil(REGION_CODE).clamp(1, MAX_REGIONS);
                        assert!((1..=MAX_REGIONS).contains(&b.store_regions), "host={host} ram={ram} n={n} code={code}: {b:?}");
                        if b.over_budget {
                            // Even one region does not fit at the answer floor.
                            assert!(b.store_regions == 1 && b.avail < at(1).saturating_add(min_ans), "host={host} ram={ram} n={n} code={code}: {b:?}");
                        } else {
                            assert!(at(b.store_regions) + b.answer_cap <= b.avail, "host={host} ram={ram} n={n} code={code}: {b:?}");
                            assert!((min_ans..=desired).contains(&b.answer_cap), "host={host} ram={ram} n={n} code={code}: {b:?}");
                            // Under the floor only when the floor does not fit at the answer floor.
                            assert!(
                                b.store_regions >= floor || b.avail < at(floor).saturating_add(min_ans),
                                "host={host} ram={ram} n={n} code={code}: {b:?}"
                            );
                        }
                    }
                }
            }
        }
        // More code than the largest store holds: the largest store.
        let big = |code: u64| budget(8 * GIB, 128 * GIB, 1, code, shadow, pool, 2 * GIB, GIB).store_regions;
        assert_eq!(big(MAX_REGIONS * REGION_CODE), MAX_REGIONS);
        assert_eq!(big(MAX_REGIONS * REGION_CODE + 1), MAX_REGIONS);
    }
    #[test]
    fn d9_budget_for_regions_keeps_the_size_and_reports_over_budget() {
        use super::cache::store::*;
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        let pool = crate::pool::PRODUCTION.mapped_bytes() as u64;
        let shadow = crate::shadow::POOL_MAX_PAGES as u64;
        for (host, ram, n, mib) in [(16 * GIB, 8 * GIB, 4, 252), (8 * GIB, 4 * GIB, 1, 126), (64 * GIB, 32 * GIB, 8, 2016)] {
            let r = regions_for_mib(mib).unwrap();
            let b = budget_for_regions(r, ram, host, n, shadow, pool, 2 * GIB, GIB);
            let cost = Layout::new(r, crate::execution::ram_end(ram)).backing_bytes();
            assert_eq!(b.store_regions, r);
            assert_eq!(b.over_budget, cost > b.avail || GIB > b.avail.saturating_sub(cost), "{b:?}");
        }
        // Extreme override values (`u64::MAX - MIB + 1`, `17592186044415`, `17592186044416`): nothing fits.
        for ov in [
            u64::MAX - MIB + 1,
            17_592_186_044_415u64.saturating_mul(MIB),
            17_592_186_044_416u64.saturating_mul(MIB),
        ] {
            let b = budget(4 * GIB, 16 * GIB, 4, 126 * MIB, shadow, pool, ov, ov);
            assert_eq!((b.store_regions, b.answer_cap, b.over_budget), (1, ov, true));
            let b_ov = budget_for_regions(2, 8 * GIB, 16 * GIB, 4, shadow, pool, ov, ov);
            assert_eq!((b_ov.store_regions, b_ov.answer_cap, b_ov.over_budget), (2, ov, true));
        }
    }
    #[test]
    fn ctlb_entry_packs_frame_and_page_and_is_never_empty() {
        use super::cache::{CTLB_ENTRIES, ctlb_entry, ctlb_frame, ctlb_frame_ok, ctlb_names, ctlb_slot, ctlb_va_frame};
        let (va, gpa) = (0x7fff_1234_5000u64, ((1u64 << 26) - 1) << 12);
        assert!(ctlb_frame_ok(va, gpa - 4096) && !ctlb_frame_ok(1 << 47, gpa - 4096) && !ctlb_frame_ok(va, 1 << 40) && !ctlb_frame_ok(va, gpa));
        // The largest entry a placement can make still fits 48 bits and is not empty.
        assert!(ctlb_entry((1 << 47) - 4096, gpa - 4096, 0) < 1 << 48);
        assert_eq!(ctlb_entry(0, 0, 0), 1, "0 is empty");
        assert!(ctlb_entry(va, gpa - 4096, 0) < 1 << 48, "three move words, and a fourth for the generation");
        // 128 MiB stride no longer aliases in the XOR-hashed CTLB, while XOR-colliding pages share one slot with distinct entries.
        let stride_128m = va.wrapping_sub((CTLB_ENTRIES as u64) * 4096);
        assert_ne!(ctlb_slot(va), ctlb_slot(stride_128m), "128 MiB stride must not alias");
        let other = va ^ ((1u64 << 27) | (1u64 << 12));
        assert_eq!(ctlb_slot(va), ctlb_slot(other));
        assert_ne!(ctlb_entry(va, gpa - 4096, 0), ctlb_entry(other, gpa - 4096, 0));
        assert_ne!(ctlb_entry(va, gpa - 4096, 0), ctlb_entry(va, gpa - 8192, 0));
        // U3 (guard A): two generations of one page and frame give two entries, down to 65,536 apart, where the bump
        // that gets there asks for a flush first; the frame and the page read back whatever the generation.
        assert_ne!(ctlb_entry(va, gpa - 4096, 7), ctlb_entry(va, gpa - 4096, 8));
        assert_ne!(ctlb_entry(va, gpa - 4096, 0xffff), ctlb_entry(va, gpa - 4096, 0x1_0000));
        assert_eq!(ctlb_entry(va, gpa - 4096, 7), ctlb_entry(va, gpa - 4096, 0x1_0007), "the wrap");
        assert_ne!(ctlb_entry(0, 0, 0xffff), 0);
        for generation in [0, 1, 0xffff, 0x1234_5678] {
            let e = ctlb_entry(va, gpa - 4096, generation);
            assert_eq!(ctlb_frame(e), Some((gpa - 4096) >> 12));
            assert_eq!(ctlb_va_frame(ctlb_slot(va) as u64, e), Some((va, (gpa - 4096) >> 12)));
            assert!(ctlb_names(e, va, gpa - 4096) && !ctlb_names(e, other, gpa - 4096) && !ctlb_names(e, va, gpa - 8192));
        }
        // MODE 72: canonical upper-half supervisor addresses pack with bit 26 set, bit 27 clear, and lossless VA decode.
        for uva in [0xffff_8000_0000_0000u64, 0xffff_f800_1234_5000, 0xffff_ffff_ffff_f000] {
            assert!(ctlb_frame_ok(uva, gpa - 4096) && !ctlb_frame_ok(uva, gpa));
            let lva = uva & ((1 << 47) - 1);
            assert_eq!(ctlb_slot(uva), ctlb_slot(lva));
            let eu = ctlb_entry(uva, gpa - 4096, 0xabcd);
            let el = ctlb_entry(lva, gpa - 4096, 0xabcd);
            assert_ne!(eu, el, "upper and lower halves sharing low 47 bits stay disjoint");
            assert_eq!(eu >> 48, 0xabcd, "upper bits of VA must not corrupt generation");
            assert_eq!((eu & ((1 << 48) - 1)) - 1 >> 27 & 1, 0, "upper-half entry never sets pic bit");
            assert_eq!(ctlb_frame(eu), Some((gpa - 4096) >> 12));
            assert_eq!(ctlb_va_frame(ctlb_slot(uva) as u64, eu), Some((uva, (gpa - 4096) >> 12)));
            assert!(ctlb_names(eu, uva, gpa - 4096) && !ctlb_names(eu, lva, gpa - 4096));
        }
        assert!(!ctlb_frame_ok(0xfffe_ffff_ffff_f000, 0x1000));
        assert_eq!(ctlb_frame(0), None);
        assert_eq!(ctlb_va_frame(0, 0), None);
    }
    #[test]
    fn block_size_alignment_and_record_id_bounds() {
        use super::cache::{Block, Control, L1_OWNERS, META_BYTES};
        assert_eq!(core::mem::size_of::<Block>() % 16, 0);
        assert_eq!(core::mem::align_of::<Block>(), 16);
        assert!((META_BYTES >> 4) < (1 << crate::shared::RECORD_BITS));
        assert!((META_BYTES >> 4) < (1 << 30));
        assert!(core::mem::size_of::<Control>() <= L1_OWNERS);
    }
    #[test]
    fn guard_words_reach_the_slot_and_compare_the_entry() {
        // Decoded as the CPU runs them: x1 = x28 +/- pages * 4096, then [x1 + off] must be the slot's address; x2 = the entry;
        // the branches go to the miss word, the entry and the dispatcher's miss; nothing writes NZCV (no `subs`/`cmp`).
        use super::cache::{
            BLOCK, CTLB_ENTRIES, GUARD_MISS, REGION_BYTES, REGION_HEAD, ctlb_delta, ctlb_entry, ctlb_slot,
            guard_words, head_at,
        };
        let branch = |w: u32, from: u64| from.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
        for block in [0u64, 1, 300, 509, 510, 511] {
            let gsv = 0xffff_8f00_0000_0000u64 | block << 21 | 0x7000;
            for rip in [0x4000u64, 0x7fff_ffff_f000, 0x55_5555_5123, (CTLB_ENTRIES as u64 - 1) << 12] {
                for r in [0u64, 1, 3, 15] {
                    let at = if r == 0 { 0x3_0000u64 } else { r * REGION_BYTES + REGION_HEAD };
                    let entry = at + 0x400;
                    let gpa = 0x1234_5000u64;
                    for generation in [0u32, 1, 0xfffe, 0x1_0000, 0x1234_abcd] {
                        let w = guard_words(at, entry, rip, gpa, generation, gsv, false);
                        assert_eq!(w[0], 0xd503_201f, "nop: the only word a forwarding patch may change");
                        let pages = u64::from(w[1] >> 10 & 0xfff) << 12;
                        let x1 = if w[1] & 0xff00_0000 == 0x9100_0000 { gsv.wrapping_add(pages) } else { gsv.wrapping_sub(pages) };
                        assert!(w[1] & 0x3f80_001f == 0x1100_0001 && w[1] >> 22 & 1 == 1 && w[1] >> 5 & 31 == 28, "add/sub x1, x28, #pages, lsl #12");
                        assert_eq!(w[2] & 0xffc0_03ff, 0xf940_0021, "ldr x1, [x1, #off]");
                        let slot = x1 + u64::from(w[2] >> 10 & 0xfff) * 8;
                        assert_eq!(slot as i64 - gsv as i64, ctlb_delta(gsv) + 8 * ctlb_slot(rip) as i64, "{block} {rip:#x}");
                        assert_eq!(w[3] & 0xffe0_001f, 0xd280_0002, "movz x2");
                        for (k, hw) in [(4, 1), (5, 2), (6, 3)] {
                            assert_eq!(w[k] & 0xffe0_001f, 0xf280_0002 | hw << 21, "movk x2, lsl #{}", 16 * hw);
                        }
                        let e = (3..7).fold(0u64, |v, k| v | u64::from(w[k] >> 5 & 0xffff) << (16 * (k - 3)));
                        assert_eq!(e, ctlb_entry(rip, gpa, generation));
                        assert_eq!(e >> 48, u64::from(generation & 0xffff), "the generation's low 16 bits");
                        assert_eq!(w[7], 0xca02_0021);
                        assert_eq!(w[8] & 0xff00_001f, 0xb500_0001);
                        assert_eq!(at + 32 + u64::from(w[8] >> 5 & 0x7_ffff) * 4, at + super::cache::GUARD_MISS_ADR, "cbnz to the miss words");
                        assert_eq!(branch(w[9], at + 36), entry);
                        assert_eq!(w[10], 0x1000_0001, "adr x1, .");
                        let r_imm = (11..14).fold(0u64, |v, k| v | u64::from(w[k] >> 5 & 0xffff) << (16 * (k - 11)));
                        assert_eq!(r_imm, rip);
                        assert_eq!(branch(w[14], at + 56), head_at(at + 56, GUARD_MISS as u64), "region {r}");
                        assert_eq!(w[15] & 0xffe0_001f, 0xd420_0000, "brk");
                        // No word writes NZCV, and only word 0 is of the set that may change under execution.
                        assert!((1..16).all(|k| !crate::shared::patchable(w[k], 0x1400_0000) || k == 9 || k == 14));
                        assert!(crate::shared::patchable(w[0], 0x1400_0000));
                        assert_eq!(16 * 4, super::cache::GUARD_LEAD);
                    }
                    assert!(ctlb_delta(gsv).unsigned_abs() < 4 * BLOCK as u64);
                }
            }
        }
    }
    #[test]
    fn pic_guard_words_take_the_page_from_x0() {
        // U6: the stub of a position-independent translation, run word by word on a model of x0-x2 and one code-TLB
        // slot: it enters exactly when the slot of x0's page is that page from the stub's frame at its generation and
        // the page can run position-independent code; x0 is never written.
        use super::cache::{CTLB_ENTRIES, GUARD_MISS, GUARD_MISS_ADR_PIC, ctlb_delta, ctlb_entry, ctlb_frame_ok, ctlb_slot, guard_words_pic, head_at, pic_page};
        let gsv = 0xffff_8f00_0000_0000u64 | 300 << 21 | 0x7000;
        let (at, entry, gpa, generation) = (0x3_0000u64, 0x3_0000 + 76, 0x1234_5000u64, 0x1_0007u32);
        let w = guard_words_pic(at, entry, gpa, generation, gsv);
        assert_eq!(w[0], 0xd503_201f);
        assert!((1..16).all(|k| !crate::shared::patchable(w[k], 0x1400_0000) || k == 14));
        // The words' meaning: decoded here by their fixed fields (13 insns + 1 branch on pass path).
        assert_eq!(w[1], 0xca40_3c01, "eor x1, x0, x0, lsr #15");
        assert_eq!(w[2], 0xd34c_6821, "ubfx x1, x1, #12, #15");
        assert_eq!(w[4], 0x8b01_0c42, "add x2, x2, x1, lsl #3");
        assert_eq!(w[5] & 0xffc0_03ff, 0xf940_0041, "ldr x1, [x2, #off]");
        assert_eq!(w[9], 0xca02_0021);
        assert_eq!(w[10], 0xd35b_fc02, "lsr x2, x0, #27");
        assert_eq!(w[11], 0xca02_7021, "eor x1, x1, x2, lsl #28");
        assert_eq!(w[12] & 0xff00_001f, 0xb400_0001, "cbz x1, entry");
        let cbz_delta = ((((w[12] >> 5) & 0x7_ffff) << 13) as i32 >> 13) as i64 * 4;
        assert_eq!((at + 48).wrapping_add(cbz_delta as u64), entry);
        assert_eq!(at + 52, at + GUARD_MISS_ADR_PIC);
        assert_eq!(w[13], 0x1000_0001, "adr x1, .");
        let branch = |w: u32, from: u64| from.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
        assert_eq!(branch(w[14], at + 56), head_at(at + 56, GUARD_MISS as u64));
        assert_eq!(w[15], 0);
        // The table's address from x28, and the constant (hw 0, 1, 3; hw 2 is omitted because always 0).
        let pages = u64::from(w[3] >> 10 & 0xfff) << 12;
        let base = if w[3] & 0xff00_0000 == 0x9100_0000 { gsv.wrapping_add(pages) } else { gsv.wrapping_sub(pages) };
        let table = base + u64::from(w[5] >> 10 & 0xfff) * 8;
        assert_eq!(table as i64 - gsv as i64, ctlb_delta(gsv));
        let c = u64::from(w[6] >> 5 & 0xffff)
            | u64::from(w[7] >> 5 & 0xffff) << 16
            | u64::from(w[8] >> 5 & 0xffff) << 48;
        // The model: passes iff the eor chain leaves 0.
        let passes = |x0: u64, slot_of: &dyn Fn(u64) -> u64| {
            let x1 = ((x0 ^ (x0 >> 15)) >> 12) & (CTLB_ENTRIES as u64 - 1);
            let x1 = slot_of(x1) ^ c;
            x1 ^ (x0 >> 27) << 28 == 0
        };
        for rip in [0x5555_5555_5123u64, 0x7f00_1234_5678, 0x8000_0000, 0x1_1234_5000] {
            assert!(pic_page(rip) && ctlb_frame_ok(rip, gpa));
            let filled = ctlb_entry(rip, gpa, generation);
            let slot = ctlb_slot(rip) as u64;
            let table_with = |e: u64| move |k: u64| if k == slot { e } else { 0 };
            assert!(passes(rip, &table_with(filled)), "{rip:#x}");
            assert!(passes(rip ^ 0xabc, &table_with(filled)), "any offset of the page (the caller's to have right)");
            assert!(!passes(rip, &table_with(0)), "an empty slot");
            assert!(!passes(rip, &table_with(ctlb_entry(rip, gpa + 4096, generation))), "another frame");
            assert!(!passes(rip, &table_with(ctlb_entry(rip, gpa, generation + 1))), "another generation");
            let other = rip ^ ((1u64 << 27) | (1u64 << 12));
            assert_eq!(ctlb_slot(other), ctlb_slot(rip));
            assert!(!passes(other, &table_with(filled)), "another page of the slot");
            assert!(!passes(rip, &table_with(ctlb_entry(other, gpa, generation))));
            // An upper-half CTLB entry in the same slot (bit 26 set, bit 27 clear) is rejected by PIC guard stubs.
            let upper = 0xffff_8000_0000_0000 | (rip & ((1 << 47) - 1));
            assert_eq!(ctlb_slot(upper), ctlb_slot(rip));
            assert!(!passes(rip, &table_with(ctlb_entry(upper, gpa, generation))), "upper-half supervisor entry");
            assert!(!passes(upper, &table_with(ctlb_entry(upper, gpa, generation))), "upper-half x0");
        }
        // A page that cannot run position-independent code has an entry no such stub accepts (and an absolute
        // block's stub of that page builds the very same entry: `guard_words` uses `ctlb_entry`).
        for low in [0x40_0000u64, 0xff_f000, 0x1234_5000, (1 << 47) - 4096, (1 << 47) - (1 << 31)] {
            assert!(!pic_page(low) && ctlb_frame_ok(low, gpa));
            let slot = ctlb_slot(low) as u64;
            let e = ctlb_entry(low, gpa, generation);
            assert!(!passes(low, &move |k: u64| if k == slot { e } else { 0 }), "{low:#x}");
        }
        assert!(pic_page(1 << 31) && pic_page((1 << 47) - (1 << 31) - 3 * 4096) && !pic_page((1 << 31) - 1));
        // It agrees with the rule the resident applies before it enters a translation at an address.
        for base in [
            0u64,
            0x1000,
            (1 << 24) - 4096,
            1 << 24,
            (1 << 31) - 4096,
            1 << 31,
            0x5555_5555_5000,
            (1 << 47) - (1 << 31) - 12288,
            (1 << 47) - (1 << 31) - 8192,
            (1 << 47) - (1 << 24) - 12288,
            (1 << 47) - (1 << 24) - 8192,
            (1 << 47) - 4096,
        ] {
            assert_eq!(pic_page(base), crate::pic::reaches(base), "{base:#x}");
        }
    }
    #[test]
    fn global_guard_words_read_the_global_table_and_rebuild_an_upper_half_rip() {
        // U6: the stub of a block of the upper half, decoded as the CPU runs it: the slot is the global-page code
        // TLB's, the compared value its entry, and the miss leaves the whole 64-bit RIP in x0.
        use super::cache::{
            CTLB, GTLB, GTLB_ENTRIES, ctlb_delta, ctlb_entry, ctlb_frame_ok, ctlb_slot, gtlb_entry, gtlb_frame,
            gtlb_frame_ok, gtlb_names, gtlb_slot, guard_words, upper_half,
        };
        let gpa = 0x1234_5000u64;
        for block in [0u64, 1, 300, 509, 510, 511] {
            let gsv = 0xffff_8f00_0000_0000u64 | block << 21 | 0x7000;
            for rip in [0xffff_ffff_8100_0000u64, 0xffff_ffff_81ab_cdef, 0xffff_ffff_c012_3456, 0xffff_8000_0000_0000, u64::MAX - 15] {
                assert!(upper_half(rip) && gtlb_frame_ok(rip, gpa) && ctlb_frame_ok(rip, gpa));
                for generation in [0u32, 1, 0xfffe, 0x1_0000, 0x1234_abcd] {
                    for global_guard in [true, false] {
                        let w = guard_words(0x3_0000, 0x3_0400, rip, gpa, generation, gsv, global_guard);
                        assert_eq!(w[0], 0xd503_201f);
                        let pages = u64::from(w[1] >> 10 & 0xfff) << 12;
                        let x1 = if w[1] & 0xff00_0000 == 0x9100_0000 { gsv.wrapping_add(pages) } else { gsv.wrapping_sub(pages) };
                        let slot = x1 + u64::from(w[2] >> 10 & 0xfff) * 8;
                        let expected_delta = if global_guard {
                            ctlb_delta(gsv) + (GTLB - CTLB) as i64 + 8 * gtlb_slot(rip) as i64
                        } else {
                            ctlb_delta(gsv) + 8 * ctlb_slot(rip) as i64
                        };
                        assert_eq!(slot as i64 - gsv as i64, expected_delta);
                        let e = (3..7).fold(0u64, |v, k| v | u64::from(w[k] >> 5 & 0xffff) << (16 * (k - 3)));
                        let expected_entry = if global_guard {
                            gtlb_entry(rip, gpa, generation)
                        } else {
                            ctlb_entry(rip, gpa, generation)
                        };
                        assert_eq!(e, expected_entry);
                        assert_eq!(w[11] & 0xffe0_001f, 0x9280_0000, "movn x0");
                        let mut x0 = !u64::from(w[11] >> 5 & 0xffff);
                        for (k, hw) in [(12, 1u32), (13, 2)] {
                            assert_eq!(w[k] & 0xffe0_001f, 0xf280_0000 | hw << 21, "movk x0");
                            x0 = x0 & !(0xffff << (16 * hw)) | u64::from(w[k] >> 5 & 0xffff) << (16 * hw);
                        }
                        assert_eq!(x0, rip);
                        assert!((1..16).all(|k| !crate::shared::patchable(w[k], 0x1400_0000) || k == 9 || k == 14));
                    }
                }
            }
        }
        // The entry: never empty, 48 bits before the generation, and two pages of one slot, two frames or two
        // generations differ. A user address or a frame too high has none.
        let va = 0xffff_ffff_8123_4000u64;
        let other = va - (GTLB_ENTRIES as u64) * 4096;
        assert_eq!(gtlb_slot(va), gtlb_slot(other));
        assert_ne!(gtlb_entry(va, gpa, 0), gtlb_entry(other, gpa, 0));
        assert_ne!(gtlb_entry(va, gpa, 0), gtlb_entry(va, gpa + 4096, 0));
        assert_ne!(gtlb_entry(va, gpa, 7), gtlb_entry(va, gpa, 8));
        assert_ne!(gtlb_entry(0xffff_8000_0000_0000, 0, 0), 0);
        let top = ((1u64 << 27) - 2) << 12;
        assert!(gtlb_frame_ok(u64::MAX, top) && !gtlb_frame_ok(u64::MAX, top + 4096));
        assert!(gtlb_entry(u64::MAX, top, 0) < 1 << 48);
        assert!(!gtlb_frame_ok(0x7fff_ffff_f000, gpa) && !gtlb_frame_ok(0xfffe_ffff_ffff_f000, gpa) && !upper_half(0x7fff_ffff_f000));
        for generation in [0, 0xffff, 0x1234_5678] {
            let e = gtlb_entry(va, gpa, generation);
            assert_eq!(gtlb_frame(e), Some(gpa >> 12));
            assert!(gtlb_names(e, va, gpa) && !gtlb_names(e, other, gpa) && !gtlb_names(e, va, gpa + 4096));
        }
        assert_eq!(gtlb_frame(0), None);
        // The two tables are apart: a user stub and a global one never read the same slot.
        assert!(GTLB >= CTLB + 8 * super::cache::CTLB_ENTRIES + 4 * super::cache::CTLB_LIST_ENTRIES);
        let _ = (ctlb_entry(0, 0, 0), ctlb_slot(0));
    }
    #[test]
    fn is_dispatch_pc_normalizes_all_regions() {
        use super::cache::{
            CODE_VA, DISPATCH_BYTES, DISPATCH_MISS, DISPATCH_VA, HEAD_BYTES, REGION_BYTES, REGION_HEAD, TAIL,
            is_dispatch_pc,
        };
        for r in [0u64, 3, 15, 30] {
            let base = r * REGION_BYTES;
            assert!(is_dispatch_pc(DISPATCH_VA + base));
            assert!(is_dispatch_pc(CODE_VA + base + DISPATCH_MISS as u64));
            assert!(is_dispatch_pc(DISPATCH_VA + base + DISPATCH_BYTES as u64 - 4));
            assert!(!is_dispatch_pc(CODE_VA + base + TAIL as u64));
            assert!(!is_dispatch_pc(CODE_VA + base + HEAD_BYTES as u64));
            assert!(!is_dispatch_pc(CODE_VA + base + REGION_HEAD));
        }
    }
    #[test]
    fn is_probe_branch_rejects_tail_and_cross_region() {
        use super::cache::{
            HEAD_BYTES, PROBES, PROBES_BYTES, REGION_BYTES, REGION_HEAD, TAIL, head_at, is_probe_branch,
        };
        let b = |from: u64, to: u64| 0x1400_0000u32 | ((to.wrapping_sub(from) >> 2) as u32 & 0x03ff_ffff);
        for r in [0u64, 3] {
            let at = if r == 0 { HEAD_BYTES as u64 + 0x40 } else { r * REGION_BYTES + REGION_HEAD + 0x40 };
            let first = head_at(at, PROBES as u64);
            let last = head_at(at, (PROBES + PROBES_BYTES - 4) as u64);
            let tail = head_at(at, TAIL as u64);
            assert!(is_probe_branch(b(at, first), at), "region {r} first probe");
            assert!(is_probe_branch(b(at, last), at), "region {r} last probe");
            assert!(!is_probe_branch(b(at, tail), at), "region {r} tail must not match");
        }
        // Reachable branch from region 2 (`0x1020_0000`) forward into region 3's PROBES alias (`0x1801_4000`, +126 MiB + 80 KiB < 128 MiB):
        let r2_at = 2 * REGION_BYTES + REGION_HEAD;
        let r3_probe = 3 * REGION_BYTES + PROBES as u64;
        assert_eq!((r2_at, r3_probe), (0x1020_0000, 0x1801_4000));
        assert!(r2_at.abs_diff(r3_probe) < (1 << 27));
        assert!(!is_probe_branch(b(r2_at, r3_probe), r2_at));
    }
    #[test]
    fn ctlb_block_sits_beside_the_data_tables() {
        use super::cache::{BLOCK, ctlb_block, ctlb_delta, dl1_after};
        for i in [0u64, 1, 2, 300, 509, 510, 511] {
            let va = 0xffff_8f00_0000_0000u64 | i << 21 | 0x5000;
            let dl1 = if dl1_after(va) { i + 1 } else { i - 1 };
            let c = ctlb_block(va) as u64;
            assert!(c != i && c != dl1 && c <= 511, "{i}");
            assert_eq!(ctlb_delta(va), ((c as i64 - i as i64) * BLOCK as i64) - 0x5000, "{i}");
        }
    }
    #[test]
    fn tail_word_moves_only_branches_and_known_probe_returns() {
        let (from, to, hot) = (0x2_0010, cache::TAIL as u64 + 0x10, 0x1_e000);
        let map = |target| if target == hot { to + 0x24 } else { target };
        let adr = probe::adr_x0(from, hot).unwrap();
        let moved = tail_word(adr, from, to, map, || true).unwrap();
        assert_eq!(probe::adr_x0_target(moved, to), Some(to + 0x24));
        assert_eq!(tail_word(adr, from, to, map, || false), None);
        assert_eq!(tail_word(adr, from, to, |_| to + (1 << 20), || true), None);
        // A run-end branch to the hot body needs the same mapping. An ordinary branch to the head keeps its target.
        let branch = |at: u64, target: u64| 0x1400_0000 | ((target.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff);
        for target in [hot, cache::PROBES as u64] {
            assert_eq!(tail_word(branch(from, target), from, to, map, || false), Some(branch(to, map(target))));
        }
        for w in [adr | 5, 0x9000_0000, 0x9400_0000, 0x5800_0001, 0x1c00_0002, 0xd65f_03c0, 0xd61f_0000, 0xd63f_0000] {
            assert_eq!(tail_word(w, from, to, map, || true), None, "{w:#x}");
        }
        assert_eq!(tail_word(0xf940_0380, from, to, map, || false), Some(0xf940_0380));
    }

    /// Hot/cold layout: a branch out of the moved words is re-encoded to reach the same target, one inside (or to the
    /// first exit word) stays, forms naming their own address are refused, and an out-of-reach `tbz` is refused.
    #[test]
    fn moved_word_reencodes_branches_out() {
        let (base, h) = (0x10_0000u64, 0x20u64);
        let from = base + 8;
        // Inside the block's first h bytes (and its first exit word): moved with the copy; else the same word.
        let map = |hot: u64| move |t: u64| if t >= base && t <= base + h { hot + (t - base) } else { t };
        // b.ne +0x40 (to base + 0x48, outside): out of reach from 0, re-encoded from 4 KiB below.
        let bne = 0x5400_0001 | (0x40 / 4) << 5;
        assert_eq!(moved_word(bne, from, 8, map(0)), None, "out of b.cond reach");
        let hot = base - 0x1000;
        let d = ((base + 0x48 - (hot + 8)) / 4) as u32;
        assert_eq!(moved_word(bne, from, hot + 8, map(hot)), Some(0x5400_0001 | d << 5));
        // A branch to the first exit word (base + h) moves with the copy: the same word.
        let b_exit = 0x1400_0000 | ((h - 8) / 4) as u32;
        assert_eq!(moved_word(b_exit, from, hot + 8, map(hot)), Some(b_exit));
        // A branch to a word mapped elsewhere (another exit's trampoline) reaches it.
        let at_exit = |t: u64| if t == base + 0x30 { 0x500 } else { t };
        let b = 0x1400_0000 | ((0x30 - 8) / 4);
        assert_eq!(moved_word(b, from, 0x400, at_exit), Some(0x1400_0000 | 0x40));
        // tbnz w0, #12, +0x20 moved 64 KiB away: out of reach; 16 KiB away: re-encoded.
        let tbnz = 0x3760_0000 | (0x40 / 4) << 5;
        assert_eq!(moved_word(tbnz, from, from - 0x1_0000, map(0)), None);
        let t = moved_word(tbnz, from, from - 0x4000, map(0)).unwrap();
        assert_eq!(t & !(0x3fff << 5), 0x3760_0000);
        assert_eq!(((t >> 5 & 0x3fff) as u64) * 4, 0x4000 + 0x40);
        // bl, adr, adrp, ldr literal: refused; anything else unchanged.
        for w in [0x9400_0010, 0x1000_0040, 0x9000_0000, 0x5800_0040, 0x1800_0040] {
            assert_eq!(moved_word(w, from, 0, map(0)), None, "{w:#x}");
        }
        assert_eq!(moved_word(0x8b01_0042, from, 0, map(0)), Some(0x8b01_0042));
        // The body's end: entry 4; 8 `b.eq` to 0x20 (a stop: exit word); 0x0c falls into 0x10, `b` 0x18; 0x14 dead (inline
        // stub) ; 0x18 body, falls into 0x1c, a stop; 0x20 stop; 0x24 a check stub reached by nothing in the body.
        let words = |o: u64| -> u32 {
            match o {
                8 => 0x5400_0000 | ((0x20 - 8) / 4) << 5,
                0x10 => 0x1400_0000 | (0x18 - 0x10) / 4,
                0x14 => 0xd400_0001,
                0x24 => 0xd420_0040,
                _ => 0x8b01_0042,
            }
        };
        let stop = |o: u64| matches!(o, 0x1c | 0x20 | 0x24);
        assert_eq!(body_end(words, 0x28, stop), Some(0x1c));
        // Exit offsets, ascending.
        let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
        (links[0].offset, links[1].offset, links[2].offset) = (0x40, 0x34, 0x4c);
        let (e, n) = exit_offsets(&links, 0x30);
        assert_eq!(&e[..n], &[0x30, 0x34, 0x40, 0x4c]);
    }

    /// The two-way L1 (l1-two-way plan): slot, set and way arithmetic, the memory the tables take, the data tables'
    /// layout, and the owner flags.
    #[test]
    fn l1_two_way_layout_and_words() {
        use super::cache::*;
        assert_eq!((L1_SETS, L1_WAYS, L1_ENTRIES), (1 << 15, 2, 1 << 16));
        // The set is RIP bits 14:0 folded with bits 29:15 and 44:30; slots are 2 * set + way.
        for rip in [0, 0x1234, 0x7fff, 0x8000, 0xdead_beef_cafe, u64::MAX] {
            let set = ((rip ^ rip >> 15 ^ rip >> 30) & 0x7fff) as usize;
            assert_eq!(l1_set_of(rip), set);
            assert_eq!(l1_slots_of(rip), (2 * set, 2 * set + 1));
            assert_eq!(l1_set_slots(set), l1_slots_of(rip));
        }
        // RIPs 32 KiB, 64 KiB, 128 KiB apart at one page offset (the unhashed index's conflicts) are in sets of their
        // own; so are RIPs 1 GiB apart.
        let v = 0x7f12_3440_b000u64;
        let sets = [0, 0x8000, 0x1_0000, 0x2_0000, 0x1_8000, 0x4000_0000].map(|d| l1_set_of(v + d));
        assert!((0..sets.len()).all(|a| (a + 1..sets.len()).all(|b| sets[a] != sets[b])), "{sets:x?}");
        assert_eq!(v & L1_SET_MASK, (v + 0x8000) & L1_SET_MASK, "(the unhashed index put V and V + 32 KiB in one set)");
        // The hash is linear over XOR: `rip ^ d` shares `rip`'s set exactly when `l1_set_of(d) == 0`.
        for x in [1u64, 0x10, 0x1000, 0x7fff] {
            for d in [x | x << 15, x << 15 | x << 30, x | x << 30] {
                assert_eq!(l1_set_of(d), 0);
                assert_eq!(l1_set_of(v ^ d), l1_set_of(v), "{d:#x}");
            }
        }
        let mut r = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r
        };
        for _ in 0..4096 {
            let (a, b) = (next(), next());
            assert_eq!(l1_set_of(a ^ b), l1_set_of(a) ^ l1_set_of(b));
        }
        // Every set is reached by RIPs of one page offset: a translation's entries (any RIP of its offset) may be in
        // any set (`drop_own_entries` visits them all).
        let mut reached = [0u64; L1_SETS / 64];
        for k in 0..1u64 << 15 {
            let set = l1_set_of(0xa40 | k << 15);
            reached[set / 64] |= 1 << (set % 64);
        }
        assert!(reached.iter().all(|&w| w == u64::MAX));
        // The dispatcher's index words compute `l1_set_of`'s set address (decoded and run here on x0 = rip, x2 = a table
        // base aligned to its 1 MiB, as `write_slot` reaches it).
        assert_eq!(L1_SET_INSERT, 0xb37b_3822, "bfi x2, x1, #5, #15");
        for rip in [0, 0x1234, 0x7fff, 0x8000, 0x1_8040, 0x4000_8000, 0xdead_beef_cafe, 0xffff_8000_0010_0000, u64::MAX] {
            for base in [0u64, 0x10_0000, 0xffff_8f00_0030_0000] {
                let mut x = [rip, 0x5a5a, base];
                for w in L1_HASH_WORDS.into_iter().chain([L1_SET_INSERT]) {
                    run_index_word(w, &mut x);
                }
                assert_eq!(x[0], rip, "x0 kept");
                assert_eq!(x[2], base + 32 * l1_set_of(rip) as u64, "{rip:#x} {base:#x}");
            }
        }
        // The flags and the block number do not overlap.
        assert_eq!(L1_FLAGS, L1_LISTED | L1_NEXT | L1_GLOBAL | L1_LARGE);
        assert_eq!(L1_META_FLAGS, L1_LISTED | L1_NEXT);
        assert_eq!(L1_ID_MASK ^ L1_FLAGS, u32::MAX);
        assert!((META_BYTES >> 4) < L1_GLOBAL as usize);
        assert_eq!(core::mem::size_of::<Block>() % 16, 0);
        assert_eq!(
            BLOCK_UNUSED_FLAGS & (DEAD | STEP | SYSTEM | RELOCATABLE | STI_FIRST | PIC | UNSHAREABLE | TRANSLATION | INSTANCE | INTERPRETED | GUARDED | TAIL_FLAG | TIER0 | GUARDED_GLOBAL | REGION),
            0
        );
        // The data tables: two words (the RIP, the address to branch to) per slot, a set's two ways 32 bytes, one 2 MiB
        // block per privilege class: tables 0 and 1 supervisor, 2 and 3 user.
        assert_eq!(DL1_BYTES, L1_TABLES * L1_ENTRIES * 16);
        assert_eq!(L1_WAYS * 16 * L1_SETS, DL1_BYTES / L1_TABLES);
        assert_eq!((DL1_BYTES, DL1 % BLOCK), (2 * BLOCK, 0));
        assert_eq!([0, 1, 2, 3].map(l1_user_table), [false, false, true, true]);
        assert_eq!(DL1_EMPTY >> 63, DL1_EMPTY >> 47 & 1, "the empty marker passes the computed exit's canonical check (bits 63 and 47)");
    }

    /// Runs one of the dispatcher's index words ([`super::cache::L1_HASH_WORDS`], [`super::cache::L1_SET_INSERT`]) on
    /// registers x0-x2: `eor` (shifted register, 64-bit), `and` (immediate, 64-bit, N = 1: `imms + 1` ones rotated
    /// right by `immr`) and `bfi` (`bfm`, 64-bit, `imms < immr`: `imms + 1` bits of Rn at bit `64 - immr` of Rd);
    /// anything else fails the test.
    fn run_index_word(w: u32, x: &mut [u64; 3]) {
        let (rd, rn) = ((w & 31) as usize, (w >> 5 & 31) as usize);
        if w & 0xff20_0000 == 0xca00_0000 {
            let (shift, rm, amount) = (w >> 22 & 3, (w >> 16 & 31) as usize, w >> 10 & 63);
            let m = match shift {
                0 => x[rm] << amount,
                1 => x[rm] >> amount,
                2 => ((x[rm] as i64) >> amount) as u64,
                _ => x[rm].rotate_right(amount),
            };
            x[rd] = x[rn] ^ m;
        } else if w & 0xffc0_0000 == 0x9240_0000 {
            let (immr, imms) = (w >> 16 & 63, w >> 10 & 63);
            let ones = if imms == 63 { u64::MAX } else { (1u64 << (imms + 1)) - 1 };
            x[rd] = x[rn] & ones.rotate_right(immr);
        } else if w & 0xffc0_0000 == 0xb340_0000 {
            let (immr, imms) = (w >> 16 & 63, w >> 10 & 63);
            assert!(imms < immr, "bfi form only");
            let (lsb, width) = (64 - immr, imms + 1);
            let field = ((1u64 << width) - 1) << lsb;
            x[rd] = x[rd] & !field | (x[rn] << lsb) & field;
        } else {
            panic!("not an index word: {w:#010x}");
        }
    }

    /// `l1_fill` modelled as the resident drives it (owner words with the flags, the set's next-victim bit in way 0's
    /// word): the empty way first, fill order after, a block never in both ways, the flags kept.
    #[test]
    fn segment_records_cover_only_limited_expand_up_rw_data() {
        let mut c = crate::power_on::reset();
        c.cpl = 3;
        c.efer |= EFER_LMA;
        c.seg[SREG_CS].attributes = ATTR_D;
        let fs = &mut c.seg[SREG_FS];
        fs.base = 0x1_1234_5678;
        fs.limit = u32::MAX;
        fs.limit = 0x0fff_ffff;
        for a in 0..=255 {
            c.seg[SREG_FS].attributes = a;
            let d = c.seg[SREG_FS];
            let data = a & ATTR_P != 0 && a & 0x10 != 0 && a & 0x0c == 0 && a & 2 != 0;
            let expected = if data { 0x1000_0000_1234_5678 } else { 0 };
            assert_eq!(c.compat_segment_records()[0], expected, "access byte {a:#x}");
            // Present and not flat-limit: limited, whatever the type; the record models only the writable expand-up data segment.
            assert_eq!(c.limited_segment(SREG_FS), a & ATTR_P != 0, "access byte {a:#x}");
            assert_eq!(c.code_context() >> 34 & 1, u64::from(a & ATTR_P != 0));
            if data {
                assert!(d.allows(0x0fff_fffc, 4, true, true));
                assert!(!d.allows(0x0fff_fffd, 4, false, true));
            }
        }
        // The check's arithmetic on the record: (limit + 1) - width - offset >= 0; record 0 passes nothing.
        let passes = |record: u64, offset: u32, width: i64| (record >> 32) as i64 - width - i64::from(offset) >= 0;
        c.seg[SREG_FS].attributes = 0xf3;
        for limit in [0, 1, 3, 0xfffe, 0xffff_fffe] {
            c.seg[SREG_FS].limit = limit;
            let record = c.compat_segment_records()[0];
            for width in [1u32, 2, 4, 8, 16, 32] {
                for offset in [0, 1, limit.wrapping_sub(width), limit.wrapping_sub(width).wrapping_add(1), limit.wrapping_sub(width).wrapping_add(2), limit, u32::MAX] {
                    assert_eq!(passes(record, offset, i64::from(width)), c.seg[SREG_FS].allows(u64::from(offset), u64::from(width), true, true), "{limit:#x} {offset:#x} {width}");
                }
            }
        }
        assert!(!passes(0, 0, 1));
        // A 4 GiB writable expand-up data segment is not limited and has no record; read-only at 4 GiB is limited, record 0.
        c.seg[SREG_FS].limit = u32::MAX;
        assert_eq!((c.limited_segment(SREG_FS), c.compat_segment_records()[0]), (false, 0));
        c.seg[SREG_FS].attributes = 0xf1;
        assert_eq!((c.limited_segment(SREG_FS), c.compat_segment_records()[0]), (true, 0));
        c.seg[SREG_FS].attributes = 0xf3;
        c.seg[SREG_FS].limit = 0xffff;
        c.efer &= !EFER_LMA;
        assert_eq!(c.compat_segment_records(), [0; 2]);
        c.efer |= EFER_LMA;
        c.seg[SREG_CS].attributes = ATTR_L;
        assert_eq!((c.compat_segment_records(), c.limited_segment(SREG_FS), c.code_context() >> 34), ([0; 2], false, 0));
        c.seg[SREG_CS].attributes = ATTR_D;
        c.cpl = 0;
        assert_eq!((c.compat_segment_records(), c.limited_segment(SREG_FS), c.code_context() >> 34), ([0; 2], false, 0));
    }

    #[test]
    fn segment_view_tags_keep_the_miss_target_and_the_other_way() {
        use cache::*;
        assert_eq!(SEGMENT_SLOTS.map(|i| i * 16), [48, 80]);
        // The host puts all guest/device RAM after all vCPU strides and the pool. The
        // minimum stride is BACKING_BYTES; the vCPU's lookup alias lies inside that stride.
        let user_table = LOOKUP_OFFSET + DL1 + SEGMENT_TABLE * L1_ENTRIES * 16;
        assert!(SEGMENT_SLOTS.into_iter().all(|slot| user_table + (slot + 1) * 16 <= super::BACKING_BYTES));
        for table in 0..L1_TABLES {
            for set in 0..L1_SETS {
                let (_, way1) = l1_set_slots(set);
                let fill = l1_fill_set(table, way1, 7 | L1_NEXT, 0, 9);
                if table == SEGMENT_TABLE && (set == 1 || set == 2) {
                    assert_eq!(fill, L1Fill { way: 0, there: false, victim: true });
                    assert_eq!(l1_fill_set(table, way1, 9 | L1_LISTED, 0, 9),
                               L1Fill { way: 0, there: true, victim: false });
                } else {
                    assert_eq!(fill, L1Fill { way: 1, there: false, victim: false });
                }
            }
        }
    }

    #[test]
    fn l1_fill_order_replacement() {
        use super::cache::*;
        struct Set([u32; 2]);
        impl Set {
            /// A fill of `block` (number + 1); the misses it costs (1 unless it was there).
            fn fill(&mut self, block: u32) -> bool {
                let f = l1_fill(self.0[0], self.0[1], block);
                let flip = if f.victim { L1_NEXT } else { 0 };
                let listed = self.0[f.way] & L1_LISTED;
                if f.way == 0 {
                    self.0[0] = listed | (self.0[0] & L1_NEXT ^ flip) | block;
                } else {
                    self.0[1] = listed | block;
                    self.0[0] ^= flip;
                }
                !f.there
            }
            /// A dispatcher visit: a hit (one of the ways has it) or a miss that fills.
            fn visit(&mut self, block: u32) -> bool {
                let hit = self.0.iter().any(|&o| o & !L1_FLAGS == block);
                if !hit { self.fill(block) } else { false }
            }
            fn holds(&self) -> [u32; 2] {
                self.0.map(|o| o & !L1_FLAGS)
            }
        }
        let (a, b, c) = (1, 2, 3);
        // The pair fits: A and B take the two ways, then every visit hits.
        let mut s = Set([0, 0]);
        assert!(s.visit(a) && s.visit(b));
        assert_eq!(s.holds(), [a, b]);
        assert_eq!((0..10).filter(|_| s.visit(a) | s.visit(b)).count(), 0);
        // A triple in turn: fill order replacement misses on every visit (3 a round), whichever round.
        let mut s = Set([0, 0]);
        for round in 0..6 {
            assert_eq!([a, b, c].map(|x| s.visit(x)), [true; 3], "round {round}");
        }
        // After the triple, A then B (as `l1-triple`): the set holds the last two (the older of them is the next
        // victim): A misses and replaces the older, B misses and replaces the other, then no more, whatever the
        // parity of the rounds before.
        for rounds in 1..=6 {
            let mut s = Set([0, 0]);
            for _ in 0..rounds {
                let _ = [a, b, c].map(|x| s.visit(x));
            }
            let first: usize = [a, b].iter().filter(|&&x| s.visit(x)).count();
            let later: usize = (0..5).map(|_| [a, b].iter().filter(|&&x| s.visit(x)).count()).sum();
            assert_eq!((first, later), (2, 0), "after {rounds} rounds");
        }
        // The resident's re-entry at a block that is in way 1 while the bit names way 0 (`l1-dup`): nothing changes.
        let mut s = Set([0, 0]);
        s.visit(a);
        s.visit(b);
        assert_eq!(s.0, [a, b], "empty ways fill without flipping: the bit names way 0");
        let before = s.0;
        assert!(!s.fill(b), "already there");
        assert_eq!(s.0, before);
        assert!(!s.fill(a));
        assert_eq!(s.0, before);
        assert_eq!(l1_fill(before[0], before[1], b), L1Fill { way: 1, there: true, victim: false });
        // Flags are kept: a listed way and the bit.
        let mut s = Set([a | L1_LISTED, b | L1_LISTED]);
        s.fill(c);
        assert_eq!(s.0, [c | L1_LISTED | L1_NEXT, b | L1_LISTED], "way 0 replaced: the bit now names way 1");
        s.fill(a);
        assert_eq!(s.0, [c | L1_LISTED, a | L1_LISTED], "way 1 replaced: the bit flipped back");
        // An emptied way 0 is the first choice; the bit is untouched.
        let f = l1_fill(L1_NEXT | L1_LISTED, b, c);
        assert_eq!(f, L1Fill { way: 0, there: false, victim: false });
        // M4's input: a raw owner with the bit set is still the block (the masks).
        assert_eq!(l1_fill(c | L1_NEXT, b, c), L1Fill { way: 0, there: true, victim: false });
    }

    #[test]
    fn halt_poll_window_opens_on_short_sleeps_and_closes_on_long_ones() {
        use super::halt_poll::next;
        let (min, max) = (10, 100);
        // A sleep the longest window would have caught opens the window at the minimum, then doubles it to the cap.
        let mut w = 0;
        for expected in [10, 20, 40, 80, 100, 100] {
            w = next(w, 40, min, max);
            assert_eq!(w, expected);
        }
        // A wait that ended inside the window leaves it (and an oversized one is brought under the cap).
        assert_eq!(next(40, 0, min, max), 40);
        assert_eq!(next(400, 0, min, max), 100);
        // A sleep within two caps still counts as a wake about to come; longer ones halve the window, to nothing
        // below the minimum: an idle vCPU stops polling.
        assert_eq!(next(50, 200, min, max), 100);
        for expected in [50, 25, 12, 0, 0] {
            w = next(w, 201, min, max);
            assert_eq!(w, expected);
        }
        // Off stays off, whatever the waits; a minimum above the cap never exceeds the cap.
        assert_eq!(next(0, 1, min, 0), 0);
        assert_eq!(next(50, 0, min, 0), 0);
        assert_eq!(next(0, 1, 30, 20), 20);
        assert_eq!(next(u64::MAX, 1, min, max), 100);
    }

    /// A fence at the next page's first byte reaches a block crossing into that page only; one at the RIP always; one
    /// ending at the RIP, or past the bytes, never; and nothing wraps at the top of the address space.
    #[test]
    fn reuse_fences_reach_the_bytes_fetched() {
        let rip = 0x7f00_0000_1ff0;
        assert!(!reuse_fenced(
            rip,
            false,
            [0x7f00_0000_2000, 0x7f00_0000_2001]
        ));
        assert!(reuse_fenced(
            rip,
            true,
            [0x7f00_0000_2000, 0x7f00_0000_2001]
        ));
        assert!(reuse_fenced(
            rip,
            false,
            [0x7f00_0000_1fff, 0x7f00_0000_2000]
        ));
        assert!(!reuse_fenced(
            rip,
            true,
            [0x7f00_0000_3000, 0x7f00_0000_3001]
        ));
        assert!(
            reuse_fenced(rip, false, [rip, rip + 1]) && !reuse_fenced(rip, false, [rip - 16, rip])
        );
        assert!(reuse_fenced(rip, true, [0, u64::MAX]));
        let top = 0xffff_ffff_ffff_f800;
        assert!(reuse_fenced(
            top,
            false,
            [0xffff_ffff_ffff_fff0, 0xffff_ffff_ffff_fff1]
        ));
        assert!(reuse_fenced(
            0xffff_ffff_ffff_e800,
            true,
            [0xffff_ffff_ffff_f000, 0xffff_ffff_ffff_f001]
        ));
        // No stop RIP (`u64::MAX`): its range [MAX, 0) is empty.
        assert!(!reuse_fenced(top, false, [u64::MAX, 0]));
    }
    /// The entry frame's unwritten rest: zero passes; a written field may hold anything; any other field fails.
    #[test]
    fn entry_frame_rest() {
        let mut f = crate::NativeFrame::ZERO;
        assert!(entry_frame_rest_zero(&f));
        (f.x[4], f.x[28], f.sp, f.fpcr, f.q[16], f.q[31]) = (1, 2, 3, 4, [5; 16], [6; 16]);
        assert!(entry_frame_rest_zero(&f));
        let pokes: [fn(&mut crate::NativeFrame); 6] = [
            |f| f.x[0] = 1,
            |f| f.x[18] = 1,
            |f| f.x[30] = 1,
            |f| f.q[15][0] = 1,
            |f| f.nzcv = 1 << 30,
            |f| f.reserved = 1,
        ];
        for poke in pokes {
            let mut g = f;
            poke(&mut g);
            assert!(!entry_frame_rest_zero(&g));
        }
    }
    /// Reserved logical immediates are `None`, among them N = 0 with imms = 63 (no element size).
    #[test]
    fn bitmask_reserved_encodings() {
        assert_eq!(super::bitmask(0x3200_fc00), None); // orr w0, w0, N = 0, imms = 63
        assert_eq!(super::bitmask(0xb240_fc00), None); // 64-bit, N = 1, imms = 63 (all ones)
        assert_eq!(super::bitmask(0x3200_0000), Some(0x1_0000_0001)); // N = 0, imms = 0: one bit per 32
    }
    use super::*;

    #[test]
    fn capacity_boundaries_and_interrupt_affinities() {
        assert_eq!(MAX_GUEST_RAM_BYTES, 34usize << 30);
        for bytes in [
            3 << 30,
            (3 << 30) + (2 << 20),
            4 << 30,
            MAX_GUEST_RAM_BYTES as u64,
        ] {
            let low = bytes.min(LOW_RAM_END);
            assert!(ram_contains(bytes, low - 1));
            assert!(!ram_contains(bytes, low));
            assert!(!ram_contains(bytes, HIGH_RAM_START - 1));
            assert_eq!(ram_contains(bytes, HIGH_RAM_START), bytes > LOW_RAM_END);
            assert!(ram_contains(bytes, ram_end(bytes) - 1));
            assert!(!ram_contains(bytes, ram_end(bytes)));
            assert!(!ram_contains(bytes, LEGACY_HOLE.start));
        }
        for v in [0, 15, 16, 31, 32, 47, 48, 63] {
            let affinity = vcpu_affinity(v);
            let sgi = vcpu_sgi(v);
            assert_eq!((sgi >> 16) & 255, (affinity >> 8) & 255);
            assert_eq!(sgi & 0xffff, 1 << (affinity & 255));
            assert_eq!((sgi >> 24) & 15, KICK_SGI);
            assert_eq!(vcpu_mask(v as u64 + 1).count_ones(), v as u32 + 1);
        }
        assert_eq!(vcpu_mask(0), 0);
    }

    /// The firmware image: its own region below 4 GiB, after RAM's (two, or three above 3 GiB of RAM: four in all at most),
    /// never RAM, and none without an image.
    #[test]
    fn firmware_region() {
        const VA: u64 = 0x10_0000_0000;
        let fw = 0x40_0000;
        for bytes in [2 << 20, 3 << 30, 4 << 30] {
            let mem = unsafe { guest_memory(bytes, fw, VA) };
            let ram = unsafe { guest_ram(bytes, VA) };
            assert_eq!(mem.range(FIRMWARE_END - fw, fw), Some((VA + FIRMWARE_END - fw) as *mut u8));
            assert_eq!(mem.range(FIRMWARE_END - fw - 1, 1), None);
            assert_eq!(mem.range(FIRMWARE_END - 1, 2), None);
            assert_eq!(ram.range(FIRMWARE_END - fw, 1), None);
            assert!(!ram_contains(bytes, FIRMWARE_END - fw));
            assert_eq!(mem.range(0x1000, 8), ram.range(0x1000, 8));
            assert_eq!(unsafe { guest_memory(bytes, 0, VA) }, ram);
        }
        let image = unsafe { firmware_ram(fw, VA) };
        assert_eq!(image.range(FIRMWARE_END - 16, 16), Some((VA + FIRMWARE_END - 16) as *mut u8));
        assert_eq!(image.range(0x1000, 1), None);
        assert_eq!(unsafe { firmware_ram(0, VA) }.range(FIRMWARE_END - 1, 1), None);
        assert!(firmware_size(0x1_0000) && firmware_size(MAX_FIRMWARE_BYTES));
        assert!(!firmware_size(0) && !firmware_size(0x1_0800) && !firmware_size(MAX_FIRMWARE_BYTES + 4096));
        // Above the I/O APIC and the local APIC, inside the hole RAM leaves below 4 GiB.
        assert!(FIRMWARE_END - MAX_FIRMWARE_BYTES > 0xfee0_0fff && FIRMWARE_END - MAX_FIRMWARE_BYTES >= LOW_RAM_END);
    }

    /// The legacy ROM range (SMBIOS's entry point page): whole pages inside the legacy hole or none, read through the
    /// alias at its guest-physical offset beside the firmware image, never RAM.
    #[test]
    fn legacy_rom_region() {
        const VA: u64 = 0x10_0000_0000;
        let page = (0xf_0000, 0xf_1000);
        assert!(legacy_rom_valid((0, 0)) && legacy_rom_valid(page) && legacy_rom_valid((0xa_0000, 0x10_0000)));
        for bad in [(0xf_0000, 0xf_0000), (0xf_0800, 0xf_1000), (0xf_0000, 0xf_0fff), (0x9_f000, 0xa_1000),
                    (0xf_f000, 0x10_1000), (0x10_0000, 0x10_1000), (0xf_1000, 0xf_0000)] {
            assert!(!legacy_rom_valid(bad), "{bad:x?}");
        }
        let roms = unsafe { rom_ram(0, page, VA) };
        assert_eq!(roms.range(0xf_0000, 4096), Some((VA + 0xf_0000) as *mut u8));
        assert_eq!(roms.range(0xf_0fff, 2), None);
        assert_eq!(roms.range(0xe_f000, 1), None);
        assert!(!ram_contains(2 << 20, 0xf_0000));
        let both = unsafe { rom_ram(0x1000, page, VA) };
        assert_eq!(both.range(FIRMWARE_END - 1, 1), Some((VA + FIRMWARE_END - 1) as *mut u8));
        assert_eq!(both.range(0xf_0018, 8), Some((VA + 0xf_0018) as *mut u8));
        let none = unsafe { rom_ram(0, (0, 0), VA) };
        assert_eq!((none.range(0, 1), none.range(0xf_0000, 1)), (None, None));
    }
    #[test]
    fn pam_regions_and_bits_follow_i440fx() {
        assert_eq!(pam_access(0, 0xc_0000), (false, false));
        assert_eq!(pam_region(0xb_ffff), None);
        assert_eq!(pam_region(0x10_0000), None);
        // PAM0[5:4] -> 0xF0000..0x100000 (64 KiB)
        assert_eq!(pam_region(0xf_1234), Some((0xf_0000, 0x1_0000)));
        assert_eq!(pam_access(0x10, 0xf_0000), (true, false));
        assert_eq!(pam_access(0x20, 0xf_ffff), (false, true));
        assert_eq!(pam_access(0x30, 0xf_8000), (true, true));
        // PAM1..PAM6 -> twelve 16 KiB regions 0xC0000..0xF0000
        for idx in 0u64..12 {
            let base = 0xc_0000 + idx * 0x4000;
            assert_eq!(pam_region(base + 0x123), Some((base, 0x4000)));
            let reg = 1 + (idx >> 1);
            let shift = (reg * 8 + (idx & 1) * 4) as u32;
            let pam = 3u64 << shift;
            assert_eq!(pam_access(pam, base), (true, true));
            assert_eq!(pam_access(pam, base + 0x3fff), (true, true));
            if idx > 0 {
                assert_eq!(pam_access(pam, base - 1), (false, false));
            }
            assert_eq!(pam_access(pam, base + 0x4000), (false, false));
        }
        // Coalescing contiguous RW PAM slices: PAM1=0x33 -> single 32 KiB [0xC0000, 0xC8000).
        let pam1_rw = 0x33u64 << 8;
        assert_eq!(pam_rw_region(pam1_rw, 0xc_3fff), Some((0xc_0000, 0x8000)));
        assert_eq!(pam_rw_region(pam1_rw, 0xc_4000), Some((0xc_0000, 0x8000)));
        assert_eq!(pam_rw_region(pam1_rw, 0xc_8000), None);
        // Coalescing across PAM6 odd (0xEC000..0xF0000) and PAM0 (0xF0000..0x100000).
        let pam6_pam0 = (0x30u64 << (6 * 8)) | 0x30u64;
        assert_eq!(pam_rw_region(pam6_pam0, 0xef_fff), Some((0xe_c000, 0x1_4000)));
        assert_eq!(pam_rw_region(pam6_pam0, 0xf_0000), Some((0xe_c000, 0x1_4000)));
    }

    #[test]
    fn ownership_masks_preserve_high_peers_and_neighbor_pages() {
        use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
        let words = [AtomicU64::new(0), AtomicU64::new(0)];
        for page in 0..2 {
            let (word, shift) = cache::mask_location(page);
            for v in [0, 15, 16, 31, 32, 63] {
                words[word].fetch_or(1 << (v + shift), SeqCst);
            }
        }
        let (word, shift) = cache::mask_location(0);
        let before = cache::mask_peers(words[word].fetch_and(!(1 << (63 + shift)), SeqCst), shift);
        assert_eq!(before.count_ones(), 6);
        assert_eq!(before & (1 << 63), 1 << 63);
        assert_eq!(words[0].load(SeqCst).count_ones(), 5);
        assert_eq!(words[1].load(SeqCst).count_ones(), 6);
        let (last, _) = cache::mask_location(MAX_GUEST_PAGES - 1);
        assert!((last + 1) * 8 <= cache::MASK_BYTES);
    }

    /// S4: data breakpoint ranges (LEN masks the address), R/W 01 writes only, 11 either, straddles, several bits.
    #[test]
    fn data_breakpoint_hits() {
        // DR0: 4 bytes at 0x1003 (masked to 0x1000), write only; DR1: 8 bytes at 0x1008, read or write; DR2 disabled.
        let dr = [
            0x1003,
            0x1008,
            0x1000,
            0,
            DR6_FIXED,
            0x400 | 1 | 4 | (1 | 3 << 2) << 16 | (3 | 2 << 2) << 20,
        ];
        assert_eq!(dr_range(&dr, 0), (0x1000, 4));
        assert_eq!(dr_range(&dr, 1), (0x1008, 8));
        assert_eq!(data_hits(&dr, 0x1000, 1, false), 0);
        assert_eq!(data_hits(&dr, 0x1000, 1, true), 1);
        assert_eq!(data_hits(&dr, 0xffe, 4, true), 1); // straddles into DR0's range
        assert_eq!(data_hits(&dr, 0xffc, 4, true), 0);
        assert_eq!(data_hits(&dr, 0x1002, 8, true), 3); // both ranges
        assert_eq!(data_hits(&dr, 0x1002, 8, false), 2);
        assert_eq!(data_hits(&dr, 0x1010, 8, false), 0);
    }

    /// G1 invariants: the guest-state fields lie in the page, the writable ones among them; `pushf` sees the bank's
    /// flags exactly (FEX ORs each byte shifted by its bit; DF is the byte's sign); DF round-trips.
    #[test]
    fn guest_state_page_layout() {
        let inside = |f: &[(u32, u32)], at: u32| f.iter().any(|&(o, n)| (o..o + n).contains(&at));
        for &(o, n) in frame::GUEST_STATE
            .iter()
            .chain(&frame::GUEST_STATE_WRITABLE)
        {
            assert!(o as usize + n as usize <= frame::BYTES);
        }
        assert!(
            frame::GUEST_STATE_WRITABLE
                .iter()
                .all(|&(o, n)| (o..o + n).all(|b| inside(&frame::GUEST_STATE, b)))
        );
        assert_eq!(GUEST_STATE_VA % 4096, 0);
        for va in [
            GUEST_STATE_SLOT.start,
            GUEST_STATE_VA,
            GUEST_STATE_SLOT.end - 4096,
        ] {
            assert!(guest_state_alias_valid(va));
            assert!(!crate::paging::canonical(va) && !crate::paging::canonical(va + 4095));
            assert_eq!(va >> 63, 1);
        }
        for va in [
            0,
            GUEST_STATE_SLOT.start - 4096,
            GUEST_STATE_SLOT.start + 1,
            GUEST_STATE_SLOT.end,
            u64::MAX,
        ] {
            assert!(!guest_state_alias_valid(va));
        }
        // G1: x86 non-canonical with bit 63 set (Linux's user-access paths refuse it), outside the window and outside
        // every guest shadow (both halves), and inside its own slot.
        assert!(
            !crate::paging::canonical(GUEST_STATE_VA)
                && !crate::paging::canonical(GUEST_STATE_VA + 4095)
        );
        assert!(
            GUEST_STATE_VA >> 63 == 1
                && GUEST_STATE_SLOT.contains(&GUEST_STATE_VA)
                && GUEST_STATE_SLOT.contains(&(GUEST_STATE_VA + 4095))
        );
        assert!(!(PRIVATE..PRIVATE + PRIVATE_BYTES).contains(&GUEST_STATE_VA));
        // ... which holds only with 48-bit linear addresses and no masking of the upper bits: no LA57 (CPUID 7.0:ECX[16],
        // CR4 bit 12), 48 linear bits (80000008H:EAX[15:8]), and no LAM (CPUID 7.1:EAX[26], CR4 bit 28 LAM_SUP: it would
        // make the alias's supervisor address canonical by ignoring bits 62:48).
        let d = crate::cpu::Dynamic {
            vcpus: 1,
            vcpu: 0,
            cr4: 0,
            apic_base: 0xfee0_0800,
            misc_enable: 0x1801,
            xcr0: 1,
        };
        let leaf = |l: u32, sub: u32| crate::cpu::cpuid(l, sub, &d);
        assert!(
            leaf(7, 0)[2] & 1 << 16 == 0
                && crate::cpu_profile::CR4_VALID & 1 << 12 == 0
                && leaf(0x8000_0008, 0)[0] >> 8 & 0xff == 48
        );
        assert!(leaf(7, 1)[0] & 1 << 26 == 0 && crate::cpu_profile::CR4_VALID & 1 << 28 == 0);
        // Every combination of bits 8..=21, including both IOPL bits in a single byte.
        for bits in 0..1u64 << 14 {
            let rflags = (bits << 8) | 2;
            let mut image = 0u64;
            let mut written = 0u32;
            frame::flag_bytes(rflags, |at, v| {
                assert!(inside(&frame::GUEST_STATE, at), "{at:#x}");
                let b = at - frame::FLAGS;
                assert_eq!(written & (1 << b), 0);
                written |= 1 << b;
                image |= if b == 10 {
                    assert_eq!(v, if rflags & 0x400 != 0 { 0xff } else { 1 });
                    u64::from(frame::df(v))
                } else {
                    assert!(v <= if b == 12 { 3 } else { 1 }, "flag byte {b} = {v}");
                    u64::from(v)
                } << b;
            });
            assert_eq!(written, 0x3f_5700);
            assert_eq!(image, rflags & 0x3f_7700 & !(3 << 16), "{rflags:#x}");
        }
        assert!(!frame::df(0) && !frame::df(1) && frame::df(0xff));
        // I7: FEX's gs_cached/fs_cached, 8 bytes each right below the flag bytes, readable, never writable.
        assert_eq!((frame::GS_BASE, frame::FS_BASE), (992, 1000));
        for at in [frame::GS_BASE, frame::FS_BASE] {
            assert!(
                (at..at + 8).all(|b| inside(&frame::GUEST_STATE, b))
                    && !inside(&frame::GUEST_STATE_WRITABLE, at)
            );
        }
        // I6: FEX's x87 fields in the pinned CPUState (TOP and C0..C3 are flag bytes 43, 40..42, 46; mm[8][2] after the 48
        // flag bytes; FCW and AbridgedFTW after the segment arrays), the x87 exception word in the padding after the tag word.
        assert_eq!(frame::X87_SF, frame::X87_PE + 1);
        let x87 = [
            frame::X87_IE,
            frame::X87_PE,
            frame::X87_C0,
            frame::X87_C1,
            frame::X87_C2,
            frame::X87_TOP,
            frame::X87_C3,
            frame::X87_MM,
        ];
        assert_eq!(
            x87,
            [0x410, 0x415, 0x418, 0x419, 0x41a, 0x41b, 0x41e, 0x420]
        );
        assert_eq!(
            (frame::X87_FCW, frame::X87_FTW, frame::X87_EXCEPTIONS),
            (0x4b0, 0x4b2, 0x4b4)
        );
        for at in x87.into_iter().chain([
            frame::X87_MM + 127,
            frame::X87_FTW,
            frame::X87_EXCEPTIONS,
            frame::X87_EXCEPTIONS + 3,
        ]) {
            assert!(inside(&frame::GUEST_STATE_WRITABLE, at), "{at:#x}");
        }
        // (M2 task 4: a translated FLDCW writes FCW.)
        assert!(inside(&frame::GUEST_STATE, frame::X87_FCW + 1) && inside(&frame::GUEST_STATE_WRITABLE, frame::X87_FCW + 1));
        assert!(
            !inside(&frame::GUEST_STATE, frame::X87_MM + 128)
                && !inside(&frame::GUEST_STATE, frame::X87_IE + 7) // (X87_IE + 4 is the x87 run byte, M2 task 4)
                && inside(&frame::GUEST_STATE_WRITABLE, frame::X87_RUN)
        );
        // The DE-pending byte (FEX's OE flag byte): readable by generated code, written only by the resident.
        assert_eq!(frame::DE_PENDING, 0x413);
        assert!(
            inside(&frame::GUEST_STATE, frame::DE_PENDING)
                && !inside(&frame::GUEST_STATE_WRITABLE, frame::DE_PENDING)
        );
        // I5c: the SIMD flag byte and the x87 pending byte, FEX's flag bytes 33 and 34, readable and writable.
        assert_eq!((frame::SIMD_FLAGS, frame::X87_PENDING), (0x411, 0x412));
        // M2 task 4: the integer kept for a FISTP m64's rerun is live only under the CR3 it was kept under.
        assert_eq!(frame::x87_int_live(0x8049d5d, 0x1000, 0x1000), 0x8049d5d);
        assert_eq!(frame::x87_int_live(0x8049d5d, 0x1000, 0x2000), 0);
        assert_eq!(frame::x87_int_live(0, 0x1000, 0x1000), 0);
        // (the review:) an entry used in its own address space is gone, also after CR3 is loaded again; one that waits in
        // another address space, or for its return to CPL 3, is kept.
        assert!(frame::x87_int_kept(0x8049d5d, 0x1000, 0x8049d5d, 0x1000));
        assert!(!frame::x87_int_kept(0x8049d5d, 0x1000, 0, 0x1000));
        assert!(frame::x87_int_kept(0x8049d5d, 0x1000, 0, 0x2000));
        assert!(frame::x87_int_kept(frame::X87_INT_UNBOUND, frame::X87_INT_UNBOUND, 0, 0x1000));
        assert!(!frame::x87_int_kept(0, 0, 0, 0));
        assert!(
            [frame::SIMD_FLAGS, frame::X87_PENDING]
                .iter()
                .all(|&b| inside(&frame::GUEST_STATE_WRITABLE, b))
        );
        // I8: FEX's avx_high[16][2] (the pinned CPUState), readable and writable, nothing around it.
        assert!(
            (frame::AVX_HIGH..frame::AVX_HIGH + 256)
                .all(|b| inside(&frame::GUEST_STATE_WRITABLE, b))
        );
        assert!(!inside(&frame::GUEST_STATE, frame::AVX_HIGH + 256));
        // Perf chunk 15: the TSC offset right below them (FEX's `_pad1`), readable, never writable; the event-pending byte
        // (flags[22]) likewise; nothing below the offset.
        assert_eq!(
            (frame::TSC_OFFSET + 8, frame::EVENT_PENDING),
            (frame::AVX_HIGH, 0x406)
        );
        for at in [
            frame::TSC_OFFSET,
            frame::TSC_OFFSET + 7,
            frame::EVENT_PENDING,
        ] {
            assert!(
                inside(&frame::GUEST_STATE, at) && !inside(&frame::GUEST_STATE_WRITABLE, at),
                "{at:#x}"
            );
        }
        assert!(
            !inside(&frame::GUEST_STATE, frame::TSC_OFFSET - 1)
                && !inside(&frame::GUEST_STATE_WRITABLE, frame::IF)
        );
        // Perf chunk 17: IA32_KERNEL_GS_BASE in FEX's `L1Pointer` (CPUState 0xa0: 16 bytes of header and PF/AF, RIP, 16 GPRs),
        // in neither list (admission allows it only in a CPL-0 block's SWAPGS), 8-aligned for one `ldr`/`str`.
        assert_eq!(
            (frame::KERNEL_GS_BASE, frame::KERNEL_GS_BASE % 8),
            (0x18 + 8 + 16 * 8, 0)
        );
        assert!(
            (frame::KERNEL_GS_BASE..frame::KERNEL_GS_BASE + 8)
                .all(|b| !inside(&frame::GUEST_STATE, b))
        );
        // Perf chunk 26: CR2 in FEX's `L1Mask`, right after it, likewise in neither list (only a CPL-0 MOV r64, CR2 loads it).
        assert_eq!(frame::CR2, frame::KERNEL_GS_BASE + 8);
        assert!(
            (frame::CR2..frame::CR2 + 8).all(
                |b| !inside(&frame::GUEST_STATE, b) && !inside(&frame::GUEST_STATE_WRITABLE, b)
            )
        );
        // PIC study: the page base in FEX's `rip` (CPUState 0x18: header, deferred-signal count, PF/AF), in neither list.
        assert_eq!(frame::PAGE_BASE, frame::KERNEL_GS_BASE - 8 * 17);
        assert!(
            (frame::PAGE_BASE..frame::PAGE_BASE + 8).all(
                |b| !inside(&frame::GUEST_STATE, b) && !inside(&frame::GUEST_STATE_WRITABLE, b)
            )
        );
        // Perf P2: the VERW fields lie between the x87 slots and FCW, outside every admitted field.
        assert_eq!(
            (frame::VERW_GDT_BASE, frame::VERW_GDT_LIMIT),
            (frame::X87_MM + 128, frame::X87_FCW - 8)
        );
        assert!(
            (frame::VERW_GDT_BASE..frame::VERW_GDT_LIMIT + 8).all(|b| !inside(
                &frame::GUEST_STATE,
                b
            ) && !inside(
                &frame::GUEST_STATE_WRITABLE,
                b
            ))
        );
        // Inline RDTSCP reads 32-bit `TSC_AUX` (read-only); inline CR8 uses `CR8` and `IRR_ANY` (neither in GUEST_STATE*).
        assert_eq!(frame::TSC_AUX, frame::X87_INT_KEPT_RIP + 8);
        assert!(
            (frame::TSC_AUX..frame::TSC_AUX + 4)
                .all(|b| inside(&frame::GUEST_STATE, b) && !inside(&frame::GUEST_STATE_WRITABLE, b))
        );
        assert_eq!((frame::CR8, frame::IRR_ANY), (frame::WATCH_ARMED + 1, frame::WATCH_ARMED + 2));
        assert!(
            (frame::CR8..=frame::IRR_ANY).all(|b| {
                !inside(&frame::GUEST_STATE, b) && !inside(&frame::GUEST_STATE_WRITABLE, b)
            })
        );
        // Trap-once sticky FP flag tracking: X87_FPCR_TARGET & CUR_FPCR are R/W, SSE_FPCR_TARGET is RO to EL0.
        assert_eq!((frame::X87_FPCR_TARGET, frame::CUR_FPCR, frame::SSE_FPCR_TARGET), (0x50, 0x54, 0x58));
        assert!((0x50..0x58).all(|b| inside(&frame::GUEST_STATE, b) && inside(&frame::GUEST_STATE_WRITABLE, b)));
        assert!((0x58..0x5c).all(|b| inside(&frame::GUEST_STATE, b) && !inside(&frame::GUEST_STATE_WRITABLE, b)));
    }

    /// I6: x87 arithmetic runs under MXCSR's FPCR when FCW.RC equals MXCSR.RC and neither FTZ nor DAZ is set, else under its own.
    /// AFP accurate plan chunks 3 and 4: IOE is on in accurate mode without AFP always, UFE where FZ is clear; they are the only bits that
    /// differ from [`fpcr`] (so fast mode and AFP hosts are as before); x87 words never carry a trap bit and are explicit wherever the
    /// SSE word has one (the block switches to them around every x87 operation), which is every word in accurate mode without AFP.
    #[test]
    fn accurate_mode_without_afp_enables_ioe_and_ufe_where_fz_is_clear() {
        let (mut on, mut off) = (0, 0);
        for mxcsr in 0..1u64 << 16 {
            for (no_afp, accurate) in [(false, false), (false, true), (true, false), (true, true)] {
                let (w, base) = (fpcr_run(mxcsr, no_afp, u64::from(accurate)), fpcr(mxcsr, no_afp));
                if accurate && no_afp {
                    assert_eq!(w, base & !(1 << 24) | FPCR_IOE | FPCR_UFE, "{mxcsr:#x}");
                    on += 1;
                    for fcw in [FCW_INIT, FCW_INIT | 3 << 10, 0x3f | 1 << 10] {
                        let x87 = x87_fpcr(fcw, mxcsr, no_afp, u64::from(accurate));
                        assert_eq!(x87 & crate::FPTRAPS_MASK, 0, "x87 never traps");
                        assert_ne!(x87 & X87_FPCR_EXPLICIT, 0, "explicit, so a switch is emitted: {mxcsr:#x}");
                    }
                } else {
                    assert_eq!(w, base, "{mxcsr:#x} {no_afp} {accurate}");
                    off += 1;
                }
            }
        }
        assert!(on > 0 && off > on);
        // chunk 5: DAZ + FTZ runs with FZ = 0 (the hardware flush is the handler's now) and both traps on; fast mode keeps FZ = 1
        let both = MXCSR_RESET | 1 << 15 | 1 << 6;
        assert_eq!(fpcr_run(both, true, 1), FPCR_UFE | FPCR_IOE);
        assert_eq!(fpcr_run(both, true, 0) >> 24 & 1, 1);
        assert_eq!(fpcr_run(MXCSR_RESET, true, 1), FPCR_UFE | FPCR_IOE);
        // chunk 6: the measurement-only fast modes: the fast word plus UFE (where FZ = 0) and/or IOE; none changes an AFP host
        for mxcsr in [MXCSR_RESET, both, MXCSR_RESET | 1 << 15, MXCSR_RESET | 1 << 13] {
            let base = fpcr(mxcsr, true);
            let ufe = if base >> 24 & 1 == 0 { FPCR_UFE } else { 0 };
            assert_eq!(fpcr_run(mxcsr, true, FP_FAST_UFE), base | ufe);
            assert_eq!(fpcr_run(mxcsr, true, FP_FAST_IOE), base | FPCR_IOE);
            assert_eq!(fpcr_run(mxcsr, true, FP_FAST_UFE | FP_FAST_IOE), base | ufe | FPCR_IOE);
            assert_eq!(fpcr_run(mxcsr, false, FP_FAST_UFE | FP_FAST_IOE), fpcr(mxcsr, false));
            assert_eq!(x87_fpcr(FCW_INIT, mxcsr, true, FP_FAST_IOE), 0, "not keyed: an x87 run makes its own trap-free word");
            assert_ne!(x87_fpcr(FCW_INIT & !1, mxcsr, true, FP_FAST_IOE), 0, "keyed: unmasked x87 switches to its trap-free word");
            assert_eq!(accurate_key(FP_FAST_UFE | FP_FAST_IOE, 1), 0);
        }
    }
    #[test]
    fn x87_fpcr_differs_only_when_it_must() {
        // M2 task 4: with AFP and every x87 exception masked there is no keyed x87 word at all (x87 runs make it from FCW.RC).
        for rc in 0..4u64 {
            for mxcsr in [MXCSR_RESET | rc << 13, MXCSR_RESET | (rc ^ 1) << 13, MXCSR_RESET | 1 << 15, MXCSR_RESET | MXCSR_DAZ] {
                assert_eq!(x87_fpcr(FCW_INIT | rc << 10, mxcsr, false, 0), 0);
            }
        }
        // An unmasked x87 exception keeps the per-operation wrapper and its keyed word, as before.
        let unmasked = FCW_INIT & !1;
        assert_eq!(x87_fpcr(unmasked, MXCSR_RESET, false, 0), 0);
        for rc in 0..4u64 {
            assert_eq!(x87_fpcr(unmasked | rc << 10, MXCSR_RESET | rc << 13, false, 0), 0);
            assert_eq!(
                x87_fpcr(unmasked | rc << 10, MXCSR_RESET | (rc ^ 1) << 13, false, 0),
                fpcr(MXCSR_RESET | rc << 13, false)
            );
        }
        assert_eq!(x87_fpcr(unmasked, MXCSR_RESET | 1 << 15, false, 0), fpcr(MXCSR_RESET, false)); // FTZ
        assert_eq!(x87_fpcr(unmasked, MXCSR_RESET | MXCSR_DAZ, false, 0), fpcr(MXCSR_RESET, false));
        assert_eq!(x87_fpcr(unmasked & !0x300, MXCSR_RESET, false, 0), 0); // precision control has no FPCR effect (doubles throughout)
    }

    /// AFP fallback chunks 1 and 3a: without AFP no AFP bit (AH 1, NEP 2, FIZ 0) is ever written: FPCR holds RMode and FZ only,
    /// the x87 word RMode only; `x87_fpcr` is still 0 exactly when it equals MXCSR's. RMode is as with AFP; FZ is set only with
    /// DAZ and effective FTZ both (FZ also flushes inputs there, so DAZ alone and FTZ alone flush in software, keyed code).
    #[test]
    fn without_afp_the_fpcr_words_hold_no_afp_bits() {
        const AFP: u64 = 7;
        assert_eq!(fpcr(MXCSR_RESET, true), 0);
        assert_eq!(fpcr(MXCSR_RESET, false), 6);
        for mxcsr in 0..1u64 << 16 {
            let (with, without) = (fpcr(mxcsr, false), fpcr(mxcsr, true));
            assert_eq!(without & AFP, 0, "{mxcsr:#x}");
            let fz = (with >> 24 & mxcsr >> 6 & 1) << 24;
            assert_eq!(without, with & !AFP & !(1 << 24) | fz, "{mxcsr:#x}: RMode as with AFP, FZ with DAZ and FTZ");
            for rc in 0..4u64 {
                // Fast mode with every x87 exception masked: no keyed word (x87 runs, as with AFP); else the own word.
                assert_eq!(x87_fpcr(FCW_INIT & !(3 << 10) | rc << 10, mxcsr, true, 0), 0);
                let fcw = FCW_INIT & !(3 << 10 | 1) | rc << 10;
                let x87 = x87_fpcr(fcw, mxcsr, true, 0);
                assert_eq!(x87 & AFP, 0);
                // Own word: RMode from FCW.RC only (marked explicit); none when it equals MXCSR's.
                let own = [0, 2, 1, 3][rc as usize] << 22;
                let want = if own == without { 0 } else { own | X87_FPCR_EXPLICIT };
                assert_eq!(x87, want, "{fcw:#x} {mxcsr:#x}");
            }
        }
        // The default modes need no x87 word without AFP either; FTZ and a different RC do, and so does nearest rounding
        // under FTZ or another MXCSR.RC, whose FPCR is 0: it is sent with the explicit marker, never as a bare 0.
        // (With an x87 exception unmasked, IE here: masked x87 has no keyed word in fast mode.)
        const UNMASKED: u64 = FCW_INIT & !1;
        assert_eq!(x87_fpcr(UNMASKED, MXCSR_RESET, true, 0), 0);
        assert_eq!(x87_fpcr(UNMASKED, MXCSR_RESET | 1 << 15, true, 0), 0); // FTZ alone: FZ stays clear (software flush)
        assert_eq!(x87_fpcr(UNMASKED, MXCSR_RESET | 1 << 6, true, 0), 0); // DAZ alone, likewise
        assert_eq!(x87_fpcr(UNMASKED, MXCSR_RESET | 1 << 15 | 1 << 6, true, 0), X87_FPCR_EXPLICIT); // both: FZ = 1 (hardware flush)
        assert_eq!(x87_fpcr(UNMASKED, MXCSR_RESET | 1 << 13, true, 0), X87_FPCR_EXPLICIT);
        assert_eq!(x87_fpcr(UNMASKED | 3 << 10, MXCSR_RESET, true, 0), X87_FPCR_EXPLICIT | 3 << 22);
        // Accurate mode keeps the keyed word with every exception masked too (the per-operation wrapper).
        assert_eq!(x87_fpcr(FCW_INIT | 3 << 10, MXCSR_RESET, true, 1), X87_FPCR_EXPLICIT | 3 << 22);
    }

    /// `code_context` bit 33 is the stack check's state alone: set from [`STACK_TRAP_LIMIT`] firings, and clearing the count (what a
    /// guest CR3 load does) gives back exactly the word the vCPU had before, so the shared-check code and its table are found again.
    #[test]
    fn clearing_the_stack_trap_count_restores_the_context() {
        let mut c = Cpu {
            gpr: [0; 16], rip: 0, rflags: 2, cr0: 0, cr3: 0, cr4: 0, efer: 0, cpl: 0, cr2: 0, cr8: 0,
            dr: DR_RESET, seg: flat_segments(0), ldtr: LDTR_RESET, tr: TR_RESET, gdtr: TABLE_RESET, idtr: TABLE_RESET, mov_ss: 0,
            xmm: [[0; 2]; 16], mxcsr: MXCSR_RESET, fcw: FCW_INIT, xcr0: 1, no_afp: 1, accurate_fp: 0, stack_traps: 0,
        };
        let shared = c.code_context();
        c.stack_traps = STACK_TRAP_LIMIT - 1;
        assert_eq!(c.code_context(), shared);
        c.stack_traps = STACK_TRAP_LIMIT;
        assert_eq!(c.code_context(), shared | 1 << 33);
        c.stack_traps = 0;
        assert_eq!(c.code_context(), shared);
    }

    /// AFP accurate plan chunk 1: `code_context` bit 32 is accurate mode AND no AFP, and nothing else moves: accurate mode on an AFP
    /// host and fast mode anywhere leave the word as it was (bit 32 clear).
    #[test]
    fn accurate_mode_keys_bit_32_only_without_afp() {
        let c = |no_afp, accurate_fp| Cpu {
            gpr: [0; 16], rip: 0, rflags: 2, cr0: 0, cr3: 0, cr4: 0, efer: 0, cpl: 3, cr2: 0, cr8: 0,
            dr: DR_RESET, seg: flat_segments(3), ldtr: LDTR_RESET, tr: TR_RESET, gdtr: TABLE_RESET, idtr: TABLE_RESET, mov_ss: 0,
            xmm: [[0; 2]; 16], mxcsr: MXCSR_RESET, fcw: FCW_INIT, xcr0: 1, no_afp, accurate_fp, stack_traps: 0,
        };
        let base = c(0, 0).code_context();
        assert_eq!([c(0, 1), c(1, 0)].map(|c| c.code_context()), [base, base]);
        // Chunk 3: accurate mode without AFP also runs with UFE (`fpcr_run`), so x87 code switches to its own trap-free FPCR even at the default
        // MXCSR, which the x87 rounding bits (14-16) key; nothing else moves.
        assert_eq!(c(1, 1).code_context(), base | 1 << 32 | 1 << 14);
        assert_eq!(base >> 32, 0);
    }

    /// AFP fallback chunk 3a: the keys. Without AFP code is keyed on MXCSR.DAZ (bit 30) and effective FTZ (bit 31: FTZ with UM
    /// masked, the condition `fpcr` uses), whatever else MXCSR holds; with AFP never (and so `code_context` is as before: the host's
    /// identity test covers every MXCSR). FZ is 1 exactly when both keys are, DAZ alone and FTZ alone leaving FZ clear.
    #[test]
    fn without_afp_code_is_keyed_on_daz_and_effective_ftz() {
        let mut c = Cpu {
            gpr: [0; 16], rip: 0, rflags: 2, cr0: 0, cr3: 0, cr4: 0, efer: 0, cpl: 3, cr2: 0, cr8: 0,
            dr: DR_RESET, seg: flat_segments(3), ldtr: LDTR_RESET, tr: TR_RESET, gdtr: TABLE_RESET, idtr: TABLE_RESET, mov_ss: 0,
            xmm: [[0; 2]; 16], mxcsr: MXCSR_RESET, fcw: FCW_INIT, xcr0: 1, no_afp: 1, accurate_fp: 0, stack_traps: 0,
        };
        let plain = c.code_context();
        assert_eq!(plain >> 30, 0, "the default MXCSR keys nothing");
        for mxcsr in 0..1u64 << 16 {
            let (daz, ftz) = (mxcsr >> 6 & 1, mxcsr >> 15 & mxcsr >> 11 & 1);
            c.no_afp = 1;
            c.mxcsr = mxcsr;
            let keyed = c.code_context();
            assert_eq!((daz_key(mxcsr, true), ftz_key(mxcsr, true)), (daz, ftz));
            assert_eq!((keyed >> 30) & 3, daz | ftz << 1, "{mxcsr:#x}");
            assert_eq!(fpcr(mxcsr, true) >> 24 & 1, daz & ftz, "{mxcsr:#x}");
            c.no_afp = 0;
            assert_eq!((daz_key(mxcsr, false), ftz_key(mxcsr, false)), (0, 0));
            assert_eq!((c.code_context() >> 30) & 3, 0, "{mxcsr:#x}: with AFP no key bit");
            assert_eq!(fpcr(mxcsr, false) >> 24 & 1, ftz, "{mxcsr:#x}: AFP keeps FZ = FTZ");
        }
        // The same MXCSR with another mode is another context, so a mode change re-keys (LDMXCSR is a resident transaction).
        c.no_afp = 1;
        let ctx = |mxcsr: u64| Cpu { mxcsr, ..c }.code_context();
        let modes = [MXCSR_RESET, MXCSR_RESET | MXCSR_DAZ, MXCSR_RESET | 1 << 15, MXCSR_RESET | MXCSR_DAZ | 1 << 15];
        for (i, a) in modes.iter().enumerate() {
            for b in &modes[..i] {
                assert_ne!(ctx(*a), ctx(*b), "{a:#x} {b:#x}");
            }
        }
        let um = !(1 << 11);
        assert_eq!(ctx((MXCSR_RESET | 1 << 15) & um), ctx(MXCSR_RESET & um), "FTZ is ignored with UM unmasked");
    }

    /// AFP fallback row 3: without AFP, under effective FTZ (FZ, UM masked) a UFC also sets PE, since the flush has no IXC; no
    /// other flag, control or FPSR bit changes, and with AFP (or no FTZ, or UM unmasked) the mapping is the old one.
    #[test]
    fn without_afp_a_flush_under_ftz_also_sets_pe() {
        const UE: u64 = 1 << 4;
        const PE: u64 = 1 << 5;
        let ftz = MXCSR_RESET | 1 << 15;
        assert_eq!(mxcsr_flags(1 << 3, ftz, true), UE | PE);
        assert_eq!(mxcsr_flags(1 << 3, ftz, false), UE);
        assert_eq!(mxcsr_flags(1 << 3, MXCSR_RESET, true), UE); // no FTZ: UFC without IXC is a real UE only
        assert_eq!(mxcsr_flags(1 << 3, ftz & !(1 << 11), true), UE); // UM unmasked: FTZ is ignored
        assert_eq!(mxcsr_flags(0, ftz, true), 0);
        assert_eq!(mxcsr_flags(1 << 4, ftz, true), PE);
        for mxcsr in 0..1u64 << 16 {
            for fpsr in 0..=0xffu64 {
                let (with, without) = (mxcsr_flags(fpsr, mxcsr, false), mxcsr_flags(fpsr, mxcsr, true));
                assert_eq!(without & !PE, with & !PE, "{fpsr:#x} {mxcsr:#x}");
                let want = (fpsr >> 3 & mxcsr >> 15 & mxcsr >> 11 & 1) * PE;
                assert_eq!(without, with | want, "{fpsr:#x} {mxcsr:#x}");
            }
        }
    }

    /// I5c: FTZ only flushes with the underflow exception masked; the unmasked sets in flag order, DE dropped under DAZ.
    #[test]
    fn unmasked_exceptions_and_flush_to_zero() {
        assert_eq!(fpcr(MXCSR_RESET | 1 << 15, false) & 1 << 24, 1 << 24);
        assert_eq!(fpcr((MXCSR_RESET | 1 << 15) & !(1 << 11), false) & 1 << 24, 0);
        assert_eq!(
            (
                simd_unmasked(MXCSR_RESET),
                simd_unmasked(0),
                simd_unmasked(MXCSR_DAZ),
                simd_unmasked(MXCSR_RESET & !(1 << 9))
            ),
            (0, 0x3f, 0x3d, 4)
        );
        assert_eq!(
            (
                x87_unmasked(FCW_INIT),
                x87_unmasked(0x37b),
                x87_unmasked(0x340)
            ),
            (0, 4, 0x3f)
        );
        let mut c = Cpu {
            gpr: [0; 16],
            rip: 0,
            rflags: 2,
            cr0: 0,
            cr3: 0,
            cr4: 0,
            efer: 0,
            cpl: 3,
            cr2: 0,
            cr8: 0,
            dr: DR_RESET,
            seg: flat_segments(3),
            ldtr: LDTR_RESET,
            tr: TR_RESET,
            gdtr: TABLE_RESET,
            idtr: TABLE_RESET,
            mov_ss: 0,
            xmm: [[0; 2]; 16],
            mxcsr: MXCSR_RESET,
            fcw: FCW_INIT,
            xcr0: 1,
            no_afp: 0,
            accurate_fp: 0,
            stack_traps: 0,
        };
        let masked = c.code_context();
        c.mxcsr &= !(1 << 12);
        assert_eq!(c.code_context(), masked | 32 << 18);
        c.fcw = 0x37e;
        assert_eq!(c.code_context(), masked | 32 << 18 | 1 << 24);
        assert_eq!(
            (fpsr_bits(0x3f), fpsr_bits(2), fpsr_bits(4)),
            (0x9f, 0x80, 2)
        );
    }

    /// I5c: the flags an unmasked SIMD or x87 exception leaves (SDM Vol.1 4.9.2, 8.5, 11.5.3).
    #[test]
    fn unmasked_exception_flags() {
        let (ioc, dzc, ofc, ufc, ixc, idc) = (1, 2, 4, 8, 0x10, 0x80);
        // Unmasked IE beside another element's overflow: IE only; masked pre beside an unmasked PE: all; DE under DAZ is no DE.
        assert_eq!(simd_fault_flags(ioc | ofc | ixc, 0x1f80 & !(1 << 7)), ioc);
        assert_eq!(simd_fault_flags(idc | ixc, 0x1f80 & !(1 << 12)), idc | ixc);
        assert_eq!(simd_fault_flags(idc | ofc | ixc, 0x1f80 & !(1 << 8)), idc);
        assert_eq!(
            simd_fault_flags(idc | ufc | ixc, (0x1f80 | MXCSR_DAZ) & !(1 << 8 | 1 << 11)),
            idc | ufc | ixc
        );
        // x87: a stack overflow with IE unmasked; an unmasked ZE; FST m64 with UE unmasked (an exact tiny result); FIST's invalid.
        assert_eq!(
            x87_fault_flags(1 << 8 | 1 << 9 | idc, 0x37e),
            (ioc | 0x40, Some(true))
        );
        assert_eq!(x87_fault_flags(1 << 8, 0x37e), (ioc | 0x40, Some(false)));
        assert_eq!(x87_fault_flags(dzc, 0x37b), (dzc, None));
        assert_eq!(x87_fault_flags(1 << 11, 0x36f), (ufc, Some(false)));
        assert_eq!(x87_fault_flags(ofc | ixc, 0x377), (ofc, Some(false)));
        assert_eq!(x87_fault_flags(1 << 10, 0x37e), (ioc, None));
        assert_eq!(
            (
                fsw_summary(0x20, 0x37f),
                fsw_summary(0x20, 0x35f),
                fsw_summary(0x40, 0x340)
            ),
            (0, 0x8080, 0)
        );
    }

    #[test]
    fn flags_round_trip_through_fex_registers() {
        for rflags in 0..=ARITHMETIC_FLAGS {
            if rflags & !ARITHMETIC_FLAGS != 0 {
                continue;
            }
            let (nzcv, pf, af) = native_flags(rflags | 0x202);
            assert_eq!(guest_flags(0x202, nzcv, pf, af, true), rflags | 0x202);
        }
        // C is the inverse of CF; PF from the parity of a raw result byte.
        assert_eq!(native_flags(0).0, 1 << 29);
        assert_eq!(guest_flags(0, 0, 0x03, 0x03, false) & 4, 4);
        assert_eq!(guest_flags(0, 0, 0x01, 0x01, false) & 4, 0);
        assert_eq!(guest_flags(0, 0, 0x00, 0x10, false), 0x10 | 1 << 2);
    }

    #[test]
    fn division_of_128_by_64_bits() {
        let neg = |v: i64| v as u64;
        assert_eq!(divide(false, 1, 0, 2), Some((1 << 63, 0)));
        assert_eq!(divide(false, 0, 7, 2), Some((3, 1)));
        assert_eq!(divide(false, 2, 0, 2), None); // quotient 2^64
        assert_eq!(divide(false, 0, 5, 0), None);
        assert_eq!(divide(true, neg(-1), neg(-7), 2), Some((neg(-3), neg(-1)))); // remainder takes the dividend's sign
        assert_eq!(divide(true, 0, 7, neg(-2)), Some((neg(-3), 1)));
        assert_eq!(divide(true, neg(-1), 1 << 63, neg(-1)), None); // -2^63 / -1 = 2^63
        assert_eq!(divide(true, neg(-1), 1 << 63, 1), Some((1 << 63, 0))); // -2^63 fits
        assert_eq!(divide(true, 0, 1 << 63, 1), None); // 2^63 does not
        assert_eq!(divide(true, i64::MIN as u64, 0, neg(-1)), None); // -2^127 / -1 overflows i128 too
        assert_eq!(divide(true, 0, 5, 0), None);
    }

    /// INS/OUTS write rSI/rDI/rCX at their address size: 16 bits keep 63:16, 32 bits zero-extend, 64 bits whole.
    #[test]
    fn string_registers_follow_the_address_size() {
        use system::{ADDRESS16, ADDRESS32, address_register};
        let (old, new) = (0x1234_5678_9abc_def0, 0xffff_ffff_0000_0001);
        assert_eq!(address_register(ADDRESS16, old, new), 0x1234_5678_9abc_0001);
        assert_eq!(address_register(ADDRESS32, old, new), 0x0000_0001);
        assert_eq!(address_register(system::REP, old, new), new);
        assert_eq!(address_register(system::REP | ADDRESS16, old, 0xffff), 0x1234_5678_9abc_ffff);
    }

    #[test]
    fn system_replies_are_range_checked() {
        let mov = System {
            kind: system::MOV_TO_CR,
            length: 3,
            cr: 3,
            ..System::NONE
        };
        let invlpg = System {
            kind: system::INVLPG,
            length: 7,
            base: system::RIP,
            ..System::NONE
        };
        assert!(mov.well_formed() && invlpg.well_formed());
        let ltr = System {
            kind: system::LTR,
            length: 3,
            reg: 0,
            ..System::NONE
        };
        let far = System {
            kind: system::JMP_FAR,
            length: 3,
            memory: 1,
            size: 8,
            base: 0,
            segment: SREG_GS as u32,
            ..System::NONE
        };
        let ret = System {
            kind: system::RET_FAR,
            length: 3,
            size: 4,
            disp: 0xffff,
            ..System::NONE
        };
        assert!(ltr.well_formed() && far.well_formed() && ret.well_formed());
        let outs = System {
            kind: system::OUTS,
            length: 1,
            size: 1,
            segment: 3,
            prefixes: system::REP | system::ADDRESS16,
            ..System::NONE
        };
        assert!(outs.well_formed());
        assert!(
            System {
                kind: system::IRET,
                size: 2,
                ..mov
            }
            .well_formed()
        );
        assert!(
            !System {
                disp: 0x1_0000,
                ..ret
            }
            .well_formed()
                && !System {
                    memory: 1,
                    base: 17,
                    ..ltr
                }
                .well_formed()
        );
        for bad in [
            System { kind: 31, ..mov },
            System {
                kind: system::INT,
                cr: 256,
                ..mov
            }, // no such vector
            System {
                kind: system::LGDT,
                ..mov
            }, // no memory operand
            System {
                kind: system::IRET,
                size: 1,
                ..mov
            },
            System {
                kind: system::MOV_FROM_SREG,
                size: 8,
                memory: 0,
                reg: 16,
                ..mov
            },
            System {
                kind: system::JMP_FAR,
                size: 8,
                memory: 1,
                segment: 6,
                ..mov
            }, // no such segment register
            System {
                kind: system::JMP_FAR,
                size: 8,
                memory: 1,
                prefixes: system::ADDRESS32 | system::ADDRESS16,
                ..mov
            }, // two address sizes
            System {
                kind: system::OUTS,
                length: 1,
                size: 1,
                segment: 3,
                prefixes: system::REP | system::ADDRESS32 | system::ADDRESS16,
                ..System::NONE
            }, // likewise on OUTS
            System {
                kind: system::MOV_FROM_DR,
                cr: 16,
                ..mov
            },
            System { length: 0, ..mov },
            System { length: 16, ..mov },
            System { reg: 16, ..mov },
            System { cr: 16, ..mov },
            System { lock: 2, ..mov },
            System { index: 3, ..invlpg }, // RIP-relative has no index
            System { base: 17, ..invlpg },
            System {
                scale: 4,
                base: 0,
                ..invlpg
            },
        ] {
            assert!(!bad.well_formed(), "{bad:?}");
        }
    }

    #[test]
    fn only_four_level_long_mode_has_walk_controls() {
        let cpu = Cpu {
            gpr: [0; 16],
            rip: 0,
            rflags: 0x202,
            cr0: CR0_PE | CR0_PG | CR0_WP,
            cr3: 0x1000,
            cr4: CR4_PAE,
            efer: EFER_LME | EFER_LMA | EFER_NXE,
            cpl: 3,
            cr2: 0,
            cr8: 0,
            dr: DR_RESET,
            seg: flat_segments(3),
            ldtr: LDTR_RESET,
            tr: TR_RESET,
            gdtr: TABLE_RESET,
            idtr: TABLE_RESET,
            mov_ss: 0,
            xmm: [[0; 2]; 16],
            mxcsr: MXCSR_RESET,
            fcw: FCW_INIT,
            xcr0: crate::cpu_profile::XCR0_RESET,
            no_afp: 0,
            accurate_fp: 0,
            stack_traps: 0,
        };
        let c = cpu.paging().unwrap();
        assert_eq!((c.cr3, c.cpl, c.wp, c.nxe, c.smep), (0x1000, 3, 1, 1, 0));
        // The driver's flat segments (QEMU stub's selectors) and a descriptor's hidden part.
        assert_eq!(
            flat_segments(0)[SREG_CS],
            Segment {
                selector: 0x08,
                attributes: 0xa09b,
                limit: 0xffff_ffff,
                base: 0
            }
        );
        assert_eq!(
            flat_segments(3)[SREG_SS],
            Segment {
                selector: 0x1b,
                attributes: 0xc0f3,
                limit: 0xffff_ffff,
                base: 0
            }
        );
        assert_eq!(flat_segments(3)[SREG_DS], Segment::NULL);
        assert_eq!(
            Segment::loaded(0x50, 0x12cf_9334_5678_0067),
            Segment {
                selector: 0x50,
                attributes: 0xc093,
                limit: 0xf006_7fff,
                base: 0x1234_5678
            }
        );
        assert_eq!(Segment::loaded(0x70, 0x0000_8900_0000_0067).limit, 0x67); // byte-granular
        for bad in [
            Cpu { cr0: CR0_PE, ..cpu },
            Cpu { cr4: 0, ..cpu },
            Cpu {
                cr4: CR4_PAE | CR4_LA57,
                ..cpu
            },
            Cpu {
                efer: EFER_LME,
                ..cpu
            },
            Cpu { cpl: 1, ..cpu },
            Cpu {
                cr3: 0x1000 | 1 << 40,
                ..cpu
            },
        ] {
            assert_eq!(bad.paging(), None);
        }
        // Ignored CR3 bits stay in CR3 (and in the code context) but not in the walk's root.
        // M2: PWT/PCD (4:3) too: they select the PML4 read's PAT entry, and tables are read from coherent RAM.
        assert_eq!(Cpu { cr3: 0x1fff, ..cpu }.paging().unwrap().cr3, 0x1000);
        // AM or AC alone, or both at CPL 0, check nothing; both at CPL 3 run with alignment checking (X2).
        for fine in [
            Cpu {
                cr0: cpu.cr0 | CR0_AM,
                rflags: cpu.rflags | RFLAGS_AC,
                ..cpu
            },
            Cpu {
                cr0: cpu.cr0 | CR0_AM,
                ..cpu
            },
            Cpu {
                rflags: cpu.rflags | RFLAGS_AC,
                ..cpu
            },
            Cpu {
                cr0: cpu.cr0 | CR0_AM,
                rflags: cpu.rflags | RFLAGS_AC,
                cpl: 0,
                ..cpu
            },
        ] {
            assert!(fine.paging().is_some());
        }
    }

    /// PCID stage 1: MOV to CR3's reserved bits and no-flush bit (SDM Vol.2B MOV CR, Vol.3A 5.5.2, 5.10.4.1) and
    /// MOV to CR4's PCIDE rule (5.10.1).
    #[test]
    fn pcid_control_register_rules() {
        use super::{CR3_NOFLUSH, CR4_PAE, CR4_PCIDE, EFER_LMA, EFER_LME, cr3_write, cr4_write_ok, current_pcid};
        let (pae, pcide) = (CR4_PAE, CR4_PAE | CR4_PCIDE);
        // PCIDE = 0: bit 63 reserved, bits 11:0 ignored and kept, bits 62:40 reserved.
        assert_eq!(cr3_write(pae, 0x1018), Some((0x1018, false)));
        assert_eq!(cr3_write(pae, 0x1000 | CR3_NOFLUSH), None);
        assert_eq!(cr3_write(pae, 0x1000 | 1 << 40), None);
        assert_eq!(cr3_write(pae, 0xff_ffff_f000), Some((0xff_ffff_f000, false)));
        // PCIDE = 1: bit 63 the no-flush bit, never stored; bits 62:40 still reserved; bits 11:0 the PCID.
        assert_eq!(cr3_write(pcide, 0x1005 | CR3_NOFLUSH), Some((0x1005, true)));
        assert_eq!(cr3_write(pcide, 0x1fff), Some((0x1fff, false)));
        assert_eq!(cr3_write(pcide, 0x1000 | CR3_NOFLUSH | 1 << 62), None);
        assert_eq!(cr3_write(pcide, 0x1000 | 1 << 61), None);
        assert_eq!((current_pcid(0x1005, pcide), current_pcid(0x1005, pae)), (5, 0));
        let lma = EFER_LME | EFER_LMA;
        assert!(cr4_write_ok(0x1000, pae, lma, pcide));
        assert!(!cr4_write_ok(0x1001, pae, lma, pcide)); // CR3[11:0] != 0
        assert!(!cr4_write_ok(0x1000, pae, EFER_LME, pcide)); // LMA = 0
        assert!(cr4_write_ok(0x1001, pcide, lma, pcide)); // no 0 to 1 change
        assert!(cr4_write_ok(0x1001, pcide, lma, pae)); // cleared
        assert!(!cr4_write_ok(0x1000, pcide, lma, CR4_PCIDE)); // PAE cleared in IA-32e mode
    }

    /// M2 task 1: the code mode comes from CS.L and CS.D alone (paging does not depend on it), and is the code
    /// identity's field in bits 4:2, 64-bit's value the bit 2 every identity had before.
    #[test]
    fn code_mode_from_cs_l_and_d() {
        // SAFETY: `Cpu` is plain integers.
        let mut cpu: Cpu = unsafe { core::mem::zeroed() };
        (cpu.cr0, cpu.cr3, cpu.cr4, cpu.efer, cpu.cpl) =
            (CR0_PE | CR0_PG, 0x1000, CR4_PAE, EFER_LME | EFER_LMA, 3);
        cpu.seg = flat_segments(3);
        let with_cs = |attributes: u16| {
            let mut c = cpu;
            c.seg[SREG_CS].attributes = attributes;
            c
        };
        for (attributes, mode) in [
            (0xa0fb, Some(CodeMode::Bits64)),   // L = 1, D = 0
            (0xc0fb, Some(CodeMode::Compat32)), // L = 0, D = 1
            (0x00fb, Some(CodeMode::Compat16)), // L = 0, D = 0
            (0xe0fb, None),                     // L = D = 1: reserved
        ] {
            let c = with_cs(attributes);
            assert_eq!(c.code_mode(), mode, "{attributes:#x}");
            assert_eq!(c.paging(), cpu.paging(), "{attributes:#x}");
            assert_eq!(c.code_context() >> 2 & 7, mode.map_or(0, |m| m as u64));
            // (Bits 5 to 8: the null FS, GS, DS and ES of `flat_segments`, in 32-bit code only.)
            let null = if mode == Some(CodeMode::Compat32) { 15 << 5 } else { 0 };
            assert_eq!(c.code_context() & !(7 << 2), cpu.code_context() & !(7 << 2) | null);
        }
        assert_eq!(cpu.code_context() & 0x1ff, 3 | 1 << 2); // CPL 3, 64-bit: unchanged by the field
    }

    /// M2 Part 2: the interpreted modes from CR0.PE, EFER.LMA, CS.L, CS.D and the CPL; the CPL matters only in IA-32e mode
    /// and CS.L only there.
    #[test]
    fn interpreted_mode_from_pe_lma_cs_and_cpl() {
        use InterpretedMode::*;
        // SAFETY: `Cpu` is plain integers.
        let zero: Cpu = unsafe { core::mem::zeroed() };
        let state = |cr0: u64, efer: u64, attributes: u16, cpl: u64| {
            let mut c = zero;
            (c.cr0, c.cr3, c.cr4, c.efer, c.cpl) = (cr0, 0x1000, CR4_PAE, efer, cpl);
            c.seg[SREG_CS].attributes = attributes;
            c
        };
        let (long, lma) = (CR0_PE | CR0_PG, EFER_LME | EFER_LMA);
        for (cr0, efer, attributes, cpl, want) in [
            // Real mode: whatever the hidden CS holds (the reset CS is a 16-bit data-like segment, 0x93).
            (0x6000_0010, 0, 0x0093, 0, Some(Real)),
            (0, 0, 0xc09b, 0, Some(Real)),
            (0, EFER_LME, 0x209b, 0, Some(Real)),
            // Protected mode, paging off or legacy/PAE paging: CS.D alone (L ignored), any CPL.
            (CR0_PE, 0, 0x009b, 0, Some(Protected16)),
            (CR0_PE, 0, 0x209b, 0, Some(Protected16)),
            (CR0_PE, 0, 0xc09b, 0, Some(Protected32)),
            (CR0_PE, 0, 0xe09b, 0, Some(Protected32)),
            (CR0_PE, 0, 0xc0fb, 3, Some(Protected32)),
            (long, 0, 0xc09b, 0, Some(Protected32)),
            (CR0_PE, EFER_LME, 0xc09b, 0, Some(Protected32)),
            // IA-32e mode: compatibility mode at CPL 0 only.
            (long, lma, 0x009b, 0, Some(Compat16)),
            (long, lma, 0xc09b, 0, Some(Compat32)),
            (long, lma, 0xa09b, 0, None), // 64-bit code
            (long, lma, 0xe09b, 0, None), // L = D = 1: reserved
            (long, lma, 0xc0fb, 3, None), // 32-bit user code: translated
            (long, lma, 0x00fb, 3, None),
            (long, lma, 0xa0fb, 3, None),
            (long, lma, 0xc0bb, 1, None), // CPL 1 and 2: neither
            (long, lma, 0xc0db, 2, None),
        ] {
            let c = state(cr0, efer, attributes, cpl);
            assert_eq!(c.interpreted_mode(), want, "{cr0:#x} {efer:#x} {attributes:#x} CPL {cpl}");
        }
    }

    /// M2 Part 2: no code context reaches bit 34 (so none has [`INTERPRETED_CONTEXT`]): every field at its widest.
    #[test]
    fn code_contexts_leave_the_interpreted_bit_clear() {
        // SAFETY: `Cpu` is plain integers.
        let mut c: Cpu = unsafe { core::mem::zeroed() };
        (c.cpl, c.cr0, c.cr4, c.xcr0) = (3, CR0_EM | CR0_TS | CR0_MP | CR0_AM, CR4_OSFXSR | CR4_OSXSAVE | CR4_TSD, 7);
        (c.rflags, c.dr[5], c.stack_traps) = (RFLAGS_AC, 0xff | 0x3 << 16, STACK_TRAP_LIMIT);
        for (fcw, mxcsr, no_afp, accurate) in [(0, 0, 0, 1), (0xc00, MXCSR_DAZ | 1 << 15, 1, 1), (0x37f, MXCSR_RESET, 1, 0)] {
            (c.fcw, c.mxcsr, c.no_afp, c.accurate_fp) = (fcw, mxcsr, no_afp, accurate);
            for attributes in [0x00fb, 0xa0fb, 0xc0fb, 0xe0fb] {
                c.seg[SREG_CS].attributes = attributes;
                assert_eq!(c.code_context() >> CODE_CONTEXT_BITS, 0, "{c:x?}");
            }
        }
        let mut tsd: Cpu = unsafe { core::mem::zeroed() };
        tsd.seg[SREG_CS].attributes = 0xa0fb;
        tsd.cpl = 3;
        let base = tsd.code_context();
        tsd.cr4 = CR4_TSD;
        assert_eq!(tsd.code_context(), base | (1 << 36));
        tsd.cpl = 0;
        let cpl0 = tsd.code_context();
        tsd.cr4 = 0;
        assert_eq!(tsd.code_context(), cpl0);
        for mode in [InterpretedMode::Real, InterpretedMode::Compat32] {
            assert_ne!(interpreted_context(mode, 0) & INTERPRETED_CONTEXT, 0);
        }
    }

    /// M2 Part 2: an interpreter record's key tells the modes, the CPL and the code segment's D bit apart (real mode with a
    /// 32-bit CS decodes as 32-bit code), and is no code context and never `cache::NO_CONTEXT`.
    #[test]
    fn interpreted_keys_hold_mode_cpl_and_cs_d() {
        // SAFETY: `Cpu` is plain integers.
        let mut c: Cpu = unsafe { core::mem::zeroed() };
        c.seg[SREG_CS].attributes = 0x9b;
        let real16 = interpreted_key(&c).unwrap();
        c.seg[SREG_CS].attributes = 0x409b;
        let real32 = interpreted_key(&c).unwrap();
        c.cr0 = CR0_PE;
        let p32 = interpreted_key(&c).unwrap();
        c.cpl = 3;
        let p32_cpl3 = interpreted_key(&c).unwrap();
        (c.cr0, c.efer, c.cr4, c.cpl, c.seg[SREG_CS].attributes) = (CR0_PE | CR0_PG, EFER_LME | EFER_LMA, CR4_PAE, 0, 0xc09b);
        let c32 = interpreted_key(&c).unwrap();
        let keys = [real16, real32, p32, p32_cpl3, c32];
        for (i, k) in keys.iter().enumerate() {
            assert!(k & INTERPRETED_CONTEXT != 0 && *k != cache::NO_CONTEXT, "{k:#x}");
            assert!(keys[i + 1..].iter().all(|o| o != k), "{keys:x?}");
        }
        c.seg[SREG_CS].attributes = 0xa09b; // 64-bit code: translated
        assert_eq!(interpreted_key(&c), None);
    }

    /// M2 Part 2: the interpretable predicate (EFER.LMA = 0, or CPL 0 with CS.L = 0), and that no interpretable state is
    /// one of the two the resident's `controls` returns for (64-bit code, or compatibility-mode code at CPL 3, with 4-level
    /// paging): every state reaching its halting arms is either interpreted or still a halt, none is both.
    #[test]
    fn interpretable_states_are_never_translated_ones() {
        // SAFETY: `Cpu` is plain integers.
        let zero: Cpu = unsafe { core::mem::zeroed() };
        let mut interpretable = 0;
        for cr0 in [0, CR0_PE, CR0_PE | CR0_PG, CR0_PG] {
            for efer in [0, EFER_LME, EFER_LME | EFER_LMA, EFER_LMA] {
                for cr4 in [0, CR4_PAE, CR4_PAE | CR4_SMAP] {
                    for lmd in 0..4u16 {
                        for cpl in 0..4 {
                            let mut c = zero;
                            (c.cr0, c.cr3, c.cr4, c.efer, c.cpl) = (cr0, 0x1000, cr4, efer, cpl);
                            c.seg[SREG_CS].attributes = 0x9b | lmd << 13;
                            let mode = c.interpreted_mode();
                            let predicate = efer & EFER_LMA == 0 || (cpl == 0 && lmd & 1 == 0);
                            assert_eq!(mode.is_some(), predicate, "{c:x?}");
                            let translated = match (c.paging(), c.code_mode()) {
                                (Some(_), Some(CodeMode::Bits64)) => true,
                                (Some(p), Some(_)) => p.cpl == 3,
                                _ => false,
                            };
                            assert!(!(translated && mode.is_some()), "{c:x?}");
                            interpretable += usize::from(mode.is_some());
                        }
                    }
                }
            }
        }
        assert_eq!(interpretable, 4 * 2 * 3 * 4 * 4 + 4 * 2 * 3 * 2);
    }

    /// M2 task 3a: 32-bit code runs at CPL 3 only with flat CS/SS/DS/ES (else the selector the deviation's #GP names);
    /// a null FS or GS is a code identity bit there, and FS and GS may have any base.
    #[test]
    fn compat_segments_that_run() {
        // SAFETY: `Cpu` is plain integers.
        let mut cpu: Cpu = unsafe { core::mem::zeroed() };
        (cpu.cr0, cpu.cr4, cpu.efer, cpu.cpl) = (CR0_PE | CR0_PG, CR4_PAE, EFER_LME | EFER_LMA, 3);
        let data = Segment::loaded(0x2b, 0x00cf_f300_0000_ffff);
        cpu.seg = [data; 6];
        cpu.seg[SREG_CS] = Segment::loaded(0x23, 0x00cf_fb00_0000_ffff);
        assert_eq!((cpu.code_mode(), cpu.compat_refused()), (Some(CodeMode::Compat32), None));
        assert_eq!(cpu.code_context() & 0x1ff, 3 | 2 << 2);
        let with = |sreg: usize, selector: u16, raw: u64| {
            let mut c = cpu;
            c.seg[sreg] = Segment::loaded(selector, raw);
            c
        };
        for (sreg, raw) in [
            (SREG_CS, 0x000f_fb00_0000_ffffu64), // 16-bit code
            (SREG_CS, 0x00cf_fb00_0010_ffff),    // a base
            (SREG_CS, 0x004f_fb00_0000_ffff),    // a 1 MiB limit
            (SREG_SS, 0x008f_f300_0000_ffff),    // a 16-bit stack (B = 0)
            (SREG_SS, 0x01cf_f300_0000_ffff),    // a base
            (SREG_DS, 0x00cf_f100_0000_ffff),    // read-only
            (SREG_DS, 0x00cf_f700_0000_ffff),    // expand-down
            (SREG_ES, 0x00cf_fb00_0000_ffff),    // code
        ] {
            assert_eq!(with(sreg, 0x53, raw).compat_refused(), Some(0x53), "{sreg} {raw:#x}");
        }
        // Null FS, GS, DS and ES run and are identity bits 5 to 8 (a null DS as an outer return leaves a DPL 0 one: its
        // base and limit stay); a base in FS or GS is fine. 64-bit code ignores all of it.
        let mut null = cpu;
        null.seg[SREG_FS] = Segment::NULL;
        assert_eq!((null.compat_refused(), null.code_context() >> 5 & 15), (None, 1));
        null.seg[SREG_GS] = Segment { base: 0x1000, ..Segment::NULL };
        assert_eq!(null.code_context() >> 5 & 15, 3);
        (null.seg[SREG_DS].selector, null.seg[SREG_DS].attributes) = (0, 0);
        assert_eq!((null.compat_refused(), null.code_context() >> 5 & 15), (None, 7));
        null.seg[SREG_ES] = Segment::NULL;
        assert_eq!((null.compat_refused(), null.code_context() >> 5 & 15), (None, 15));
        let based = with(SREG_GS, 0x53, 0x12cf_f300_0000_ffff);
        assert_eq!((based.compat_refused(), based.code_context() >> 5 & 15), (None, 0));
        let mut long = with(SREG_DS, 0x53, 0x12cf_f300_0000_ffff);
        (long.seg[SREG_CS], long.seg[SREG_FS], long.seg[SREG_ES]) = (flat_segments(3)[SREG_CS], Segment::NULL, Segment::NULL);
        assert_eq!((long.compat_refused(), long.code_context() & 0x1ff), (None, 3 | 1 << 2));
        // At CPL 0 nothing is refused here: compatibility-mode code there is the resident's stop.
        let mut kernel = with(SREG_CS, 0x53, 0x000f_fb00_0000_ffff);
        kernel.cpl = 0;
        assert_eq!(kernel.compat_refused(), None);
    }

    /// M2 task 1: a segment load keeps the descriptor's base and limit for every register (the resident stores
    /// `Segment::loaded` whole; FS.base and GS.base are those segments' `base`, with no second copy in [`Cpu`]).
    #[test]
    fn top_run_test_is_whole() {
        // M2 task 4: `ldrb w0, [x28, #X87_RUN]; cbnz w0, E` begins the top test only with the run's end at E and a `b` after
        // it; the same two words begin the start of a run in x87 code (the branch then goes over the start's words).
        let code = |end: bool| {
            move |o: u64| match o {
                4 => 0x3940_0380 | frame::X87_RUN << 10,
                8 => 0x3500_0000 | (0x40 - 8) / 4 << 5,
                0x40..=0x60 if end => RUN_END[((o - 0x40) / 4) as usize],
                0x64 if end => 0x1400_0000 | ((0xc_u32.wrapping_sub(0x64)) / 4) & 0x3ff_ffff,
                _ => 0xaa00_03e0,
            }
        };
        assert_eq!(run_test_end(code(true), 0x80), Some(0x40));
        assert_eq!(run_test_info(code(true), 0x80), Some((0x40, 0x64)));
        assert_eq!(run_test_end(code(false), 0x80), None);
        assert_eq!(run_test_end(code(true), 0x64), None); // (the return would lie past the code)
        assert_eq!(run_test_end(|o| if o == 4 { 0xaa00_03e0 } else { code(true)(o) }, 0x80), None);

        // RUN_END_TRAP variant (6 words + return b).
        let trap_code = |end: bool| {
            move |o: u64| match o {
                4 => 0x3940_0380 | frame::X87_RUN << 10,
                8 => 0x3500_0000 | (0x40 - 8) / 4 << 5,
                0x40..=0x54 if end => RUN_END_TRAP[((o - 0x40) / 4) as usize],
                0x58 if end => run_return_word_at(0x58),
                _ => 0xaa00_03e0,
            }
        };
        assert_eq!(run_test_info(trap_code(true), 0x80), Some((0x40, 0x58)));
        assert_eq!(run_test_end(trap_code(true), 0x80), Some(0x40));
        assert_eq!(run_test_info(trap_code(false), 0x80), None);
        assert_eq!(run_test_info(trap_code(true), 0x58), None);
    }

    #[test]
    fn trap_flags_helpers_encode_clear_sticky_traps() {
        let mut c: Cpu = unsafe { core::mem::zeroed() };
        c.cr0 = CR0_PE | CR0_PG;
        c.efer = EFER_LME | EFER_LMA;
        c.cr4 = CR4_PAE;
        c.seg[SREG_CS].attributes = 0xc0fb;
        c.no_afp = 1;
        c.fcw = FCW_INIT;
        c.mxcsr = MXCSR_RESET;
        assert!(trap_flags_mode(&c));
        assert_eq!(x87_fpcr_trap(FCW_INIT, 0), 0x1f00);
        assert_eq!(x87_fpcr_trap(FCW_INIT | (1 << 10), 0x11), (2 << 22) | 0x0e00);
        assert_eq!(sse_fpcr_trap(MXCSR_RESET), 0x1f00);
        assert_eq!(sse_fpcr_trap(MXCSR_RESET | 0x21 | (2 << 13)), (1 << 22) | 0x0e00);
        c.accurate_fp = 1;
        assert!(!trap_flags_mode(&c));
        c.accurate_fp = 0;
        c.mxcsr |= MXCSR_DAZ;
        assert!(!trap_flags_mode(&c));
        c.mxcsr = MXCSR_RESET;
        c.seg[SREG_CS].attributes = 0xa0fb; // 64-bit
        assert!(!trap_flags_mode(&c));
    }

    #[test]
    fn sse_pe_set_tracks_pm_pe_and_trap_flags_mode() {
        let mut c: Cpu = unsafe { core::mem::zeroed() };
        c.cr0 = CR0_PE | CR0_PG;
        c.efer = EFER_LME | EFER_LMA;
        c.cr4 = CR4_PAE;
        c.seg[SREG_CS].attributes = 0xa0fb; // 64-bit
        c.fcw = FCW_INIT;
        c.mxcsr = MXCSR_RESET;
        assert!(!sse_pe_set(&c));
        assert_eq!(c.code_context() >> 37, 0);
        // Setting sticky PE (bit 5) with PM (bit 12) set enables sse_pe_set and bit 37.
        c.mxcsr = MXCSR_RESET | (1 << 5);
        assert!(sse_pe_set(&c));
        assert_eq!(c.code_context() >> 37, 1);
        // Unmasking PM (clearing bit 12) disables sse_pe_set.
        c.mxcsr = (MXCSR_RESET | (1 << 5)) & !(1 << 12);
        assert!(!sse_pe_set(&c));
        assert_eq!(c.code_context() >> 37, 0);
        // Accurate mode without AFP still allows sse_pe_set (FPCR.IXE == 0).
        c.no_afp = 1;
        c.accurate_fp = 1;
        c.mxcsr = MXCSR_RESET | (1 << 5);
        assert!(sse_pe_set(&c));
        assert_eq!(c.code_context() >> 37, 1);
        // 32-bit trap_flags_mode disables sse_pe_set.
        c.accurate_fp = 0;
        c.seg[SREG_CS].attributes = 0xc0fb; // Compat32
        assert!(trap_flags_mode(&c));
        assert!(!sse_pe_set(&c));
        assert_eq!(c.code_context() >> 37, 0);
    }

    #[test]
    fn low_cr3_classifier_warmup_transitions_and_overrides() {
        const HZ: u64 = 24_000_000;
        const W: u64 = HZ / cache::LOW_CR3_WINDOW_DIV;
        assert_eq!(W, 4_800_000);

        let mut lc = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        // Loads 1..7 never activate even if widely spaced (`0` timestamp sentinel safe).
        let mut total = 0u64;
        for i in 0..(cache::LOW_CR3_WARMUP - 1) {
            total += 1;
            assert!(!lc.on_cr3_load(|| i * 10 * W, total, false, true));
            assert_eq!(lc.evaluate(|| i * 10 * W, total, false, true), (false, false));
        }
        // Load 8 spaced far past 2*W activates cleanly and reports 0 -> 1 entry.
        total += 1;
        let t_base = cache::LOW_CR3_WARMUP * 10 * W;
        assert!(lc.on_cr3_load(|| t_base, total, false, true));
        assert_eq!(lc.evaluate(|| t_base, total, false, true), (true, false));

        // Burst of 8 loads in < 1 ms suppresses activation during warmup and stays inactive.
        let mut burst = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        for i in 0..cache::LOW_CR3_WARMUP {
            assert!(!burst.on_cr3_load(|| 1_000 + i * 100, i + 1, false, true));
        }
        assert_eq!(
            burst.evaluate(|| 1_000 + cache::LOW_CR3_WARMUP * 100, cache::LOW_CR3_WARMUP, false, true),
            (false, false)
        );

        // Quiet period decays across W and activates once weighted_num <= ENTER_MAX * W (3 * W).
        // At 1*W + W/2, prev=8 has weight 8 * 0.5 = 4 > 3.
        let t_still_high = 1_000 + W + W / 2;
        assert_eq!(burst.evaluate(|| t_still_high, cache::LOW_CR3_WARMUP, false, true), (false, false));
        // At 1*W + (W - W/16), prev=8 has weight 8 / 16 = 0.5 <= 3.
        let t_decayed = 1_000 + W + (W - W / 16);
        assert_eq!(burst.evaluate(|| t_decayed, cache::LOW_CR3_WARMUP, false, true), (true, true));
        assert_eq!(burst.evaluate(|| t_decayed, cache::LOW_CR3_WARMUP, false, true), (true, false));

        // Exact rational boundary (no integer-floor distortion):
        // prev=3, cur=0 at dt = 0 -> 3*W <= 3*W enters; prev=3, cur=1 at dt = 0.5*W -> 2.5*W <= 3*W enters;
        // prev=3, cur=1 at dt = 0.25*W -> 3.25*W > 3*W does not enter.
        let mut eq_lc = cache::LowCr3 {
            cntfrq_el0: HZ,
            win_start: 10 * W,
            win_cur: 0,
            win_prev: 3,
            active: 0,
            initialized: 1,
        };
        assert_eq!(eq_lc.evaluate(|| 10 * W, cache::LOW_CR3_WARMUP, false, true), (true, true));

        let mut exact_lc = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        assert!(!exact_lc.on_cr3_load(|| 0, cache::LOW_CR3_WARMUP, false, false)); // deferred by can_enter=false
        exact_lc.win_cur = 1;
        exact_lc.win_prev = 3;
        exact_lc.win_start = 10 * W;
        assert_eq!(exact_lc.evaluate(|| 10 * W + W / 4, cache::LOW_CR3_WARMUP, false, true), (false, false));
        assert_eq!(exact_lc.evaluate(|| 10 * W + W / 2, cache::LOW_CR3_WARMUP, false, true), (true, true));

        // Deferral when can_enter=false (`armed != 0`): active stays 0 until can_enter=true.
        let mut armed_lc = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        assert!(!armed_lc.on_cr3_load(|| 100, cache::LOW_CR3_WARMUP, false, false));
        assert_eq!(armed_lc.evaluate(|| 100, cache::LOW_CR3_WARMUP, false, false), (false, false));
        assert_eq!(armed_lc.evaluate(|| 100, cache::LOW_CR3_WARMUP, false, true), (true, true));

        // Hysteresis: active stays true for 9 loads in W (< 10), demotes on 10th (>= EXIT_MIN).
        let t0 = t_decayed + 2 * W;
        assert_eq!(burst.evaluate(|| t0, cache::LOW_CR3_WARMUP, false, true), (true, false));
        for k in 1..=9u64 {
            assert!(!burst.on_cr3_load(|| t0 + k * 100, cache::LOW_CR3_WARMUP + k, false, true));
            assert_eq!(burst.evaluate(|| t0 + k * 100, cache::LOW_CR3_WARMUP + k, false, true), (true, false));
        }
        assert!(!burst.on_cr3_load(|| t0 + 1_000, cache::LOW_CR3_WARMUP + 10, false, true));
        assert_eq!(burst.evaluate(|| t0 + 1_000, cache::LOW_CR3_WARMUP + 10, false, true), (false, false));

        // Cap at 1024 prevents u64 overflow even for huge burst counts.
        let mut cap_lc = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        for i in 0..2048u64 {
            assert!(!cap_lc.on_cr3_load(|| 5_000 + i, i + 1, false, true));
        }
        assert_eq!(cap_lc.win_cur, 1024);
        assert_eq!(cap_lc.evaluate(|| 5_000 + 2048 + W, 2048, false, true), (false, false));

        // 2*W silence re-activates with zero CR3 loads; timestamp regression resets safely.
        let t_quiet = t0 + 1_000 + 2 * W;
        assert_eq!(burst.evaluate(|| t_quiet, cache::LOW_CR3_WARMUP + 10, false, true), (true, true));
        assert_eq!(burst.evaluate(|| t_quiet - 10, cache::LOW_CR3_WARMUP + 10, false, true), (true, false));

        // Disabled flag clears active and skips the clock closure.
        assert_eq!(
            burst.evaluate(
                || panic!("timer read when disabled"),
                cache::LOW_CR3_WARMUP + 10,
                true,
                true,
            ),
            (false, false)
        );
        assert!(!burst.on_cr3_load(
            || panic!("timer read when disabled"),
            cache::LOW_CR3_WARMUP + 11,
            true,
            true,
        ));
        assert_eq!(burst.active, 0);

        // Pause shifts win_start across HLT sleep so idle gaps do not falsely enter low_cr3 on wakeup.
        let mut idle = cache::LowCr3 { cntfrq_el0: HZ, ..Default::default() };
        for i in 0..cache::LOW_CR3_WARMUP {
            assert!(!idle.on_cr3_load(|| 1_000 + i * 100, i + 1, false, false));
        }
        let before_sleep = 1_000 + cache::LOW_CR3_WARMUP * 100;
        let sleep = 10 * W;
        idle.pause(sleep);
        assert_eq!(
            idle.evaluate(|| before_sleep + sleep, cache::LOW_CR3_WARMUP, false, true),
            (false, false)
        );
        // Active execution without CR3 loads still enters low_cr3 after 2*W past wakeup.
        assert_eq!(
            idle.evaluate(|| before_sleep + sleep + 2 * W, cache::LOW_CR3_WARMUP, false, true),
            (true, true)
        );

        // Uninitialized frequency disables safely.
        let mut zero_hz = cache::LowCr3::default();
        assert!(!zero_hz.on_cr3_load(|| 100, 64, false, true));
        assert_eq!(zero_hz.evaluate(|| 100, 64, false, true), (false, false));
    }

    #[test]
    fn loaded_segments_keep_base_and_limit() {
        // Code (L = 0, D = 1, G = 1) at 0x8040_2010, limit 0xbbcde pages; data (G = 0) at 0xff00_0001, limit 0x1234.
        let code = Segment::loaded(0x23, 0x80cb_fa40_2010_bcde);
        assert_eq!(
            (code.attributes, code.limit, code.base),
            (0xc0fa, 0xbbcd_efff, 0x8040_2010)
        );
        let data = Segment::loaded(0x2b, 0xff00_f300_0001_1234);
        assert_eq!(
            (data.attributes, data.limit, data.base),
            (0x00f3, 0x1234, 0xff00_0001)
        );
    }

    /// Live device memory: a reader racing the writer finds each offset as some publication had it, never a mix of two, in a
    /// table that grows, shrinks and shifts by whole entries.
    #[test]
    fn a_live_table_reader_never_sees_a_torn_entry() {
        extern crate std;
        use cache::{LiveRegion, LiveRegions, MAX_LIVE};
        use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let table: std::boxed::Box<LiveRegions> = unsafe { std::boxed::Box::new_zeroed().assume_init() };
        // Entry k of generation g: at k * 16 KiB, 4 KiB long, its place in the pool naming both.
        let region = |g: u64, k: u64| LiveRegion { offset: k << 14, len: 4096, pool: g << 32 | k << 14 };
        table.publish(0, (0..MAX_LIVE as u64).map(|k| region(0, k)).collect::<std::vec::Vec<_>>().into_iter());
        let done = AtomicBool::new(false);
        std::thread::scope(|t| {
            for start in 0..3u64 {
                let (table, done) = (&table, &done);
                t.spawn(move || {
                    let (mut k, mut seen) = (start, 0u64);
                    while !done.load(Relaxed) || seen == 0 {
                        // Entry 2 is in every publication, in slot 2 or 1: never missed.
                        assert!(table.find((2 << 14) + 8).is_some_and(|r| r.offset == 2 << 14));
                        k = (k * 5 + 1) % MAX_LIVE as u64;
                        assert_eq!(table.find((k << 14) + 4096), None, "past the entry's end");
                        if let Some(r) = table.find((k << 14) + 8) {
                            assert_eq!((r.offset, r.len, r.pool & 0xffff_ffff), (k << 14, 4096, k << 14));
                            seen += 1;
                        }
                    }
                });
            }
            for g in 1..4000u64 {
                // All of them, then a tail cut, then every second one (each entry moves to another slot).
                table.publish(0, (0..MAX_LIVE as u64).map(|k| region(g, k)).collect::<std::vec::Vec<_>>().into_iter());
                table.publish(3 + (g % 1021) as usize, core::iter::empty());
                table.publish(0, (0..512).map(|k| region(g, 2 * k)).collect::<std::vec::Vec<_>>().into_iter());
            }
            done.store(true, Relaxed);
        });
        assert_eq!(table.find(1 << 14), None);
        assert_eq!(table.find(2 << 14), Some(region(3999, 2)));
    }

    #[test]
    fn global_area_split_gen_and_io_test_layout() {
        assert_eq!(MODE, 83);
        assert_eq!(cache::REGION, 1 << 29);
        assert_eq!(core::mem::offset_of!(cache::Block, span_lo), core::mem::offset_of!(cache::Block, spec) + 4);
        assert_eq!(core::mem::offset_of!(cache::Block, region_stops), core::mem::offset_of!(cache::Block, spec) + 6);
        assert_eq!(State::new(0, crate::power_on::reset()).region_request, 0);
        assert_eq!(cache::store::PROMOTION_INTERVAL_US_DEFAULT, 10_000);
        assert_eq!(cache::store::PROMOTION_WARM_THRESHOLD_DEFAULT, 4);
        assert_eq!(cache::store::PROMOTION_HOT_THRESHOLD_DEFAULT, 12);
        assert_eq!(cache::store::PROMOTION_FALLBACK_SAMPLES_DEFAULT, 2);
        assert_eq!(cache::store::PROMOTION_REGION_THRESHOLD_DEFAULT, 20);
        assert_eq!(core::mem::size_of::<cache::store::HotPageEntry>(), 32);
        assert_eq!(core::mem::align_of::<cache::store::HotPageEntry>(), 32);
        assert_eq!(cache::store::HOT_PAGE_SETS * cache::store::HOT_PAGE_WAYS, cache::store::HOT_PAGES);
        assert_eq!(cache::store::HOT_PAGE_SET_LOCK_WORDS * 64, cache::store::HOT_PAGE_SETS);
        assert_eq!(cache::store::hot_page_slot(0x1234_5000) % cache::store::HOT_PAGE_WAYS, 0);
        let packed_region = cache::store::hot_page_pack(
            0x1234_5679,
            cache::store::HOT_PAGE_STATE_REGION,
            99,
            0x1abc,
        );
        assert_ne!(packed_region, cache::store::HOT_PAGE_LOCKED);
        assert_eq!(cache::store::hot_page_state(packed_region), cache::store::HOT_PAGE_STATE_REGION);
        assert_eq!(cache::store::hot_page_gen(packed_region), 0x1234_5679);
        assert_eq!(cache::store::hot_page_samples(packed_region), 99);
        assert_eq!(cache::store::hot_page_ver(packed_region), 0x1abc);
        // Promotion shared store lies aligned after `limits_at(MAX_VCPUS)` and fits within the header block.
        assert!(cache::store::PROMOTION_OFFSET >= cache::store::limits_at(cache::MAX_VCPUS));
        assert_eq!(cache::store::PROMOTION_OFFSET % 64, 0);
        assert!(
            cache::store::PROMOTION_OFFSET + core::mem::size_of::<cache::store::PromotionStore>() as u64
                <= cache::BLOCK as u64
        );
        // U7: one filter bit a 2 MiB region, whatever the address inside it (an INVLPG of any page of a large leaf).
        assert_eq!(cache::sys_region_bit(0xffff_ffff_8120_0000), cache::sys_region_bit(0xffff_ffff_813f_ffff));
        assert_eq!(cache::sys_region_bit(0x40_1000).count_ones(), 1);
        assert_eq!(cache::SPLIT_GEN_LEN, 256);
        assert_eq!(cache::SPLIT_GEN, cache::HOST_AWAY + cache::MAX_VCPUS * 8);
        assert_eq!(cache::SPLIT_GEN % 8, 0);
        assert!(cache::SPLIT_GEN + cache::SPLIT_GEN_LEN * 8 <= cache::EVENTS);
        assert_eq!(cache::EVENTS % 64, 0);
        assert!(cache::MAPPED + core::mem::size_of::<cache::MappedRegions>() <= cache::CODE_PAGES);
        assert!(cache::HV_MSRS + core::mem::size_of::<cache::HvGlobal>() <= cache::CODE_PAGES);
        assert_eq!(cache::HV_MSRS % 64, 0);
        assert!(cache::HOST_CPU + core::mem::size_of::<crate::cpu::HostCpu>() <= cache::CODE_PAGES);
        assert_eq!(cache::HOST_CPU % 64, 0);
        assert!(cache::PORTS + core::mem::size_of::<cache::ResidentPorts>() <= cache::CODE_PAGES);
        assert_eq!(cache::PORTS % 64, 0);
        assert!(cache::io_test::MARK_AWAY_WAITS + 8 <= cache::io_test::STRIDE);
    }

    #[test]
    fn is_plain_store_accepts_non_writeback_stores_only() {
        assert!(is_plain_store(0x3d80_0080)); // STR Q0, [X4]
        assert!(is_plain_store(0x3c9f_0080)); // STUR Q0, [X4, #-16]
        assert!(is_plain_store(0x3ca5_6880)); // STR Q0, [X4, X5]
        assert!(is_plain_store(0xad00_0480)); // STP Q0, Q1, [X4]
        assert!(is_plain_store(0xac00_0480)); // STNP Q0, Q1, [X4]
        assert!(!is_plain_store(0xf900_0080)); // STR X0, [X4]
        assert!(!is_plain_store(0xb900_0080)); // STR W0, [X4]
        assert!(!is_plain_store(0xa900_0480)); // STP X0, X1, [X4]
        assert!(!is_plain_store(0x3dc0_0080)); // LDR Q0, [X4]
        assert!(!is_plain_store(0x3cdf_0080)); // LDUR Q0, [X4, #-16]
        assert!(!is_plain_store(0xad40_0480)); // LDP Q0, Q1, [X4]
        assert!(!is_plain_store(0x3c81_0c80)); // STR Q0, [X4, #16]! (pre-index writeback)
        assert!(!is_plain_store(0x3c81_0480)); // STR Q0, [X4], #16 (post-index writeback)
        assert!(!is_plain_store(0xad81_0480)); // STP Q0, Q1, [X4, #32]! (pre-index writeback)
        assert!(!is_plain_store(0xd503_201f)); // NOP
        assert!(!is_plain_store(0xd61f_0000)); // BR X0
    }

    #[test]
    fn s4a_chunk_table_and_lookup_layout() {
        use cache::store;
        assert_eq!(core::mem::size_of::<store::ChunkTable>(), 16_384);
        assert_eq!(store::CHUNK_MAX_RECORDS, 4092);
        assert_eq!(store::CHUNK_BYTES, 256 * 1024);
        assert_eq!(store::RECORD_CHUNK_BYTES, 256 * 1024);
        assert_eq!(store::GIBS, 10);
        assert_eq!(store::MAX_SYSTEM_CHUNKS, 16 * 2 * (store::CHUNKS_PER_REGION as usize));
        assert_eq!(core::mem::size_of::<cache::Block>() % 16, 0);
        assert_eq!(core::mem::align_of::<cache::Block>(), 16);
        // (72 MiB: the lookup area lost the zero-store table, the block index and the private page generations in U1.)
        // (78 MiB: U2 piece L doubled the L1 item arena, to 8 MiB, and added the linear heads.)
        // (82 MiB: added per-slot non-PCID `root_cache` validation records past `CTLB`.)
        // (94 MiB: expanded `writers` to 512 Ki entries / window 64 and `root_cache` to a shared 2048-page `PtPage` pool.)
        assert_eq!(cache::LOOKUP_BYTES, 94 * 1024 * 1024);
        let worst_block_rec = core::mem::size_of::<cache::Block>()
            + crate::execution::STAGING_BYTES
            + 4 * (cache::MAX_RELOCS as usize)
            + 16;
        assert!(worst_block_rec <= store::RECORD_CHUNK_BYTES as usize - cache::FIRST_RECORD_OFFSET as usize);
        assert!(store::SYS_RECORD_STRIDE <= store::RECORD_CHUNK_BYTES - cache::FIRST_RECORD_OFFSET);
        assert!(cache::SEG_BYTES as usize + cache::MAX_BLOCK_BYTES + cache::PIC_LEAD as usize <= store::CHUNK_BYTES as usize);
        assert!(cache::SEG_BYTES <= store::CHUNK_BYTES);
        assert!(cache::HOT_ZONE < cache::SEG_BYTES);
        for r in 0..store::MAX_REGIONS {
            for c in [0u64, 1, store::CHUNKS_PER_REGION - 1] {
                let backing = r * store::REGION_CODE + c * store::CHUNK_BYTES;
                let row_off = store::row_offset(backing);
                assert_eq!(store::region(row_off), r);
                assert!(store::in_region(row_off) >= cache::REGION_HEAD);
                assert_eq!(store::backing(row_off), backing);
                assert_eq!(
                    store::chunk_index(row_off),
                    (r * store::CHUNKS_PER_REGION + c) as usize
                );
            }
        }
    }

    #[test]
    fn safe_32bit_window_bounds() {
        use super::safe_32bit_window;
        assert!(!safe_32bit_window(0));
        assert!(!safe_32bit_window(0x40_1000));
        assert!(!safe_32bit_window((1u64 << 31) - 0x1000));
        assert!(safe_32bit_window(1u64 << 31));
        assert!(safe_32bit_window(0x7f12_3456_7000));
        assert!(!safe_32bit_window((1u64 << 47) - (1u64 << 31)));
        assert!(!safe_32bit_window(0xffff_8000_0000_0000));
        assert!(safe_32bit_window(0xffff_8000_8000_0000));
        assert!(safe_32bit_window(0xffff_ffff_7ffe_0000));
        assert!(!safe_32bit_window(0xffff_ffff_ffff_f000));
    }

    #[test]
    fn split_pic_block_layout_and_guard_target() {
        use super::cache::{BLOCK_READY, Block, GUARDED, PIC, TIER0, TRANSLATION};
        let mut b = Block {
            rip: 0x7f00_0000_1020,
            context: 3,
            source_gpa: [0x10_0000, u64::MAX],
            code: 0x4000,
            code_size: 0x80,
            sites_count: 0,
            guest_bytes: 16,
            owner: 0,
            flags: TIER0 | TRANSLATION | PIC | GUARDED,
            dispatch_exit: 0,
            rep_exits: 0,
            links: {
                let mut l = [super::LinkPoint::NONE; super::MAX_LINK_POINTS];
                l[0] = super::LinkPoint { offset: 0x20, word: crate::pic::load_base(0), target: 0x7f00_0000_1030 };
                l[1] = super::LinkPoint { offset: 0x40, word: crate::pic::load_base(0), target: 0x7f00_0000_1050 };
                l
            },
            shared: 0,
            hot: 0x100,
            hot_size: 0x20,
            hot_body: 0,
            patch: [0; super::MAX_LINK_POINTS],
            state: BLOCK_READY,
            page_generations: [7, 0],
            spec: 0,
            span_lo: 0,
            region_stops: 0,
            stamp: 0,
            adopters: 0,
            tramp_mask: 1 << 1,
            _pad_tramp: [0; 6],
        };
        // With 1 hot-targeted exit after hot_size (offset 0x40 > 0x20): trampoline at hot+4 = 0x104,
        // base = 0x100 + 4 + 8 = 0x10c, (0x10c + 4) & 7 == 0 -> hot_body = 0x10c.
        let hb = b.hot_body_for();
        assert_eq!(hb, 0x10c);
        assert_eq!((hb + super::ENTRY_OFFSET) & 7, 0);
        assert!(hb - 4 >= b.hot + 4);
        b.hot_body = hb;
        assert_eq!(b.full_entry_at(0), u64::from(hb - 4));
        assert_eq!(b.store_base_at(0), u64::from(hb));
        assert_eq!(b.entry_at(0), u64::from(hb + super::ENTRY_OFFSET));
        // Guard stub cbz x1 at word 12 must target `hot_body - 4`.
        let stub = b.guard_stub(0x1_0000_0000);
        let at = b.guard_entry_at(0);
        let cbz = stub[12];
        assert_eq!(cbz & 0xff00_001f, 0xb400_0001);
        let imm19 = ((((cbz >> 5) & 0x7_ffff) as i32) << 13) >> 13;
        let target = ((at + 48) as i64 + i64::from(imm19) * 4) as u64;
        assert_eq!(target, u64::from(hb - 4));
        // With 0 hot-targeted exits after hot_size (tramp_mask = 0 even with cold exit at 0x40):
        // base = 0x108, (0x108 + 4) & 7 == 4 -> hot_body = 0x10c (NOP at 0x104).
        b.tramp_mask = 0;
        let hb0 = b.hot_body_for();
        assert_eq!(hb0, 0x10c);
        assert_eq!(hb0 - 8, b.hot + 4);
        assert_eq!(b.trampolines().count(), 1, "only in-place exit at hot_size gets a trampoline");
        assert_eq!(b.link_at(0x40), u64::from(b.code) + 0x40, "untargeted cold exit patches in cold");
    }

    #[test]
    fn plan_split_omits_dead_cold_trampolines_and_logical_word_round_trips() {
        use cache::*;
        use crate::tier0::{EmitConfig, MAX_SITES, compile_block};
        use crate::code_object::Site;

        // 1. Real Tier-0 Jcc with deferred flags (`test rax, rax; je +0x20; add rax, 1`):
        //    the hot conditional branch targets cold `stub_off < lp_off` (materializing PF/AF),
        //    so the cold taken exit has NO direct hot branch and MUST NOT allocate a pre-body trampoline.
        let mut code = [0u8; 4096];
        let mut sites: [Site; MAX_SITES] = unsafe { core::mem::zeroed() };
        let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
        let cfg = EmitConfig::default();
        let x86 = &[0x48, 0x85, 0xc0, 0x74, 0x20, 0x48, 0x83, 0xc0, 0x01];
        let e = compile_block(0x40_1000, x86, &cfg, &mut code, &mut sites, &mut links).unwrap();
        assert_eq!(e.links_len, 2);
        let src = |o: u64| u32::from_le_bytes(code[o as usize..o as usize + 4].try_into().unwrap());
        let (mask, _want) = plan_split(src, e.hot_body_end, e.code_len, &links, e.dispatch_exit, false, None).unwrap();
        assert_eq!(mask, 0, "deferred-flag Jcc cold exit must not allocate a dead pre-body trampoline");

        // 2. Contrast: `jbe +0x20` after `cmp` where flags are already ready (`add rax, 1` does not
        //    defer flags, wait: `cmp rax, rbx; je +0x20` has `ExitFlags::CmpReg` unless `jz` only needs
        //    ZF & AF? Test an explicit synthetic block with BOTH a direct-targeted exit and an
        //    untargeted cold-stub exit, and verify `logical_word` reconstructs EVERY word bit-for-bit!)
        let h = 0x18u32;
        let size = 0x40u32;
        let mut orig = [NOP; 16];
        orig[0] = 0; // TIER0 header
        // +0x04: b.eq +0x20 (targets +0x24 = direct cold exit lp1)
        orig[1] = 0x5400_0000 | (((0x20u32 >> 2) & 0x7_ffff) << 5);
        // +0x08: b.ne +0x24 (targets +0x2c = cold stub BEFORE lp2 at +0x30)
        orig[2] = 0x5400_0001 | (((0x24u32 >> 2) & 0x7_ffff) << 5);
        // +0x0c: cbz x4, +0x08 (internal hot branch to +0x14)
        orig[3] = 0xb400_0004 | (((0x08u32 >> 2) & 0x7_ffff) << 5);
        // +0x10: add x4, x4, #1
        orig[4] = 0x9100_0484;
        // +0x14: add x5, x5, #2 (falls through to lp0 at +0x18 = hot_size)
        orig[5] = 0x9100_08a5;
        // +0x18 (lp0): movz x0, #0x1000; svc #1; nop
        orig[6] = 0xd282_0000;
        orig[7] = 0xd400_0021;
        orig[8] = NOP;
        // +0x24 (lp1): movz x0, #0x2000; svc #1
        orig[9] = 0xd284_0000;
        orig[10] = 0xd400_0021;
        // +0x2c (cold stub before lp2): cfinv
        orig[11] = 0xd500_401f;
        // +0x30 (lp2): movz x0, #0x3000; svc #1
        orig[12] = 0xd286_0000;
        orig[13] = 0xd400_0021;
        let mut synth_links = [LinkPoint::NONE; MAX_LINK_POINTS];
        synth_links[0] = LinkPoint { offset: 0x18, word: orig[6], target: 0x1000 };
        synth_links[1] = LinkPoint { offset: 0x24, word: orig[9], target: 0x2000 };
        synth_links[2] = LinkPoint { offset: 0x30, word: orig[12], target: 0x3000 };
        let synth_src = |o: u64| orig[(o / 4) as usize];
        let (mask2, want2) = plan_split(synth_src, h, size, &synth_links, 0, false, None).unwrap();
        // Exit 0 (+0x18 == h): in-place; Exit 1 (+0x24): direct-targeted -> bit 1 set; Exit 2 (+0x30): untargeted -> bit 2 clear!
        assert_eq!(mask2, 1 << 1);
        assert_eq!(want2, 4 + u64::from(h) + 4);

        // Place deduplicated into a simulated code area: ONLY [h..size) in cold, [4..h) + 2 trampolines in hot!
        let mut mem = [0u32; 0x2000];
        let hot = 0x100u32;
        let cold_start = 0x2000u32; // GUARD_LEAD before cold_start if guarded
        let mut b: Block = unsafe { core::mem::zeroed() };
        (b.code, b.code_size, b.flags) = (cold_start - h, size, TIER0 | GUARDED);
        (b.hot, b.hot_size, b.tramp_mask, b.links) = (hot, h, mask2, synth_links);
        b.hot_body = b.hot_body_for();
        assert_eq!(b.cold_start(), cold_start);
        assert_eq!(b.guard_lead(), GUARD_LEAD);
        assert_eq!(b.guard_entry_at(0), u64::from(cold_start - GUARD_LEAD));
        assert_eq!(b.start(), cold_start - GUARD_LEAD);
        assert_eq!(b.hot_end(), b.hot_body() + u64::from(h));

        // Write ONLY cold words [h..size) at cold_start (leave [b.code..cold_start) filled with poison 0xdead_beef!).
        for off in (b.code..cold_start).step_by(4) {
            mem[(off / 4) as usize] = 0xdead_beef;
        }
        for o in (h..size).step_by(4) {
            mem[((b.code + o) / 4) as usize] = orig[(o / 4) as usize];
        }
        // Write hot body [4..h) moved and trampolines.
        let (code_base, body) = (u64::from(b.code), b.hot_body());
        let map = |t: u64| {
            if t >= code_base + 4 && t <= code_base + u64::from(h) {
                return body + (t - code_base);
            }
            b.trampolines().find(|&(ex, _)| ex == t).map_or(t, |(_, at)| at)
        };
        for o in (u64::from(ENTRY_OFFSET)..u64::from(h)).step_by(4) {
            let w = moved_word(orig[(o / 4) as usize], code_base + o, body + o, map).unwrap();
            mem[((body + o) / 4) as usize] = w;
        }
        for (ex, at) in b.trampolines() {
            mem[(at / 4) as usize] = trampoline_word(mem[(ex / 4) as usize], ex, at);
        }
        assert_eq!(b.trampolines().count(), 2, "only in-place +0x18 and targeted +0x24 have trampolines");
        assert_eq!(b.link_at(0x30), u64::from(b.code) + 0x30, "untargeted +0x30 links at cold");

        // Verify `logical_word` reconstructs EVERY SINGLE WORD [0..size) bit-for-bit without touching poisoned [b.code..cold_start)!
        let raw = |at: u64| {
            assert!(at >= u64::from(cold_start) || b.in_hot(at), "must never read unallocated virtual prefix at {at:#x}");
            mem[(at / 4) as usize]
        };
        for o in (0..size).step_by(4) {
            assert_eq!(b.logical_word(u64::from(o), raw), orig[(o / 4) as usize], "mismatch at offset {o:#x}");
        }

        // Verify `tramp_mask: u16` handles bit 8 (`MAX_LINK_POINTS = 8`, 9th exit = `dispatch_exit`).
        let mut nine_words = [NOP; 32];
        let h9 = 0x14u32; // hot body: [0x04..0x14)
        // +0x04: b.eq +0x58 (9th exit = dispatch_exit at 0x5c, delta = +0x58 = 22 words)
        nine_words[1] = 0x5400_0000 | (22 << 5);
        let mut nine_links = [LinkPoint::NONE; MAX_LINK_POINTS];
        for i in 0..MAX_LINK_POINTS {
            let off = h9 + (i as u32) * 8;
            nine_words[(off / 4) as usize] = 0xd280_0000 | ((i as u32 + 1) << 5);
            nine_words[(off / 4) as usize + 1] = 0xd400_0021;
            nine_links[i] = LinkPoint { offset: off, word: nine_words[(off / 4) as usize], target: 0x1000 + (i as u64) * 0x10 };
        }
        let disp9 = h9 + (MAX_LINK_POINTS as u32) * 8; // 0x14 + 0x40 = 0x54 -> wait: 0x04 + 20*4 = 0x54!
        nine_words[1] = 0x5400_0000 | (((disp9 - 4) / 4) << 5);
        nine_words[(disp9 / 4) as usize] = 0x1400_0001;
        let size9 = disp9 + 4;
        let (mask9, _want9) = plan_split(|o| nine_words[(o / 4) as usize], h9, size9, &nine_links, disp9, false, None).unwrap();
        assert_eq!(mask9, 1u16 << MAX_LINK_POINTS, "bit 8 (9th exit) must be representable in tramp_mask: u16");
        let mut b9: Block = unsafe { core::mem::zeroed() };
        (b9.code, b9.code_size, b9.hot, b9.hot_size, b9.tramp_mask, b9.links, b9.dispatch_exit) =
            (0x2000 - h9, size9, 0x100, h9, mask9, nine_links, disp9);
        b9.hot_body = b9.hot_body_for();
        assert!(b9.trampolines().any(|(ex, at)| ex == u64::from(b9.code) + u64::from(disp9) && at == 0x104));
    }

    #[test]
    fn seg_fill_reserve_split_deduplicates_and_falls_back_cleanly() {
        use cache::{HEAD_BYTES, SEG_BYTES, SegFill};
        let mut f = SegFill::default();
        let mut used = HEAD_BYTES as u64;
        f.reset(used);
        let limit = HEAD_BYTES as u64 + 4 * SEG_BYTES;
        // Normal split block: reserves only cold_size (64) instead of whole_size (160).
        let (cold_at, hot_at) = f.reserve_split(&mut used, limit, 0, 160, 64, 100).unwrap();
        assert_ne!(hot_at, u64::MAX);
        assert_eq!(f.stats[3], 64 + 100);
        // Oversized block that cannot fit SEG_BYTES: falls back cleanly to whole_size with hot = u64::MAX.
        used = cold_at + 64;
        let (whole_at, hot_whole) = f.reserve_split(&mut used, limit, 0, SEG_BYTES, SEG_BYTES, 100).unwrap();
        assert_eq!(hot_whole, u64::MAX);
        assert!(whole_at + SEG_BYTES <= limit);
    }
}
