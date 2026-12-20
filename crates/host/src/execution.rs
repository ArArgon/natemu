//! Host side of block execution (`natemu_abi::execution`): the execution mode's
//! private address space (code cache areas included), and the service loop that
//! answers the resident's translation requests, which arrive only on a cache miss:
//! copy the guest bytes at RIP from the guest-physical pages the resident walked, compile one block with fexc
//! (`--profile slice1`, a persistent server), admit it and stage it. A step request
//! (self-modifying code) is the same with a one-instruction block. A watchdog
//! stops a vCPU that runs too long without a host exit. A kick ([`Stops`]) rings a
//! vCPU's doorbell, which stops it precisely at its next block boundary in the VM.
use super::*;
use crate::admission;
use crate::report::Members;
use natemu_abi::execution::{self as exec, Cpu, State, cache};
use natemu_abi::guest_memory::GuestRam;
use natemu_abi::paging::Fault;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

mod diag;
pub use diag::inspect_on_signal;
pub mod io;
#[cfg(feature = "io-test-hooks")]
pub mod io_test;
#[cfg(test)]
#[path = "../../runtime/src/cache_s1.rs"]
mod runtime_cache_s1;
/// U2/U3's pure pieces (docs/restructure/u2-u3-impl.md), on threads.
#[cfg(test)]
mod unified_tests;

/// The execution mode's backing for `n` vCPUs. Block 0 holds vCPU 0's window, its lookup area, the global area, its
/// metadata arena and its code area (the `exec`/`cache` offsets); block v (`v * stride` further) holds vCPU v's own
/// window, lookup area, metadata arena and code area at the same offsets and leaves the global area's range unused
/// (never mapped, so never backed): every vCPU maps block 0's. Guest RAM (M1: `ram_bytes`, chosen at prepare) follows
/// the last block, at `n * stride`; only the pages the guest or the host touch are ever backed. With the template pool
/// ([`prepare_with_pool`]) its span (`cache::POOL_BYTES`) lies between the last block and guest RAM (RAM stays the backing's
/// last bytes), every vCPU maps it read-only at `cache::POOL_VA`. With a firmware image ([`prepare_with_firmware`], M2 Part
/// 2) the RAM span reaches 4 GiB at least and the image lies at its guest-physical place in it.
pub struct Backing {
    /// Shared (not borrowed) by whatever outlives a move of the Backing: the chipset's LAPIC view ([`crate::irq`]) and the
    /// VM ([`Machine`]). Not public: replacing it would leave `ram` pointing into a mapping that is gone.
    pub(crate) memory: Arc<Memory>,
    pub(crate) n: usize,
    stride: usize,
    /// The store (`cache::store`): its size and its backing's offset (after the last vCPU's block, before the pool).
    pub(crate) store: cache::store::Layout,
    pub(crate) store_offset: usize,
    /// Shared answer-cache byte allowance across all vCPU maps for this backing (D9).
    pub(crate) answers: Arc<AnswerAllowance>,
    /// Guest-physical RAM through the host's alias: valid while `memory` is mapped, so never handed out by value in safe
    /// code (`GuestRam` is `Copy`: a copy would outlive the backing; R2 review).
    pub(crate) ram: GuestRam,
    /// M2 Part 2: guest RAM and the firmware image (`exec::guest_memory`; RAM alone without one), as `ram`: the vCPUs' view
    /// ([`Area::ram`]) through which the host reads code to translate and reports read memory. Never written: every host
    /// writer (loaders, device DMA, copy windows) uses `ram`, so nothing of the host changes the image.
    pub(crate) readable: GuestRam,
    /// One CNTVCT sample (the host's `mach_absolute_time`: every vCPU's virtual counter has offset 0) taken when the VM
    /// was prepared: each vCPU's TSC starts from it, so all start near 0 and agree.
    epoch: u64,
    /// Serializes finite guest-RAM copy windows; epochs are never reused.
    io_epoch: Mutex<u64>,
    /// Granted windows, for the performance log ([`io::WindowCounts`]).
    io_counts: io::WindowCounters,
    /// The template pool's writer, shared by the run's compilers ([`Compiler::pool`]); `None`: no pool in this backing.
    pub(crate) pool: Option<Arc<crate::publisher::Publisher>>,
    /// The debug settings of the VM (`natemu::debug`), checked when it was prepared; each vCPU's [`Area`] reads them.
    pub(crate) debug: Arc<crate::debug::Settings>,
}
fn mapped_regions(memory: &Memory) -> &cache::MappedRegions {
    let at = cache::GLOBAL_OFFSET + cache::MAPPED;
    assert!(at % 8 == 0 && at + size_of::<cache::MappedRegions>() <= memory.1);
    // SAFETY: inside the backing, aligned, plain atomics shared with the residents.
    unsafe { &*memory.0.add(at).cast::<cache::MappedRegions>() }
}
/// The region table of a backing, owned ([`Backing::mapped_table`]).
#[derive(Clone)]
pub struct MappedTable(Arc<Memory>);
impl std::ops::Deref for MappedTable {
    type Target = cache::MappedRegions;
    fn deref(&self) -> &cache::MappedRegions {
        mapped_regions(&self.0)
    }
}
/// Mapped device memory: every region of `plan` gets its table entry, disabled (its alias and length, base 0), before any
/// vCPU exists, so the table's `seq` is nonzero exactly when the VM has regions: a resident that reads `seq` 0 (no
/// region, the default launch, which publishes nothing) skips the holding flag safely, as no publish can ever follow
/// (`mmio::mapped` in the runtime). The publisher (the bus, the driver's test device) enables entries later.
fn publish_disabled(table: &cache::MappedRegions, plan: &crate::vm::MappingPlan) {
    for (i, &(alias, len)) in plan.aliases.iter().enumerate() {
        table.publish(i, cache::MappedRegion { base: 0, len, alias, enabled: 0 });
    }
}
impl Backing {
    /// The template pool's publication counters as the performance log's `pool {...}` line (`None`: no pool).
    pub fn pool_report(&self) -> Option<String> {
        self.pool.as_ref().map(|p| p.report())
    }
    /// The unified D9 answer-cache byte allowance for this backing.
    pub fn answer_cap(&self) -> usize {
        self.answers.cap
    }
    /// The VM's debug settings ([`crate::debug`]; the compilers of its vCPUs take them).
    pub fn debug(&self) -> Arc<crate::debug::Settings> {
        self.debug.clone()
    }
    /// The backing's mapping (shared: whoever holds a clone keeps it mapped).
    pub fn memory(&self) -> &Arc<Memory> {
        &self.memory
    }
    /// The VM of this backing with the device memory `mapped` (in order; empty: none, the default launch): the machine
    /// maps each region above the backing ([`Machine::create`]), and every window's alias of it is written here before
    /// any vCPU exists, so no machine maps a region its residents cannot reach. The only way to create a machine.
    pub fn machine(&self, mapped: &[Arc<crate::pci::DeviceMemory>]) -> Result<Machine> {
        let machine = Machine::create(self.memory.clone(), mapped)?;
        self.map_mapped(machine.mapping());
        publish_disabled(self.mapped_regions(), machine.mapping());
        Ok(machine)
    }
    /// Writes every window's alias of the VM's mapped device memory ([`crate::memory::mapped_spans`]): after the RAM and
    /// firmware aliases (it replaces their entries, though none lies in its slots: `exec::MAPPED_VA`), before any vCPU
    /// runs. Nothing for a plan without regions.
    fn map_mapped(&self, plan: &crate::vm::MappingPlan) {
        let spans = crate::memory::mapped_spans(plan);
        if spans.is_empty() {
            return;
        }
        for v in 0..self.n {
            map_private(&self.memory, v * self.stride, &spans);
        }
    }
    /// The region table in the global area, which the host alone writes (`MappedRegions::publish`).
    pub fn mapped_regions(&self) -> &cache::MappedRegions {
        mapped_regions(&self.memory)
    }
    /// Writes the VM-wide host CPU identity overrides into `GLOBAL_VA + cache::HOST_CPU` before any vCPU runs.
    /// `HostCpu::NONE` (all zeros) leaves the static CPU profile unchanged.
    pub fn set_host_cpu(&self, host: natemu_abi::cpu::HostCpu) {
        self.memory
            .write_record(cache::GLOBAL_OFFSET + cache::HOST_CPU, host);
    }
    /// The region table as an owned handle (it keeps the backing mapped): for a device that publishes from its handler
    /// (the PCI bus, a test device). A publish made in a vCPU's port or device exit is what the resident's remap trigger
    /// sees (`seq` moved across the exit); one made by any other thread is not.
    pub fn mapped_table(&self) -> MappedTable {
        MappedTable(self.memory.clone())
    }
    /// Guest RAM through the host's alias.
    ///
    /// # Safety
    /// The value (and every copy) must not be used after this backing is dropped: it addresses the backing's mapping.
    /// During execution, raw host accesses must be excluded from `copy_guest` windows. Production source reads
    /// occur only while their vCPU is serving a request, before it can acknowledge a window; they may overlap a
    /// windowless device copy's writes, which the code-mark protocol covers (the vCPU marks the page before the
    /// read, and the copy's recheck posts it, so a block compiled from torn bytes is dropped before the completion
    /// is published). Boot writes precede execution. Other running-VM access must use `copy_guest` or
    /// `copy_guest_windowless` instead.
    pub unsafe fn ram(&self) -> GuestRam {
        self.ram
    }
    /// Platform-devices plan (SMBIOS): `bytes` into the legacy hole's backing at guest-physical `gpa`, and the whole pages
    /// they touch made every vCPU's legacy ROM range (`cache::Control::legacy_rom`): read as memory, a store to them dropped
    /// (x86's ROM), never fetched from. [`GuestRam`] leaves the hole out (so no loader or device write reaches it); the
    /// backing maps the whole low span, holes included, at `ram_offset + gpa`, as the resident's alias does. Before any vCPU
    /// runs, once; not with a firmware image (whose boot gets its tables from the firmware).
    ///
    /// # Panics
    /// When the pages are not inside `exec::LEGACY_HOLE`, the VM's mapping and the resident's alias, when a range is
    /// already set, or with a firmware image.
    pub fn write_legacy_rom(&self, gpa: u64, bytes: &[u8]) {
        let range = (gpa & !4095, (gpa + bytes.len() as u64).next_multiple_of(4096));
        assert!(!bytes.is_empty() && exec::legacy_rom_valid(range), "legacy ROM {range:x?}: whole pages inside the legacy hole");
        assert!(self.readable == self.ram, "a legacy ROM range with a firmware image");
        // Guest-physical 0's backing offset: the alias's first region starts there (RAM's from 0).
        let ram_offset = self.ram.range(0, 1).expect("guest RAM from 0") as usize - self.memory.0 as usize;
        assert!(ram_offset + range.1 as usize <= self.memory.1, "legacy ROM {range:x?} past the VM's mapping");
        // The resident's alias of low RAM spans [0, min(R, 3 GiB)), the hole included (`prepare`'s low data span).
        let alias_end = self.memory.1 as u64 - ram_offset as u64;
        assert!(range.1 <= alias_end.min(exec::LOW_RAM_END), "legacy ROM {range:x?} past the resident's alias");
        self.memory.copy(ram_offset + gpa as usize, bytes);
        for v in 0..self.n {
            let area = self.vcpu(v);
            let mut control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
            assert_eq!(control.legacy_rom, (0, 0), "a legacy ROM range set twice");
            control.legacy_rom = range;
            area.memory.write_record(area.base + cache::LOOKUP_OFFSET + cache::CONTROL, control);
        }
    }
    /// `N` bytes of the legacy ROM range at `gpa` ([`Backing::write_legacy_rom`]), `None` unless all lie inside it (the
    /// test driver's dump of a run).
    pub fn read_legacy_rom<const N: usize>(&self, gpa: u64) -> Option<[u8; N]> {
        let c: cache::Control = self.vcpu(0).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        let (start, end) = c.legacy_rom;
        let ram_offset = self.ram.range(0, 1)? as usize - self.memory.0 as usize;
        (start <= gpa && gpa + N as u64 <= end).then(|| self.memory.read::<N>(ram_offset + gpa as usize))
    }
    /// The VM's vCPU count.
    pub fn vcpus(&self) -> usize {
        self.n
    }
    /// vCPU `v`'s view.
    pub fn vcpu(&self, v: usize) -> Area<'_> {
        assert!(v < self.n);
        Area {
            memory: &self.memory,
            vcpu: v,
            vcpus: self.n,
            epoch: self.epoch,
            base: v * self.stride,
            ram: self.readable,
            store: self.store,
            store_offset: self.store_offset,
            debug: &self.debug,
        }
    }
    /// Advances the VM-wide flush barrier (`Header::request` then `Header::released`), resetting store allocation cursors,
    /// wrapping `GEN_ROLLED` generations if signaled, and advancing `Header::epoch`.
    ///
    /// Valid ONLY under pre-boot exclusive ownership (before any vCPU enters execution) OR while holding an
    /// admitted, serialized `IoWindow` continuously across both `request` and `released` stores.
    pub fn host_flush(&self) {
        let store = self.store;
        let header = self.store_offset + store.lookup_at() as usize;
        let request = memory_u64(
            &self.memory,
            header + std::mem::offset_of!(cache::store::Header, request),
        );
        let released = memory_u64(
            &self.memory,
            header + std::mem::offset_of!(cache::store::Header, released),
        );
        let e = request.load(SeqCst) + 1;
        request.store(e, SeqCst);
        #[cfg(feature = "io-test-hooks")]
        io_test::point(&self.memory, cache::io_test::HOST_FLUSH_AFTER_REQUEST);
        reset_store_header(&self.memory, self.store_offset, store);
        released.store(e, SeqCst);
    }
    /// Store header byte offset in `memory`, for test drivers.
    #[cfg(feature = "testing")]
    pub fn store_header_offset(&self) -> usize {
        self.store_offset + self.store.lookup_at() as usize
    }
    /// Backing byte offset of vCPU `v`'s private area, for test drivers.
    #[cfg(feature = "testing")]
    pub fn vcpu_offset(&self, v: usize) -> usize {
        assert!(v < self.n);
        v * self.stride
    }
    /// Reads a `u64` field from vCPU `v`'s `Control` at `vcpu_base`, for test drivers.
    #[cfg(feature = "testing")]
    pub fn control_u64(memory: &Memory, vcpu_base: usize, offset: usize) -> u64 {
        memory.read_record::<u64>(vcpu_base + cache::LOOKUP_OFFSET + cache::CONTROL + offset)
    }
    /// Snapshot of `store::Header`'s `Barrier` words `(request, released, ack, away)` for test drivers.
    #[cfg(feature = "testing")]
    pub fn store_barrier_snapshot(&self) -> (u64, u64, [u64; cache::MAX_VCPUS], [u64; cache::MAX_VCPUS]) {
        store_barrier_snapshot_at(&self.memory, self.store_header_offset())
    }
    /// Reads/writes store header/chunk/page-gen fields for deterministic S4a `--s3b-test` verification.
    #[cfg(feature = "testing")]
    fn header_word(&self, offset: usize) -> &AtomicU64 {
        memory_u64(&self.memory, self.store_header_offset() + offset)
    }
    #[cfg(feature = "testing")]
    pub fn store_code_fill(&self) -> u64 {
        self.header_word(std::mem::offset_of!(cache::store::Header, code_fill)).load(SeqCst)
    }
    #[cfg(feature = "testing")]
    pub fn store_l2_live(&self) -> u64 {
        self.header_word(std::mem::offset_of!(cache::store::Header, l2_live)).load(SeqCst)
    }
    #[cfg(feature = "testing")]
    pub fn store_epoch(&self) -> u64 {
        self.header_word(std::mem::offset_of!(cache::store::Header, epoch)).load(SeqCst)
    }
    #[cfg(feature = "testing")]
    pub fn set_store_epoch(&self, epoch: u64) {
        self.header_word(std::mem::offset_of!(cache::store::Header, epoch)).store(epoch, SeqCst);
    }
    #[cfg(feature = "testing")]
    fn chunk_table_offset(&self, idx: usize) -> usize {
        self.store_offset
            + self.store.records_at() as usize
            + self.store.chunks_offset() as usize
            + idx * std::mem::size_of::<cache::store::ChunkTable>()
    }
    #[cfg(feature = "testing")]
    pub fn store_chunk_epoch(&self, idx: usize) -> u64 {
        let off = self.chunk_table_offset(idx);
        memory_u64(&self.memory, off + std::mem::offset_of!(cache::store::ChunkTable, epoch)).load(SeqCst)
    }
    #[cfg(feature = "testing")]
    pub fn set_store_record_fill(&self, fill: u64) {
        self.header_word(std::mem::offset_of!(cache::store::Header, record_fill)).store(fill, SeqCst);
    }
    #[cfg(feature = "testing")]
    pub fn set_store_code_fill(&self, fill: u64) {
        self.header_word(std::mem::offset_of!(cache::store::Header, code_fill)).store(fill, SeqCst);
    }
    #[cfg(feature = "testing")]
    pub fn set_store_code_limit(&self, limit: u64) {
        self.header_word(std::mem::offset_of!(cache::store::Header, code_limit)).store(limit, SeqCst);
    }
    #[cfg(feature = "testing")]
    pub fn store_regions(&self) -> u64 {
        self.store.regions
    }
    #[cfg(feature = "testing")]
    pub fn set_store_chunk_epoch(&self, idx: usize, epoch: u64, count: u32) {
        let off = self.chunk_table_offset(idx);
        memory_u64(&self.memory, off + std::mem::offset_of!(cache::store::ChunkTable, epoch)).store(epoch, SeqCst);
        // SAFETY: `ChunkTable::count` is 4-byte aligned within `records` backing.
        unsafe {
            std::sync::atomic::AtomicU32::from_ptr(
                self.memory
                    .0
                    .add(off + std::mem::offset_of!(cache::store::ChunkTable, count))
                    .cast(),
            )
        }
        .store(count, SeqCst);
    }
    /// A guest-physical page's code generation in the store (`None`: no such page).
    #[cfg(feature = "testing")]
    pub fn store_page_gen(&self, page: usize) -> Option<u32> {
        let store = self.store;
        if page as u64 >= store.guest_pages {
            return None;
        }
        let off = self.store_offset + store.lookup_at() as usize + store.generations_offset() as usize + page * 4;
        // SAFETY: `page < store.guest_pages`, 4-byte aligned (`store::PAGE_GENS`).
        Some(unsafe { AtomicU32::from_ptr(self.memory.0.add(off).cast()) }.load(SeqCst))
    }
    /// Moves a page's code generation from `from` to `to` (false: it was not `from`, or no such page).
    #[cfg(feature = "testing")]
    pub fn advance_store_page_gen(&self, page: usize, from: u32, to: u32) -> bool {
        let store = self.store;
        if page as u64 >= store.guest_pages {
            return false;
        }
        let off = self.store_offset + store.lookup_at() as usize + store.generations_offset() as usize + page * 4;
        // SAFETY: `page < store.guest_pages`, 4-byte aligned (`store::PAGE_GENS`).
        unsafe { AtomicU32::from_ptr(self.memory.0.add(off).cast()) }.compare_exchange(from, to, SeqCst, SeqCst).is_ok()
    }
    /// The VM's count of generation bumps that wrapped the low 16 bits or saturated (`store::Header::gen16_wraps`).
    pub fn store_gen16_wraps(&self) -> u64 {
        memory_u64(
            &self.memory,
            self.store_offset + self.store.lookup_at() as usize + std::mem::offset_of!(cache::store::Header, gen16_wraps),
        )
        .load(SeqCst)
    }
    #[cfg(feature = "testing")]
    pub fn set_store_page_gen(&self, page: usize, page_gen: u32) -> bool {
        let store = self.store;
        if page as u64 >= store.guest_pages {
            return false;
        }
        let off = self.store_offset + store.lookup_at() as usize + store.generations_offset() as usize + page * 4;
        // SAFETY: `page < store.guest_pages`, 4-byte aligned (`store::PAGE_GENS`).
        let atom = unsafe { AtomicU32::from_ptr(self.memory.0.add(off).cast()) };
        atom.store(page_gen, SeqCst);
        true
    }
    /// Verifies the store-test trampoline word at `store::trampoline(regions)` in store code backing.
    #[cfg(feature = "testing")]
    pub fn store_trampoline_ok(&self) -> bool {
        let at = cache::store::trampoline(self.store.regions);
        let to = cache::store::head_at(at, cache::TAIL as u64);
        let expected = 0x1400_0000 | (to.wrapping_sub(at) >> 2) as u32 & 0x03ff_ffff;
        let off = self.store_offset + cache::store::backing(at) as usize;
        u32::from_le_bytes(self.memory.read::<4>(off)) == expected
    }
}
/// A store limit from the debug settings (`debug.store.<key>`): `None` is the layout's `default`; a value must lie in
/// `[min, max]`.
fn store_bound(key: &str, value: Option<u64>, default: u64, min: u64, max: u64) -> Result<u64> {
    match value {
        None => Ok(default),
        Some(v) if (min..=max).contains(&v) => Ok(v),
        Some(v) => Err(format!("debug.store.{key} = {v}: out of valid range [{min}, {max}]")),
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use crate::debug::Settings;

    /// A resident image on disk for `prepare` (removed when dropped).
    struct Resident(PathBuf);
    impl Resident {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("natemu-settings-{tag}-{}.elf", std::process::id()));
            std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
            Resident(path)
        }
        fn prepare(&self, pool: bool, d: Settings) -> Result<Backing> {
            let resident = self.0.to_str().unwrap();
            prepare_with_firmware(resident, cache::CODE_BYTES, 1, 4 << 20, pool, &[], shadow::POOL_MAX_PAGES, None, Arc::new(d))
        }
    }
    impl Drop for Resident {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn store_limits_come_from_the_settings() {
        let r = Resident::new("store");
        let header = |b: &Backing| -> cache::store::Header { b.memory.read_record(b.store_offset + b.store.lookup_at() as usize) };
        let mut d = Settings::default();
        let b = r.prepare(false, d.clone()).unwrap();
        assert_eq!(header(&b).code_limit, b.store.code_bytes());
        assert_eq!(header(&b).test_reserved, 0);
        d.store.code_limit = Some(1 << 20);
        (d.store.l2_limit, d.store.l2_window, d.store.region_chunks) = (Some(3), Some(4), Some(1));
        d.store.trampoline_test = true;
        let b = r.prepare(false, d.clone()).unwrap();
        let h = header(&b);
        assert_eq!((h.code_limit, h.l2_limit, h.l2_window, h.region_chunk_cap, h.test_reserved), (1 << 20, 3, 4, 1, 1));
        d.store.code_limit = Some(0);
        let e = r.prepare(false, d.clone()).err().unwrap();
        assert!(e.contains("debug.store.code_limit"), "{e}");
        d.store.code_limit = None;
        d.store.record_limit = Some(1);
        assert!(r.prepare(false, d.clone()).err().unwrap().contains("debug.store.record_limit"));
        // The settings are checked first.
        let mut d = Settings::default();
        d.pcid.slots = 0;
        assert!(r.prepare(false, d).err().unwrap().contains("debug.pcid.slots"));
    }

    #[test]
    fn pool_layout_comes_from_the_settings() {
        let mut d = Settings::default();
        assert_eq!(pool_layout_from(&d), Ok(natemu_abi::pool::PRODUCTION));
        (d.pool.ring_kib, d.pool.index_slots) = (Some(64), Some(8));
        let small = natemu_abi::pool::Layout {
            index_slots: 8,
            ring_bytes: 64 << 10,
            control_bytes: natemu_abi::pool::PRODUCTION.control_bytes,
        };
        assert_eq!(pool_layout_from(&d), Ok(small));
        let r = Resident::new("pool");
        let b = r.prepare(true, d.clone()).unwrap();
        assert_eq!(b.pool.as_ref().unwrap().layout(), small);
        d.pool.index_slots = None;
        assert!(pool_layout_from(&d).unwrap_err().contains("debug.pool"));
        assert!(r.prepare(true, d).err().unwrap().contains("debug.pool"));
    }

    #[test]
    fn hidden_features_reach_the_probe_mask() {
        let mut d = Settings::default();
        assert_eq!(d.translation.hidden(), Ok(0));
        d.translation.hide_features = vec!["afp".into(), "flagm2".into()];
        let mask = d.translation.hidden().unwrap();
        assert_eq!(mask, admission::forced_off("afp,flagm2").unwrap());
        assert_eq!(mask, 1 << admission::index("afp") | 1 << admission::index("flagm2"));
        d.translation.hide_features = vec!["no-such".into()];
        assert!(d.translation.hidden().is_err());
    }
}

/// Resets shared-store allocations and advances `Header::epoch` inside an already-admitted stop interval.
fn reset_store_header(memory: &Memory, store_offset: usize, store: cache::store::Layout) {
    let header = store_offset + store.lookup_at() as usize;
    if header + size_of::<cache::store::Header>() > memory.1 {
        return;
    }
    let wrapped = memory_u64(memory, header + std::mem::offset_of!(cache::store::Header, gen_wrapped));
    if wrapped.swap(0, SeqCst) != 0 {
        let gen_base = header + store.generations_offset() as usize;
        let count = (store.guest_pages as usize).min((memory.1.saturating_sub(gen_base)) / 4);
        for p in 0..count {
            // SAFETY: `gen_base + p * 4 + 4 <= memory.1`, 4-byte aligned.
            let atom = unsafe { std::sync::atomic::AtomicU32::from_ptr(memory.0.add(gen_base + p * 4).cast()) };
            let _ = atom.compare_exchange(cache::store::GEN_ROLLED, 0, SeqCst, SeqCst);
        }
    }
    // D10: the VM-wide dispatcher slot numbers go with the blocks that encode them.
    for k in 0..cache::DISPATCH_SLOTS {
        memory_u64(memory, header + std::mem::offset_of!(cache::store::Header, slot_contexts) + 8 * k)
            .store(cache::NO_CONTEXT, SeqCst);
    }
    for off in [
        std::mem::offset_of!(cache::store::Header, code_fill),
        std::mem::offset_of!(cache::store::Header, record_fill),
        std::mem::offset_of!(cache::store::Header, l2_live),
        std::mem::offset_of!(cache::store::Header, direct_links),
        std::mem::offset_of!(cache::store::Header, test_retired_epoch),
        std::mem::offset_of!(cache::store::Header, test_retired_id),
    ] {
        memory_u64(memory, header + off).store(0, SeqCst);
    }
    let l2_slots = memory_u64(memory, header + std::mem::offset_of!(cache::store::Header, l2_slots))
        .load(SeqCst)
        .min(store.l2_bytes() / 8) as usize;
    let epoch_atom = memory_u64(memory, header + std::mem::offset_of!(cache::store::Header, epoch));
    let old_epoch = epoch_atom.load(SeqCst);
    let (next_epoch, clear_l2, clear_chunks) = if old_epoch == u64::MAX {
        (1u64, true, true)
    } else {
        let next = old_epoch + 1;
        (next, next.is_multiple_of(natemu_abi::shared::EPOCHS), false)
    };
    if clear_l2 {
        let l2_base = header + store.l2_offset() as usize;
        if l2_base + l2_slots * 8 <= memory.1 {
            for s in 0..l2_slots {
                memory_u64(memory, l2_base + s * 8).store(0, SeqCst);
            }
        }
    }
    if clear_chunks {
        let chunks_base = store_offset + store.records_at() as usize + store.chunks_offset() as usize;
        let total = (store.regions * cache::store::CHUNKS_PER_REGION) as usize;
        let stride = size_of::<cache::store::ChunkTable>();
        if chunks_base + total * stride <= memory.1 {
            for idx in 0..total {
                let ct = chunks_base + idx * stride;
                memory_u64(memory, ct + std::mem::offset_of!(cache::store::ChunkTable, epoch)).store(0, SeqCst);
                // SAFETY: `ct + count + 4 <= memory.1`, 4-byte aligned.
                unsafe {
                    std::sync::atomic::AtomicU32::from_ptr(
                        memory.0.add(ct + std::mem::offset_of!(cache::store::ChunkTable, count)).cast(),
                    )
                    .store(0, SeqCst);
                }
            }
        }
    }
    let promo_base = header + cache::store::PROMOTION_OFFSET as usize;
    if promo_base + size_of::<cache::store::PromotionStore>() <= memory.1 {
        memory_u64(memory, promo_base + std::mem::offset_of!(cache::store::PromotionStore, bytes))
            .store(0, Relaxed);
        let claims_base = promo_base + std::mem::offset_of!(cache::store::PromotionStore, claims);
        for i in 0..cache::store::PROMO_CLAIMS {
            memory_u64(memory, claims_base + i * 8).store(0, Relaxed);
        }
        let samples_base = promo_base + std::mem::offset_of!(cache::store::PromotionStore, samples);
        let sample_stride = size_of::<cache::store::PromotionSample>();
        for i in 0..cache::store::PROMO_SAMPLES {
            let s = samples_base + i * sample_stride;
            memory_u64(memory, s + std::mem::offset_of!(cache::store::PromotionSample, epoch))
                .store(0, Relaxed);
            memory_u64(memory, s + std::mem::offset_of!(cache::store::PromotionSample, packed))
                .store(0, Relaxed);
        }
        let hot_locks_base =
            promo_base + std::mem::offset_of!(cache::store::PromotionStore, hot_page_set_locks);
        for i in 0..cache::store::HOT_PAGE_SET_LOCK_WORDS {
            memory_u64(memory, hot_locks_base + i * 8).store(0, Relaxed);
        }
        let hot_base = promo_base + std::mem::offset_of!(cache::store::PromotionStore, hot_pages);
        let hot_stride = size_of::<cache::store::HotPageEntry>();
        for i in 0..cache::store::HOT_PAGES {
            let h = hot_base + i * hot_stride;
            memory_u64(memory, h + std::mem::offset_of!(cache::store::HotPageEntry, seq)).store(0, Relaxed);
            memory_u64(memory, h + std::mem::offset_of!(cache::store::HotPageEntry, epoch)).store(0, Relaxed);
            memory_u64(memory, h + std::mem::offset_of!(cache::store::HotPageEntry, frame)).store(0, Relaxed);
            memory_u64(memory, h + std::mem::offset_of!(cache::store::HotPageEntry, meta)).store(0, Relaxed);
        }
        std::sync::atomic::fence(SeqCst);
    }
    epoch_atom.store(next_epoch, SeqCst);
}

/// Reads `store::Header`'s `Barrier` words `(request, released, ack, away)` at `header` in `memory`.
#[cfg(feature = "testing")]
pub fn store_barrier_snapshot_at(
    memory: &Memory,
    header: usize,
) -> (u64, u64, [u64; cache::MAX_VCPUS], [u64; cache::MAX_VCPUS]) {
    let request = memory_u64(
        memory,
        header + std::mem::offset_of!(cache::store::Header, request),
    )
    .load(SeqCst);
    let released = memory_u64(
        memory,
        header + std::mem::offset_of!(cache::store::Header, released),
    )
    .load(SeqCst);
    let mut ack = [0; cache::MAX_VCPUS];
    let mut away = [0; cache::MAX_VCPUS];
    for v in 0..cache::MAX_VCPUS {
        ack[v] = memory_u64(
            memory,
            header + std::mem::offset_of!(cache::store::Header, ack) + v * 8,
        )
        .load(SeqCst);
        away[v] = memory_u64(
            memory,
            header + std::mem::offset_of!(cache::store::Header, away) + v * 8,
        )
        .load(SeqCst);
    }
    (request, released, ack, away)
}
/// Reads vCPU `v`'s `Record[v].pending` word (`GLOBAL_VA`) for test drivers.
#[cfg(feature = "testing")]
pub fn record_pending_word(memory: &Memory, v: usize) -> u64 {
    record_word(memory, v, None).load(SeqCst)
}
impl Backing {
    /// The vCPUs' blocks, owned (for threads that outlive a borrow of the backing: the sampler's, a device's).
    pub fn blocks(&self) -> Blocks {
        Blocks {
            memory: self.memory.clone(),
            n: self.n,
            stride: self.stride,
        }
    }
    /// Reports each vCPU's diagnostic counters on stderr when `debug.run.counters` is enabled.
    pub fn report_counters(&self) {
        for v in 0..self.n {
            let c: cache::Control = self
                .vcpu(v)
                .read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
            eprintln!(
                "natemu-fp-traps vcpu {v} traps {} steps {} hist {:?}",
                c.fp_traps, c.fp_steps, c.fp_hist
            );
            let kinds: Vec<String> = (0..128)
                .filter(|&k| c.system_counts[k] != 0)
                .map(|k| format!("{k:x}:{}", c.system_counts[k]))
                .collect();
            eprintln!(
                "natemu-system-counts vcpu {v} stack {} kinds {} cold_exits {}",
                c.stack_checks,
                kinds.join(","),
                c.cold_exits
            );
            eprintln!("natemu-unified vcpu {v} {}", unified_json(&c.unified));
            eprintln!("natemu-promotion vcpu {v} {}", promotion_json(&c.promotion_stats));
        }
    }
}
/// Every vCPU's block of the backing, held by its mapping ([`Backing::blocks`]): what the sampler and the performance log's
/// snapshots read while the vCPUs run.
#[derive(Clone)]
pub struct Blocks {
    memory: Arc<Memory>,
    n: usize,
    stride: usize,
}
impl Blocks {
    /// Test seam: `n` blocks of `stride` bytes in `memory` (the global area at its offset in the first).
    #[cfg(test)]
    pub(crate) fn for_tests(memory: Arc<Memory>, n: usize, stride: usize) -> Self {
        Blocks {
            memory,
            n,
            stride,
        }
    }
    pub(crate) fn memory(&self) -> &Memory {
        &self.memory
    }
    /// A word of vCPU `v`'s block at `offset` (8-aligned), shared with its resident.
    pub(crate) fn word(&self, v: usize, offset: usize) -> &AtomicU64 {
        let at = v * self.stride + offset;
        assert!(v < self.n && at % 8 == 0 && at + 8 <= self.memory.1);
        unsafe { AtomicU64::from_ptr(self.memory.0.add(at).cast()) }
    }
    /// The address of `bytes` bytes of vCPU `v`'s block at `offset`.
    pub(crate) fn ptr(&self, v: usize, offset: usize, bytes: usize) -> *mut u8 {
        let at = v * self.stride + offset;
        assert!(v < self.n && at + bytes <= self.memory.1);
        unsafe { self.memory.0.add(at) }
    }
    /// The performance log's `snap` line: each vCPU's resident time so far by bucket (the current one counted to now; zero
    /// without a `perf` resident), `perf::BUCKETS` ns values per vCPU after `snap NS`.
    pub(crate) fn snap(&self) -> String {
        use exec::perf as rp;
        let mut text = format!("snap {}", crate::perf::now());
        for v in 0..self.n {
            let p: rp::Perf = self.memory.read_record(v * self.stride + rp::OFFSET);
            let mut ticks = p.ticks;
            let now = crate::clock::now();
            if p.magic == rp::MAGIC && (p.current as usize) < rp::BUCKETS {
                ticks[p.current as usize] += now.saturating_sub(p.since);
            }
            for x in ticks {
                text += &format!(" {}", ticks_ns(x));
            }
        }
        text
    }
    /// The performance log's `snapc` line, beside each `snap` (desktop profile, tests/bench/run_desktop.py: CR3 loads and
    /// TLB events per window): `snapc NS` and, per vCPU, the counters [`SNAP_COUNTERS`] names (`cache::Control`'s
    /// plain counters, every build) then the resident's entries per bucket (`perf::BUCKETS` values; zero without a `perf`
    /// resident).
    pub(crate) fn snap_counts(&self) -> String {
        use exec::perf as rp;
        let mut text = format!("snapc {}", crate::perf::now());
        for v in 0..self.n {
            let c: cache::Control = self.memory.read_record(v * self.stride + cache::LOOKUP_OFFSET + cache::CONTROL);
            for x in [c.cr3_loads, c.global_flushes, c.invlpgs, c.page_faults] {
                text += &format!(" {x}");
            }
            let p: rp::Perf = self.memory.read_record(v * self.stride + rp::OFFSET);
            for x in p.count {
                text += &format!(" {}", if p.magic == rp::MAGIC { x } else { 0 });
            }
        }
        text
    }
}
/// The counters of a `snapc` line, per vCPU, before the bucket entries ([`Blocks::snap_counts`]).
pub const SNAP_COUNTERS: [&str; 4] = ["cr3_loads", "global_flushes", "invlpgs", "page_faults"];
/// One vCPU's own part of the backing: offsets are those of block 0 (`exec`/`cache`), relocated to its block.
#[derive(Clone, Copy)]
pub struct Area<'a> {
    pub(crate) memory: &'a Memory,
    pub(crate) vcpu: usize,
    /// The VM's vCPU count, and the CNTVCT its TSCs start from ([`Backing`]).
    pub(crate) vcpus: usize,
    pub(crate) epoch: u64,
    /// Backing offset of its block (its window).
    pub(crate) base: usize,
    /// The VM's guest RAM and its firmware image ([`Backing::readable`]): read only (code to translate, reports).
    pub(crate) ram: GuestRam,
    /// The VM's shared store layout.
    pub(crate) store: cache::store::Layout,
    /// Byte offset of the shared store inside `memory`.
    pub(crate) store_offset: usize,
    /// The VM's debug settings ([`Backing::debug`]).
    pub(crate) debug: &'a crate::debug::Settings,
}
impl<'a> Area<'a> {
    /// The VM's debug settings.
    pub fn debug(&self) -> &'a crate::debug::Settings {
        self.debug
    }
    pub fn memory(&self) -> &'a Memory {
        self.memory
    }
    pub fn vcpu(&self) -> usize {
        self.vcpu
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn read_record<T: Copy>(&self, offset: usize) -> T {
        self.memory.read_record(self.base + offset)
    }
    pub(crate) fn read<const N: usize>(&self, offset: usize) -> [u8; N] {
        self.memory.read(self.base + offset)
    }
}
/// Raw writes into a vCPU's records and code cache, past admission and the resident's checks: test drivers only (the
/// `testing` feature; the `natemu` stub and library users never have it).
#[cfg(feature = "testing")]
impl<'a> Area<'a> {
    pub fn write_record<T>(&self, offset: usize, value: T) {
        self.memory.write_record(self.base + offset, value)
    }
    pub fn copy(&self, offset: usize, bytes: &[u8]) {
        self.memory.copy(self.base + offset, bytes)
    }
    /// The word at store-row offset `offset` as this vCPU runs it (its head in a head alias, else the store's code).
    pub fn cache_word(&self, offset: u64) -> u32 {
        read_cache_word(*self, offset)
    }
    /// A record at backing offset `offset` of the VM's memory (not of this vCPU's block: a store record's sites).
    pub fn read_backing<T: Copy>(&self, offset: usize) -> T {
        self.memory.read_record(offset)
    }
    /// Writes the store's code word at store-row offset `offset` (not in a head alias).
    pub fn write_store_word(&self, offset: u64, w: u32) {
        assert!(cache::store::in_region(offset) >= cache::REGION_HEAD);
        self.memory.copy(self.store_offset + cache::store::backing(offset) as usize, &w.to_le_bytes())
    }
    /// vCPU 0 of one, over the whole of `memory` as its block and its guest RAM (a driver's unit tests).
    pub fn over(memory: &'a Memory) -> Self {
        // SAFETY: `memory` is mapped for its length and outlives the area.
        Area {
            memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: unsafe { GuestRam::new(0, memory.1 as u64, memory.0 as u64) },
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        }
    }
}
#[cfg(not(feature = "testing"))]
impl Area<'_> {
    pub(crate) fn write_record<T>(&self, offset: usize, value: T) {
        self.memory.write_record(self.base + offset, value)
    }
    pub(crate) fn copy(&self, offset: usize, bytes: &[u8]) {
        self.memory.copy(self.base + offset, bytes)
    }
}

/// The template pool's layout: production's, or (the K1 `pool-wrap` test hook) `debug.pool.ring_kib` of ring and
/// `debug.pool.index_slots` index slots (both set, a ring a multiple of 64 bytes and at least 4 KiB, slots a power of two of
/// at least 8; the control granule stays 2 MiB).
fn pool_layout_from(debug: &crate::debug::Settings) -> Result<natemu_abi::pool::Layout> {
    let layout = debug.pool.layout().map_err(|e| format!("debug.pool.ring_kib / debug.pool.index_slots: {e}"))?;
    if let (Some(ring), Some(slots)) = (debug.pool.ring_kib, debug.pool.index_slots) {
        eprintln!("natemu: the template pool's ring is {ring} KiB, its index {slots} slots (test hook)");
    }
    Ok(layout)
}

/// Backing for the execution mode with `n` vCPUs (1..=`cache::MAX_VCPUS`) and `ram_bytes` of guest RAM (a 2 MiB
/// multiple, at most `exec::MAX_GUEST_RAM_BYTES`): the resident loaded into each vCPU's window, each vCPU's private
/// address space and shared record in place; guest RAM is zero. Blocks are placed in the store (`cache::store`), sized
/// by the D9 budget to hold at least `code_bytes` of generated code per vCPU where the host allows ([`store_budget`]).
///
/// The debug settings are the defaults (test drivers pass theirs to [`prepare_with_firmware`]).
pub fn prepare(resident: &str, code_bytes: usize, n: usize, ram_bytes: usize) -> Result<Backing> {
    prepare_with_pool(resident, code_bytes, n, ram_bytes, false)
}
/// [`prepare`], with the shared template pool ([`natemu_abi::pool`]) when `pool` is set: its span is backed before guest RAM
/// and mapped read-only into every vCPU's window, and the host publishes admitted templates into it (the resident does not
/// read it yet).
pub fn prepare_with_pool(
    resident: &str,
    code_bytes: usize,
    n: usize,
    ram_bytes: usize,
    pool: bool,
) -> Result<Backing> {
    prepare_with_firmware(resident, code_bytes, n, ram_bytes, pool, &[], shadow::POOL_MAX_PAGES, None, Arc::default())
}
/// [`prepare_with_pool`] with a firmware image (M2 Part 2, docs/restructure/firmware-mode.md; empty: none, as
/// [`prepare_with_pool`]): `image` (whole pages, at most `exec::MAX_FIRMWARE_BYTES`) at guest-physical
/// `[4 GiB - its size, 4 GiB)`, read and fetched as RAM, its stores dropped. The backing's RAM span then reaches 4 GiB (address
/// space only: the untouched part is never backed), so the image's backing offset is its guest-physical address's as RAM's
/// is; the resident's alias maps its 2 MiB blocks read-only (`Control::firmware_bytes` tells it the image's size). Each
/// vCPU's shadow tables come from the first `shadow_pool_pages` pages of its pool's reservation (`shadow::POOL_MAX_PAGES`,
/// the default, is all of it; at least `shadow::POOL_MIN_PAGES`): the launch's `machine.shadow_pool_pages`. The store
/// (`cache::store`, shared-code plan section 3) has `shared_code_mib` of code in whole regions (`machine.shared_code_mib`),
/// or by the budget rule when `None` ([`store_regions`]). `debug` are the VM's debug settings ([`crate::debug`]: checked
/// here, then read by every vCPU's [`Area`] and its compiler).
#[allow(clippy::too_many_arguments)]
pub fn prepare_with_firmware(
    resident: &str,
    code_bytes: usize,
    n: usize,
    ram_bytes: usize,
    pool: bool,
    image: &[u8],
    shadow_pool_pages: usize,
    shared_code_mib: Option<usize>,
    debug: Arc<crate::debug::Settings>,
) -> Result<Backing> {
    unsafe extern "C" {
        fn getentropy(buf: *mut u8, len: usize) -> i32;
    }
    let va = random_guest_state_alias(|bytes| {
        // SAFETY: the buffer is writable and 8 bytes, below getentropy's 256-byte limit.
        unsafe { getentropy(bytes.as_mut_ptr(), bytes.len()) }
    })?;
    prepare_at_alias(resident, code_bytes, n, ram_bytes, va, pool, image, shadow_pool_pages, shared_code_mib, debug)
}

/// The host's memory (`hw.memsize`; 8 GiB when it cannot be read).
fn host_memory() -> u64 {
    let mut mem: u64 = 0;
    let mut len = size_of::<u64>();
    // SAFETY: `hw.memsize` is a u64; `len` its size.
    let ok = unsafe {
        libc::sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut mem).cast(), &mut len, std::ptr::null_mut(), 0)
    } == 0;
    if ok { mem } else { 8 << 30 }
}
/// The unified D9 budget for a guest of `ram_bytes` on this host: `shared_code_mib` in whole regions
/// (`machine.shared_code_mib`), else the automatic D9 rule accounting for guest RAM, macOS, pool, global state,
/// `n` vCPUs' private spans, elastic answer cap, and store backing (a smaller store when the wanted one does not fit).
pub fn store_budget(
    ram_bytes: usize,
    n: usize,
    code_bytes: usize,
    shadow_pool_pages: usize,
    pool_bytes: usize,
    shared_code_mib: Option<usize>,
) -> Result<cache::store::Budget> {
    store_budget_with_answer_mb(
        ram_bytes,
        n,
        code_bytes,
        shadow_pool_pages,
        pool_bytes,
        shared_code_mib,
        None,
    )
}
fn store_budget_with_answer_mb(
    ram_bytes: usize,
    n: usize,
    code_bytes: usize,
    shadow_pool_pages: usize,
    pool_bytes: usize,
    shared_code_mib: Option<usize>,
    answer_mb_bytes: Option<u64>,
) -> Result<cache::store::Budget> {
    let host = host_memory();
    let (desired_ans, min_ans) = answer_cap_bounds(host, Some(ram_bytes as u64), answer_mb_bytes);
    match shared_code_mib {
        Some(mib) => {
            let r = cache::store::regions_for_mib(mib as u64).ok_or_else(|| shared_code_error(mib))?;
            Ok(cache::store::budget_for_regions(
                r,
                ram_bytes as u64,
                host,
                n as u64,
                shadow_pool_pages as u64,
                pool_bytes as u64,
                desired_ans,
                min_ans,
            ))
        }
        None => Ok(cache::store::budget(
            ram_bytes as u64,
            host,
            n as u64,
            code_bytes as u64,
            shadow_pool_pages as u64,
            pool_bytes as u64,
            desired_ans,
            min_ans,
        )),
    }
}
/// The store's layout and the answer cap the budget leaves ([`store_budget_with_answer_mb`]).
fn store_layout(
    ram_bytes: usize,
    n: usize,
    code_bytes: usize,
    shadow_pool_pages: usize,
    pool_bytes: usize,
    shared_code_mib: Option<usize>,
    answer_mb_bytes: Option<u64>,
) -> Result<(cache::store::Layout, usize)> {
    let budget =
        store_budget_with_answer_mb(ram_bytes, n, code_bytes, shadow_pool_pages, pool_bytes, shared_code_mib, answer_mb_bytes)?;
    let answer_cap = usize::try_from(budget.answer_cap).unwrap_or(usize::MAX);
    let layout = cache::store::Layout::new(budget.store_regions, exec::ram_end(ram_bytes as u64));
    assert!(layout.valid());
    Ok((layout, answer_cap))
}
fn shared_code_error(mib: usize) -> String {
    let most = cache::store::MAX_REGIONS * cache::store::REGION_CODE >> 20;
    format!("{mib}: from 1 to {most} MiB (whole regions of {} MiB, at most {})", cache::store::REGION_CODE >> 20, cache::store::MAX_REGIONS)
}
/// A launch's store size (`machine.shared_code_mib`, decimal MiB), checked as [`prepare_with_firmware`] checks it.
pub fn parse_shared_code_mib(text: &str) -> Result<usize> {
    let mib: usize = text.parse().map_err(|_| format!("bad size {text:?}"))?;
    match cache::store::regions_for_mib(mib as u64) {
        Some(_) => Ok(mib),
        None => Err(shared_code_error(mib)),
    }
}
/// The refusal of a pool size outside [`shadow::pool_pages_valid`]'s range (`machine.shadow_pool_pages`).
fn shadow_pool_error(pages: usize) -> String {
    format!("{pages}: from {} to {} pages", shadow::POOL_MIN_PAGES, shadow::POOL_MAX_PAGES)
}
/// A launch's shadow-pool size (`machine.shadow_pool_pages`, decimal pages), checked as [`prepare_with_firmware`] checks it.
pub fn parse_shadow_pool_pages(text: &str) -> Result<usize> {
    let pages: usize = text.parse().map_err(|_| format!("bad count {text:?}"))?;
    match shadow::pool_pages_valid(pages as u64) {
        true => Ok(pages),
        false => Err(shadow_pool_error(pages)),
    }
}

fn random_guest_state_alias(fill: impl FnOnce(&mut [u8; 8]) -> i32) -> Result<u64> {
    let mut bytes = [0; 8];
    if fill(&mut bytes) != 0 {
        return Err(format!(
            "guest-state alias entropy: {}",
            std::io::Error::last_os_error()
        ));
    }
    // Uniform among all 2^27 pages; no fallback to a fixed, time-derived or process-derived address.
    let mask = (exec::GUEST_STATE_SLOT.end - exec::GUEST_STATE_SLOT.start - 1) & !4095;
    Ok(exec::GUEST_STATE_SLOT.start + (u64::from_ne_bytes(bytes) & mask))
}

/// Deterministic alias selection for test drivers only, before any tables are populated. Production always uses entropy.
#[cfg(feature = "testing")]
pub fn prepare_with_guest_state_alias(
    resident: &str,
    code_bytes: usize,
    n: usize,
    ram_bytes: usize,
    va: u64,
    pool: bool,
    image: &[u8],
    shadow_pool_pages: usize,
    shared_code_mib: Option<usize>,
    debug: Arc<crate::debug::Settings>,
) -> Result<Backing> {
    prepare_at_alias(resident, code_bytes, n, ram_bytes, va, pool, image, shadow_pool_pages, shared_code_mib, debug)
}

#[allow(clippy::too_many_arguments)]
fn prepare_at_alias(
    resident: &str,
    code_bytes: usize,
    n: usize,
    ram_bytes: usize,
    va: u64,
    pool: bool,
    image: &[u8],
    shadow_pool_pages: usize,
    shared_code_mib: Option<usize>,
    debug: Arc<crate::debug::Settings>,
) -> Result<Backing> {
    prepare_at_alias_with_answer_mb(
        resident,
        code_bytes,
        n,
        ram_bytes,
        va,
        pool,
        image,
        shadow_pool_pages,
        shared_code_mib,
        None,
        debug,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_at_alias_with_answer_mb(
    resident: &str,
    code_bytes: usize,
    n: usize,
    ram_bytes: usize,
    va: u64,
    pool: bool,
    image: &[u8],
    shadow_pool_pages: usize,
    shared_code_mib: Option<usize>,
    answer_mb_bytes: Option<u64>,
    debug: Arc<crate::debug::Settings>,
) -> Result<Backing> {
    debug.validate()?;
    if !shadow::pool_pages_valid(shadow_pool_pages as u64) {
        return Err(shadow_pool_error(shadow_pool_pages));
    }
    if !exec::guest_state_alias_valid(va) {
        return Err(format!(
            "guest-state alias {va:#x}: an aligned page inside the reserved slot is required"
        ));
    }
    if !(1..=cache::MAX_VCPUS).contains(&n) {
        return Err(format!(
            "{n} vCPUs: the execution mode runs 1 to {}",
            cache::MAX_VCPUS
        ));
    }
    if ram_bytes == 0 || ram_bytes % cache::BLOCK != 0 || ram_bytes > exec::MAX_GUEST_RAM_BYTES {
        return Err(format!(
            "guest RAM of {ram_bytes:#x} bytes: a nonzero 2 MiB multiple up to {:#x}",
            exec::MAX_GUEST_RAM_BYTES
        ));
    }
    let firmware = image.len() as u64;
    if firmware != 0 && !exec::firmware_size(firmware) {
        return Err(format!(
            "firmware image of {firmware:#x} bytes: whole 4 KiB pages, at most {:#x}",
            exec::MAX_FIRMWARE_BYTES
        ));
    }
    let most_code = (cache::store::MAX_REGIONS * cache::store::REGION_CODE) as usize;
    if !(cache::MAX_BLOCK_BYTES..=most_code).contains(&code_bytes) {
        return Err(format!(
            "code cache of {code_bytes} bytes: it must hold the largest block ({} bytes) and at most {most_code} bytes (the \
             largest store)",
            cache::MAX_BLOCK_BYTES,
        ));
    }
    let pool_layout = if pool {
        pool_layout_from(&debug)?
    } else {
        natemu_abi::pool::PRODUCTION
    };
    let pool_bytes = if pool { pool_layout.mapped_bytes() } else { 0 };
    // The store follows the last block: its code, records and lookup spans, one for the VM.
    let (store, answer_cap) =
        store_layout(ram_bytes, n, code_bytes, shadow_pool_pages, pool_bytes, shared_code_mib, answer_mb_bytes)?;
    // Each vCPU's private code row is its head alone (one mapping block), which every region of the store's row aliases.
    let stride = exec::BACKING_BYTES + cache::PRIVATE_CODE_BYTES;
    let store_offset = n * stride;
    // The pool's span follows the store and precedes guest RAM, so RAM stays the backing's last bytes (N7).
    let pool_offset = store_offset + store.backing_bytes() as usize;
    let ram_offset = pool_offset + pool_bytes;
    let ram_span = exec::ram_end(ram_bytes as u64) as usize;
    // (A firmware image lies below 4 GiB, at its guest-physical offset in the span.)
    let ram_span = if firmware != 0 {
        ram_span.max(exec::FIRMWARE_END as usize)
    } else {
        ram_span
    };
    let memory = Memory::with_size(ram_offset + ram_span)?;
    let image_end = load_resident(&memory, resident)?;
    for v in 0..n {
        let base = v * stride;
        if v > 0 {
            memory.replicate_resident_text(base, image_end);
        }
        let mut spans = resident_text(base);
        let own = |offset, bytes| Span::data(offset, bytes, base + offset);
        spans.extend([
            own(SHARED_OFFSET, 4096),
            own(exec::STATE_OFFSET, 4096),
            own(exec::FRAME_OFFSET, exec::frame::BYTES),
            own(exec::WAKE_OFFSET, 4096),
            own(
                (STACK_TOP - PRIVATE) as usize - exec::STACK_BYTES,
                exec::STACK_BYTES,
            ),
            own((EXCEPTION_STACK_TOP - PRIVATE) as usize - 0x1_4000, 0x1_4000),
            own(exec::STAGING_OFFSET, exec::STAGING_BYTES),
            Span::data(
                (exec::GUEST_RAM_VA - PRIVATE) as usize,
                ram_bytes.min(exec::LOW_RAM_END as usize),
                ram_offset,
            ),
            Span::data(
                (cache::META_VA - PRIVATE) as usize,
                cache::META_BYTES,
                base + cache::META_OFFSET,
            ),
            Span::data(
                (cache::LOOKUP_VA - PRIVATE) as usize,
                cache::LOOKUP_BYTES,
                base + cache::LOOKUP_OFFSET,
            ),
            Span::data(
                (cache::GLOBAL_VA - PRIVATE) as usize,
                cache::GLOBAL_BYTES,
                cache::GLOBAL_OFFSET,
            ),
        ]);
        if pool {
            spans.push(Span::read_only(
                (cache::POOL_VA - PRIVATE) as usize,
                pool_bytes,
                pool_offset,
            ));
        }
        if firmware != 0 {
            // The 2 MiB blocks holding the image, read-only: the resident drops the guest's stores to it, and a store that
            // reached the alias would halt it rather than change the image. Their bytes below the image are no guest
            // memory (unassigned, as on a PC).
            let base = (exec::FIRMWARE_END - firmware) as usize & !(cache::BLOCK - 1);
            spans.push(Span::read_only(
                (exec::GUEST_RAM_VA - PRIVATE) as usize + base,
                exec::FIRMWARE_END as usize - base,
                ram_offset + base,
            ));
        }
        if ram_bytes as u64 > exec::LOW_RAM_END {
            spans.push(Span::data(
                (exec::GUEST_RAM_VA - PRIVATE + exec::HIGH_RAM_START) as usize,
                ram_bytes - exec::LOW_RAM_END as usize,
                ram_offset + exec::HIGH_RAM_START as usize,
            ));
        }
        private_space(&memory, base, &spans, true);
        // Generated code runs at EL0 from the code area (EL0 execute-only); the resident writes it through its alias.
        crate::memory::map_head(&memory, base);
        // The store, at the same addresses in every vCPU, each region behind this vCPU's own head.
        crate::memory::map_store(&memory, base, store_offset, store);
        // The guest-state page's EL0 alias (x28 of generated code), backed by the frame page (G1).
        guest_state_alias(&memory, base, base + exec::FRAME_OFFSET, va, Some(base + cache::LOOKUP_OFFSET + cache::DL1));
        // SAFETY: Control is plain integers; the resident owns everything but the capacity.
        let mut control: cache::Control = unsafe { std::mem::zeroed() };
        control.ram_bytes = ram_bytes as u64;
        control.firmware_bytes = firmware;
        control.guest_state_va = va;
        control.shadow_pool_pages = shadow_pool_pages as u64;
        control.store_regions = store.regions;
        control.meta_used = cache::FIRST_RECORD_OFFSET;
        control.away = 1;
        memory.write_record(base + cache::LOOKUP_OFFSET + cache::CONTROL, control);
        // SAFETY: Shared is plain integers; all-zero is its empty value.
        let mut shared: Shared = unsafe { std::mem::zeroed() };
        shared.mode = exec::MODE;
        memory.write_record(base + SHARED_OFFSET, shared);
        memory.flush_instruction_cache(base, resident::BOOT_END);
        if image_end > resident::TEXT_OFFSET {
            memory.flush_instruction_cache(base + resident::TEXT_OFFSET, image_end - resident::TEXT_OFFSET);
        }
    }
    // The store's header (`cache::store::Header`): its size, away = 1 per vCPU, epoch = 1, limits, and dispatcher slots.
    let d = &debug.store;
    let code_limit = store_bound("code_limit", d.code_limit, store.code_bytes(), 1, store.code_bytes())?;
    let min_record_limit = cache::FIRST_RECORD_OFFSET + size_of::<cache::Block>() as u64;
    let record_limit =
        store_bound("record_limit", d.record_limit, store.records_bytes(), min_record_limit, store.records_bytes())?;
    let l2_slots = store.l2_bytes() / 8;
    let l2_limit = store_bound("l2_limit", d.l2_limit, l2_slots / 2, 1, l2_slots)?;
    let l2_window = store_bound("l2_window", d.l2_window, l2_slots, 1, l2_slots)?;
    let region_chunk_cap = store_bound(
        "region_chunks",
        d.region_chunks,
        cache::store::CHUNKS_PER_REGION,
        1,
        cache::store::CHUNKS_PER_REGION,
    )?;
    let store_test = d.trampoline_test;
    // SAFETY: Header is plain integers; all-zero is its empty value.
    let mut header: cache::store::Header = unsafe { std::mem::zeroed() };
    (header.regions, header.guest_pages, header.away, header.slot_contexts) = (
        store.regions,
        store.guest_pages,
        [1; cache::MAX_VCPUS],
        [cache::NO_CONTEXT; cache::DISPATCH_SLOTS],
    );
    header.epoch = 1;
    header.code_limit = code_limit;
    header.record_limit = record_limit;
    header.l2_slots = l2_slots;
    header.l2_limit = l2_limit;
    header.l2_window = l2_window;
    header.region_chunk_cap = region_chunk_cap;
    header.test_reserved = u64::from(store_test);
    memory.write_record(store_offset + store.lookup_at() as usize, header);
    // U3: `synced[v]` all ones: a vCPU that has not started (or is in its resident) holds up no link.
    for v in 0..cache::MAX_VCPUS {
        memory_u64(&memory, store_offset + store.lookup_at() as usize + cache::store::synced_at(v) as usize).store(u64::MAX, SeqCst);
    }
    // Before any vCPU runs: the image's bytes, through the backing (the guest's view of them is read-only).
    if firmware != 0 {
        memory.copy(ram_offset + (exec::FIRMWARE_END - firmware) as usize, image);
    }
    // SAFETY: the alias is the backing's last `ram_span` bytes, alive as long as the Backing holding this value.
    let ram = unsafe { exec::guest_ram(ram_bytes as u64, memory.0 as u64 + ram_offset as u64) };
    // SAFETY: as `ram`; the image lies in the same span.
    let readable = unsafe { exec::guest_memory(ram_bytes as u64, firmware, memory.0 as u64 + ram_offset as u64) };
    let memory = Arc::new(memory);
    // Zero memory, nothing reading yet: the publisher makes the pool empty and on.
    let pool = pool.then(|| {
        Arc::new(crate::publisher::Publisher::with_layout(
            memory.clone(),
            pool_offset,
            pool_layout,
        ))
    });
    Ok(Backing {
        memory,
        n,
        stride,
        store,
        store_offset,
        answers: AnswerAllowance::new(answer_cap),
        ram,
        readable,
        epoch: unsafe { mach_absolute_time() },
        io_epoch: Mutex::new(0),
        io_counts: io::WindowCounters::default(),
        pool,
        debug,
    })
}
/// Whether this host reports Arm feature `name` (`sysctl hw.optional.arm.<name>` = 1; absent or unreadable: no). Only the
/// probe's sysctl cross-check test uses it: natemu answers from the vCPU's registers ([`crate::probe`]).
#[cfg(test)]
pub fn host_feature(name: &str) -> bool {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            old: *mut std::ffi::c_void,
            len: *mut usize,
            new: *mut std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let key = std::ffi::CString::new(format!("hw.optional.arm.{name}"))
        .expect("no NUL in a feature name");
    let (mut value, mut len) = (0i32, size_of::<i32>());
    // SAFETY: `value` and `len` describe a writable 4-byte buffer; no new value is set.
    let rc = unsafe {
        sysctlbyname(
            key.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    rc == 0 && len == size_of::<i32>() && value == 1
}
/// Sets the vCPU's initial architectural state (before it first runs). `speculation_barriers` turns on the resident's
/// page-walk barriers (PCID plan P1) and, together with the host's FEAT_CSV3, is the sole condition for advertising
/// RDCL_NO: a guest never sees "not susceptible to Meltdown" without the barriers that make it true.
pub fn set_cpu(area: Area, cpu: Cpu, speculation_barriers: bool) -> Result<()> {
    set_cpu_with(area, cpu, speculation_barriers, false)
}
/// [`set_cpu`] for the firmware boot mode (M2 Part 2, docs/restructure/firmware-mode.md): the MSRs at their power-on values
/// (`cpu::power_on_msrs`: the MTRRs disabled, IA32_MTRR_DEF_TYPE 0, no variable range), not the virtual firmware's that
/// [`set_cpu`] gives every other start; the TSC and IA32_ARCH_CAPABILITIES as there.
pub fn set_cpu_at_power_on(area: Area, cpu: Cpu, speculation_barriers: bool) -> Result<()> {
    set_cpu_with(area, cpu, speculation_barriers, true)
}
fn set_cpu_with(area: Area, cpu: Cpu, speculation_barriers: bool, power_on: bool) -> Result<()> {
    let mut state = State::new(area.vcpu as u64, cpu);
    state.vcpus = area.vcpus as u64;
    state.halt_poll_max_us = exec::HALT_POLL_MAX_US;
    area.write_record(exec::STATE_OFFSET, state);
    // The TSC (L5, `natemu_abi::clock::tsc`) is the resident's CNTVCT scaled to TSC_HZ plus this offset: from the shared epoch.
    const _: () = assert!(natemu_abi::cpu_profile::TSC_HZ == 1_000_000_000); // ticks_ns scales like the resident
    let mut msrs = if power_on {
        natemu_abi::cpu::power_on_msrs(area.vcpu == 0)
    } else {
        natemu_abi::cpu::reset_msrs(area.vcpu == 0)
    };
    msrs[natemu_abi::cpu::msr(natemu_abi::cpu::MSR_TSC).unwrap()] =
        ticks_ns(area.epoch).wrapping_neg();
    // The virtual firmware's MTRRs cover the guest RAM this VM has (M1's run-time size, set at prepare).
    let mut control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    control.speculation_barriers = u64::from(speculation_barriers);
    area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, control);
    if !power_on {
        natemu_abi::cpu::firmware_mtrrs(&mut msrs, control.ram_bytes.min(exec::LOW_RAM_END));
    }
    // IA32_ARCH_CAPABILITIES: RDCL_NO only with the barriers on AND a host whose own loads do not pass faulting data on
    // (FEAT_CSV3). Off by default, so a default-command-line guest keeps PTI (owner decision, November 5).
    let rdcl_no = speculation_barriers && crate::probe::csv3()?;
    msrs[natemu_abi::cpu::msr(natemu_abi::cpu::MSR_ARCH_CAPABILITIES).unwrap()] =
        natemu_abi::cpu::arch_capabilities(rdcl_no);
    area.write_record(exec::MSRS_OFFSET, msrs);
    area.write_record(
        exec::ENTROPY_OFFSET,
        exec::Entropy {
            taken: exec::ENTROPY_WORDS as u64,
            words: [0; exec::ENTROPY_WORDS],
        },
    );
    refill_entropy(area);
    set_lapic(area, natemu_abi::lapic::RESET);
    Ok(())
}
/// Sets the vCPU's local APIC record (X3) and the word peers match IPI destinations against, from its reset
/// IA32_APIC_BASE (before it first runs).
pub fn set_lapic(area: Area, l: natemu_abi::lapic::Lapic) {
    area.write_record(exec::LAPIC_OFFSET, l);
    let base = natemu_abi::cpu::reset_msrs(area.vcpu == 0)
        [natemu_abi::cpu::msr(natemu_abi::cpu::MSR_APIC_BASE).unwrap()];
    let word = natemu_abi::lapic::published(base, &l, area.vcpu as u64);
    event_word(
        area.memory,
        area.vcpu,
        std::mem::offset_of!(cache::Events, apic),
    )
    .store(word, SeqCst);
}
/// The re-armable mailbox's record (before the vCPU first runs): the mailbox's address and the firmware's wake state.
pub fn set_wake(area: Area, mailbox: u64, cpu: exec::Cpu) {
    area.write_record(
        exec::WAKE_OFFSET,
        exec::Wake {
            mailbox,
            vector: 0,
            rearms: 0,
            tests: 0,
            cpu,
        },
    );
}
/// The vCPU's re-armable mailbox record (its resident's counts once it runs).
pub fn wake(area: Area) -> exec::Wake {
    area.read_record(exec::WAKE_OFFSET)
}
/// The vCPU's local APIC record (X3; the resident's once it runs).
pub fn lapic(area: Area) -> natemu_abi::lapic::Lapic {
    area.read_record(exec::LAPIC_OFFSET)
}
/// Tops up the vCPU's entropy pool (RDRAND, [`exec::Entropy`]) while it is in the host: the words it took are replaced
/// from the host's entropy source (`getentropy`, macOS's kernel CSPRNG). If the source fails, the pool stays as it is
/// and an empty pool makes RDRAND return CF = 0 (its architectural failure), never a predictable value.
fn refill_entropy(area: Area) {
    unsafe extern "C" {
        fn getentropy(buf: *mut u8, len: usize) -> i32;
    }
    let mut pool: exec::Entropy = area.read_record(exec::ENTROPY_OFFSET);
    let taken = (pool.taken as usize).min(exec::ENTROPY_WORDS);
    if taken == 0 {
        return;
    }
    let mut fresh = [0u64; exec::ENTROPY_WORDS];
    // SAFETY: `fresh` is 256 bytes, getentropy's maximum.
    if unsafe { getentropy(fresh.as_mut_ptr().cast(), 8 * taken) } == 0 {
        pool.words[..taken].copy_from_slice(&fresh[..taken]);
        pool.taken = 0;
        area.write_record(exec::ENTROPY_OFFSET, pool);
    }
}
/// Enters the vCPU at the resident in its window, its tables tagged with its own ASIDs (2v + 2 for its supervisor
/// shadow space, loaded at boot; the resident uses 2v + 3 for its user space), as GIC vCPU `area.vcpu` with its peer
/// doorbell enabled (`doorbell`; disabled only by a test driver's never-answering peer).
pub fn enter(cpu: &Vcpu, area: Area, doorbell: bool) -> Result<()> {
    // 8-bit ASIDs, never 0.
    // (M2 checkpoint C: the resident's third, for the compat root, lies above both: `shadow::asids`.)
    const _: () = assert!(2 * cache::MAX_VCPUS + 1 < natemu_abi::shadow::COMPAT_ASID as usize);
    const _: () = assert!(natemu_abi::shadow::COMPAT_ASID as usize + cache::MAX_VCPUS - 1 <= 255);
    cpu.doorbell(area.vcpu, doorbell)?;
    cpu.enter_resident_with_asid(
        area.base,
        natemu_abi::shadow::TCR_BOTH,
        2 * area.vcpu as u8 + 2,
    )?;
    // The startup probe (host features, TSO readback) runs here, in the setup closure's error path, so a refusal is one
    // setup error and not one per started owner.
    crate::probe::startup(cpu, area.debug.translation.hidden()?).map(drop)
}

/// An aligned atomic word in `memory` at absolute byte offset `at`.
fn memory_u64(memory: &Memory, at: usize) -> &AtomicU64 {
    assert!(at % 8 == 0 && at + 8 <= memory.1);
    unsafe { AtomicU64::from_ptr(memory.0.add(at).cast()) }
}
/// The global area word at `offset` (shared by all vCPUs; atomic access only).
fn global_u64(memory: &Memory, offset: usize) -> &AtomicU64 {
    memory_u64(memory, cache::GLOBAL_OFFSET + offset)
}
/// vCPU `v`'s invalidation record: `pending`, or `stale` word `i`.
fn record_word(memory: &Memory, v: usize, i: Option<usize>) -> &AtomicU64 {
    let record = cache::RECORDS + v * size_of::<cache::Record>();
    global_u64(
        memory,
        record + i.map_or(0, |i| std::mem::offset_of!(cache::Record, stale) + 8 * i),
    )
}
/// vCPU `v`'s event record word at `field` (an offset in [`cache::Events`], X2).
fn event_word(memory: &Memory, v: usize, field: usize) -> &AtomicU64 {
    global_u64(
        memory,
        cache::EVENTS + v * size_of::<cache::Events>() + field,
    )
}
/// Test drivers: vCPU `v`'s event record (IRR, pending word, halted, posts...), each word read atomically.
#[cfg(feature = "testing")]
pub fn events_snapshot(memory: &Memory, v: usize) -> [u64; size_of::<cache::Events>() / 8] {
    std::array::from_fn(|i| event_word(memory, v, 8 * i).load(SeqCst))
}
/// `post` value of an NMI (else an interrupt vector, 0..=255).
pub const NMI: u64 = 256;
/// `post` value of an INIT (M2 Part 2; test drivers' event sources): sent as a peer's APIC sends it
/// (`natemu_abi::lapic::startup::init_sent`).
pub const INIT: u64 = 257;
/// Posts `event` (a vector, or [`NMI`]) into vCPU `v`'s event record (X2); the caller then rings its doorbell, which makes
/// it stop precisely and take the event when it is eligible. L4a: `level`, a level-triggered interrupt: its TMR bit is
/// set (else cleared) before the IRR bit, as the LAPIC accepts it (SDM Vol.3 11.8.4), so its EOI is broadcast. Returns
/// whether the target accepted it.
pub fn post(memory: &Memory, v: usize, event: u64, level: bool) -> bool {
    // X3: as from a peer's APIC: an NMI needs the target's APIC hardware enabled, an interrupt also software enabled
    // (SDM Vol.3 11.4.7.2); otherwise the message is not accepted.
    let apic = event_word(memory, v, std::mem::offset_of!(cache::Events, apic)).load(SeqCst);
    let needs = if event == NMI || event == INIT {
        natemu_abi::lapic::HW_ENABLED
    } else {
        natemu_abi::lapic::SW_ENABLED
    };
    if apic & needs == 0 {
        return false;
    }
    match event {
        // The pending word's NMI bit (the word holds INIT and SIPI state too: an OR, not a store).
        NMI => {
            event_word(memory, v, std::mem::offset_of!(cache::Events, pending))
                .fetch_or(cache::pending::NMI, SeqCst);
        }
        INIT => {
            let _ = event_word(memory, v, std::mem::offset_of!(cache::Events, pending)).fetch_update(
                SeqCst,
                SeqCst,
                |w| Some(natemu_abi::lapic::startup::init_sent(w)),
            );
        }
        _ => {
            let w = 8 * (event as usize / 64 % 4);
            let tmr = event_word(memory, v, std::mem::offset_of!(cache::Events, tmr) + w);
            if level {
                tmr.fetch_or(1 << (event % 64), SeqCst)
            } else {
                tmr.fetch_and(!(1 << (event % 64)), SeqCst)
            };
            event_word(memory, v, std::mem::offset_of!(cache::Events, vectors) + w)
                .fetch_or(1 << (event % 64), SeqCst);
        }
    }
    // Perf chunk 14: the post's time, for a `perf` resident's wake latency (kept only while 0: the first since it parked).
    if crate::perf::on() {
        let _ = event_word(memory, v, std::mem::offset_of!(cache::Events, rung)).compare_exchange(
            0,
            unsafe { mach_absolute_time() },
            SeqCst,
            SeqCst,
        );
    }
    event_word(memory, v, std::mem::offset_of!(cache::Events, posts)).fetch_add(1, SeqCst);
    true
}
/// L4b: whether `vector` is still in vCPU `v`'s IRR (posted, not yet accepted into service).
pub(crate) fn pending(memory: &Memory, v: usize, vector: u64) -> bool {
    let w = event_word(
        memory,
        v,
        std::mem::offset_of!(cache::Events, vectors) + 8 * (vector as usize / 64 % 4),
    )
    .load(SeqCst);
    w >> (vector % 64) & 1 != 0
}
/// L4a: vCPU `v`'s published APIC word (what senders match destinations against, `natemu_abi::lapic::published`).
pub(crate) fn published(memory: &Memory, v: usize) -> u64 {
    event_word(memory, v, std::mem::offset_of!(cache::Events, apic)).load(SeqCst)
}
/// Test seam: vCPU `v`'s park state word (`Events::halted`).
#[cfg(test)]
pub(crate) fn set_halted(memory: &Memory, v: usize, word: u64) {
    event_word(memory, v, std::mem::offset_of!(cache::Events, halted)).store(word, SeqCst);
}
/// Test seam: stores vCPU `v`'s published APIC word, and reads a vector's TMR bit.
#[cfg(test)]
pub(crate) fn set_published(memory: &Memory, v: usize, word: u64) {
    event_word(memory, v, std::mem::offset_of!(cache::Events, apic)).store(word, SeqCst);
}
#[cfg(test)]
pub(crate) fn tmr(memory: &Memory, v: usize, vector: u64) -> bool {
    let w = 8 * (vector as usize / 64 % 4);
    event_word(memory, v, std::mem::offset_of!(cache::Events, tmr) + w).load(SeqCst)
        >> (vector % 64)
        & 1
        != 0
}
/// L4a: vCPU `v`'s LINT0 input level (the 8259's output). A rise at an APIC that passes ExtINTs to its core
/// (`natemu_abi::lapic::EXTINT`) counts as a post: true, the caller rings it.
pub(crate) fn set_lint0(memory: &Memory, v: usize, level: bool) -> bool {
    event_word(memory, v, std::mem::offset_of!(cache::Events, lint0))
        .store(u64::from(level), SeqCst);
    let post = level && published(memory, v) & natemu_abi::lapic::EXTINT != 0;
    if post {
        event_word(memory, v, std::mem::offset_of!(cache::Events, posts)).fetch_add(1, SeqCst);
    }
    post
}
/// vCPU `v`'s park state (X3): its `halted` word and its `posts` count, read in that order.
pub fn park_state(memory: &Memory, v: usize) -> (u64, u64) {
    let halted = event_word(memory, v, std::mem::offset_of!(cache::Events, halted)).load(SeqCst);
    (
        halted,
        event_word(memory, v, std::mem::offset_of!(cache::Events, posts)).load(SeqCst),
    )
}
/// A park state in which nothing but a new post can wake the vCPU: halted, its own timer unable to wake it, and every
/// post seen.
pub fn idle((halted, posts): (u64, u64)) -> bool {
    halted & 0xff == 1
        && halted >> cache::HALTED_SEEN_SHIFT == posts & (u64::MAX >> cache::HALTED_SEEN_SHIFT)
}
/// M2 Part 2: vCPU `area.vcpu` starts in the wait-for-SIPI state (an AP the firmware did not start: a boot without the ACPI
/// mailbox, Multiboot, a program driver's `wait-for-sipi` section; its state the INIT or power-on state the caller set).
/// Published in its pending word before any vCPU runs, so a SIPI sent before this one first enters the guest is latched
/// (`cache::pending::WAIT`; the resident's `startup::wait` takes it).
pub fn wait_for_sipi(area: Area) {
    event_word(area.memory, area.vcpu, std::mem::offset_of!(cache::Events, pending))
        .store(cache::pending::WAIT, SeqCst);
}
/// Where vCPU `area.vcpu` waited when its run ended, for the run reports: `sipi` (the wait-for-SIPI state: never started,
/// or parked by an INIT; never reported as halted), `mailbox` (the ACPI wakeup mailbox, never woken), `halted` (HLT), or
/// `None` (it was running).
pub fn waiting(area: Area) -> Option<&'static str> {
    let word = |field| event_word(area.memory, area.vcpu, field).load(SeqCst);
    let state: State = area.read_record(exec::STATE_OFFSET);
    if word(std::mem::offset_of!(cache::Events, pending)) & cache::pending::WAIT != 0 {
        Some("sipi")
    } else if state.mailbox != 0 {
        Some("mailbox")
    } else if word(std::mem::offset_of!(cache::Events, halted)) != 0 {
        Some("halted")
    } else {
        None
    }
}
/// M2 Part 2: vCPU `v`'s pending word (`cache::Events::pending`: NMI, INIT, wait-for-SIPI, a latched SIPI), for reports.
pub fn pending_word(memory: &Memory, v: usize) -> u64 {
    event_word(memory, v, std::mem::offset_of!(cache::Events, pending)).load(SeqCst)
}
/// vCPU `v`'s IRR (`cache::Events::vectors`), for reports.
pub fn irr(memory: &Memory, v: usize) -> [u64; 4] {
    std::array::from_fn(|w| {
        event_word(memory, v, std::mem::offset_of!(cache::Events, vectors) + 8 * w).load(SeqCst)
    })
}
/// Asks vCPU `v` to end its run when it is halted with no event it can take (`stop::HALTED`), or waits for a SIPI with
/// none latched (`stop::WAIT_FOR_SIPI`); the caller rings it.
pub fn end_when_halted(memory: &Memory, v: usize) {
    event_word(memory, v, std::mem::offset_of!(cache::Events, end)).store(1, SeqCst);
}
/// vCPU `area.vcpu`'s shadow resets so far (the resident's counter: evictions, shootdowns, control changes, halts).
pub fn shadow_resets(area: Area) -> u64 {
    global_u64(area.memory, cache::RESETS + 8 * area.vcpu).load(SeqCst)
}
/// K1: vCPU `area.vcpu`'s TLB events and revalidations (`cache::Control`); with M2's data shadows by memory type
/// (`memory_types`: {"UC": n, ...}, the types with a non-zero count) and its UC accesses (`uncached`: instructions run
/// alone for one, the resident's own).
pub fn k1_stats(area: Area) -> K1 {
    let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    // The crash tripwire (`cache::Control::trip`): user-mode faults that look like a crash, on stderr.
    if control.trip_count != 0 {
        let n = control.trip_count;
        eprintln!(
            "natemu: vCPU {} user faults like a crash: {n} (the last {} below)",
            area.vcpu,
            n.min(cache::TRIP_ENTRIES as u64)
        );
        for k in n.saturating_sub(cache::TRIP_ENTRIES as u64)..n {
            let [rip, v, cr2, flags, code_rip, slot, cr3, targets] =
                control.trip[k as usize % cache::TRIP_ENTRIES];
            eprintln!(
                "natemu:   rip {rip:#x} vector {} error {:#x} cr2 {cr2:#x} block flags {:#x} translation {} code rip {code_rip:#x} slot {slot:#x} cr3 {cr3:#x} link targets (low 16 bits) {targets:#x}",
                v & 0xff,
                v >> 8,
                flags & 0xffff_ffff,
                flags >> 32
            );
        }
    }
    // Hot/cold layout (`debug.translation.check_links`): the cache self-check after the run, trampolines included, on stderr.
    if area.debug.translation.check_links {
        match check_links(area) {
            Ok((points, linked)) => eprintln!("natemu: vCPU {} check_links ok: {points} link points, {linked} linked", area.vcpu),
            Err(e) => eprintln!("natemu: vCPU {} check_links FAILED: {e}", area.vcpu),
        }
    }
    let mut k = K1::new(&control);
    k.region_evidence = region_evidence(area);
    let perf: exec::perf::Perf = area.read_record(exec::perf::OFFSET);
    if perf.magic == exec::perf::MAGIC {
        k.dispatch_misses = perf.count[exec::perf::MISS as usize];
    }
    // EL0 sampler (`profile` residents, `natemu_abi::sample`): the ring's counters; the samples themselves go to the
    // `--profile` files.
    {
        let h: natemu_abi::sample::Head = area.read_record(cache::LOOKUP_OFFSET + cache::PCID_STUDY);
        if h.magic == natemu_abi::sample::MAGIC {
            k.profile = Some(serde_json::json!({"written": h.write, "drained": h.read, "lost": h.lost, "bells": h.bells,
                "bells_in_wait": h.bells_in_wait, "unknown_calls": h.unknown_calls}));
        }
    }
    // Code-size study: the live translations with code of their own at the end (blocks, guest bytes, native bytes; hot/cold
    // layout: bytes entered, a split block's hot copy or the whole code, and blocks split). Detached promotion bodies
    // are accounted separately so guest entries are not double-counted.
    for b in placed_blocks(area) {
        if b.flags & (cache::INSTANCE | cache::SYSTEM | cache::STEP | cache::DEAD | cache::DETACHED) == 0
            && b.code_size != 0
            && b.state & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
        {
            k.code_size[0] += 1;
            k.code_size[1] += u64::from(b.guest_bytes);
            k.code_size[2] += u64::from(b.code_size);
            k.code_size[3] += u64::from(if b.hot_size != 0 { b.hot_size } else { b.code_size });
            k.code_size[4] += u64::from(b.hot_size != 0);
            if b.state & cache::BLOCK_UNSHAREABLE != 0 {
                k.unshareable_blocks += 1;
            }
            if b.flags & cache::REGION != 0 {
                k.region_blocks += 1;
                k.region_code_bytes += u64::from(b.code_size);
            }
        } else if b.flags & (cache::INSTANCE | cache::SYSTEM | cache::STEP | cache::DEAD | cache::DETACHED)
            == cache::DETACHED
            && b.code_size != 0
            && b.state & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
        {
            k.detached_blocks += 1;
            k.detached_code_bytes += u64::from(b.code_size);
        }
    }
    k
}
/// PCID gain study counters are all zero (a resident without `pcid-study`).
fn pcid_study_empty(c: &[u64; natemu_abi::execution::cache::pcid_study::COUNT]) -> bool {
    c.iter().all(|&v| v == 0)
}
/// [`k1_stats`]: a vCPU's TLB, code-cache and system-instruction counters (times in us).
#[derive(Debug, Default, serde::Serialize)]
pub struct K1 {
    cr3_loads: u64,
    global_flushes: u64,
    invlpgs: u64,
    revalidated: u64,
    remapped: u64,
    capacity_flushes: u64,
    killed: u64,
    unvalidated: u64,
    tlb_us: u64,
    invlpg_us: u64,
    page_faults: u64,
    page_fault_us: u64,
    scanned: u64,
    memory_types: Members<&'static str, u64>,
    uncached: K1Uncached,
    l1_switches: u64,
    l1_clears: u64,
    flushes: u64,
    flush_us: u64,
    full: [u64; 3],
    /// The store's segment fill (`Control::store_seg`'s stats since the last flush): segments opened, hot bytes abandoned,
    /// cold bytes abandoned, bytes placed.
    segments: [u64; 4],
    /// The store's code fill point in this vCPU's chunks and the metadata arena's bytes: now, at most, and their spans.
    used: [u64; 2],
    peak: [u64; 2],
    capacity: [u64; 2],
    reuse: K1Reuse,
    pool: K1Pool,
    slot_writes: u64,
    kept_resets: u64,
    /// L1 replacement counters (`natemu_abi::execution::cache::L1_NEW_CONFLICT`; `perf` resident builds only).
    l1_counts: [u64; natemu_abi::execution::cache::L1_COUNTS],
    /// Dispatcher misses entered (the `perf` bucket `miss`'s entry count; 0 from a resident built without `perf`). K1's
    /// L1 programs take it as the difference between two runs of one program at different round counts.
    dispatch_misses: u64,
    systems: K1Systems,
    /// PIC study counters (`natemu_abi::pic::count`).
    pic: [u64; natemu_abi::pic::count::COUNTS],
    /// Shared-code plan chunk 3: the private tail's counters (`natemu_abi::execution::cache::tail`).
    tail: [u64; natemu_abi::execution::cache::tail::COUNTS],
    /// Page-currency chunk 0 (`page-study` resident builds only: absent when every counter is zero).
    #[serde(skip_serializing_if = "K1PageStudy::is_empty")]
    page_study: K1PageStudy,
    /// Code-size study: live translations with their own code at the vCPU's end: count, guest bytes, native bytes.
    code_size: [u64; 5],
    /// EL0 sampler counters (`profile` resident builds only).
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<serde_json::Value>,
    /// PCID gain study (`natemu_abi::execution::cache::pcid_study`; `pcid-study` resident builds only).
    #[serde(skip_serializing_if = "pcid_study_empty")]
    pcid_study: [u64; natemu_abi::execution::cache::pcid_study::COUNT],
    /// Page-currency plan chunk 1 (the page record, `Control::pages`) and the fast miss path (fast-miss plan): absent while every
    /// counter is zero.
    #[serde(skip_serializing_if = "K1Page::is_empty")]
    page: K1Page,
    #[serde(skip_serializing_if = "K1FastMiss::is_empty")]
    fast_miss: K1FastMiss,
    /// PCID stage 1 (`natemu_abi::execution::cache::pcid`): absent while every counter is zero.
    #[serde(skip_serializing_if = "K1Pcid::is_empty")]
    pcid: K1Pcid,
    /// Frame-keyed plan: absent while every counter is zero.
    #[serde(skip_serializing_if = "K1Fkeys::is_empty")]
    fkeys: K1Fkeys,
    /// The reverse map of writable shadows (docs/writable-drop.md, `natemu_abi::writers::count`): absent while every
    /// counter is zero.
    #[serde(skip_serializing_if = "writers_empty")]
    writers: [u64; natemu_abi::writers::count::COUNT],
    page_fault_scanned: u64,
    scanned_instances: u64,
    scanned_stale: u64,
    chain_dropped: u64,
    relisted: u64,
    /// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): shadows installed onto regions and remap
    /// shootdowns run (`Control::mapped_installs`, `remaps`); absent while both are zero (always without regions).
    #[serde(skip_serializing_if = "K1Mapped::is_empty")]
    mapped: K1Mapped,
    /// Fault-around plan chunk 2 (`natemu_abi::fault_around::count`, by name): absent while every counter is zero.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    fault_around: std::collections::BTreeMap<&'static str, u64>,
    /// Regions (shared-code plan chunk 2): the regions of the vCPU's code area, and the one the fill point is in.
    regions: [u64; 2],
    /// The store (shared-code plan chunk 2, `cache::store`): its regions (`Control::store_regions`), and the test hook's
    /// counts (`debug.store.trampoline_test`): whether this vCPU wrote the trampoline, the misses its own head served from the
    /// store's last region, and those that were not (`Control::store_wrote`, `store_entries`, `store_foreign`).
    store: [u64; 4],
    /// The resident's CTR_EL0 (`Control::ctr_el0`: what its code synchronization goes by; 0 before it started).
    ctr_el0: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    r3_linker_traps: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    r3_split_completions: u64,
    #[serde(skip_serializing_if = "u64s_zero")]
    store_test_watch_hits: [u64; 2],
    #[serde(skip_serializing_if = "u64s_zero")]
    store_test_shared: [u64; 4],
    #[serde(skip_serializing_if = "u64s_zero")]
    irq_dispatch_sample: [u64; 3],
    #[serde(skip_serializing_if = "u64s_zero")]
    guard_stop_break: [u64; 3],
    #[serde(skip_serializing_if = "u64_zero")]
    dispatch_merged: u64,
    #[serde(skip_serializing_if = "u64s_zero")]
    probe_return_sample: [u64; 7],
    #[serde(skip_serializing_if = "Option::is_none")]
    region_evidence: Option<K1RegionEvidence>,
    barrier_epoch: u64,
    barrier_requests: u64,
    barrier_joins: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    store_full_retries: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    store_contended_retries: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    store_full_fallbacks: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    store_lost_retries: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    store_lost_fallbacks: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    l1_arena_resets: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    block_at_oracle_checks: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    block_at_oracle_mismatches: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    unshareable_blocks: u64,
    /// U2/U3's counters (docs/restructure/u2-u3-impl.md section 6): every field always written, zeros included (the
    /// `u4-*` cases treat a missing field as skipped).
    unified: K1Unified,
    /// EL1 Tier-0 compiler stats (`debug.translation.tier0`), omitted when all zero.
    #[serde(skip_serializing_if = "K1Tier0::is_empty")]
    tier0: K1Tier0,
    #[serde(skip_serializing_if = "K1Promotion::is_empty")]
    promotion: K1Promotion,
    #[serde(skip_serializing_if = "u64_zero")]
    detached_blocks: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    detached_code_bytes: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    region_blocks: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    region_code_bytes: u64,
}
#[derive(Debug, Default, serde::Serialize)]
struct K1Promotion {
    nominated: u64,
    distinct_owners: u64,
    forced_nominations: u64,
    attempts: u64,
    installed: u64,
    placed_detached: u64,
    detached_samples: u64,
    stale_refused: u64,
    unmapped_refused: u64,
    split_gen_refused: u64,
    unsupported_state_refused: u64,
    claim_collisions: u64,
    host_declined: u64,
    pic_ineligible: u64,
    pic_unproved: u64,
    placement_excluded: u64,
    branch_out_of_reach: u64,
    budget_refused: u64,
    oracle_refused: u64,
    revalidation_failed: u64,
    races: u64,
    compile_us: u64,
    compile_ticks: u64,
    committed_bytes: u64,
    abandoned_bytes: u64,
    deferred_queued: u64,
    deferred_expired: u64,
    store_flushes: u64,
    warm_pages: u64,
    turnover_attempts: u64,
    turnover_committed: u64,
    turnover_aborted: u64,
    fallback_stops: u64,
}
impl K1Promotion {
    fn new(p: &cache::PromotionStats) -> Self {
        Self {
            nominated: p.nominated,
            distinct_owners: p.distinct_owners,
            forced_nominations: p.forced_nominations,
            attempts: p.attempts,
            installed: p.installed,
            placed_detached: p.placed_detached,
            detached_samples: p.detached_samples,
            stale_refused: p.stale_refused,
            unmapped_refused: p.unmapped_refused,
            split_gen_refused: p.split_gen_refused,
            unsupported_state_refused: p.unsupported_state_refused,
            claim_collisions: p.claim_collisions,
            host_declined: p.host_declined,
            pic_ineligible: p.pic_ineligible,
            pic_unproved: p.pic_unproved,
            placement_excluded: p.placement_excluded,
            branch_out_of_reach: p.branch_out_of_reach,
            budget_refused: p.budget_refused,
            oracle_refused: p.oracle_refused,
            revalidation_failed: p.revalidation_failed,
            races: p.races,
            compile_us: ticks_ns(p.compile_ticks) / 1000,
            compile_ticks: p.compile_ticks,
            committed_bytes: p.committed_bytes,
            abandoned_bytes: p.abandoned_bytes,
            deferred_queued: p.deferred_queued,
            deferred_expired: p.deferred_expired,
            store_flushes: p.store_flushes,
            warm_pages: p.warm_pages,
            turnover_attempts: p.turnover_attempts,
            turnover_committed: p.turnover_committed,
            turnover_aborted: p.turnover_aborted,
            fallback_stops: p.fallback_stops,
        }
    }
    fn is_empty(&self) -> bool {
        self.nominated
            | self.distinct_owners
            | self.forced_nominations
            | self.attempts
            | self.installed
            | self.placed_detached
            | self.detached_samples
            | self.stale_refused
            | self.unmapped_refused
            | self.split_gen_refused
            | self.unsupported_state_refused
            | self.claim_collisions
            | self.host_declined
            | self.pic_ineligible
            | self.pic_unproved
            | self.placement_excluded
            | self.branch_out_of_reach
            | self.budget_refused
            | self.oracle_refused
            | self.revalidation_failed
            | self.races
            | self.compile_ticks
            | self.committed_bytes
            | self.abandoned_bytes
            | self.deferred_queued
            | self.deferred_expired
            | self.store_flushes
            | self.warm_pages
            | self.turnover_attempts
            | self.turnover_committed
            | self.turnover_aborted
            | self.fallback_stops
            == 0
    }
}
/// [`cache::PromotionStats`] on one line for `debug.run.counters`.
pub fn promotion_json(p: &cache::PromotionStats) -> String {
    serde_json::to_string(&K1Promotion::new(p)).expect("promotion counters serialize")
}
#[derive(Debug, Default, serde::Serialize)]
struct K1Tier0 {
    blocks_compiled: u64,
    blocks_cut: u64,
    blocks_system: u64,
    blocks_cross_page: u64,
    blocks_full: u64,
    code_bytes: u64,
    guest_bytes: u64,
    guest_insns: u64,
    mark_us: u64,
    decode_us: u64,
    emit_us: u64,
    icache_us: u64,
    publish_us: u64,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    stop_index: std::collections::BTreeMap<String, u64>,
}
impl K1Tier0 {
    fn new(t: &cache::Tier0Stats) -> Self {
        let stop_index = t
            .stop_index
            .iter()
            .enumerate()
            .filter(|&(_, &n)| n != 0)
            .map(|(i, &n)| {
                let key = if i >= 256 {
                    format!("0f_{:02x}", i - 256)
                } else {
                    format!("{i:02x}")
                };
                (key, n)
            })
            .collect();
        Self {
            blocks_compiled: t.blocks_compiled,
            blocks_cut: t.blocks_cut,
            blocks_system: t.blocks_system,
            blocks_cross_page: t.blocks_cross_page,
            blocks_full: t.blocks_full,
            code_bytes: t.code_bytes,
            guest_bytes: t.guest_bytes,
            guest_insns: t.guest_insns,
            mark_us: ticks_ns(t.mark_ticks) / 1000,
            decode_us: ticks_ns(t.decode_ticks) / 1000,
            emit_us: ticks_ns(t.emit_ticks) / 1000,
            icache_us: ticks_ns(t.icache_ticks) / 1000,
            publish_us: ticks_ns(t.publish_ticks) / 1000,
            stop_index,
        }
    }
    fn is_empty(&self) -> bool {
        self.blocks_compiled
            | self.blocks_cut
            | self.blocks_system
            | self.blocks_cross_page
            | self.blocks_full
            | self.code_bytes
            | self.guest_bytes
            | self.guest_insns
            == 0
            && self.stop_index.is_empty()
    }
}
/// [`cache::Unified`] by name.
#[derive(Debug, serde::Serialize)]
struct K1Unified {
    adoptions: u64,
    adoption_refills: u64,
    lost_cases: u64,
    admit_stale: u64,
    admit_flushed: u64,
    refusals: u64,
    refusals_debug: u64,
    spec_misses: u64,
    kills: u64,
    kill_kicks: u64,
    drains: u64,
    drained_entries: u64,
    ctlb_drained: u64,
    gen16_wraps: u64,
    l1_emptied: std::collections::BTreeMap<&'static str, u64>,
    lin_walked: u64,
    resets: std::collections::BTreeMap<&'static str, u64>,
    pool_calls: u64,
    pool_calls_after_reset: u64,
    link_trips: u64,
    links_local: u64,
    links_guarded: u64,
    links_checked: u64,
    links_deferred_synced: u64,
    links_armed: u64,
    links_lost: u64,
    links_far: u64,
    guard_misses: u64,
    guard_miss_dead: u64,
    transfers: std::collections::BTreeMap<&'static str, [u64; 2]>,
    /// U6 experiment 1 (`cache::unified::{NO_LINK, CHECKED_BY, CHECKED_TO, COLD_EXITS}`).
    link_none: std::collections::BTreeMap<&'static str, u64>,
    links_checked_by: std::collections::BTreeMap<&'static str, u64>,
    transfers_checked: std::collections::BTreeMap<&'static str, [u64; 2]>,
    transfers_checked_pic: [u64; 2],
    cold_exits_by: std::collections::BTreeMap<&'static str, u64>,
    guard_forwards: u64,
    guard_checked: u64,
    forward_none: std::collections::BTreeMap<&'static str, u64>,
    guard_misses_global: u64,
    gtlb_fills: u64,
    gtlb_unfilled: u64,
    gtlb_clears: u64,
    gtlb_invalidated: u64,
    gtlb_drained: u64,
    links_guarded_sup: u64,
    links_guarded_pic: u64,
    guard_misses_pic: u64,
    synced_kicks: u64,
    transfers_checked_far: [u64; 2],
    links_queued: u64,
    links_queue_made: u64,
    low_cr3_entries: u64,
    l1_direct_fills: u64,
    sys_current_misses: u64,
    l2_finds: std::collections::BTreeMap<&'static str, u64>,
    l2_read: std::collections::BTreeMap<&'static str, u64>,
}
/// [`cache::Unified`] as the K1 report writes it, on one line.
pub fn unified_json(u: &cache::Unified) -> String {
    serde_json::to_string(&K1Unified::from(u)).expect("counters serialize")
}
impl Default for K1Unified {
    fn default() -> Self {
        Self::from(&cache::Unified::default())
    }
}
impl From<&cache::Unified> for K1Unified {
    fn from(u: &cache::Unified) -> Self {
        Self {
            adoptions: u.adoptions,
            adoption_refills: u.adoption_refills,
            lost_cases: u.lost_cases,
            admit_stale: u.admit_stale,
            admit_flushed: u.admit_flushed,
            refusals: u.refusals,
            refusals_debug: u.refusals_debug,
            spec_misses: u.spec_misses,
            kills: u.kills,
            kill_kicks: u.kill_kicks,
            drains: u.drains,
            drained_entries: u.drained_entries,
            ctlb_drained: u.ctlb_drained,
            gen16_wraps: u.gen16_wraps,
            l1_emptied: cache::unified::EMPTIED.into_iter().zip(u.l1_emptied).collect(),
            lin_walked: u.lin_walked,
            resets: cache::unified::RESETS.into_iter().zip(u.resets).collect(),
            pool_calls: u.pool_calls,
            pool_calls_after_reset: u.pool_calls_after_reset,
            link_trips: u.link_trips,
            links_local: u.links_local,
            links_guarded: u.links_guarded,
            links_checked: u.links_checked,
            links_deferred_synced: u.links_deferred_synced,
            links_armed: u.links_armed,
            links_lost: u.links_lost,
            links_far: u.links_far,
            guard_misses: u.guard_misses,
            guard_miss_dead: u.guard_miss_dead,
            transfers: cache::unified::FORMS.into_iter().zip(u.transfers).collect(),
            link_none: cache::unified::NO_LINK.into_iter().zip(u.link_none).collect(),
            links_checked_by: cache::unified::CHECKED_BY.into_iter().zip(u.links_checked_by).collect(),
            transfers_checked: cache::unified::CHECKED_TO.into_iter().zip(u.transfers_checked).collect(),
            transfers_checked_pic: u.transfers_checked_pic,
            cold_exits_by: cache::unified::COLD_EXITS.into_iter().zip(u.cold_exits_by).collect(),
            guard_forwards: u.guard_forwards,
            guard_checked: u.guard_checked,
            forward_none: cache::unified::NO_FORWARD.into_iter().zip(u.forward_none).collect(),
            guard_misses_global: u.guard_misses_global,
            gtlb_fills: u.gtlb_fills,
            gtlb_unfilled: u.gtlb_unfilled,
            gtlb_clears: u.gtlb_clears,
            gtlb_invalidated: u.gtlb_invalidated,
            gtlb_drained: u.gtlb_drained,
            links_guarded_sup: u.links_guarded_sup,
            links_guarded_pic: u.links_guarded_pic,
            guard_misses_pic: u.guard_misses_pic,
            synced_kicks: u.synced_kicks,
            transfers_checked_far: u.transfers_checked_far,
            links_queued: u.links_queued,
            links_queue_made: u.links_queue_made,
            low_cr3_entries: u.low_cr3_entries,
            l1_direct_fills: u.l1_direct_fills,
            sys_current_misses: u.sys_current_misses,
            l2_finds: cache::unified::L2_PROBES.into_iter().zip(u.l2_finds).collect(),
            l2_read: cache::unified::L2_PROBES.into_iter().zip(u.l2_read).collect(),
        }
    }
}
#[derive(Debug, Default, serde::Serialize)]
struct K1RegionEvidence {
    checked_edges: Vec<K1CheckedEdge>,
    /// U3: this vCPU's blocks' exits linked directly, read from the store's words: to a block's entry (local) and to a
    /// guard stub's first word (guarded).
    local_edges: Vec<K1DirectEdge>,
    guarded_edges: Vec<K1DirectEdge>,
    probing_stubs: Vec<K1ProbingStub>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    guarded_targets: Vec<K1GuardedTarget>,
}
#[derive(Debug, Default, serde::Serialize)]
struct K1GuardedTarget {
    rip: u64,
    region: u64,
    body_entry_offset: u64,
    guard_entry_offset: u64,
}
#[derive(Debug, Default, serde::Serialize)]
struct K1CheckedEdge {
    source_id: u32,
    source_rip: u64,
    target_rip: u64,
    svc_offset: u64,
    slot_target_offset: u64,
    source_region: u64,
    slot_region: u64,
    slot_active_for_source_ctx: bool,
    source_translation: bool,
    target_body_region: u64,
}
/// U3: a direct link as its word stands in the store (L-b in the exit's trampoline, L-s in its `svc` word).
#[derive(Debug, Default, serde::Serialize)]
struct K1DirectEdge {
    source_rip: u64,
    /// The exit's RIP (its link point's target).
    exit_rip: u64,
    /// The RIP of the block (of any vCPU) whose entry or guard stub the word branches to.
    target_rip: u64,
    /// The link is in the exit's `svc` word (L-s), not its trampoline (L-b).
    in_svc: bool,
    /// Local: the word enters the target's body (its first word, or the word after an x87 run test's two).
    enters_body: bool,
    source_pic: bool,
}
#[derive(Debug, Default, serde::Serialize)]
struct K1ProbingStub {
    block_rip: u64,
    stub_offset: u64,
    adr_return_pc: u64,
    probe_target_offset: u64,
    stub_region: u64,
    in_hot_copy: bool,
    hot_continuation_offset: u64,
    continuation_offset: u64,
}
fn u64_zero(v: &u64) -> bool {
    *v == 0
}
fn u64s_zero<const N: usize>(v: &[u64; N]) -> bool {
    v.iter().all(|&x| x == 0)
}
#[derive(Debug, Default, serde::Serialize)]
struct K1Mapped {
    installs: u64,
    remaps: u64,
}
impl K1Mapped {
    fn is_empty(&self) -> bool {
        self.installs | self.remaps == 0
    }
}
fn writers_empty(w: &[u64; natemu_abi::writers::count::COUNT]) -> bool {
    w.iter().all(|&n| n == 0)
}
/// The frame-keyed plan's counters (docs/work/frame-keyed-plan.md): templates found in the shared L2 and of them those
/// the old hint table had lost.
#[derive(Debug, Default, serde::Serialize)]
struct K1Fkeys {
    found: u64,
    lost: u64,
    /// Step 1b: INVLPG and #PF scans of the L1 fill lists for shared translations' entries, the list slots looked at, the
    /// entries emptied.
    tl1_scans: u64,
    tl1_scanned: u64,
    tl1_emptied: u64,
    /// Plan 8.2: guard stubs that missed; the code TLB's fills, conflicts, whole clears, page clears.
    guard_misses: u64,
    #[serde(skip_serializing_if = "u64_zero")]
    guard_miss_elr: u64,
    ctlb_fills: u64,
    ctlb_conflicts: u64,
    ctlb_clears: u64,
    ctlb_invalidated: u64,
}
impl K1Fkeys {
    fn is_empty(&self) -> bool {
        self.found
            | self.lost
            | self.tl1_scans
            | self.tl1_scanned
            | self.tl1_emptied
            | self.guard_misses
            | self.guard_miss_elr
            | self.ctlb_fills
            | self.ctlb_conflicts
            | self.ctlb_clears
            | self.ctlb_invalidated
            == 0
    }
}
/// `Control::pages` and its counters: fetch walks made, record hits, check-mode differences, 2 MiB leaves not recorded.
#[derive(Debug, Default, serde::Serialize)]
struct K1Page {
    mode: u64,
    walks: u64,
    hits: u64,
    disagree: u64,
    split_2m: u64,
}
impl K1Page {
    fn is_empty(&self) -> bool {
        self.walks | self.hits | self.disagree | self.split_2m == 0
    }
}
/// The fast miss path: misses it served from the exit's frame, and the ones it declined by reason
/// (`natemu_abi::execution::cache::fast_decline`).
#[derive(Debug, Default, serde::Serialize)]
struct K1FastMiss {
    taken: u64,
    declined: Members<&'static str, u64>,
}
impl K1FastMiss {
    fn is_empty(&self) -> bool {
        self.taken == 0 && self.declined.0.is_empty()
    }
}
/// PCID stage 1 (docs/restructure/pcid-design.md section 5, `natemu_abi::execution::cache::pcid`): CR3 loads by form
/// (`held`: bit 63 set to a PCID made current since its last invalidation; `cold`: bit 63 set to another; `flush`: bit 63
/// clear, another value; `same`: bit 63 clear, CR3's value), the demand shadow installs after each form's loads (until the
/// vCPU's next load; `before`: before its first), INVPCIDs by type 0..3, and the distinct PCIDs made current.
#[derive(Debug, Default, serde::Serialize)]
struct K1Pcid {
    loads: Members<&'static str, u64>,
    installs: Members<&'static str, u64>,
    invpcid: [u64; 4],
    distinct: u64,
    /// PCID stage 2: the shadow slots (`Control::pcid_slots`) and what CR3 loads did with them (`cache::pcid_switch`).
    slots: u64,
    switch: Members<&'static str, u64>,
    /// PCID stage 3: the code TLB's saves and restores (`cache::pcid_code`).
    code: Members<&'static str, u64>,
    /// Non-PCID (`CR4.PCIDE == 0`) slot validation outcomes (`cache::root_cache_stat`).
    root_cache: Members<&'static str, u64>,
    /// PCID check mode (`debug.pcid.check`): loads checked and entries compared (`Control::pcid_checks`).
    check: [u64; 2],
}
impl K1Pcid {
    fn new(
        c: &[u64; cache::pcid::COUNT],
        slots: u64,
        switch: &[u64; cache::pcid_switch::COUNT],
        code: &[u64; cache::pcid_code::COUNT],
        root_cache: &[u64; cache::root_cache_stat::COUNT],
        check: [u64; 2],
    ) -> Self {
        use cache::pcid::*;
        let forms = || FORMS.into_iter();
        Self {
            loads: forms().zip(c[LOADS..LOADS + 4].iter().copied()).collect(),
            installs: core::iter::once("before")
                .chain(forms())
                .zip(c[INSTALLS..INSTALLS + 5].iter().copied())
                .collect(),
            invpcid: c[INVPCID..INVPCID + 4].try_into().unwrap(),
            distinct: c[DISTINCT],
            slots,
            switch: cache::pcid_switch::NAMES.into_iter().zip(switch.iter().copied()).collect(),
            code: cache::pcid_code::NAMES.into_iter().zip(code.iter().copied()).collect(),
            root_cache: cache::root_cache_stat::NAMES
                .into_iter()
                .zip(root_cache.iter().copied())
                .collect(),
            check,
        }
    }
    fn is_empty(&self) -> bool {
        self.loads.0.iter().chain(&self.installs.0).chain(&self.switch.0).all(|&(_, n)| n == 0)
            && self.invpcid == [0; 4]
            && self.distinct == 0
    }
}
/// Page-currency plan chunk 0 (`natemu_abi::page_study::Counts`): fetch walks by caller (`[revalidation, placement]`) with the
/// record's would-be answers, its disagreements with the walk, and the walk and probe times in ns (`walk_ns[caller][hit]`: the
/// walks the record would not / would have answered). `class_*[caller]` are `[global, large, user]`; `blocks*` are
/// `[all, global, large, user, crossing]`.
#[derive(Debug, Default, serde::Serialize)]
struct K1PageStudy {
    calls: [u64; 2],
    hit_4k: [u64; 2],
    hit_2m: [u64; 2],
    class_calls: [[u64; 3]; 2],
    class_hits: [[u64; 3]; 2],
    faulted: [u64; 2],
    not_ram: [u64; 2],
    disagree: [u64; 2],
    disagree_frame: u64,
    disagree_flags: u64,
    disagree_fault: u64,
    records: u64,
    evictions: u64,
    split_2m: u64,
    clear_events: u64,
    cleared: u64,
    live_max: u64,
    probe_ns: u64,
    walk_ns: [[u64; 2]; 2],
    walk_count: [[u64; 2]; 2],
    blocks: [u64; natemu_abi::page_study::B_CLASSES],
    blocks_hit: [u64; natemu_abi::page_study::B_CLASSES],
    /// The cost of two counter reads in a row, in ns per pair (x1000: the counter ticks at 24 MHz).
    tick_pair_milli_ns: u64,
}
impl K1PageStudy {
    /// Written by a `page-study` resident only (its start-up measures the counter, so `tick_pairs` is nonzero then).
    fn is_empty(&self) -> bool {
        self.calls == [0; 2] && self.tick_pair_milli_ns == 0
    }
    fn new(c: &natemu_abi::page_study::Counts) -> Self {
        let pair = if c.tick_pairs == 0 {
            0
        } else {
            // (ticks_ns of the whole sum, so the 24 MHz quantum averages out over the pairs.)
            ticks_ns(c.tick_pair_ticks) * 1000 / c.tick_pairs
        };
        Self {
            calls: c.calls,
            hit_4k: c.hit_4k,
            hit_2m: c.hit_2m,
            class_calls: c.class_calls,
            class_hits: c.class_hits,
            faulted: c.faulted,
            not_ram: c.not_ram,
            disagree: c.disagree,
            disagree_frame: c.disagree_frame,
            disagree_flags: c.disagree_flags,
            disagree_fault: c.disagree_fault,
            records: c.records,
            evictions: c.evictions,
            split_2m: c.split_2m,
            clear_events: c.clear_events,
            cleared: c.cleared,
            live_max: c.live_max,
            probe_ns: ticks_ns(c.probe_ticks),
            walk_ns: c.walk_ticks.map(|w| w.map(ticks_ns)),
            walk_count: c.walk_count,
            blocks: c.blocks,
            blocks_hit: c.blocks_hit,
            tick_pair_milli_ns: pair.max(u64::from(c.tick_pairs != 0)),
        }
    }
}
#[derive(Debug, Default, serde::Serialize)]
struct K1Uncached {
    steps: u64,
    resident: u64,
}
#[derive(Debug, Default, serde::Serialize)]
struct K1Reuse {
    copies: u64,
    refused: [u64; 5],
    checks: u64,
}
/// The template pool's counters (cross-vCPU reuse plan chunk 3): lookups, blocks copied, refusals by
/// [`cache::pool_refusal`].
#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct K1Pool {
    pub probes: u64,
    pub hits: u64,
    pub candidates: u64,
    pub refused: Members<&'static str, u64>,
    /// The re-check refusals by reason, `same|other` (the RIP the entry was published at) and `user|kernel` (the context's CPL).
    pub recheck: Members<String, u64>,
}
impl K1Pool {
    pub(crate) fn new(c: &cache::Control) -> Self {
        Self {
            probes: c.pool_probes,
            hits: c.pool_hits,
            candidates: c.pool_candidates,
            recheck: (0..cache::pool_recheck::COUNT * 4)
                .filter(|&i| c.pool_recheck[i] != 0)
                .map(|i| {
                    (
                        format!(
                            "{}.{}.{}",
                            cache::pool_recheck::NAMES[i / 4],
                            if i & 2 != 0 { "same" } else { "other" },
                            if i & 1 != 0 { "user" } else { "kernel" }
                        ),
                        c.pool_recheck[i],
                    )
                })
                .collect(),
            refused: cache::pool_refusal::NAMES
                .into_iter()
                .zip(c.pool_refused)
                .collect(),
        }
    }
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
/// Perf chunk 12: system instructions by kind ([count, transaction us]) and by the resident bucket that reached them.
#[derive(Debug, Default, serde::Serialize)]
struct K1Systems {
    kinds: Members<String, [u64; 2]>,
    from: Members<&'static str, u64>,
    chained: u64,
    declined: Members<&'static str, u64>,
    #[serde(skip_serializing_if = "is_zero")]
    dropped: u64,
}
impl K1 {
    fn new(c: &cache::Control) -> Self {
        use natemu_abi::execution::perf::SYS_FAST_DECLINE_NAMES;
        const NAMES: [&str; 8] = ["UC", "WC", "2", "3", "WT", "WP", "WB", "UC-"];
        let us = |ticks| ticks_ns(ticks) / 1000;
        Self {
            cr3_loads: c.cr3_loads,
            global_flushes: c.global_flushes,
            invlpgs: c.invlpgs,
            revalidated: c.revalidated,
            remapped: c.remapped,
            capacity_flushes: c.capacity_flushes,
            killed: c.killed,
            unvalidated: c.unvalidated,
            tlb_us: us(c.tlb_ticks),
            invlpg_us: us(c.invlpg_ticks),
            page_faults: c.page_faults,
            page_fault_us: us(c.page_fault_ticks),
            scanned: c.scanned,
            memory_types: (0..8)
                .filter(|&t| c.memory_types[t] != 0)
                .map(|t| (NAMES[t], c.memory_types[t]))
                .collect(),
            uncached: K1Uncached {
                steps: c.uncached_steps,
                resident: c.uncached_resident,
            },
            l1_switches: c.l1_switches,
            l1_clears: c.l1_clears,
            flushes: c.flushes,
            flush_us: us(c.flush_ticks),
            full: c.full,
            segments: c.store_seg.stats,
            used: [c.store_code_used, c.meta_used],
            // (The store's code allocator's high-water mark across reclamations.)
            peak: [c.peak[0].max(c.store_code_used), c.peak[1].max(c.meta_used)],
            capacity: [c.store_regions * cache::store::REGION_CODE, cache::META_BYTES as u64],
            reuse: K1Reuse {
                copies: c.reuse_copies,
                refused: c.reuse_refused,
                checks: c.reuse_checks,
            },
            pool: K1Pool::new(c),
            slot_writes: c.slot_writes,
            kept_resets: c.kept_resets,
            l1_counts: c.l1_counts,
            dispatch_misses: 0,
            systems: K1Systems {
                kinds: (0..128)
                    .filter(|&k| c.system_counts[k] != 0)
                    .map(|k| {
                        (
                            format!("{k:#x}"),
                            [c.system_counts[k], us(c.system_ticks[k])],
                        )
                    })
                    .collect(),
                from: (0..32)
                    .filter(|&b| c.system_from[b] != 0)
                    .map(|b| (natemu_abi::execution::perf::from_name(b), c.system_from[b]))
                    .collect(),
                chained: c.system_chained,
                declined: SYS_FAST_DECLINE_NAMES
                    .into_iter()
                    .zip(c.sys_fast_declined)
                    .collect(),
                dropped: c.sys_l2_dropped,
            },
            pic: c.pic_counts,
            tail: c.tails,
            page_study: K1PageStudy::new(&c.page_study),
            pcid_study: c.pcid_study,
            code_size: [0; 5],
            profile: None,
            page: K1Page {
                mode: c.pages,
                walks: c.page_walks,
                hits: c.page_hits,
                disagree: c.page_disagree,
                split_2m: c.page_split_2m,
            },
            pcid: K1Pcid::new(
                &c.pcid,
                c.pcid_slots,
                &c.pcid_switch,
                &c.pcid_code,
                &c.root_cache_stats,
                c.pcid_checks,
            ),
            fast_miss: K1FastMiss {
                taken: c.fast_taken,
                declined: cache::fast_decline::NAMES
                    .into_iter()
                    .zip(c.fast_declined)
                    .filter(|&(_, n)| n != 0)
                    .collect(),
            },
            fkeys: K1Fkeys {
                found: c.fkey_found,
                lost: c.fkey_lost,
                tl1_scans: c.tl1_scans,
                tl1_scanned: c.tl1_scanned,
                tl1_emptied: c.tl1_emptied,
                guard_misses: c.guard_misses,
                guard_miss_elr: c.guard_miss_elr,
                ctlb_fills: c.ctlb_fills,
                ctlb_conflicts: c.ctlb_conflicts,
                ctlb_clears: c.ctlb_clears,
                ctlb_invalidated: c.ctlb_invalidated,
            },
            writers: c.writers,
            page_fault_scanned: c.page_fault_scanned,
            scanned_instances: c.scanned_instances,
            scanned_stale: c.scanned_stale,
            chain_dropped: c.chain_dropped,
            relisted: c.relisted,
            mapped: K1Mapped { installs: c.mapped_installs, remaps: c.remaps },
            fault_around: natemu_abi::fault_around::count::NAMES
                .into_iter()
                .zip(c.fault_around_counts)
                .filter(|&(_, n)| n != 0)
                .collect(),
            // (The region of the last byte placed: a fill point at a region's very end is still that region's.)
            regions: [c.store_regions, cache::region(c.store_code_used.saturating_sub(1))],
            store: [c.store_regions, c.store_wrote, c.store_entries, c.store_foreign],
            ctr_el0: c.ctr_el0,
            r3_linker_traps: c.r3_linker_traps,
            r3_split_completions: c.r3_split_completions,
            store_test_watch_hits: c.store_test_watch_hits,
            store_test_shared: c.store_test_shared,
            irq_dispatch_sample: c.irq_dispatch_sample,
            guard_stop_break: c.guard_stop_break,
            dispatch_merged: c.dispatch_merged,
            probe_return_sample: c.probe_return_sample,
            region_evidence: None,
            barrier_epoch: c.barrier_epoch,
            barrier_requests: c.barrier_requests,
            barrier_joins: c.barrier_joins,
            store_full_retries: c.store_full_retries,
            store_contended_retries: c.store_contended_retries,
            store_full_fallbacks: c.store_full_fallbacks,
            store_lost_retries: c.store_lost_retries,
            store_lost_fallbacks: c.store_lost_fallbacks,
            l1_arena_resets: c.l1_arena_resets,
            block_at_oracle_checks: c.block_at_oracle_checks,
            block_at_oracle_mismatches: c.block_at_oracle_mismatches,
            unshareable_blocks: 0,
            unified: K1Unified::from(&c.unified),
            tier0: K1Tier0::new(&c.tier0_stats),
            promotion: K1Promotion::new(&c.promotion_stats),
            detached_blocks: 0,
            detached_code_bytes: 0,
            region_blocks: 0,
            region_code_bytes: 0,
        }
    }
}
/// The word at store-row offset `offset` as this vCPU runs it: its own head in a head alias, else the store's code.
fn read_cache_word(area: Area, offset: u64) -> u32 {
    let in_reg = cache::store::in_region(offset);
    if in_reg < cache::REGION_HEAD as u64 {
        return u32::from_le_bytes(area.read::<4>(cache::code_at(in_reg)));
    }
    let b = cache::store::backing(offset) as usize;
    assert!(b + 4 <= area.store.code_bytes() as usize);
    u32::from_le_bytes(area.memory.read::<4>(area.store_offset + b))
}

fn region_evidence(area: Area) -> Option<K1RegionEvidence> {
    let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    let many_regions = area.store.regions > 1;
    if !many_regions {
        return None;
    }
    let word = |offset: u64| read_cache_word(area, offset);
    let entries = placed_entries(area);
    let blocks: Vec<cache::Block> = entries.iter().map(|&(_, b, _)| b).collect();
    let record_ids: Vec<u32> = entries.iter().map(|&(id, _, _)| id).collect();
    let mut id_to_index = HashMap::with_capacity(entries.len());
    for (n, &id) in record_ids.iter().enumerate() {
        id_to_index.insert(id, n);
    }
    fn body_block<'a>(
        blocks: &'a [cache::Block],
        id_to_index: &HashMap<u32, usize>,
        t: &'a cache::Block,
    ) -> &'a cache::Block {
        if t.flags & cache::INSTANCE != 0 {
            id_to_index
                .get(&t.shared)
                .and_then(|&idx| blocks.get(idx))
                .unwrap_or(t)
        } else {
            t
        }
    }
    let mut by_key: HashMap<(u64, u64), Option<u64>> = HashMap::new();
    let mut guarded_targets = Vec::new();
    for t in blocks.iter() {
        if t.flags & (cache::SYSTEM | cache::DEAD | cache::DETACHED) != 0 {
            continue;
        }
        let body = body_block(&blocks, &id_to_index, t);
        let r = cache::region(u64::from(body.code));
        if t.flags & cache::INSTANCE == 0 && body.flags & cache::GUARDED != 0 && r >= 1 {
            guarded_targets.push(K1GuardedTarget {
                rip: t.rip,
                region: r,
                body_entry_offset: body.entry() - cache::CODE_VA,
                guard_entry_offset: body.guard_entry() - cache::CODE_VA,
            });
        }
        by_key
            .entry((t.rip, t.context))
            .and_modify(|slot| {
                if *slot != Some(r) {
                    *slot = None;
                }
            })
            .or_insert(Some(r));
    }
    let slots = (cache::DISPATCH + cache::DISPATCH_SLOT_BYTES) as u64
        ..(cache::DISPATCH + cache::DISPATCH_BYTES) as u64;
    let mut checked_edges = Vec::new();
    let mut checked_per_region = [0usize; cache::store::MAX_REGIONS as usize];
    let mut probing_stubs = Vec::new();
    // U3: where a direct link may lead, over every vCPU's blocks (the store is one: a vCPU's exit is linked into a block
    // any of them placed): a block's entry (or the word after an x87 run test's two), or a guarded block's stub.
    let mut entries_at: HashMap<u64, u64> = HashMap::new();
    let mut stubs_at: HashMap<u64, u64> = HashMap::new();
    for t in (0..area.vcpus).flat_map(|v| placed_entries(Area { vcpu: v, ..area })).map(|(_, b, _)| b) {
        if t.flags & (cache::INSTANCE | cache::SYSTEM | cache::DEAD | cache::DETACHED) != 0 || t.code_size == 0 {
            continue;
        }
        let e = t.entry() - cache::CODE_VA;
        entries_at.insert(e, t.rip);
        if t.flags & cache::SLOTTED == 0
            && exec::run_test_info(|o| word(u64::from(t.code) + o), u64::from(t.code_size)).is_some()
        {
            entries_at.insert(e + 8, t.rip);
        }
        if t.flags & cache::GUARDED != 0 {
            stubs_at.insert(u64::from(t.code) - u64::from(t.guard_lead()), t.rip);
        }
    }
    let branch_to = |at: u64| {
        let w = word(at);
        (w & 0xfc00_0000 == 0x1400_0000).then(|| at.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64))
    };
    let (mut local_edges, mut guarded_edges) = (Vec::new(), Vec::new());
    for (n, b) in blocks.iter().enumerate() {
        if b.flags & (cache::INSTANCE | cache::SYSTEM | cache::DEAD) != 0 || b.code_size == 0 {
            continue;
        }
        let src_region = cache::region(u64::from(b.code));
        for p in b.links.iter().filter(|p| p.offset != 0) {
            let svc_offset =
                u64::from(b.code) + natemu_abi::pic::svc_slot(|o| word(u64::from(b.code) + o), p);
            // U3: the exit's direct links, L-b (a trampoline's word other than its admitted one) and L-s.
            let at_b = b.link_at(p.offset);
            let linked_b = (word(at_b) != b.admitted_at(p)).then(|| (at_b, false));
            let linked_s = (word(svc_offset) != natemu_abi::pic::SVC_LINK).then_some((svc_offset, true));
            for (at, in_svc) in [linked_b, linked_s].into_iter().flatten() {
                let Some(to) = branch_to(at) else { continue };
                let edge = |target_rip| K1DirectEdge {
                    source_rip: b.rip,
                    exit_rip: p.target,
                    target_rip,
                    in_svc,
                    enters_body: entries_at.contains_key(&to),
                    source_pic: b.flags & (cache::PIC | cache::TRANSLATION) != 0,
                };
                if let Some(&t) = entries_at.get(&to)
                    && local_edges.len() < 8192
                {
                    local_edges.push(edge(t));
                } else if let Some(&t) = stubs_at.get(&to)
                    && guarded_edges.len() < 8192
                {
                    guarded_edges.push(edge(t));
                }
            }
            let w = word(svc_offset);
            if w & 0xfc00_0000 == 0x1400_0000 {
                let to = svc_offset.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
                let head = cache::head_offset(to);
                if cache::region(to) == cache::region(svc_offset)
                    && slots.contains(&head)
                    && head % cache::DISPATCH_SLOT_BYTES as u64 == 0
                {
                    let slot_k = (head - cache::DISPATCH as u64) / cache::DISPATCH_SLOT_BYTES as u64;
                    let active_table = (0..cache::L1_TABLES).find(|&t| {
                        control.l1_slots[t] == slot_k && control.l1_contexts[t] == b.context
                    });
                    let slot_active = active_table.is_some();
                    let l1_region = active_table.and_then(|t| {
                        let (w0, w1) = cache::l1_slots_of(p.target);
                        [w0, w1].into_iter().find_map(|i| {
                            if cache::segment_slot(t, i) {
                                return None;
                            }
                            let dl1: [u64; 2] = area.read_record(
                                cache::LOOKUP_OFFSET + cache::DL1 + 16 * (t * cache::L1_ENTRIES + i),
                            );
                            if dl1[0] != p.target {
                                return None;
                            }
                            let owner = u32::from_le_bytes(area.read::<4>(
                                cache::LOOKUP_OFFSET + cache::L1_OWNERS + 4 * (t * cache::L1_ENTRIES + i),
                            )) & !cache::L1_FLAGS;
                            if let Some(&idx) = (owner != 0).then(|| id_to_index.get(&owner)).flatten() {
                                let tgt = &blocks[idx];
                                (tgt.flags & cache::DEAD == 0)
                                    .then(|| cache::region(u64::from(body_block(&blocks, &id_to_index, tgt).code)))
                            } else {
                                None
                            }
                        })
                    });
                    let target_body_region = l1_region.unwrap_or_else(|| {
                        by_key
                            .get(&(p.target, b.context))
                            .and_then(|&r| r)
                            .unwrap_or(u64::MAX)
                    });
                    let slot_bucket = (src_region as usize).min(checked_per_region.len() - 1);
                    if checked_per_region[slot_bucket] < 2048 && checked_edges.len() < 8192 {
                        checked_per_region[slot_bucket] += 1;
                        checked_edges.push(K1CheckedEdge {
                            source_id: record_ids[n],
                            source_rip: b.rip,
                            target_rip: p.target,
                            svc_offset,
                            slot_target_offset: to,
                            source_region: src_region,
                            slot_region: cache::region(to),
                            slot_active_for_source_ctx: slot_active,
                            source_translation: b.flags & cache::TRANSLATION != 0,
                            target_body_region,
                        });
                    }
                }
            }
        }
        let sites_at = entries[n].2;
        for k in 0..b.sites_count as usize {
            let site: natemu_abi::code_object::Site =
                area.memory.read_record(sites_at + k * size_of::<natemu_abi::code_object::Site>());
            let at = u64::from(b.code) + u64::from(site.native_offset);
            if site.kind != natemu_abi::code_object::kind::SPLIT {
                continue;
            }
            let Some(t) = exec::probe::adr_x0_target(word(at), at) else {
                continue;
            };
            let bw = word(at + 4);
            let probe_target_offset = if bw & 0xfc00_0000 == 0x1400_0000 {
                (at + 4).wrapping_add((((bw << 6) as i32 >> 6) as i64 * 4) as u64)
            } else {
                0
            };
            let admitted = b.probe_return_admitted(t);
            let hot_continuation_offset = b.hot_word(admitted - u64::from(b.code)).unwrap_or(0);
            probing_stubs.push(K1ProbingStub {
                block_rip: b.rip,
                stub_offset: at,
                adr_return_pc: t,
                probe_target_offset,
                stub_region: cache::region(at),
                in_hot_copy: hot_continuation_offset != 0 && t == hot_continuation_offset,
                hot_continuation_offset,
                continuation_offset: admitted - u64::from(b.code),
            });
        }
    }
    if !many_regions && checked_edges.is_empty() {
        None
    } else {
        Some(K1RegionEvidence { checked_edges, local_edges, guarded_edges, probing_stubs, guarded_targets })
    }
}
/// Guest RAM was written by the host (only while every vCPU is stopped): each vCPU drops its cached code before it
/// next runs guest code.
pub fn guest_ram_written(memory: &Memory) {
    for v in 0..cache::MAX_VCPUS {
        record_word(memory, v, None).fetch_or(cache::FLUSH, SeqCst);
    }
}
/// Precise stops from the host. A kick rings vCPU v's doorbell (its GIC SPI, from any thread, no host exit); the
/// resident's IRQ handler stops v at its next block boundary, drains its invalidation record and counts the stop
/// (`State::stops`, with its CNTVCT, which is the host's `mach_absolute_time`). A kick that finds v in the host or the
/// resident (interrupts masked) stays pending in the GIC and stops v as soon as it runs generated code again; a kick
/// while one is pending merges into it in the GIC. Peers' residents ring v's SGI directly (`cache::kick`), never the host.
pub struct Stops {
    kicks: Vec<Mutex<Kick>>,
    /// vCPU v is in the host (not in `hv_vcpu_run`). Accounting only (`Kick::in_host`, latency classes).
    in_host: Vec<AtomicBool>,
}
/// One vCPU's host kicks.
#[derive(Default, Clone)]
pub struct Kick {
    /// Kicks (doorbells rung), of which while the vCPU was in the host.
    pub issued: u64,
    pub in_host: u64,
    /// Nanoseconds spent in the `hv_gic_set_spi` calls.
    pub ring_ns: u64,
    /// Its doorbell was still pending when it ended (read before the VM goes).
    pub pending: bool,
    /// Per kick a stop followed, as the driver reported it ([`Stops::followed`]): nanoseconds from the ring to the
    /// resident's stop, and whether the kick found the vCPU in the host.
    pub latency: Vec<(u64, bool)>,
    /// The last ring: `mach_absolute_time`, in the host.
    rung: Option<(u64, bool)>,
    /// The vCPU's run ended (or it never ran): no kick rings it any more ([`Stops::end`]).
    ended: bool,
}
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
}
/// Nanoseconds of `ticks` of `mach_absolute_time` (and CNTVCT: 24 MHz on Apple silicon).
pub fn ticks_ns(ticks: u64) -> u64 {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut t = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut t) };
    (ticks as u128 * u128::from(t.numer) / u128::from(t.denom.max(1))) as u64
}
impl Stops {
    /// Kicks of `backing`'s vCPUs.
    pub fn new(backing: &Backing) -> Self {
        Self {
            kicks: (0..backing.n).map(|_| Mutex::default()).collect(),
            in_host: (0..backing.n).map(|_| AtomicBool::new(true)).collect(),
        }
    }
    /// Stops vCPU `v` of `machine` at its next block boundary; false (nothing rung) once its run [ended](Self::end).
    pub fn kick(&self, machine: &Machine, v: usize) -> Result<bool> {
        self.kick_if_needed(machine, v, true)
    }
    /// An admitted I/O participant still needs the terminal check, but no new doorbell.
    fn kick_if_needed(&self, machine: &Machine, v: usize, needed: bool) -> Result<bool> {
        let mut k = self
            .kicks
            .get(v)
            .ok_or_else(|| format!("kick of vCPU {v}: no such vCPU"))?
            .lock()
            .unwrap();
        if k.ended {
            return Ok(false);
        }
        if !needed {
            return Ok(true);
        }
        let in_host = self.in_host[v].load(SeqCst);
        let at = unsafe { mach_absolute_time() };
        machine.ring(v)?;
        k.ring_ns += ticks_ns(unsafe { mach_absolute_time() } - at);
        k.rung = Some((at, in_host));
        k.issued += 1;
        k.in_host += u64::from(in_host);
        Ok(true)
    }
    /// vCPU `v`'s run ended (or it never started): from now on no kick rings it, and a kick in progress has completed
    /// (the mutex). That every GIC call is serialized with vCPU create and destroy is `vm.rs`'s (its GIC lock).
    pub fn end(&self, v: usize) {
        self.kicks[v].lock().unwrap().ended = true;
    }
    pub fn ended(&self, v: usize) -> bool {
        self.kicks[v].lock().unwrap().ended
    }
    /// Whether vCPU `v`'s doorbell is still pending (rung, not acknowledged), asked under its kick mutex: `None` once
    /// its run [ended](Self::end).
    pub fn ringing(&self, machine: &Machine, v: usize) -> Result<Option<bool>> {
        let k = self.kicks[v].lock().unwrap();
        if k.ended {
            return Ok(None);
        }
        machine.ringing(v).map(Some)
    }
    /// Stops vCPU `v` (`area`) has taken (the resident's count).
    pub fn taken(&self, area: Area) -> u64 {
        area.read_record(exec::STATE_OFFSET + std::mem::offset_of!(State, stops))
    }
    /// A stop of `area`'s vCPU followed the last kick (a kicker that waits for it says so): its latency is kept.
    pub fn followed(&self, area: Area) {
        let mut k = self.kicks[area.vcpu].lock().unwrap();
        if let Some((at, in_host)) = k.rung.take() {
            // The resident writes its record field by field: the stop's time may land just after its count.
            let ticks = || {
                area.read_record::<u64>(
                    exec::STATE_OFFSET + std::mem::offset_of!(State, stop_ticks),
                )
            };
            let stop = (0..10_000)
                .map(|_| ticks())
                .find(|&t| t >= at)
                .unwrap_or(at);
            k.latency.push((ticks_ns(stop - at), in_host));
        }
    }
    /// Records whether vCPU `v`'s doorbell is still pending (after it and its kicker ended, before the VM goes).
    pub fn pending_at_end(&self, machine: &Machine, v: usize) -> Result<()> {
        let pending = machine.ringing(v)?;
        self.kicks[v].lock().unwrap().pending = pending;
        Ok(())
    }
    /// vCPU `v`'s accounting.
    pub fn report(&self, v: usize) -> Kick {
        self.kicks[v].lock().unwrap().clone()
    }
}

/// This vCPU's placed blocks (the records of the store chunks it claimed in the current epoch, the per-chunk PC
/// ownership), each with its id and its sites' backing offset.
pub fn placed_entries(area: Area) -> Vec<(u32, cache::Block, usize)> {
    let store = area.store;
    let hdr_off = area.store_offset + store.lookup_at() as usize;
    if hdr_off + size_of::<cache::store::Header>() > area.memory.1 {
        return Vec::new();
    }
    let hdr: cache::store::Header = area.memory.read_record(hdr_off);
    let rec_base = area.store_offset + store.records_at() as usize;
    let chunks_base = rec_base + store.chunks_offset() as usize;
    let total_chunks = (store.regions * cache::store::CHUNKS_PER_REGION) as usize;
    let rec_limit = hdr.record_limit.min(store.records_bytes());
    let mut out = Vec::new();
    for idx in 0..total_chunks {
        let ct: cache::store::ChunkTable = area
            .memory
            .read_record(chunks_base + idx * size_of::<cache::store::ChunkTable>());
        if ct.epoch != hdr.epoch || ct.owner != area.vcpu as u32 {
            continue;
        }
        let count = (ct.count as usize).min(cache::store::CHUNK_MAX_RECORDS);
        for &id in &ct.records[..count] {
            let off = u64::from(id) << 4;
            if id == 0
                || off < cache::FIRST_RECORD_OFFSET
                || off + size_of::<cache::Block>() as u64 > rec_limit
            {
                continue;
            }
            let at = rec_base + off as usize;
            let b: cache::Block = area.memory.read_record(at);
            if b.owner == area.vcpu as u32 && b.state & cache::BLOCK_READY != 0 {
                out.push((id, b, at + size_of::<cache::Block>()));
            }
        }
    }
    out
}

/// The vCPU's placed blocks, in placement order (its active-epoch store chunks).
pub fn placed_blocks(area: Area) -> Vec<cache::Block> {
    placed_entries(area).into_iter().map(|(_, b, _)| b).collect()
}
/// D10: the context VM-wide dispatcher slot `k` is bound to (the store header's `slot_contexts`); `None`: no such slot.
fn store_slot_context(area: Area, k: usize) -> Option<u64> {
    let at = area.store_offset + area.store.lookup_at() as usize + std::mem::offset_of!(cache::store::Header, slot_contexts);
    (k < cache::DISPATCH_SLOTS && at + 8 * (k + 1) <= area.memory.1).then(|| memory_u64(area.memory, at + 8 * k).load(SeqCst))
}
/// U2: whether block `b`'s source pages are at the code generations it was made under, as the resident's `gens_live`
/// asks (no latched wrap, neither generation rolled, each page's current one its record's).
fn store_gens_live(area: Area, b: &cache::Block) -> bool {
    let header = area.store_offset + area.store.lookup_at() as usize;
    let gens = header + area.store.generations_offset() as usize;
    if header + size_of::<cache::store::Header>() > area.memory.1
        || memory_u64(area.memory, header + std::mem::offset_of!(cache::store::Header, gen_wrapped)).load(SeqCst) != 0
    {
        return false;
    }
    b.source_gpa.iter().zip(b.page_generations).all(|(&gpa, made)| {
        let page = (gpa >> 12) as usize;
        gpa == u64::MAX
            || (made != cache::store::GEN_ROLLED
                && (page as u64) < area.store.guest_pages
                && gens + 4 * page + 4 <= area.memory.1
                // SAFETY: inside the backing (checked above), 4-byte aligned (`store::PAGE_GENS`).
                && unsafe { AtomicU32::from_ptr(area.memory.0.add(gens + 4 * page).cast()) }.load(SeqCst) == made)
    })
}
/// Self-check of the vCPU's cache after a run (the contract's rule (d), independent of the resident): every link point of
/// every placed block holds its admitted words (no link is made until U3; a stop patches no placed word: it runs in the
/// tail, a copy), every guard stub is its record's, and the probes are pointed right. Returns (link points, linked).
pub fn check_links(area: Area) -> Result<(u64, u64)> {
    let word = |offset: u64| read_cache_word(area, offset);
    let entries = placed_entries(area);
    let blocks: Vec<cache::Block> = entries.iter().map(|&(_, b, _)| b).collect();
    let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    let every_guarded: Vec<cache::Block> = (0..area.vcpus)
        .flat_map(|v| placed_entries(Area { vcpu: v, ..area }))
        .map(|(_, b, _)| b)
        .filter(|b| b.flags & (cache::GUARDED | cache::DETACHED) == cache::GUARDED)
        .collect();
    // Frame-keyed plan 8.2: each guarded block's stub is the one its record makes (review S4: the host recomputes it).
    for t in blocks
        .iter()
        .filter(|t| t.flags & (cache::GUARDED | cache::DETACHED | cache::DEAD) == cache::GUARDED)
    {
        // (U6: a position-independent translation's is `guard_words_pic`'s, before its own lead.)
        let at = u64::from(t.code) - u64::from(t.guard_lead());
        let want = t.guard_stub(control.guest_state_va);
        // (U6: word 0 is the forwarding slot: the `nop`, or a `b` to the stub of a guarded block of the same RIP and
        // context, which a vCPU wrote once this block was dead by generation.)
        let w0 = word(at);
        let forward = (w0 >> 26 == 5).then(|| at.wrapping_add((((w0 << 6) as i32 >> 6) as i64 * 4) as u64));
        let forwarded = forward.is_some_and(|to| {
            every_guarded.iter().any(|n| {
                let pic = t.flags & cache::PIC != 0;
                (n.flags ^ t.flags) & cache::PIC == 0
                    && (if pic { (n.rip ^ t.rip) & 0xfff == 0 } else { n.rip == t.rip })
                    && n.context == t.context
                    && to == u64::from(n.code) - u64::from(n.guard_lead())
            })
        });
        // (U6: the miss's last word, `b GUARD_MISS`, may be a `b` to a dispatcher slot of the stub's own region: a dead
        // stub whose successor was out of reach, made checked. Only a stub dead by generation, and only to its own
        // context's slot, the store header's `slot_contexts`.)
        let miss = if t.flags & cache::PIC != 0 { 13 } else { 14 };
        let checked = |k: usize| {
            let (from, w) = (at + 4 * k as u64, word(at + 4 * k as u64));
            let to = from.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
            let head = cache::store::in_region(to);
            let slot = (head.wrapping_sub(cache::DISPATCH as u64) / cache::DISPATCH_SLOT_BYTES as u64) as usize;
            k == miss
                && w >> 26 == 5
                && cache::store::region(to) == cache::store::region(from)
                && head > cache::DISPATCH as u64
                && head < (cache::DISPATCH + cache::DISPATCH_BYTES) as u64
                && (head - cache::DISPATCH as u64) % cache::DISPATCH_SLOT_BYTES as u64 == 0
                && store_slot_context(area, slot) == Some(t.context)
                && !store_gens_live(area, t)
        };
        if (w0 != want[0] && !forwarded) || (1..want.len()).any(|k| word(at + 4 * k as u64) != want[k] && !checked(k)) {
            return Err(format!("the guard stub of the block at {:#x} is not its record's", t.rip));
        }
    }
    let mut points = 0;
    let mut linked = 0;
    // U3: where a link may lead. A direct one: the entry of a placed block with code (its first word, or the word after
    // an x87 run test's two), or a guarded block's stub. A checked one: a dispatcher slot's first word, in the head
    // alias of the source's own region.
    // (Any vCPU's blocks: a link is made by whichever vCPU first takes the exit, into a block any of them placed.)
    let every: Vec<cache::Block> =
        (0..area.vcpus).flat_map(|v| placed_entries(Area { vcpu: v, ..area })).map(|(_, b, _)| b).collect();
    let branch = |at: u64| {
        let w = word(at);
        (w & 0xfc00_0000 == 0x1400_0000)
            .then(|| at.checked_add_signed((((w << 6) as i32 >> 6) as i64) * 4))
            .flatten()
    };
    let valid_slotted_record = |t: &cache::Block| -> bool {
        t.hot_size == 0
            && t.flags
                & (cache::TIER0
                    | cache::INSTANCE
                    | cache::SYSTEM
                    | cache::STEP
                    | cache::TAIL_FLAG
                    | cache::STI_FIRST
                    | cache::INTERPRETED)
                == cache::TIER0
            && t.spec == 0
            && t.code_size >= exec::ENTRY_OFFSET + 4
            && t.guest_bytes != 0
            && t.source_gpa[0] != u64::MAX
            && t.source_gpa[1] == u64::MAX
            && !exec::context_bits32(t.context)
            && t.rip >> 12 == t.rip.wrapping_add(u64::from(t.guest_bytes) - 1) >> 12
            && exec::run_test_info(
                |o| {
                    if o == u64::from(exec::ENTRY_OFFSET) {
                        exec::NOP
                    } else {
                        word(u64::from(t.code) + o)
                    }
                },
                u64::from(t.code_size),
            )
            .is_none()
    };
    // Audit promotion slots on `SLOTTED` records and invariants on `DETACHED` records before link checks.
    for t in &blocks {
        if t.flags & (cache::SLOTTED | cache::DETACHED) == (cache::SLOTTED | cache::DETACHED) {
            return Err(format!("block at {:#x} carries both SLOTTED and DETACHED flags", t.rip));
        }
        if t.flags & cache::DETACHED != 0 {
            if t.hot_size != 0
                || t.flags
                    & (cache::GUARDED
                        | cache::TRANSLATION
                        | cache::INSTANCE
                        | cache::SYSTEM
                        | cache::SLOTTED
                        | cache::STEP
                        | cache::TAIL_FLAG
                        | cache::STI_FIRST
                        | cache::INTERPRETED)
                    != 0
                || t.spec != 0
                || t.code_size < exec::ENTRY_OFFSET + 4
                || t.guest_bytes == 0
                || t.source_gpa[0] == u64::MAX
                || t.source_gpa[1] != u64::MAX
                || exec::context_bits32(t.context)
                || t.rip >> 12 != t.rip.wrapping_add(u64::from(t.guest_bytes) - 1) >> 12
                || exec::run_test_info(|o| word(u64::from(t.code) + o), u64::from(t.code_size)).is_some()
            {
                return Err(format!("detached block at {:#x} violates detached invariants", t.rip));
            }
        }
        if t.flags & cache::REGION != 0 {
            if t.hot_size != 0
                || t.flags
                    & (cache::INSTANCE
                        | cache::SYSTEM
                        | cache::SLOTTED
                        | cache::DETACHED
                        | cache::TIER0
                        | cache::STEP
                        | cache::TAIL_FLAG
                        | cache::INTERPRETED)
                    != 0
                || (t.flags & cache::PIC != 0) != (t.flags & cache::TRANSLATION != 0)
                || t.code_size < exec::ENTRY_OFFSET + 4
                || t.guest_bytes == 0
                || u64::from(t.span_lo) > (t.rip & 4095)
                || usize::from(t.span_lo) + t.guest_bytes as usize > 4096
                || t.region_stops == 0
                || t.source_gpa[0] == u64::MAX
                || t.source_gpa[1] != u64::MAX
                || exec::context_bits32(t.context)
            {
                return Err(format!("region block at {:#x} violates region invariants", t.rip));
            }
        }
        if t.flags & cache::SLOTTED != 0 {
            if !valid_slotted_record(t) {
                return Err(format!("slotted block at {:#x} violates slotted invariants", t.rip));
            }
            let slot_at = t.entry() - cache::CODE_VA;
            let slot_w = word(slot_at);
            if slot_w != exec::NOP {
                let valid_dest = branch(slot_at).is_some_and(|to| {
                    every
                        .iter()
                        .any(|d| cache::detached_slot_matches(t, d, to, cache::CODE_VA, d.state, true))
                });
                if !valid_dest {
                    return Err(format!(
                        "promotion slot at {:#x} of slotted block at {:#x} has invalid word {slot_w:#010x}",
                        slot_at, t.rip
                    ));
                }
            }
        }
    }
    // Collect active redirected `(cand_entry_off -> cand)` targets proven by live `SLOTTED` owners.
    let mut active_detached: std::collections::HashMap<u64, &cache::Block> = std::collections::HashMap::new();
    for t in every.iter().filter(|t| {
        t.flags & (cache::SLOTTED | cache::DETACHED | cache::DEAD) == cache::SLOTTED
            && t.state & (cache::BLOCK_READY | cache::BLOCK_DEAD) == cache::BLOCK_READY
            && valid_slotted_record(t)
    }) {
        let slot_at = t.entry() - cache::CODE_VA;
        if word(slot_at) != exec::NOP
            && let Some(to) = branch(slot_at)
            && let Some(cand) = every
                .iter()
                .find(|d| cache::detached_slot_matches(t, d, to, cache::CODE_VA, d.state, true))
        {
            active_detached.insert(to, cand);
        }
    }
    let link_targets: std::collections::HashSet<u64> = every
        .iter()
        .filter(|t| t.flags & (cache::INSTANCE | cache::SYSTEM | cache::DETACHED) == 0 && t.code_size != 0)
        .flat_map(|t| {
            let e = t.entry() - cache::CODE_VA;
            let skip = (t.flags & cache::SLOTTED == 0
                && exec::run_test_info(|o| word(u64::from(t.code) + o), u64::from(t.code_size)).is_some())
                .then_some(e + 8);
            let stub = (t.flags & cache::GUARDED != 0).then(|| u64::from(t.code) - u64::from(t.guard_lead()));
            [Some(e), skip, stub].into_iter().flatten()
        })
        .collect();
    let valid_detached_local_target = |b: &cache::Block, p: &exec::LinkPoint, to: u64| -> bool {
        let Some(&cand) = active_detached.get(&to) else {
            return false;
        };
        if b.context != cand.context
            || cand.source_gpa[0] == u64::MAX
            || cand.source_gpa[1] != u64::MAX
        {
            return false;
        }
        let source_pic = b.flags & (cache::PIC | cache::TRANSLATION) != 0;
        let cand_pic = cand.flags & cache::PIC != 0;
        if source_pic != cand_pic {
            return false;
        }
        if cand_pic {
            b.source_gpa[0] == cand.source_gpa[0]
                && p.target >> 12 == b.rip >> 12
                && ((p.target ^ cand.rip) & ((1 << 63) | 0xfff)) == 0
        } else {
            let (tp, sp) = (cand.rip >> 12, b.rip >> 12);
            p.target == cand.rip
                && ((tp == sp && b.source_gpa[0] == cand.source_gpa[0])
                    || (tp == sp.wrapping_add(1) && b.source_gpa[1] == cand.source_gpa[0]))
        }
    };
    let slot = |from: u64, to: u64| {
        let head = cache::store::in_region(to);
        cache::store::region(to) == cache::store::region(from)
            && head > cache::DISPATCH as u64
            && head < (cache::DISPATCH + cache::DISPATCH_BYTES) as u64
            && (head - cache::DISPATCH as u64) % cache::DISPATCH_SLOT_BYTES as u64 == 0
    };
    // Every link point holds its admitted words (the first word of its RIP move, or its trampoline's `b` to it, and
    // the `svc #LINK` after the move) or a link the resident's one patch function may write there (shared-code plan
    // section 4: L-b in a trampoline, L-s in the `svc` word; never the move's first word). PIC study stage 3: an
    // instance's link points are its translation's.
    for b in blocks.iter().filter(|b| b.flags & (cache::INSTANCE | cache::SYSTEM) == 0) {
        // Hot/cold layout: a split block's trampolines stand for its exit words as admitted.
        for (from, at) in b.trampolines() {
            let point = b.links.iter().find(|p| p.offset != 0 && u64::from(b.code) + u64::from(p.offset) == from);
            let ok = match point {
                Some(p) => word(from) == p.word,
                None => word(at) == exec::trampoline_word(word(from), from, at),
            };
            // (A link point's trampoline is checked below with its point: it may hold a link.)
            if !ok {
                return Err(format!("trampoline of the block at {:#x}: word {:#010x}, its exit word {:#010x}", b.rip, word(at), word(from)));
            }
        }
        for p in b.links.iter().filter(|p| p.offset != 0) {
            points += 1;
            let at = b.link_at(p.offset);
            let w = word(at);
            if w != b.admitted_at(p) {
                // L-b: only where the admitted word is itself a `b` (a trampoline), and only to a block's entry or stub,
                // or a same-page Form::Local bypass to an actively redirected DETACHED target.
                let direct = natemu_abi::shared::patchable(b.admitted_at(p), w)
                    && branch(at).is_some_and(|to| {
                        link_targets.contains(&to) || valid_detached_local_target(b, p, to)
                    });
                if !direct {
                    return Err(format!(
                        "link point patched at {:#x} of block at {:#x}: word {w:#010x} (admitted {:#010x}) is no link to a block's entry",
                        p.offset,
                        b.rip,
                        b.admitted_at(p)
                    ));
                }
                linked += 1;
            }
            let svc = u64::from(b.code) + natemu_abi::pic::svc_slot(|o| word(u64::from(b.code) + o), p);
            let w = word(svc);
            if w != natemu_abi::pic::SVC_LINK {
                // L-s: a direct link, a checked one into a dispatcher slot of the block's own region, or a
                // Form::Local bypass to an actively redirected DETACHED target.
                if !branch(svc).is_some_and(|to| {
                    link_targets.contains(&to)
                        || slot(svc, to)
                        || valid_detached_local_target(b, p, to)
                }) {
                    return Err(format!(
                        "exit patched at {:#x} of block at {:#x}: word {w:#010x} is neither SVC_LINK nor a link",
                        p.offset, b.rip
                    ));
                }
                linked += 1;
            }
        }
    }
    // M2 task 4: the one word of a block's code the resident changes besides its link points: the return of the run's end
    // of a top x87 run test, to the third word of the copy the block is entered at (its hot copy's when it has one).
    for b in blocks.iter().filter(|b| b.flags & (cache::INSTANCE | cache::SYSTEM | cache::SLOTTED) == 0 && b.code_size != 0) {
        if let Some((_, ret)) = exec::run_test_info(|o| word(u64::from(b.code) + o), u64::from(b.code_size)) {
            let at = u64::from(b.code) + ret;
            let w = word(at);
            let to = at.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
            if w >> 26 != 5 || to != b.entry() - cache::CODE_VA + 8 {
                return Err(format!("x87 run test of the block at {:#x}: its end returns by {w:#010x}", b.rip));
            }
        }
    }
    // The shared probes of page-crossing stores (`natemu_abi::execution::probe`): the head holds exactly every probe's words,
    // and every probing split stub of a block with code of its own (`adr x0` its first word) branches to its store's probe.
    // Skip when `control.epoch == 0`: the vCPU was cancelled during startup before finishing `fill_probes()` + `reset()`.
    if control.epoch != 0 {
        for i in 0..exec::probe::THUNKS as u32 {
            let at = exec::probe::offset(i);
            if let Some(k) = exec::probe::words(i).iter().enumerate().position(|(k, &w)| word(at + 4 * k as u64) != w) {
                return Err(format!("shared probe {i}: word {k} is {:#010x}", word(at + 4 * k as u64)));
            }
        }
    }
    for &(_, b, sites_at) in &entries {
        if b.flags & (cache::INSTANCE | cache::SYSTEM) != 0 || b.code_size == 0 {
            continue;
        }
        let bits32 = exec::context_bits32(b.context);
        for k in 0..b.sites_count as usize {
            let site: natemu_abi::code_object::Site =
                area.memory.read_record(sites_at + k * size_of::<natemu_abi::code_object::Site>());
            let at = u64::from(b.code) + u64::from(site.native_offset);
            if site.kind != natemu_abi::code_object::kind::SPLIT || exec::probe::adr_x0_target(word(at), at).is_none() {
                continue;
            }
            let want = exec::probe::index(bits32, site.base_reg, u32::from(site.width)).map(|i| exec::probe::branch_word(at + 4, i));
            if want != Some(word(at + 4)) {
                return Err(format!("probing split stub at {:#x} of the block at {:#x}: word {:#010x}", site.native_offset, b.rip, word(at + 4)));
            }
            // Split-check plan step A: the `adr`'s target as admitted (a target in the block's hot copy, where the resident
            // re-points it, stands for the code word code + (t - hot_body)) is the word after the one branch to the stub.
            let code = u64::from(b.code);
            let t = exec::probe::adr_x0_target(word(at), at).unwrap_or(0);
            let admitted = b.probe_return_admitted(t);
            let into = |o: u64| {
                let w = word(o);
                let d = if w & 0x7e00_0000 == 0x3600_0000 {
                    (((w >> 5 & 0x3fff) << 18) as i32 >> 16) as i64 // tbz/tbnz
                } else if w & 0x7e00_0000 == 0x3400_0000 || w & 0xff00_0010 == 0x5400_0000 {
                    (((w >> 5 & 0x7_ffff) << 13) as i32 >> 11) as i64 // cbz/cbnz, b.cond
                } else if w & 0xfc00_0000 == 0x1400_0000 {
                    ((w << 6) as i32 >> 4) as i64 // b
                } else {
                    return false;
                };
                o.wrapping_add(d as u64) == at
            };
            let branches: Vec<u64> = (code..at).step_by(4).filter(|&o| into(o)).collect();
            if branches.len() != 1 || admitted != branches[0] + 4 {
                return Err(format!(
                    "probing split stub at {:#x} of the block at {:#x}: its `adr` returns to {:#x}, branches to it from {:x?}",
                    site.native_offset,
                    b.rip,
                    admitted.wrapping_sub(code),
                    branches.iter().map(|o| o - code).collect::<Vec<_>>()
                ));
            }
        }
    }
    Ok((points, linked))
}

/// Why execution stopped.
#[derive(Debug)]
pub enum Stop {
    /// RIP reached the caller's stop address at a block boundary.
    Reached,
    /// The instruction fetch at RIP faults in a way the resident cannot deliver (`Fault::Unsupported`); #PF and #GP from
    /// a fetch are delivered (X1a, [`exec::REPLY_FETCH_FAULT`]).
    FetchFault(Fault),
    /// The driver's [`Hook::at`] ended the run at RIP ([`At::Stop`], with its code), before anything there was fetched.
    Hooked(u32),
    /// fexc translated nothing at RIP; its end reason (e.g. `system_instruction`).
    NoCode(String),
    /// The resident stopped the VM: `State::stop` (0 for a non-execution stop) and the shared status/detail.
    Resident { stop: u64, status: u64, detail: u64 },
    /// The watchdog forced the vCPU out (imprecise: the bank is not current) at native `pc`: in generated code (`el0`: a
    /// guest loop ran past the budget) or in the resident (EL1: a resident wait, e.g. for a peer's shadow reset or page
    /// drop, never ended); `asked` = the peers whose `SHADOWS` or `DROPS` request was still pending then (bit p: vCPU p).
    Watchdog { pc: u64, el0: bool, asked: u64 },
    /// A peer's failure cancelled the run (imprecise when the vCPU was forced out).
    Cancelled,
    /// L4b: a port write asked the platform to power off (PM1a_CNT SLP_EN with `_S5`'s SLP_TYP, `pm::POWEROFF`) or to
    /// reset (the FADT reset register, `pm::RESET`); the write was made, RIP is at the writing instruction.
    Power(u8),
}

/// One `fexc --serve` process (protocol in tools/fexc/fexc.cpp): length-prefixed requests and replies through a mapping
/// shared with it ([`Channel`], perf chunk 21); its stdin and stdout carry nothing, but stdout's EOF says it died.
struct Server {
    child: Child,
    /// `None` once [`Server::finish`] closed it.
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    /// [`Server::finish`] reaped it.
    reaped: bool,
    channel: Channel,
}
unsafe extern "C" {
    fn shm_open(name: *const std::ffi::c_char, flags: i32, ...) -> i32;
    fn shm_unlink(name: *const std::ffi::c_char) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(
        address: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> i32;
    fn close(fd: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn os_sync_wait_on_address_with_timeout(
        addr: *mut u8,
        value: u64,
        size: usize,
        flags: u32,
        clock: u32,
        timeout_ns: u64,
    ) -> i32;
    fn os_sync_wake_by_address_any(addr: *mut u8, size: usize, flags: u32) -> i32;
}
/// Perf chunk 21: a server's requests and replies, through a mapping it shares with the host (layout and protocol in
/// tools/fexc/fexc.cpp, `--channel`). The server can write any byte of it at any time, so the host reads nothing there
/// it has not bounds-checked and copied out first, and nothing it trusts lives there.
struct Channel {
    base: *mut u8,
    fd: i32,
    /// The last request's number.
    n: u32,
}
// The mapping is the channel's own; one thread uses it at a time (`&mut Server`).
unsafe impl Send for Channel {}
impl Channel {
    const BYTES: usize = 16 << 20;
    const REQUEST: usize = 4096;
    const REQUEST_CAP: usize = 1 << 20;
    const REPLY: usize = Self::REQUEST + Self::REQUEST_CAP;
    const REPLY_CAP: usize = Self::BYTES - Self::REPLY;
    /// The layout's magic (and version), "CHN1": the host writes it at 8 when it makes the mapping, the server checks it and
    /// writes it at 72 before it answers; the host checks that with every reply (fexc.cpp's kChanMagic).
    const MAGIC: u32 = 0x314e_4843;
    /// How long the host spins for a reply before it sleeps. 30 us (99.6% of chunk 21's round trips) left 18% of a
    /// Speedometer boot's compiles to a sleep and a wake-up (experiment, M3, fexc profile); the spinning thread is the vCPU
    /// waiting for the answer anyway. (The server spins 100 us for the next request; with only one side spinning the other's
    /// wake-up costs what the pipe did.)
    const SPIN: Duration = Duration::from_micros(100);
    /// A sleep's longest stretch: then the host checks whether the server died (and its deadline).
    const SLICE_NS: u64 = 5_000_000;
    /// A new mapping (close-on-exec: `shm_open` takes no O_CLOEXEC; its name is unlinked at once).
    fn new() -> Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        const O_RDWR: i32 = 2;
        const O_CREAT: i32 = 0x200;
        const O_EXCL: i32 = 0x800;
        let name = std::ffi::CString::new(format!(
            "/natemu.{}.{}",
            std::process::id(),
            COUNT.fetch_add(1, Relaxed)
        ))
        .unwrap();
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        let fd = unsafe {
            shm_open(
                name.as_ptr(),
                O_RDWR | O_CREAT | O_EXCL,
                0o600 as std::ffi::c_uint,
            )
        };
        if fd < 0 {
            return Err(format!(
                "fexc channel: shm_open: {}",
                std::io::Error::last_os_error()
            ));
        }
        unsafe { shm_unlink(name.as_ptr()) };
        const PROT_RW: i32 = 3;
        const MAP_SHARED: i32 = 1;
        let base = match unsafe {
            fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 && ftruncate(fd, Self::BYTES as i64) == 0
        } {
            true => unsafe {
                mmap(
                    std::ptr::null_mut(),
                    Self::BYTES,
                    PROT_RW,
                    MAP_SHARED,
                    fd,
                    0,
                ) as *mut u8
            },
            false => usize::MAX as *mut u8,
        };
        if base as usize == usize::MAX {
            let e = std::io::Error::last_os_error();
            unsafe { close(fd) };
            return Err(format!("fexc channel: {e}"));
        }
        let channel = Self { base, fd, n: 0 };
        channel.word(8).store(Self::MAGIC, Relaxed);
        Ok(channel)
    }
    fn word(&self, at: usize) -> &std::sync::atomic::AtomicU32 {
        unsafe { &*(self.base.add(at) as *const std::sync::atomic::AtomicU32) }
    }
    /// Posts a request payload: copied in, its length, then its number in the request word (waking a sleeping server).
    fn post(&mut self, body: &[u8]) -> std::io::Result<()> {
        if body.is_empty() || body.len() > Self::REQUEST_CAP {
            return Err(std::io::Error::other(format!(
                "a request of {} bytes does not fit the fexc channel",
                body.len()
            )));
        }
        self.n = self.n.wrapping_add(1) & 0x7fff_ffff;
        unsafe {
            channel_copy(
                self.base.add(Self::REQUEST),
                body.as_ptr() as *mut u8,
                body.len(),
                true,
            )
        };
        self.word(4).store(body.len() as u32, Relaxed);
        self.publish();
        Ok(())
    }
    /// The request word: request `n` posted; a sleeping server woken.
    fn publish(&self) {
        const SHARED: u32 = 1;
        if self.word(0).swap(self.n << 1, SeqCst) & 1 != 0 {
            unsafe { os_sync_wake_by_address_any(self.base, 4, SHARED) };
        }
    }
    /// Ends the server: an empty request.
    fn end(&mut self) {
        self.n = self.n.wrapping_add(1) & 0x7fff_ffff;
        self.word(4).store(0, Relaxed);
        self.publish();
    }
    /// Waits for the reply to the last request (spin, then sleep in slices), checking `dead` after every sleep that ends without
    /// it and `deadline` throughout; then its payload, bounds-checked and copied out.
    fn reply(
        &self,
        deadline: Instant,
        mut dead: impl FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<Vec<u8>> {
        const SHARED: u32 = 1;
        const MACH_ABSOLUTE_TIME: u32 = 32;
        // Retried, as os/os_sync_wait_on_address.h says (spurious wake-up, kernel memory, a failed copyin of a valid address).
        const ETIMEDOUT: i32 = 60;
        const EINTR: i32 = 4;
        const ENOMEM: i32 = 12;
        const EFAULT: i32 = 14;
        let w = self.word(64);
        let spin = Instant::now() + Self::SPIN;
        loop {
            let v = w.load(std::sync::atomic::Ordering::Acquire);
            if v >> 1 == self.n {
                break;
            }
            let now = Instant::now();
            if now < spin {
                std::hint::spin_loop();
                continue;
            }
            if now >= deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            if v & 1 == 0 && w.compare_exchange(v, v | 1, SeqCst, SeqCst).is_err() {
                continue;
            }
            let left = (deadline - now).as_nanos().min(Self::SLICE_NS as u128) as u64;
            let ns = unsafe {
                os_sync_wait_on_address_with_timeout(
                    self.base.add(64),
                    (v | 1) as u64,
                    4,
                    SHARED,
                    MACH_ABSOLUTE_TIME,
                    left.max(1),
                )
            };
            if ns < 0 {
                let e = std::io::Error::last_os_error();
                if !matches!(e.raw_os_error(), Some(ETIMEDOUT | EINTR | ENOMEM | EFAULT)) {
                    return Err(e);
                }
            }
            if w.load(std::sync::atomic::Ordering::Acquire) >> 1 != self.n {
                dead()?;
            }
        }
        let magic = self.word(72).load(Relaxed);
        if magic != Self::MAGIC {
            return Err(std::io::Error::other(format!(
                "malformed fexc reply: channel magic {magic:#x}"
            )));
        }
        let len = self.word(68).load(Relaxed) as usize;
        if !(20..=Self::REPLY_CAP).contains(&len) {
            return Err(std::io::Error::other(format!(
                "malformed fexc reply: length {len}"
            )));
        }
        let mut reply = vec![0; len];
        unsafe { channel_copy(self.base.add(Self::REPLY), reply.as_mut_ptr(), len, false) };
        Ok(reply)
    }
}
/// Copies `len` bytes into (`into`) or out of the channel's mapping at `at`, which the server may write at any time: volatile
/// accesses to the mapping, eight bytes at a time where they fit (both areas start 4 KiB-aligned), so a racing writer can only
/// make the copy's bytes wrong, which the reply's checks then see; `buf` is the host's own memory.
unsafe fn channel_copy(at: *mut u8, buf: *mut u8, len: usize, into: bool) {
    unsafe {
        let words = len / 8;
        for i in 0..words {
            let (m, b) = ((at as *mut u64).add(i), buf.add(i * 8) as *mut u64);
            if into {
                m.write_volatile(b.read_unaligned())
            } else {
                b.write_unaligned(m.read_volatile())
            }
        }
        for i in words * 8..len {
            if into {
                at.add(i).write_volatile(*buf.add(i))
            } else {
                *buf.add(i) = at.add(i).read_volatile()
            }
        }
    }
}
impl Drop for Channel {
    fn drop(&mut self) {
        unsafe {
            munmap(self.base as *mut c_void, Self::BYTES);
            close(self.fd);
        }
    }
}
impl Server {
    fn start(fexc: &Path) -> Result<Self> {
        Self::spawn(fexc, &[])
    }
    /// `start` with further server options (tests: `--report`, `--serve-mode fork`).
    fn spawn(fexc: &Path, extra: &[&str]) -> Result<Self> {
        // One spawn at a time in the process. On macOS, std makes a child's pipes with `pipe` and only then marks them
        // close-on-exec, so a server spawned by another owner in between inherits this one's pipe end: a server holding
        // a killed sibling's stdout hides its death (no EOF) until the holder exits, and the request waits for its
        // deadline or the peers' watchdogs (seen with `lsof` in the compile-server-kill runs).
        static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _spawn = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        let channel = Channel::new()?;
        // Its own process group (R2 review): a terminal's Ctrl-C goes to the foreground group, and must reach only the
        // embedder (the stub cancels the run), not kill the server under a compile. The channel's fd is inherited: it is
        // not close-on-exec only for this spawn (under SPAWN). The host must never fork while a VM runs: no `pre_exec`,
        // `uid`, `gid` or anything else that makes std fork instead of `posix_spawn` here. A fork makes the private guest
        // RAM copy-on-write under the running VM; with it the multi-vCPU stress cases (`run_x3.py`, `run_l4a.py` stress)
        // lost interrupts (perf chunk 21).
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        if unsafe { fcntl(channel.fd, F_SETFD, 0) } < 0 {
            return Err(format!("fexc channel: {}", std::io::Error::last_os_error()));
        }
        let child = Command::new(fexc)
            .args(["--serve", "--channel", &channel.fd.to_string()])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn();
        let cloexec = unsafe { fcntl(channel.fd, F_SETFD, FD_CLOEXEC) };
        let mut child = child.map_err(|e| format!("fexc --serve: {e}"))?;
        if cloexec < 0 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("fexc channel: {}", std::io::Error::last_os_error()));
        }
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        crate::perf::mark(&format!(
            "server_start{}",
            std::thread::current()
                .name()
                .unwrap_or("")
                .trim_start_matches("vcpu-")
        ));
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout,
            reaped: false,
            channel,
        })
    }
    /// [`Self::request_with_posted`] with no observer.
    #[cfg(test)]
    fn request(&mut self, body: &[u8], deadline: Instant) -> std::io::Result<Reply> {
        self.request_with_posted(body, deadline, || Ok(()))
    }
    /// The server's reply to one request body; a `TimedOut` error when the whole reply has not arrived by `deadline`, an
    /// `UnexpectedEof` one when the server died first (its stdout closed; seen within [`Channel::SLICE_NS`]). `posted`
    /// runs once the request is posted, before its reply is read (the test driver's [`Hook::compiler_posted`]); its error
    /// is returned without consuming the reply.
    fn request_with_posted(
        &mut self,
        body: &[u8],
        deadline: Instant,
        posted: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<Reply> {
        if self.stdin.is_none() {
            return Err(std::io::Error::other("fexc --serve: closed"));
        }
        self.channel.post(body)?;
        posted()?;
        let stdout = &mut self.stdout;
        let mut reply = self.channel.reply(deadline, || Self::alive(stdout))?;
        let field = |at: usize| u32::from_le_bytes(reply[at..at + 4].try_into().unwrap());
        if reply.len() < 20 || reply.len() != 20 + field(4) as usize + field(8) as usize {
            return Err(std::io::Error::other("malformed fexc reply"));
        }
        let (code, json_len, extent, read) =
            (field(0) as i32, field(4) as usize, field(12), field(16));
        let object = reply.split_off(20 + json_len);
        let json = reply.split_off(20);
        Ok(Reply {
            code,
            json,
            object,
            extent,
            read,
        })
    }
    /// Whether the server still runs: its stdout carries nothing in channel mode, so readable means EOF (it died) or a
    /// protocol error.
    fn alive(stdout: &mut ChildStdout) -> std::io::Result<()> {
        #[repr(C)]
        struct PollFd {
            fd: i32,
            events: i16,
            revents: i16,
        }
        unsafe extern "C" {
            fn poll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
        }
        const POLLIN: i16 = 1;
        let mut fd = PollFd {
            fd: std::os::fd::AsRawFd::as_raw_fd(stdout),
            events: POLLIN,
            revents: 0,
        };
        if unsafe { poll(&mut fd, 1, 0) } <= 0 {
            return Ok(());
        }
        match stdout.read(&mut [0; 64])? {
            0 => Err(std::io::ErrorKind::UnexpectedEof.into()),
            _ => Err(std::io::Error::other("fexc --serve wrote to its stdout")),
        }
    }
    /// A failed request's error, naming the server and, if it has exited, how (its pipes close as it exits, so a dead
    /// server is normally reaped here at once; wait briefly for the exit status).
    fn failed(&mut self, e: std::io::Error) -> String {
        let pid = self.child.id();
        for _ in 0..100 {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return format!("fexc --serve (pid {pid}) exited ({status}): {e}");
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                Err(_) => break,
            }
        }
        format!("fexc --serve (pid {pid}) failed, still running: {e}")
    }
}
impl Server {
    /// Ends it (an empty request; its stdin closed too) and reaps it: its user and system CPU nanoseconds and maximum resident
    /// bytes (`wait4`'s rusage; the performance log).
    fn finish(&mut self) -> Option<(u64, u64, u64)> {
        #[repr(C)]
        struct Rusage {
            user: [i64; 2],
            system: [i64; 2],
            max_rss: i64,
            rest: [i64; 13],
        }
        unsafe extern "C" {
            fn wait4(pid: i32, status: *mut i32, options: i32, rusage: *mut Rusage) -> i32;
        }
        const WNOHANG: i32 = 1;
        self.channel.end();
        self.stdin = None;
        let (pid, mut status, mut r) = (
            self.child.id() as i32,
            0,
            Rusage {
                user: [0; 2],
                system: [0; 2],
                max_rss: 0,
                rest: [0; 13],
            },
        );
        // EOF ends it at once; one that does not end within a second is killed (its CPU time is still reported).
        let mut waited = 0;
        loop {
            match unsafe {
                wait4(
                    pid,
                    &mut status,
                    if waited < 1000 { WNOHANG } else { 0 },
                    &mut r,
                )
            } {
                0 => {
                    if waited == 1000 {
                        let _ = self.child.kill();
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                        waited += 1;
                    }
                }
                n if n == pid => break,
                _ => return None,
            }
        }
        self.reaped = true;
        let ns = |t: [i64; 2]| t[0] as u64 * 1_000_000_000 + (t[1] as i32) as u64 * 1000;
        Some((ns(r.user), ns(r.system), r.max_rss as u64))
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[repr(C)]
struct FexcCReply {
    code: i32,
    extent: u32,
    args_read: u32,
    json_len: u32,
    object_len: u32,
    json: *const u8,
    object: *const u8,
}
type FexcReplyFn = extern "C" fn(*mut std::ffi::c_void, *const FexcCReply);
type FexcCompileFn = unsafe extern "C" fn(
    *const u8,
    usize,
    *const u8,
    usize,
    FexcReplyFn,
    *mut std::ffi::c_void,
) -> i32;

/// Sibling `libfexc.dylib` loaded once per canonical file identity (`(dev, ino)`), bypassing subprocess pipes and spin loops.
struct InProcessFexc {
    compile: FexcCompileFn,
}
unsafe impl Send for InProcessFexc {}
unsafe impl Sync for InProcessFexc {}

impl InProcessFexc {
    fn for_binary(fexc: &Path) -> Result<Arc<Self>> {
        use std::os::unix::fs::MetadataExt;
        unsafe extern "C" {
            fn dlopen(filename: *const std::ffi::c_char, flag: i32) -> *mut std::ffi::c_void;
            fn dlsym(handle: *mut std::ffi::c_void, symbol: *const std::ffi::c_char) -> *mut std::ffi::c_void;
            fn dlerror() -> *const std::ffi::c_char;
            fn dlclose(handle: *mut std::ffi::c_void) -> i32;
        }
        const RTLD_NOW: i32 = 0x2;
        const RTLD_LOCAL: i32 = 0x4;

        let direct = fexc.with_file_name("libfexc.dylib");
        let path = if direct.is_file() {
            direct
        } else {
            let alt = fexc.canonicalize().ok().map(|p| p.with_file_name("libfexc.dylib"));
            alt.filter(|p| p.is_file()).ok_or_else(|| {
                format!(
                    "libfexc.dylib not found beside {}: build/install libfexc.dylib (e.g. natemu-setup build) or pass --set debug.translation.fexc_subprocess=true",
                    fexc.display()
                )
            })?
        };
        let meta = std::fs::metadata(&path)
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
        let key = (meta.dev(), meta.ino());
        static LIBS: std::sync::OnceLock<Mutex<HashMap<(u64, u64), Result<Arc<InProcessFexc>>>>> =
            std::sync::OnceLock::new();
        let mut map = LIBS.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = map.get(&key) {
            return cached.clone();
        }
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|e| format!("invalid path {}: {e}", path.display()))?;
        let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        let loaded = if handle.is_null() {
            let err = unsafe { dlerror() };
            let msg = if err.is_null() {
                "unknown dlopen error".to_string()
            } else {
                unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy().into_owned()
            };
            Err(format!("failed to load {}: {msg}", path.display()))
        } else {
            let sym = unsafe { dlsym(handle, c"fexc_compile_in_process".as_ptr()) };
            if sym.is_null() {
                unsafe { dlclose(handle) };
                Err(format!("symbol fexc_compile_in_process not found in {}", path.display()))
            } else {
                Ok(Arc::new(Self {
                    compile: unsafe { std::mem::transmute::<*mut std::ffi::c_void, FexcCompileFn>(sym) },
                }))
            }
        };
        map.insert(key, loaded.clone());
        loaded
    }

    fn compile(&self, body: &[u8]) -> Result<Reply> {
        extern "C" fn capture(ctx: *mut std::ffi::c_void, raw: *const FexcCReply) {
            let slot = unsafe { &mut *(ctx as *mut Option<Reply>) };
            let r = unsafe { &*raw };
            let json = if r.code == 0 || r.json_len == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(r.json, r.json_len as usize) }.to_vec()
            };
            let object = if r.object_len == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(r.object, r.object_len as usize) }.to_vec()
            };
            *slot = Some(Reply {
                code: r.code,
                json,
                object,
                extent: r.extent,
                read: r.args_read,
            });
        }
        if body.len() < 4 {
            return Err("fexc_compile_in_process: short request".into());
        }
        let args_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        let args_end = 4 + args_len;
        if args_end > body.len() {
            return Err("fexc_compile_in_process: truncated args".into());
        }
        let args = &body[4..args_end];
        let bytes = &body[args_end..];
        let mut out: Option<Reply> = None;
        let rc = unsafe {
            (self.compile)(
                args.as_ptr(),
                args.len(),
                bytes.as_ptr(),
                bytes.len(),
                capture,
                (&mut out as *mut Option<Reply>).cast(),
            )
        };
        if rc != 0 {
            return Err(format!("fexc_compile_in_process returned {rc}").into());
        }
        out.ok_or_else(|| "fexc_compile_in_process produced no reply".into())
    }
}

/// fexc's reply to one request (protocol in tools/fexc/fexc.cpp): its exit code (0 object, 1 no code, else an error), the
/// JSON report (error text for an error), the object; `extent` and `read` say what the compile depended on: the guest bytes
/// before `extent` (and their length only when `extent` reaches it) and the gating arguments with a bit in `read` (bits in
/// [`Compiler::gating`] order).
struct Reply {
    code: i32,
    json: Vec<u8>,
    object: Vec<u8>,
    extent: u32,
    read: u32,
}
impl Reply {
    /// As the persistent cache stores it (the JSON only for an answer without code: nothing else reads it).
    fn payload(&self) -> Vec<u8> {
        let json: &[u8] = if self.code == 0 { &[] } else { &self.json };
        let mut p = Vec::with_capacity(16 + json.len() + self.object.len());
        for w in [self.code as u32, self.extent, self.read, json.len() as u32] {
            p.extend_from_slice(&w.to_le_bytes());
        }
        p.extend_from_slice(json);
        p.extend_from_slice(&self.object);
        p
    }
    fn from_payload(p: &[u8]) -> Option<Self> {
        let field = |i: usize| {
            p.get(4 * i..4 * i + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let (code, extent, read, json_len) = (field(0)?, field(1)?, field(2)?, field(3)? as usize);
        let json = p.get(16..16 + json_len)?.to_vec();
        Some(Self {
            code: code as i32,
            json,
            object: p[16 + json_len..].to_vec(),
            extent,
            read,
        })
    }
}

/// What fexc answered (errors are not kept): an object, or no code with its end reason and, when the instruction at the RIP
/// cut the block, its opcode map and opcode and whether its gating cut it (`Some`: "mmx" for an MMX form, "null_segment"
/// for an access through a null segment in 32-bit code, else ""), or (`ud`, I10) whether
/// fexc found an encoding the presented CPU raises #UD for (reserved or unadvertised: `cut_ud`).
#[derive(Clone, Debug, PartialEq)]
enum Answer {
    Object(Vec<u8>),
    Cut {
        reason: String,
        cut: Option<(u8, u8)>,
        gated: Option<&'static str>,
        ud: bool,
    },
}
impl Answer {
    fn new(reply: Reply, rip: u64) -> Result<Self> {
        if reply.code == 0 {
            return Ok(Answer::Object(reply.object));
        }
        let end = serde_json::from_slice::<FexcReport>(&reply.json)
            .map_err(|e| format!("fexc report without guest.end.reason: {e}"))?
            .guest
            .end;
        Ok(Answer::Cut {
            cut: end.system_cut(rip),
            gated: end.cut_gated.map(|v| match v.as_str() {
                Some("mmx") => "mmx",
                Some("null_segment") => "null_segment",
                _ => "",
            }),
            ud: end.cut_ud.is_some(),
            reason: end.reason,
        })
    }
    /// This answer, kept for `from`, as fexc's answer at `to` (same half and page offset): an object relocated
    /// ([`crate::relocation`]), a no-code answer fexc decides from the bytes alone; `None` when it would not be fexc's.
    fn at(&self, from: u64, to: u64) -> Option<Self> {
        match self {
            Answer::Object(o) => crate::relocation::object(o, from, to).map(Answer::Object),
            Answer::Cut { reason, .. } => (crate::relocation::same_place(from, to)
                && crate::relocation::no_code_reusable(reason))
            .then(|| self.clone()),
        }
    }
}
/// The number of fexc's gating arguments (`FEXC_ARG_*`, [`Compiler::gating`]): the low bits of its `args_read`. The next
/// bit is the x87 guess's, which is not one of them: 32-bit code's answers carry it in their tagged RIP ([`tag32`]).
pub(crate) const GATING: usize = 15;
/// M2 reuse: the kept answers' RIP of 32-bit code, tagged in its upper half, which a 32-bit address leaves free, with
/// everything of the request that 64-bit code has not: bit 62 (32-bit code; with bit 63 clear, so no canonical address:
/// 64-bit code also runs below 4 GiB, and never shares an entry), the null FS, GS, DS and ES (bits 32 to 35), the limited
/// FS and GS (M2 checkpoint C: bits 49 and 50) and the
/// x87 guess (from bit 36; 13 bits): the request's for an answer whose compile read it, [`GUESS_FREE`] for one that did
/// not (a unit without x87 instructions: one entry, and one publication, under every guess). The answers table alone
/// sees it ([`Answers::find`], [`Answers::insert`], an entry's fingerprint): an answer of another tag is under another
/// key, never a hit; every address use (relocation's distance, admission, fexc's request, the persistent cache's key,
/// the pool) has the plain RIP.
const TAG32: u64 = 1 << 62;
/// The guess field of a 32-bit answer that did not read the guess: no guess's value (a guess is 0 or has bit 12 set and
/// bit 11 clear: 0x1000 | TOP << 8 | tags).
const GUESS_FREE: u64 = 0x800;
fn tag32(null_segments: [bool; 4], limited_segments: [bool; 2], x87_guess: u64) -> Result<u64> {
    if x87_guess >> 13 != 0 {
        return Err(format!("x87 guess {x87_guess:#x}: more than 13 bits").into());
    }
    let null = null_segments.iter().enumerate().fold(0, |m, (i, &null)| m | u64::from(null) << i);
    let limited = limited_segments.iter().enumerate().fold(0, |m, (i, &on)| m | u64::from(on) << i);
    Ok(TAG32 | limited << 49 | x87_guess << 36 | null << 32)
}
/// A tagged RIP ([`tag32`]): no canonical address has bit 62 set and bit 63 clear.
fn tagged(at: u64) -> bool {
    at >> 62 == 1
}
/// The address of a kept answer's RIP, tagged or not.
fn untagged(at: u64) -> u64 {
    if tagged(at) { at & 0xffff_ffff } else { at }
}
/// The memory cache's key (perf chunk 4): the block limit, the RIP's half (bit 63) and page offset, and the first bytes the
/// answer read (at most [`LEAD`], with their count): an answer is found at every RIP of that half and offset. As words
/// ([`Universal`]); no limit is `1 << 32`. `at`: the RIP as the table holds it, 32-bit code's tagged ([`tag32`]): the tag
/// is part of the key with the page offset.
type Key = (u64, u64, u64);
const LEAD: usize = 4;
fn key(limit: Option<u32>, at: u64, lead: &[u8]) -> Key {
    (
        limit.map_or(1 << 32, u64::from),
        at & if tagged(at) { !0xffff_f000 } else { 1 << 63 | 0xfff },
        lead.iter()
            .fold(lead.len() as u64, |v, &b| v << 8 | u64::from(b)),
    )
}
/// The memory cache's hash (perf chunk 7; SipHash's was about 25 ns a probe): Thorup's strongly universal multiply-shift for
/// vectors of words ("High Speed Hashing for Integers and Strings", 2015, 3.4) under random keys per map. The guest chooses
/// the keys (its bytes, RIPs) but never sees a hash, so they collide no more than by chance: no quadratic buckets.
type Cache = HashMap<Key, Vec<Slot>, Universal>;
#[derive(Clone)]
struct Universal([u128; 4]);
impl Default for Universal {
    fn default() -> Self {
        let s = std::collections::hash_map::RandomState::new();
        let r = |i: u64| {
            u128::from(std::hash::BuildHasher::hash_one(&s, 2 * i)) << 64
                | u128::from(std::hash::BuildHasher::hash_one(&s, 2 * i + 1))
        };
        Self([r(0), r(1), r(2), r(3)])
    }
}
impl std::hash::BuildHasher for Universal {
    type Hasher = Words;
    fn build_hasher(&self) -> Words {
        Words {
            keys: self.0,
            sum: self.0[3],
            i: 0,
        }
    }
}
/// The sum of key i times word i (mod 2^128) plus the last key; the hash is its top 64 bits, reversed (hashbrown indexes by
/// the low bits, and the top ones are the universal ones). Words only: the three of a [`Key`].
struct Words {
    keys: [u128; 4],
    sum: u128,
    i: usize,
}
impl std::hash::Hasher for Words {
    fn write(&mut self, _: &[u8]) {
        unreachable!("the memory cache hashes its keys' words");
    }
    fn write_u64(&mut self, x: u64) {
        self.sum = self
            .sum
            .wrapping_add(self.keys[self.i].wrapping_mul(u128::from(x)));
        self.i += 1;
    }
    fn finish(&self) -> u64 {
        ((self.sum >> 64) as u64).reverse_bits()
    }
}
/// The memory cache's bound in answers, over all its shards ([`Shard::sweep`]): far above any run's (a CPython `make -j4` asks
/// for about 660 k distinct blocks, Speedometer about 1.55 M, a KDE desktop with Chromium about 2.35 M); the bytes are the
/// bound that matters ([`cap_bytes`]: every answer counts at least its bookkeeping, about 500 bytes), and this one a flood of
/// small answers, or a cap above about 12 GiB (a guest of 48 GiB), where answers of a typical 1.45 KB meet it first.
const CAP_ANSWERS: usize = 1 << 23;
/// A cap in MiB as bytes (the tests' overrides).
#[cfg(test)]
fn parse_answer_cache_mb(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok().map(|mb| mb.saturating_mul(1 << 20))
}
/// Elastic answer-cache `(desired_cap, min_cap)` bounds on a host of `host` bytes for `guest` RAM, or `(ov, ov)` when
/// `override_bytes` is set (the tests').
pub(crate) fn answer_cap_bounds(host: u64, guest: Option<u64>, override_bytes: Option<u64>) -> (u64, u64) {
    if let Some(ov) = override_bytes {
        return (ov, ov);
    }
    let min_cap = (1u64 << 30).min(host / 16);
    let desired = match guest {
        None => min_cap,
        Some(ram) => (ram / ANSWERS_PER_GUEST_RAM)
            .min(host.saturating_sub(ram).saturating_sub(ANSWER_RESERVE))
            .max(min_cap),
    };
    (desired, min_cap)
}
/// The memory cache's bound in bytes, over all its shards ([`answer_cap`] of the host's memory and, for a boot, the guest's).
fn cap_bytes(guest: Option<u64>) -> usize {
    let (desired, _) = answer_cap_bounds(host_memory(), guest, None);
    usize::try_from(desired).unwrap_or(usize::MAX)
}
/// The bytes the memory cache may keep on a host of `host` bytes of memory running a guest of `guest` bytes of RAM
/// (`None`: unknown, a compiler outside a boot: the old bound, 1 GiB or a sixteenth of the host's memory when that is
/// less). For a boot: a quarter of the guest's RAM ([`ANSWERS_PER_GUEST_RAM`]), at most what the host's memory leaves
/// after the guest and [`ANSWER_RESERVE`], and never less than that old bound (so no boot keeps fewer answers than
/// before).
#[cfg(test)]
pub(crate) fn answer_cap(host: u64, guest: Option<u64>) -> usize {
    let (desired, _) = answer_cap_bounds(host, guest, None);
    usize::try_from(desired).unwrap_or(usize::MAX)
}
/// The cap's share of the guest's RAM: a quarter, provisional (the pooled checkpoint's counters decide it). Speedometer 3.1
/// in a 4 GiB guest kept about 0.87 GB under the sweep (1.9 GB never swept, of which a third was ever found again; an
/// experiment, a replay of one boot's trace), so a quarter, 1 GiB there, holds what is found again.
const ANSWERS_PER_GUEST_RAM: u64 = 4;
/// What the host's memory keeps beside the guest and the cache: macOS and the rest of natemu (code caches, the shadow
/// pool, each vCPU's link record span of about 96 MiB and the 16 MiB frame-keyed table, the fexc servers, the compile
/// cache's index).
const ANSWER_RESERVE: u64 = 3 << 30;

/// What an answer's bookkeeping costs beside the bytes [`Entry`] holds (the memory cache counts it, [`Entry::size`]): its
/// `Arc`'s header, its [`Slot`] and its share of the shard's map, the allocator's rounding; and for one in the moved index
/// ([`movable`]) its [`MovedSlot`] and that map's share (a moved answer's copy, kept outside that index, is counted as if
/// in it: a little more than it holds). Estimates from the types and a counting allocator (about 90 bytes a
/// map's share with its one-element vector at its usual load, about 60 more just after the table doubles).
const BOOKKEEPING: usize = 128;
const MOVED_BOOKKEEPING: usize = 96;
/// The memory cache's shards (perf chunk 13), each locked alone and bounded at a 64th of the caps.
const SHARDS: usize = 64;
/// A kept answer and what it was compiled from: its RIP, the gating values (those with a bit in `read` matter) and the guest
/// bytes before the compile's extent (`whole`: the extent reached their end, so their length matters too); `owner`: the vCPU
/// that put it in the map (a compile or a disk answer). Kept by reference (perf chunk 13): another vCPU's insert may drop it
/// from the map between a lookup and its use, which keeps its own reference.
struct Entry {
    rip: u64,
    /// The tag of `rip` in the answers table ([`tag32`]; 0: 64-bit code).
    tag: u64,
    owner: u8,
    read: u32,
    gating: [u64; GATING],
    prefix: Vec<u8>,
    whole: bool,
    answer: Answer,
    /// Option (d): what admission made of `answer` at `rip`, set by the first use there ([`Compiler::answered`]).
    kept: std::sync::OnceLock<Box<Kept>>,
    /// The template pool: the position this answer was last published at (0: never), so it is published once and again only
    /// when that position has fallen below the ring's tail ([`crate::publisher::Publisher::publish`]).
    published: AtomicU64,
}
/// Why an object answer was admitted again, or not ([`Compiler::admissions`]; the performance log's `state.admissions`). A hit
/// that cannot reuse its kept form gets the first of `CPL0`, `BULK`, `SHAPE`, `SHORT_PREFIX` that applies.
pub(crate) mod why {
    /// The kept form was reused: no admission.
    pub const SKIPPED: usize = 0;
    /// The first use of an answer fexc just compiled, one the persistent cache gave, and one fexc compiled again after the
    /// memory cache dropped it.
    pub const FRESH: usize = 1;
    pub const DISK: usize = 2;
    pub const RECOMPILED: usize = 3;
    /// A hit whose answer keeps no form yet (no admission of it at its own RIP, or only at another RIP's first use).
    pub const NO_KEPT: usize = 4;
    pub const CPL0: usize = 5;
    pub const BULK: usize = 6;
    pub const SHAPE: usize = 7;
    pub const SHORT_PREFIX: usize = 8;
    /// The kept form could not be moved to another RIP (a relocation that does not pack, too many, `relocate_code`'s
    /// refusal, or its code differing from the moved answer's).
    pub const MOVE_REFUSED: usize = 9;
    /// An object the host translates again with fewer instructions ([`crate::admission::retry`]): never admitted.
    pub const RETRY: usize = 10;
    /// The first use of an answer moved from another page offset ([`Answers::find_moved`]).
    pub const MOVED: usize = 11;
    pub const NAMES: [&str; 12] = [
        "skipped",
        "fresh",
        "disk",
        "recompiled",
        "no_kept",
        "cpl0",
        "bulk",
        "shape",
        "short_prefix",
        "move_refused",
        "retry",
        "moved",
    ];
}
/// An answer's admitted form (its record without the object, which [`crate::relocation::resolved`] gives back) and the
/// CPL-0, bulk and code-shape values admission ran under: it is reused only where they are the request's. The feature
/// bits (`supported`) are not compared: they are fixed per [`Compiler`], and [`Compiler::share`] joins only maps made for
/// equal ones.
struct Kept {
    cpl0: bool,
    tsc: bool,
    bulk: bool,
    shape: bool,
    form: admission::Admitted,
}
impl Entry {
    /// PIC study: what makes it the same answer (its key with `limit`, gating values read, bytes read), hashed: a later
    /// compile with this fingerprint is one of an answer the map dropped.
    fn fingerprint(&self, limit: Option<u32>) -> u64 {
        let k = key(limit, self.rip | self.tag, &self.prefix[..LEAD.min(self.prefix.len())]);
        let read: Vec<u64> = (0..GATING)
            .filter(|&i| self.read & 1 << i != 0)
            .map(|i| self.gating[i])
            .collect();
        std::hash::BuildHasher::hash_one(
            &std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default(),
            (k, self.read, read, &self.prefix, self.whole),
        )
    }
    /// Bytes it keeps, its bookkeeping included (the memory cache's bound).
    fn size(&self) -> usize {
        size_of::<Self>()
            + BOOKKEEPING
            + if movable(self) { MOVED_BOOKKEEPING } else { 0 }
            + self.prefix.len()
            + if let Answer::Object(o) = &self.answer {
                // And its kept form ([`Kept`], its link points at most): set after the answer is, but counted with it.
                o.len() + size_of::<Kept>() + exec::MAX_LINK_POINTS * size_of::<exec::LinkPoint>()
            } else {
                0
            }
    }
    /// fexc gives the same answer for `bytes` under `gating`: it reads nothing that differs (tools/fexc/fexc.cpp, `Extent`
    /// and `FexcArg`).
    fn matches(&self, bytes: &[u8], gating: &[u64; GATING]) -> bool {
        // (Bit `GATING`, the x87 guess: 32-bit code's, matched by the entry's tag.)
        self.read >> (GATING + 1) == 0
            && (0..GATING).all(|i| self.read & 1 << i == 0 || self.gating[i] == gating[i])
            && if self.whole {
                bytes == self.prefix
            } else {
                bytes.starts_with(&self.prefix)
            }
    }
}
/// A kept answer in its shard ([`Shard`]): `used`, the shard's insert count when it was kept or last found.
struct Slot {
    entry: Arc<Entry>,
    used: u64,
    /// The prefix's length and its bytes after the lead ([`tail`]), so a lookup passes over an answer for other bytes without
    /// reading the answer; [`HIT`] in the length: found since it was kept.
    len: u32,
    /// The answer's [`Entry::size`], so a sweep reads no answer.
    size: u32,
    tail: u64,
}
/// A [`Slot`]'s length bit that says it was found since it was kept (prefixes are far shorter).
const HIT: u32 = 1 << 31;
impl Slot {
    fn len(&self) -> usize {
        (self.len & !HIT) as usize
    }
    fn hit(&self) -> bool {
        self.len & HIT != 0
    }
}
/// The (up to) 8 bytes after the lead [`LEAD`] of `bytes`, cut to `len`, as a little-endian word.
fn tail(bytes: &[u8], len: usize) -> u64 {
    let end = len.min(bytes.len()).min(LEAD + 8);
    let mut w = [0u8; 8];
    if end > LEAD {
        w[..end - LEAD].copy_from_slice(&bytes[LEAD..end]);
    }
    u64::from_le_bytes(w)
}
/// One shard of the kept answers, bounded by a sweep ([`Shard::sweep`]): when its answers or their bytes pass the shard's
/// share of the cap, the lowest-ranked go until a quarter of the cap is free. Rank: `used`, plus a bonus of half the
/// answers kept for one found since it was kept, so an answer used again outlives the many never used again (on
/// Speedometer two thirds of the answers are never found again: a two-generation flip dropped the reused third with them).
#[derive(Default)]
struct Shard {
    cache: Cache,
    /// Per (limit word, RIP word) of a key, the answers kept under each lead length, so a lookup probes the map only for
    /// lengths some answer has there (a small map that stays in cache; a miss usually costs no map probe).
    lens: HashMap<(u64, u64), [u32; LEAD + 1], Universal>,
    count: usize,
    bytes: usize,
    clock: u64,
    /// Sweeps made, the answers they dropped, and their nanoseconds in all and at most (the performance log's).
    sweeps: u64,
    swept: u64,
    sweep_ns: u64,
    sweep_ns_max: u64,
}
impl Shard {
    /// The kept answer matching `bytes` at `at` (key, index): one kept for that RIP itself in any bucket first, then one for
    /// another RIP. Keys hold the leading bytes the answer read (at most [`LEAD`]), so each length is tried; one pass, each
    /// bucket looked up once. (`at`: tagged for 32-bit code; a bucket's entries have its key's tag.)
    fn find(
        &self,
        bytes: &[u8],
        at: u64,
        limit: Option<u32>,
        gating: &[u64; GATING],
    ) -> Option<(Key, usize)> {
        let mut other = None;
        let rip = untagged(at);
        let k0 = key(limit, at, &[]);
        let lens = self.lens.get(&(k0.0, k0.1))?;
        for n in (0..=LEAD.min(bytes.len())).rev() {
            if lens[n] == 0 {
                continue;
            }
            let key = key(limit, at, &bytes[..n]);
            let Some(v) = self.cache.get(&key) else {
                continue;
            };
            let all = tail(bytes, bytes.len());
            let mut matching = v.iter().enumerate().filter(|(_, s)| {
                let len = s.len();
                let n = len.min(LEAD + 8).saturating_sub(LEAD);
                let mask = if n >= 8 { u64::MAX } else { (1u64 << (8 * n)) - 1 };
                len <= bytes.len() && all & mask == s.tail && s.entry.matches(bytes, gating)
            });
            let Some((first, _)) = matching.next() else {
                continue;
            };
            let own = if v[first].entry.rip == rip {
                Some(first)
            } else {
                matching.find(|(_, s)| s.entry.rip == rip).map(|(i, _)| i)
            };
            match own {
                Some(i) => return Some((key, i)),
                None => other = other.or(Some((key, first))),
            }
        }
        other
    }
    fn at(&self, (key, i): (Key, usize)) -> &Arc<Entry> {
        &self.cache[&key][i].entry
    }
    /// The entry [`Shard::find`] gave, marked found now.
    fn take(&mut self, (key, i): (Key, usize)) -> Arc<Entry> {
        let clock = self.clock;
        let s = &mut self.cache.get_mut(&key).unwrap()[i];
        (s.used, s.len) = (clock, s.len | HIT);
        s.entry.clone()
    }
    /// Keeps `entry`; past `cap` (the shard's bytes and answers) sweeps. Returns the answers dropped with their limits, for the
    /// caller to free after unlocking the shard.
    fn insert(&mut self, limit: Option<u32>, entry: Arc<Entry>, cap: (usize, usize)) -> Vec<(Option<u32>, Arc<Entry>)> {
        let key = key(
            limit,
            entry.rip | entry.tag,
            &entry.prefix[..LEAD.min(entry.prefix.len())],
        );
        self.clock += 1;
        let size = u32::try_from(entry.size()).unwrap_or(u32::MAX);
        self.bytes += size as usize;
        self.count += 1;
        self.lens.entry((key.0, key.1)).or_default()[LEAD.min(entry.prefix.len())] += 1;
        let (len, tail) = (entry.prefix.len() as u32 & !HIT, tail(&entry.prefix, entry.prefix.len()));
        // One element's room at first: most keys keep one answer (a vector's first push would make room for four).
        self.cache.entry(key).or_insert_with(|| Vec::with_capacity(1)).push(Slot {
            entry,
            used: self.clock,
            len,
            size,
            tail,
        });
        if self.bytes > cap.0 || self.count > cap.1 {
            self.sweep_to(cap.0 / 4 * 3, cap.1 / 4 * 3)
        } else {
            Vec::new()
        }
    }
    /// Drops the lowest-ranked answers until at most `want_bytes` and `want_count` are kept.
    fn sweep_to(&mut self, want_bytes: usize, want_count: usize) -> Vec<(Option<u32>, Arc<Entry>)> {
        let start = std::time::Instant::now();
        let bonus = self.count as u64 / 2;
        let rank = |s: &Slot| s.used + if s.hit() { bonus } else { 0 };
        let mut ranks: Vec<(u64, usize)> = self.cache.values().flatten().map(|s| (rank(s), s.size as usize)).collect();
        ranks.sort_unstable();
        let (mut bytes, mut count, mut n) = (self.bytes, self.count, 0usize);
        for &(_, size) in &ranks {
            if bytes <= want_bytes && count <= want_count {
                break;
            }
            (bytes, count, n) = (bytes - size, count - 1, n + 1);
        }
        // The n lowest-ranked go: every answer ranked below the last of them, and as many of those ranked as it as are among
        // the n (ranks tie: hits share the clock), so a sweep never drops more answers than it counted.
        let (last, mut ties) = match n.checked_sub(1) {
            Some(i) => (ranks[i].0, ranks[..n].iter().rev().take_while(|r| r.0 == ranks[i].0).count()),
            None => (0, 0),
        };
        let (mut dropped, mut gone) = (Vec::new(), Vec::new());
        self.cache.retain(|k, v| {
            let limit = (k.0 != 1 << 32).then_some(k.0 as u32);
            let mut i = 0;
            while i < v.len() {
                let r = rank(&v[i]);
                if n > 0 && (r < last || (r == last && ties > 0)) {
                    ties -= usize::from(r == last);
                    let s = v.swap_remove(i);
                    gone.push(((k.0, k.1), s.len(), s.size as usize));
                    dropped.push((limit, s.entry));
                } else {
                    i += 1;
                }
            }
            !v.is_empty()
        });
        // From the slots and their keys (the map's first two words are the lens map's): no answer is read under the lock.
        for (k, len, size) in gone {
            self.bytes -= size;
            let lens = self.lens.get_mut(&k).unwrap();
            lens[LEAD.min(len)] -= 1;
            if lens.iter().all(|&n| n == 0) {
                self.lens.remove(&k);
            }
        }
        self.count -= dropped.len();
        self.sweeps += 1;
        self.swept += dropped.len() as u64;
        let ns = start.elapsed().as_nanos() as u64;
        (self.sweep_ns, self.sweep_ns_max) = (self.sweep_ns + ns, self.sweep_ns_max.max(ns));
        dropped
    }
}
const DROPPED_CAP: usize = 1 << 16;
/// Bounded FIFO cache of dropped answer fingerprints (upper bound ~2 MiB).
#[derive(Default)]
struct Dropped {
    map: HashMap<u64, (u8, u64)>,
    order: VecDeque<(u64, u64)>,
    next_seq: u64,
}
impl Dropped {
    fn insert(&mut self, fp: u64, owner: u8) {
        if self.map.contains_key(&fp) {
            return;
        }
        while self.order.len() >= DROPPED_CAP || self.map.len() >= DROPPED_CAP {
            if let Some((k, seq)) = self.order.pop_front() {
                if self.map.get(&k).is_some_and(|&(_, s)| s == seq) {
                    self.map.remove(&k);
                }
            } else {
                break;
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.order.push_back((fp, seq));
        self.map.insert(fp, (owner, seq));
    }
    fn remove(&mut self, fp: u64) -> Option<u8> {
        self.map.remove(&fp).map(|(owner, _)| owner)
    }
}
/// Shared byte budget governing one or more [`Answers`] maps (primary + differing-feature vCPUs).
pub(crate) struct AnswerAllowance {
    cap: usize,
    used: AtomicUsize,
    maps: AtomicUsize,
    registered: Mutex<Vec<Weak<Answers>>>,
}
impl AnswerAllowance {
    pub(crate) fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            cap,
            used: AtomicUsize::new(0),
            maps: AtomicUsize::new(0),
            registered: Mutex::default(),
        })
    }
    fn register(&self, answers: &Arc<Answers>) {
        let mut reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        reg.push(Arc::downgrade(answers));
        self.maps.fetch_add(1, AcqRel);
    }
    fn unregister(&self) {
        let mut reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        self.maps.fetch_sub(1, AcqRel);
    }
    fn reclaim(&self, need: usize) -> usize {
        // Clone Weak handles under registry lock, drop lock before upgrading & sweeping to avoid lock-order cycles.
        let maps = {
            let reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
            reg.clone()
        };
        let mut freed = 0usize;
        for w in maps {
            if freed >= need {
                break;
            }
            if let Some(a) = w.upgrade() {
                freed += a.sweep_to(need - freed);
            }
        }
        freed
    }
    #[cfg(test)]
    fn used(&self) -> usize {
        self.used.load(Acquire)
    }
    #[cfg(test)]
    fn maps(&self) -> usize {
        self.maps.load(Acquire)
    }
}
/// fexc's answers kept in memory (perf chunk 13): one map for every vCPU of a run whose compilers present the same
/// features (`supported`, which the key leaves out and fexc's request carries), in [`SHARDS`] shards chosen by the block
/// limit and the RIP's half and page offset, so that every lead length of one request is in one shard (one lock a lookup).
/// Each vCPU still relocates and admits every answer at its own RIP, with its own bytes.
pub struct Answers {
    supported: u64,
    pick: Universal,
    shards: [Mutex<Shard>; SHARDS],
    /// Per shard: nanoseconds waited for its lock and the waits (a lock taken at the first try is not timed).
    waits: [[AtomicU64; 2]; SHARDS],
    /// PIC study: bounded FIFO cache of the fingerprints ([`Entry::fingerprint`]) of answers dropped with a generation,
    /// with their owners, until compiled again ([`Answers::recompiled`]).
    dropped: Mutex<Dropped>,
    has_dropped: AtomicBool,
    /// The caps over all shards: bytes and answers ([`cap_bytes`], [`CAP_ANSWERS`]).
    cap: (usize, usize),
    allowance: Arc<AnswerAllowance>,
    own_bytes: AtomicUsize,
    #[cfg(test)]
    on_after_reserve: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    on_before_refund: Mutex<Option<Arc<dyn Fn(&AnswerAllowance) + Send + Sync>>>,
    /// The moved index: the answers [`movable`] to another page offset, by limit, half and up to [`MOVED_LEAD`] lead bytes
    /// ([`moved_key`]), in shards by that key ([`Answers::find_moved`]). An answer is in it while its shard keeps it.
    moved: [Mutex<HashMap<MovedKey, MovedBucket, Universal>>; SHARDS],
    /// The lead lengths kept, as masks with no lock: lengths 4 to 16 by a hash of (limit, half, first four bytes) in
    /// [`MOVED_MASKS`] words, lengths 1 to 3 by one of (limit, half, first byte) in [`MOVED_SHORT`] (bits are never
    /// cleared; a stale or shared one costs a probe).
    moved_masks: Box<[AtomicU32]>,
    moved_short: Box<[AtomicU32]>,
    /// Stage 2 Variant C host region cache: admitted regions share `AnswerAllowance`; declined regions live in a
    /// standalone bounded ring per shard (`REGION_DECLINED_CAP = 65_536` total).
    region_admitted: [Mutex<RegionAdmittedShard>; SHARDS],
    region_declined: [Mutex<RegionDeclinedShard>; SHARDS],
}
const REGION_DECLINED_CAP: usize = 1 << 16;
const REGION_DECLINED_SHARD_CAP: usize = REGION_DECLINED_CAP / SHARDS;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegionKey {
    half: u8,
    inline_flags: u8,
    page_off: u16,
    page_sha256: [u8; 32],
}
impl std::hash::Hash for RegionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let meta = u64::from(self.half)
            | (u64::from(self.inline_flags) << 8)
            | (u64::from(self.page_off) << 16);
        let w0 = u64::from_le_bytes(self.page_sha256[0..8].try_into().unwrap()) ^ meta;
        let w1 = u64::from_le_bytes(self.page_sha256[8..16].try_into().unwrap()) ^ meta.rotate_left(17);
        let w2 = u64::from_le_bytes(self.page_sha256[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(self.page_sha256[24..32].try_into().unwrap());
        state.write_u64(w0);
        state.write_u64(w1);
        state.write_u64(w2);
        state.write_u64(w3);
    }
}
struct RegionAdmittedEntry {
    rip: u64,
    read: u32,
    gating: [u64; GATING],
    object: Vec<u8>,
    kept: std::sync::OnceLock<Box<Kept>>,
}
impl RegionAdmittedEntry {
    fn size(&self) -> usize {
        size_of::<Self>()
            + BOOKKEEPING
            + self.object.len()
            + size_of::<Kept>()
            + exec::MAX_LINK_POINTS * size_of::<exec::LinkPoint>()
    }
    fn matches(&self, gating: &[u64; GATING]) -> bool {
        self.read >> GATING == 0
            && (0..GATING).all(|i| self.read & (1 << i) == 0 || self.gating[i] == gating[i])
    }
}
struct RegionAdmittedSlot {
    entry: Arc<RegionAdmittedEntry>,
    used: u64,
    size: u32,
    hit: bool,
}
#[derive(Default)]
struct RegionAdmittedShard {
    cache: HashMap<RegionKey, Vec<RegionAdmittedSlot>, Universal>,
    count: usize,
    bytes: usize,
    clock: u64,
}
impl RegionAdmittedShard {
    fn find(&self, key: &RegionKey, rip: u64, gating: &[u64; GATING]) -> Option<usize> {
        let v = self.cache.get(key)?;
        let mut first = None;
        for (i, s) in v.iter().enumerate() {
            if !s.entry.matches(gating) {
                continue;
            }
            if s.entry.rip == rip {
                return Some(i);
            }
            first = first.or(Some(i));
        }
        first
    }
    fn take(&mut self, key: &RegionKey, i: usize) -> Arc<RegionAdmittedEntry> {
        let clock = self.clock;
        let s = &mut self.cache.get_mut(key).unwrap()[i];
        s.used = clock;
        s.hit = true;
        s.entry.clone()
    }
    fn insert(&mut self, key: RegionKey, entry: Arc<RegionAdmittedEntry>, cap: (usize, usize)) -> Vec<Arc<RegionAdmittedEntry>> {
        self.clock += 1;
        let size = u32::try_from(entry.size()).unwrap_or(u32::MAX);
        self.bytes += size as usize;
        self.count += 1;
        self.cache.entry(key).or_insert_with(|| Vec::with_capacity(1)).push(RegionAdmittedSlot {
            entry,
            used: self.clock,
            size,
            hit: false,
        });
        if self.bytes > cap.0 || self.count > cap.1 {
            self.sweep_to(cap.0 / 4 * 3, cap.1 / 4 * 3)
        } else {
            Vec::new()
        }
    }
    fn sweep_to(&mut self, want_bytes: usize, want_count: usize) -> Vec<Arc<RegionAdmittedEntry>> {
        let bonus = self.count as u64 / 2;
        let rank = |s: &RegionAdmittedSlot| s.used + if s.hit { bonus } else { 0 };
        let mut ranks: Vec<(u64, usize)> = self.cache.values().flatten().map(|s| (rank(s), s.size as usize)).collect();
        ranks.sort_unstable();
        let (mut bytes, mut count, mut n) = (self.bytes, self.count, 0usize);
        for &(_, size) in &ranks {
            if bytes <= want_bytes && count <= want_count {
                break;
            }
            (bytes, count, n) = (bytes - size, count - 1, n + 1);
        }
        let (last, mut ties) = match n.checked_sub(1) {
            Some(i) => (ranks[i].0, ranks[..n].iter().rev().take_while(|r| r.0 == ranks[i].0).count()),
            None => (0, 0),
        };
        let mut dropped = Vec::new();
        self.cache.retain(|_, v| {
            let mut i = 0;
            while i < v.len() {
                let r = rank(&v[i]);
                if n > 0 && (r < last || (r == last && ties > 0)) {
                    ties -= usize::from(r == last);
                    let s = v.swap_remove(i);
                    self.bytes -= s.size as usize;
                    self.count -= 1;
                    dropped.push(s.entry);
                } else {
                    i += 1;
                }
            }
            !v.is_empty()
        });
        dropped
    }
}
struct RegionDeclinedEntry {
    seq: u64,
    read: u32,
    gating: Option<Box<[u64; GATING]>>,
}
impl RegionDeclinedEntry {
    fn matches(&self, gating: &[u64; GATING]) -> bool {
        if self.read >> GATING != 0 {
            return false;
        }
        if self.read == 0 {
            return true;
        }
        self.gating
            .as_deref()
            .is_some_and(|g| (0..GATING).all(|i| self.read & (1 << i) == 0 || g[i] == gating[i]))
    }
}
#[derive(Default)]
struct RegionDeclinedShard {
    map: HashMap<RegionKey, Vec<RegionDeclinedEntry>, Universal>,
    order: VecDeque<(RegionKey, u64)>,
    next_seq: u64,
    count: usize,
}
impl RegionDeclinedShard {
    fn contains(&self, key: &RegionKey, gating: &[u64; GATING]) -> bool {
        self.map
            .get(key)
            .is_some_and(|v| v.iter().any(|e| e.matches(gating)))
    }
    fn insert(&mut self, key: RegionKey, read: u32, gating: [u64; GATING]) {
        if read >> GATING != 0 || self.contains(&key, &gating) {
            return;
        }
        while self.count >= REGION_DECLINED_SHARD_CAP {
            let Some((old_key, old_seq)) = self.order.pop_front() else {
                break;
            };
            if let Some(v) = self.map.get_mut(&old_key) {
                if let Some(pos) = v.iter().position(|e| e.seq == old_seq) {
                    v.swap_remove(pos);
                    self.count -= 1;
                }
                if v.is_empty() {
                    self.map.remove(&old_key);
                }
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.order.push_back((key, seq));
        self.map
            .entry(key)
            .or_insert_with(|| Vec::with_capacity(1))
            .push(RegionDeclinedEntry {
                seq,
                read,
                gating: (read != 0).then(|| Box::new(gating)),
            });
        self.count += 1;
    }
}
struct LargeMovedBucket {
    slots: Vec<MovedSlot>,
    index: HashMap<usize, usize>,
}
enum MovedBucket {
    Small(Vec<MovedSlot>),
    Large(Box<LargeMovedBucket>),
}
const _: () = assert!(size_of::<MovedBucket>() <= 32);
const _: () = assert!(size_of::<MovedKey>() + size_of::<MovedBucket>() + size_of::<MovedSlot>() <= MOVED_BOOKKEEPING);
impl MovedBucket {
    fn new() -> Self {
        Self::Small(Vec::with_capacity(1))
    }
    fn slots(&self) -> &[MovedSlot] {
        match self {
            Self::Small(slots) => slots,
            Self::Large(large) => &large.slots,
        }
    }
    fn push(&mut self, slot: MovedSlot) {
        let ptr = Arc::as_ptr(&slot.entry) as usize;
        match self {
            Self::Small(slots) => {
                slots.push(slot);
                if slots.len() > 8 {
                    let slots = std::mem::take(slots);
                    let mut index = HashMap::with_capacity(slots.len());
                    for (j, s) in slots.iter().enumerate() {
                        index.insert(Arc::as_ptr(&s.entry) as usize, j);
                    }
                    *self = Self::Large(Box::new(LargeMovedBucket { slots, index }));
                }
            }
            Self::Large(large) => {
                let i = large.slots.len();
                large.slots.push(slot);
                large.index.insert(ptr, i);
            }
        }
    }
    fn remove(&mut self, e: &Arc<Entry>) {
        let ptr = Arc::as_ptr(e) as usize;
        match self {
            Self::Small(slots) => {
                if let Some(i) = slots.iter().position(|x| Arc::ptr_eq(&x.entry, e)) {
                    slots.swap_remove(i);
                }
            }
            Self::Large(large) => {
                if let Some(i) = large.index.remove(&ptr) {
                    large.slots.swap_remove(i);
                    if large.slots.len() <= 4 {
                        let mut slots = std::mem::take(&mut large.slots);
                        slots.shrink_to(4);
                        *self = Self::Small(slots);
                    } else {
                        if let Some(moved) = large.slots.get(i) {
                            large.index.insert(Arc::as_ptr(&moved.entry) as usize, i);
                        }
                        let target = (large.slots.len() * 2).max(8);
                        if large.slots.capacity() > 16
                            && large.slots.len() * 4 <= large.slots.capacity()
                        {
                            large.slots.shrink_to(target);
                        }
                        if large.index.capacity() > 16
                            && large.index.len() * 4 <= large.index.capacity()
                        {
                            large.index.shrink_to(target);
                        }
                    }
                }
            }
        }
    }
    fn is_empty(&self) -> bool {
        self.slots().is_empty()
    }
}
/// A moved index entry: the answer, and its prefix's length and hash ([`fnv`]), compared before the answer is read.
struct MovedSlot {
    len: u32,
    hash: u64,
    entry: Arc<Entry>,
}
/// FNV-1a over `bytes`, from `h` (the offset basis for a fresh hash): a lookup extends it a byte at a time.
fn fnv(h: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(h, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
thread_local! {
    /// FNV-1a of each prefix of a lookup's bytes (index n: the first n bytes), extended as needed.
    static PREFIX_HASHES: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}
const MOVED_MASKS: usize = 1 << 20;
const MOVED_SHORT: usize = 1 << 12;
/// The moved masks' slot of `lead` (its first four bytes, or the first one) under `limit` and `half`, among `n` slots.
fn moved_slot(limit: Option<u32>, half: u64, lead: &[u8], n: usize) -> usize {
    let mut w = [0u8; 4];
    w[..lead.len()].copy_from_slice(lead);
    let x = (limit.map_or(1 << 32, u64::from) | half << 33 | (lead.len() as u64) << 40) ^ u64::from(u32::from_le_bytes(w)) << 20;
    (x.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - n.trailing_zeros())) as usize
}
/// The lead bytes of the moved index's keys.
const MOVED_LEAD: usize = 16;
type MovedKey = (u64, u64, u64);
fn moved_key(limit: Option<u32>, half: u64, lead: &[u8]) -> MovedKey {
    let mut w = [0u8; MOVED_LEAD];
    w[..lead.len()].copy_from_slice(lead);
    (
        limit.map_or(1 << 32, u64::from) | half << 33 | (lead.len() as u64) << 40,
        u64::from_le_bytes(w[..8].try_into().unwrap()),
        u64::from_le_bytes(w[8..].try_into().unwrap()),
    )
}
/// An answer that may serve another page offset ([`crate::relocation::object_moved`]): 64-bit code's object, not cut by the
/// end of the bytes it was given (`whole`), whose prefix lies in its page.
fn movable(e: &Entry) -> bool {
    e.tag == 0
        && !e.whole
        && !e.prefix.is_empty()
        && matches!(e.answer, Answer::Object(_))
        && (e.rip & 0xfff) as usize + e.prefix.len() <= 4096
}
impl Drop for Answers {
    fn drop(&mut self) {
        // 1. Clear all primary shards and moved index first so all owned Arc<Entry> values are dropped.
        for s in &self.shards {
            s.lock().unwrap_or_else(|e| e.into_inner()).cache.clear();
        }
        for m in &self.moved {
            m.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        for r in &self.region_admitted {
            r.lock().unwrap_or_else(|e| e.into_inner()).cache.clear();
        }
        for r in &self.region_declined {
            let mut g = r.lock().unwrap_or_else(|e| e.into_inner());
            g.map.clear();
            g.order.clear();
            g.count = 0;
        }
        // 2. Unregister weak pointer and decrement allowance.maps under registry lock.
        self.allowance.unregister();
        // 3. Test hook strictly before refunding own_bytes.
        #[cfg(test)]
        if let Some(hook) = self.on_before_refund.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            hook(&self.allowance);
        }
        // 4. Refund this map's reserved bytes last.
        let own = self.own_bytes.swap(0, AcqRel);
        if own != 0 {
            self.allowance.used.fetch_sub(own, AcqRel);
        }
    }
}
impl Answers {
    pub(crate) fn new(supported: u64) -> Arc<Self> {
        Self::with_cap(supported, cap_bytes(None), CAP_ANSWERS)
    }
    /// With the caps `bytes` and `answers` over all shards.
    pub(crate) fn with_cap(supported: u64, bytes: usize, answers: usize) -> Arc<Self> {
        Self::with_allowance(supported, answers, AnswerAllowance::new(bytes))
    }
    pub(crate) fn with_allowance(
        supported: u64,
        answers: usize,
        allowance: Arc<AnswerAllowance>,
    ) -> Arc<Self> {
        Self::with_allowance_and_pick(supported, answers, allowance, Universal::default())
    }
    fn with_allowance_and_pick(
        supported: u64,
        answers: usize,
        allowance: Arc<AnswerAllowance>,
        pick: Universal,
    ) -> Arc<Self> {
        let map = Arc::new(Self {
            supported,
            pick,
            shards: std::array::from_fn(|_| Mutex::default()),
            waits: std::array::from_fn(|_| Default::default()),
            dropped: Mutex::default(),
            has_dropped: AtomicBool::new(false),
            cap: (allowance.cap, answers),
            allowance: allowance.clone(),
            own_bytes: AtomicUsize::new(0),
            #[cfg(test)]
            on_after_reserve: Mutex::default(),
            #[cfg(test)]
            on_before_refund: Mutex::default(),
            moved: std::array::from_fn(|_| Mutex::default()),
            moved_masks: (0..MOVED_MASKS).map(|_| AtomicU32::new(0)).collect(),
            moved_short: (0..MOVED_SHORT).map(|_| AtomicU32::new(0)).collect(),
            region_admitted: std::array::from_fn(|_| Mutex::default()),
            region_declined: std::array::from_fn(|_| Mutex::default()),
        });
        allowance.register(&map);
        map
    }
    fn moved_shard(&self, k: &MovedKey) -> usize {
        std::hash::BuildHasher::hash_one(&self.pick, k) as usize % SHARDS
    }
    /// An answer kept at another page offset whose bytes are `bytes`' (and gating values `gating`'s), for `rip`: one whose
    /// prefix fits in `rip`'s page, under the same limit and half.
    fn find_moved(&self, bytes: &[u8], rip: u64, limit: Option<u32>, gating: &[u64; GATING]) -> Option<Arc<Entry>> {
        if bytes.is_empty() {
            return None;
        }
        let half = rip >> 63;
        let long = if bytes.len() >= 4 {
            self.moved_masks[moved_slot(limit, half, &bytes[..4], MOVED_MASKS)].load(Relaxed)
        } else {
            0
        };
        let short = |n: usize| self.moved_short[moved_slot(limit, half, &bytes[..n.min(2)], MOVED_SHORT)].load(Relaxed);
        let masks = long & !0xf | short(1) & 0x2 | if bytes.len() >= 2 { short(2) & 0xc } else { 0 };
        let room = 4096 - (rip & 0xfff) as usize;
        let most = room.min(bytes.len());
        PREFIX_HASHES.with(|hs| {
            let mut hs = hs.borrow_mut();
            hs.clear();
            hs.push(FNV_BASIS);
            for n in (1..=MOVED_LEAD.min(bytes.len())).rev() {
                if masks & 1 << n == 0 {
                    continue;
                }
                let k = moved_key(limit, half, &bytes[..n]);
                let m = self.moved[self.moved_shard(&k)].lock().unwrap_or_else(|e| e.into_inner());
                let Some(v) = m.get(&k) else { continue };
                for s in v.slots() {
                    let len = s.len as usize;
                    if len > most || (n < MOVED_LEAD && len != n) {
                        continue;
                    }
                    while hs.len() <= len {
                        let (i, h) = (hs.len(), *hs.last().unwrap());
                        hs.push(fnv(h, &bytes[i - 1..i]));
                    }
                    if hs[len] != s.hash {
                        continue;
                    }
                    if s.entry.matches(bytes, gating) {
                        return Some(s.entry.clone());
                    }
                }
            }
            None
        })
    }
    fn moved_add(&self, limit: Option<u32>, e: &Arc<Entry>) {
        let n = MOVED_LEAD.min(e.prefix.len());
        let (half, lead) = (e.rip >> 63, &e.prefix[..n]);
        if n >= 4 {
            self.moved_masks[moved_slot(limit, half, &lead[..4], MOVED_MASKS)].fetch_or(1 << n, Relaxed);
        } else {
            self.moved_short[moved_slot(limit, half, &lead[..n.min(2)], MOVED_SHORT)].fetch_or(1 << n, Relaxed);
        }
        let k = moved_key(limit, half, lead);
        let slot = MovedSlot { len: e.prefix.len() as u32, hash: fnv(FNV_BASIS, &e.prefix), entry: e.clone() };
        let mut m = self.moved[self.moved_shard(&k)].lock().unwrap_or_else(|e| e.into_inner());
        m.entry(k).or_insert_with(MovedBucket::new).push(slot);
    }
    fn moved_remove(&self, limit: Option<u32>, e: &Arc<Entry>) {
        let n = MOVED_LEAD.min(e.prefix.len());
        let k = moved_key(limit, e.rip >> 63, &e.prefix[..n]);
        let mut m = self.moved[self.moved_shard(&k)].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = m.get_mut(&k) {
            v.remove(e);
            if v.is_empty() {
                m.remove(&k);
            }
        }
    }
    /// Each shard's share of the caps.
    fn shard_cap(&self) -> (usize, usize) {
        (self.cap.0 / SHARDS, self.cap.1 / SHARDS)
    }
    /// The shard of `limit` and `rip`, locked, and the nanoseconds waited for it.
    fn lock(&self, limit: Option<u32>, rip: u64) -> (std::sync::MutexGuard<'_, Shard>, u64) {
        let k = key(limit, rip, &[]);
        let i = std::hash::BuildHasher::hash_one(&self.pick, (k.0, k.1)) as usize % SHARDS;
        match self.shards[i].try_lock() {
            Ok(g) => (g, 0),
            Err(std::sync::TryLockError::Poisoned(e)) => (e.into_inner(), 0),
            Err(std::sync::TryLockError::WouldBlock) => {
                let t = crate::perf::now();
                let g = self.shards[i].lock().unwrap_or_else(|e| e.into_inner());
                let waited = crate::perf::now() - t;
                self.waits[i][0].fetch_add(waited, Relaxed);
                self.waits[i][1].fetch_add(1, Relaxed);
                (g, waited)
            }
        }
    }
    /// The kept answer matching `bytes` at `rip` ([`Shard::find`]; an older one moves to the newer generation). `rip`, here
    /// and in [`Answers::insert`]: as [`Compiler::at`] gives it (32-bit code's tagged).
    fn find(
        &self,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        gating: &[u64; GATING],
    ) -> (Option<Arc<Entry>>, u64) {
        let (mut shard, waited) = self.lock(limit, rip);
        let Some(f) = shard.find(bytes, rip, limit, gating) else {
            return (None, waited);
        };
        let entry = shard.take(f);
        (Some(entry), waited)
    }
    /// Keeps `entry`, made for `bytes` at `rip`; returns the owner of a matching answer the map held already (perf chunk 13:
    /// after a lookup that found none, one made meanwhile by another vCPU) and the nanoseconds waited.
    fn insert(
        &self,
        limit: Option<u32>,
        entry: Arc<Entry>,
        bytes: &[u8],
        rip: u64,
    ) -> (Option<u8>, u64) {
        self.insert_with(limit, entry, bytes, rip, true)
    }
    fn try_reserve(&self, size: usize) -> bool {
        let mut cur = self.allowance.used.load(Acquire);
        loop {
            let Some(next) = cur.checked_add(size) else {
                return false;
            };
            if next > self.allowance.cap {
                return false;
            }
            match self.allowance.used.compare_exchange_weak(cur, next, AcqRel, Acquire) {
                Ok(_) => {
                    self.own_bytes.fetch_add(size, AcqRel);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }
    fn reserve(&self, size: usize) -> bool {
        if size > self.allowance.cap {
            return false;
        }
        if self.try_reserve(size) {
            return true;
        }
        let need = self
            .allowance
            .used
            .load(Acquire)
            .saturating_add(size)
            .saturating_sub(self.allowance.cap)
            .max(size);
        self.sweep_to(need);
        if self.try_reserve(size) {
            return true;
        }
        self.allowance.reclaim(need);
        self.try_reserve(size)
    }
    fn refund(&self, freed: usize) {
        if freed != 0 {
            self.own_bytes.fetch_sub(freed, AcqRel);
            self.allowance.used.fetch_sub(freed, AcqRel);
        }
    }
    fn sweep_to(&self, need: usize) -> usize {
        let mut rem = need;
        for s in &self.shards {
            if rem == 0 {
                break;
            }
            let mut shard = s.lock().unwrap_or_else(|e| e.into_inner());
            if shard.bytes == 0 {
                continue;
            }
            let want = shard.bytes.saturating_sub(rem);
            let dropped = shard.sweep_to(want, usize::MAX);
            let freed: usize = dropped.iter().map(|(_, e)| e.size()).sum();
            drop(shard);
            self.forget(dropped);
            self.refund(freed);
            rem = rem.saturating_sub(freed);
        }
        for r in &self.region_admitted {
            if rem == 0 {
                break;
            }
            let mut shard = r.lock().unwrap_or_else(|e| e.into_inner());
            if shard.bytes == 0 {
                continue;
            }
            let want = shard.bytes.saturating_sub(rem);
            let dropped = shard.sweep_to(want, usize::MAX);
            let freed: usize = dropped.iter().map(|e| e.size()).sum();
            drop(shard);
            drop(dropped);
            self.refund(freed);
            rem = rem.saturating_sub(freed);
        }
        need - rem
    }
    fn region_shard(&self, key: &RegionKey) -> usize {
        std::hash::BuildHasher::hash_one(&self.pick, key) as usize % SHARDS
    }
    fn find_region_declined(&self, key: &RegionKey, gating: &[u64; GATING]) -> bool {
        let i = self.region_shard(key);
        let shard = self.region_declined[i].lock().unwrap_or_else(|e| e.into_inner());
        shard.contains(key, gating)
    }
    fn insert_region_declined(&self, key: RegionKey, read: u32, gating: [u64; GATING]) {
        let i = self.region_shard(&key);
        let mut shard = self.region_declined[i].lock().unwrap_or_else(|e| e.into_inner());
        shard.insert(key, read, gating);
    }
    fn find_region_admitted(
        &self,
        key: &RegionKey,
        rip: u64,
        gating: &[u64; GATING],
    ) -> Option<Arc<RegionAdmittedEntry>> {
        let i = self.region_shard(key);
        let mut shard = self.region_admitted[i].lock().unwrap_or_else(|e| e.into_inner());
        let pos = shard.find(key, rip, gating)?;
        Some(shard.take(key, pos))
    }
    fn insert_region_admitted(&self, key: RegionKey, entry: Arc<RegionAdmittedEntry>) {
        if entry.read >> GATING != 0 {
            return;
        }
        let size = entry.size();
        if !self.reserve(size) {
            return;
        }
        let i = self.region_shard(&key);
        let mut shard = self.region_admitted[i].lock().unwrap_or_else(|e| e.into_inner());
        if shard
            .find(&key, entry.rip, &entry.gating)
            .is_some_and(|pos| shard.cache[&key][pos].entry.rip == entry.rip)
        {
            drop(shard);
            self.refund(size);
            return;
        }
        let dropped = shard.insert(key, entry, self.shard_cap());
        drop(shard);
        let freed: usize = dropped.iter().map(|e| e.size()).sum();
        drop(dropped);
        self.refund(freed);
    }
    /// [`Answers::insert`]; `index`: also in the moved index when [`movable`] (not for a moved answer's copy, whose
    /// original is there).
    fn insert_with(
        &self,
        limit: Option<u32>,
        entry: Arc<Entry>,
        bytes: &[u8],
        rip: u64,
        index: bool,
    ) -> (Option<u8>, u64) {
        let size = entry.size();
        if !self.reserve(size) {
            return (None, 0);
        }
        #[cfg(test)]
        if let Some(hook) = self.on_after_reserve.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            hook();
        }
        // Indexed before its shard keeps it: a sweep (of another thread's insert) can then never drop it unindexed, which
        // would leave it in the index for good. (Found there first, it is an answer as any: only kept a moment sooner.)
        if index && movable(&entry) {
            self.moved_add(limit, &entry);
        }
        let (mut shard, waited) = self.lock(limit, rip);
        let held = shard
            .find(bytes, rip, limit, &entry.gating)
            .map(|f| shard.at(f).owner);
        let dropped = shard.insert(limit, entry, self.shard_cap());
        drop(shard);
        let freed: usize = dropped.iter().map(|(_, e)| e.size()).sum();
        self.forget(dropped); // freed unlocked
        self.refund(freed);
        (held, waited)
    }
    /// Notes the fingerprints of a sweep's dropped answers, then frees them.
    fn forget(&self, dropped: Vec<(Option<u32>, Arc<Entry>)>) {
        if dropped.is_empty() {
            return;
        }
        for (limit, e) in &dropped {
            if movable(e) {
                self.moved_remove(*limit, e);
            }
        }
        // Hashed before the lock, which every vCPU's fresh compile takes ([`Answers::recompiled`]).
        let prints: Vec<_> = dropped.iter().map(|(limit, e)| (e.fingerprint(*limit), e.owner)).collect();
        {
            let mut set = self.dropped.lock().unwrap_or_else(|e| e.into_inner());
            for (fp, owner) in prints {
                set.insert(fp, owner);
            }
            self.has_dropped.store(true, Release);
        }
    }
    /// Sweeps and the answers they dropped, over the shards (the tests').
    #[cfg(test)]
    fn sweeps(&self) -> (u64, u64) {
        self.shards.iter().fold((0, 0), |(n, d), s| {
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            (n + s.sweeps, d + s.swept)
        })
    }
    /// PIC study: `entry`, just compiled, is an answer the map dropped: the owner of the dropped one.
    fn recompiled(&self, limit: Option<u32>, entry: &Entry) -> Option<u8> {
        if !self.has_dropped.load(Acquire) {
            return None;
        }
        let mut set = self.dropped.lock().unwrap_or_else(|e| e.into_inner());
        if set.map.is_empty() {
            return None;
        }
        set.remove(entry.fingerprint(limit))
    }
    /// Bytes and entries kept.
    fn kept(&self) -> (usize, usize) {
        self.shards.iter().fold((0, 0), |(b, n), s| {
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            let all = || s.cache.values().flatten();
            (
                b + all().map(|s| s.size as usize).sum::<usize>(),
                n + all().count(),
            )
        })
    }
    /// The performance log's line for the run: each shard's lock waits, `[ns, count]`, and the bytes and answers kept.
    pub fn report(&self) -> String {
        #[derive(serde::Serialize)]
        struct Report {
            lock_waits: Vec<[u64; 2]>,
            kept_bytes: usize,
            kept_answers: usize,
            cap_bytes: usize,
            /// Over the shards: sweeps, answers they dropped, their nanoseconds in all and the longest.
            sweeps: [u64; 4],
        }
        let (kept_bytes, kept_answers) = self.kept();
        let sweeps = self.shards.iter().fold([0; 4], |[n, d, ns, max], s| {
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            [n + s.sweeps, d + s.swept, ns + s.sweep_ns, max.max(s.sweep_ns_max)]
        });
        let report = Report {
            lock_waits: self
                .waits
                .iter()
                .map(|[ns, n]| [ns.load(Relaxed), n.load(Relaxed)])
                .collect(),
            kept_bytes,
            kept_answers,
            cap_bytes: self.cap.0,
            sweeps,
        };
        format!("answers {}", serde_json::to_string(&report).unwrap())
    }
}
/// What [`Compiler::compile`] gives the service loop.
pub(crate) enum Code {
    Block(admission::Admitted),
    System(exec::System),
    None(String),
}

/// The compiler options every request carries: extended blocks of up to 4 conditional branches (here), one stack check per
/// run of stack stores (`--push-run`, [`Compiler::push_run`]: left out for a vCPU whose stack pointer keeps tripping it,
/// `Cpu::stack_traps`) and narrow compares. They are request arguments, so part of every request body and so of the
/// persistent cache's key (docs/restructure/translated-code-layout.md).
const TRANSLATION_ARGS: &[u8] = b"--ext-conds\x004\0";

/// fexc for one vCPU's feature set: one persistent `fexc --serve` process (started at the first compile), a cache of its
/// answers in memory and, when set, the persistent one on disk. Objects are byte-identical to the one-shot CLI's.
/// In memory an answer is kept by block limit, the RIP's half and page offset and its leading bytes (the profile and
/// features are the compiler's), with its RIP and what fexc says the compile read: the guest bytes up to its extent and the
/// gating arguments it consulted. A request equal in those gets it (fexc is deterministic and would read the same), so a
/// block is not compiled again because later bytes on its page or an unrelated control bit changed; at another RIP the
/// answer is relocated ([`crate::relocation`], perf chunk 4), or compiled when it cannot be. On disk, answers are kept by
/// the request with its RIP as half and page offset, with that RIP, and the fexc build, for CPL-3 requests only
/// (`compile_cache`).
/// Every object, from fexc or a cache, goes through admission's mandatory validation when it is used: a damaged or forged
/// cache entry can at worst be refused (a stop) or give the guest the effects of other x86 code inside its own containment,
/// as a faulty fexc could; it cannot give code a way out of it.
pub struct Compiler {
    fexc: PathBuf,
    server: Option<Server>,
    in_process: Option<Arc<InProcessFexc>>,
    pub(crate) use_in_process: bool,
    body_buf: Vec<u8>,
    supported: u64,
    /// The request body's `--feature NAME=0` arguments for `supported`, NUL-terminated (formatted once: `body_with`).
    feature_args: Vec<u8>,
    /// Block size limit in guest instructions (fexc's own limit when `None`).
    max_instructions: Option<u32>,
    /// Kept answers: its own, or the run's ([`Compiler::share`]).
    answers: Arc<Answers>,
    /// This vCPU, the owner of the answers it keeps (perf chunk 13).
    pub vcpu: u8,
    /// The persistent cache (`boot-linux` sets it; test drivers never do), used only by requests with `cpl3` set.
    pub disk: Option<std::sync::Arc<crate::compile_cache::DiskCache>>,
    /// Requests that reached fexc.
    pub compiles: u64,
    /// Stage 2 Variant C single-page region compile outcomes (attempts, declines, cache hits, negative hits, unexpected admission failures).
    pub region_compiles: u64,
    pub region_declined: u64,
    pub region_cache_hits: u64,
    pub region_neg_hits: u64,
    pub region_admission_failures: u64,
    /// Requests answered from the cache in memory, and from the persistent one.
    pub(crate) hits: u64,
    pub(crate) disk_hits: u64,
    /// Perf chunk 13: memory hits by the vCPU that kept the answer (this one's own included); compiles whose answer another
    /// vCPU made while this one compiled (nothing matched before, a match was kept at the insert); nanoseconds waited for
    /// shard locks, and the waits.
    pub hits_by_source: [u64; cache::MAX_VCPUS],
    pub duplicates: u64,
    pub lock_wait: (u64, u64),
    /// PIC study: compiles of an answer the memory cache had dropped, and of them of this vCPU's own; disk hits of one (with
    /// the persistent cache on, a dropped user-mode answer comes back from disk instead of fexc).
    pub recompiled: [u64; 2],
    pub dropped_disk_hits: u64,
    /// Answers kept for another RIP and used at this one (perf chunk 4: [`crate::relocation`]); answers that could not be
    /// (compiled instead); relocated objects admission refused (compiled instead, logged; none expected); fresh compiles
    /// made by the reuse check.
    pub relocated: u64,
    pub relocation_refused: u64,
    pub relocation_fallbacks: u64,
    pub reuse_checks: u64,
    /// Every object answer [`Compiler::answered`] handled, by [`why`] (their sum is the total; all but `SKIPPED` ran
    /// admission, or were refused before it as a retry).
    pub admissions: [std::cell::Cell<u64>; why::NAMES.len()],
    /// Debug check (`debug.translation.check_reuse`; the program driver's `--code-shape` too): every answer used at
    /// another RIP than its own is also compiled there, and the two must be equal (else a host error).
    pub check_reuse: bool,
    /// Page-currency plan chunk 1: the resident's [`cache::Control::pages`] ([`cache::PAGES_ON`] by default;
    /// `debug.translation.page_currency`).
    pub page_currency: u64,
    /// Gather plan (docs/restructure/gather-fast-path-plan.md): the AVX2 gathers of a `--bulk` request in 64-bit and 32-bit code run inside
    /// the block (the default); false sends fexc `--no-inline-gather`, under which every gather stays the system cut (the
    /// resident's transaction), as in a step (`debug.translation.inline_gather`, taken at [`Compiler::new`]). Fixed for
    /// the process: the argument is part of the request, so of the persistent cache's key.
    pub inline_gather: bool,
    /// Fix 2 (trap-once sticky FP flags): 32-bit masked fast-mode code without FEAT_AFP, DAZ or FTZ tracks sticky
    /// exception flags via per-flag FPCR traps; false omits `--fp-trap-flags` (default true).
    pub fp_trap_flags: bool,
    /// PCMPxSTRx inside the block (the default); false sends fexc `--string-svc`, under which each one is the resident's
    /// `svc #STRING` (the oracle the i6b cases compare the inline code with). Tests only: `debug.translation.inline_string`.
    /// Part of the request, so of the persistent cache's key.
    pub inline_string: bool,
    /// PIC study stage 2: the resident's [`cache::Control::pic`] ([`cache::PIC_USER`] by default; the program driver's
    /// [`cache::PIC_ALL`]); `debug.translation.pic` (off, user, user64, all) overrides it (`user64`: 32-bit code not shared, copied).
    pub pic: u64,
    /// How long one request may wait for the server's whole reply (the first one includes the server's start); then the
    /// server is killed and the run fails with a host error ([`COMPILE_DEADLINE`] by default).
    pub deadline: Duration,
    /// The longest request so far (reply received), for the deadline's margin.
    pub slowest: Duration,
    /// Admission's code-shape debug check ([`admission`]); off unless the caller sets it (the program driver's
    /// `--code-shape`).
    pub shape: bool,
    /// M2 task D: a Linux boot's diagnostics ([`diag`]): each stop but a power-off, reset or cancel (and a host error) prints the
    /// vCPU's report on standard error, and a vCPU in the host for the watchdog's time outside a translation (whose wait has its
    /// own deadline) is reported once per stay while the run goes on. Off unless the caller sets it (`linux::Prepared::run` does).
    pub report: bool,
    /// The vCPU's controls gate SSE (I5a: CR0.EM, CR0.TS or no CR4.OSFXSR, [`sse_gated`]): fexc cuts every SSE form as a
    /// system instruction, which the resident raises as #UD or #NM. Set per request (part of the request, so of the cache key).
    pub(crate) sse_gated: bool,
    /// The vCPU's controls gate the VEX AVX forms (I8: no CR4.OSXSAVE, XCR0[2:1] != 11b, or CR0.TS, [`avx_gated`]): fexc cuts
    /// them as system instructions, which the resident raises as #UD or #NM. Set per request, like `sse_gated`.
    pub(crate) avx_gated: bool,
    /// The vCPU runs under alignment checking (X2: CR0.AM, RFLAGS.AC, CPL 3) or with a data breakpoint armed (S4,
    /// `Cpu::bit_tests_cut`): fexc cuts every BT* memory form as a system instruction, which the resident checks (#AC, the
    /// operand-sized unit against the breakpoints) and then steps compiled without it (`State::plain_step`).
    pub(crate) alignment_gated: bool,
    /// The vCPU's x87 gating and rounding (I6, [`x87_args`]) and its unmasked floating-point exceptions (I5c): fexc's
    /// `--x87-gated`, `--wait-gated`, `--x87-fpcr`, `--simd-unmasked`, `--x87-unmasked`, and (without AFP) `--daz` and `--ftz`
    /// arguments, and (AFP accurate plan chunk 1) `--accurate`.
    pub(crate) x87: Vec<String>,
    x87_fast: X87Gating,
    /// AFP accurate plan chunk 1: the process runs in accurate floating-point mode (`--fp accurate`). Fixed for the process; the
    /// vCPU's [`exec::Cpu::accurate_fp`] is set from it in [`run`], and only a host without AFP then changes code (key bit 32).
    pub accurate_fp: bool,
    /// Perf chunk 15: a translate request at CPL 0 (never a step): fexc's `--cpl0`, under which it translates the one-byte
    /// CLI and STI inline (the CPL is part of `Cpu::code_context`, so such a block runs only at CPL 0).
    pub(crate) cpl0: bool,
    /// Perf chunk 15: a CPL-0 translate request on a host whose counter runs at 24 MHz ([`crate::clock::frequency`], fexc's
    /// `--tsc`): RDTSC is translated inline with the resident's formula for that rate.
    pub(crate) tsc: bool,
    /// Perf chunk 27: a request at CPL 3, translate or step: only these look up and store answers in the persistent cache
    /// (`compile_cache`); the cache in memory serves every CPL.
    pub(crate) cpl3: bool,
    /// The request's code lies on a page whose leaf has D set ([`runtime_code`]): run-time-generated code (a JIT's), whose
    /// bytes rarely come again in another run, so the persistent cache neither looks it up nor stores it.
    pub(crate) runtime_code: bool,
    /// Perf chunk 26: a translate request (never a step) without alignment checking or a data breakpoint (`alignment_gated`
    /// off, which is part of `Cpu::code_context`): fexc's `--bulk`, under which REP STOS stores the part of its string inside
    /// RDI's page in bulk (each store a site at an iteration boundary). A step runs one element: TF traps after each
    /// iteration, and the watchpoint, UC and code-write paths step the element that met them.
    pub(crate) bulk: bool,
    /// fexc's `--push-run` (the default; false for a vCPU past [`exec::STACK_TRAP_LIMIT`] stack-check firings: part of the
    /// code context, bit 33, and the last gating argument).
    pub(crate) push_run: bool,
    /// M2 task 4: fexc's `--x87-guess` for a request for 32-bit code ([`exec::State::x87_guess`]; 0: none).
    pub(crate) x87_guess: u64,
    /// M2: a request for 32-bit code (the code segment's mode): fexc's `--bitness 32` and admission's 32-bit rules
    /// ([`admission::admit_mode`]). Its answers are kept in memory like 64-bit code's, under a tagged RIP ([`tag32`]: the
    /// mode, null and limited segments and the x87 guess are in the tag, which keeps them apart from 64-bit answers); an
    /// answer found again is reused only at its own RIP. (`--push-run` is sent as for 64-bit code since M2 task 4: fexc
    /// and admission take the stack slot as 4 bytes there.)
    pub(crate) bits32: bool,
    /// M2 task 3a, 32-bit requests only: FS, GS, DS, ES hold a null selector ([`exec::NULL_SREGS`], code identity bits
    /// 5 to 8): fexc's `--fs-null` .. `--es-null` cut every access through that segment, which the resident raises as
    /// #GP(0) ([`exec::system::NULL_SEGMENT`]). Not gating values of the kept answers: 32-bit requests keep none.
    pub(crate) null_segments: [bool; 4],
    /// M2 checkpoint C, 32-bit user code: FS, GS is a limited segment ([`exec::Cpu::limited_segment`]: fexc's `--fs-limited`,
    /// `--gs-limited`, under which every instruction's operand through it is checked; admission holds the code to it). Part
    /// of a 32-bit answer's tagged RIP ([`tag32`]), as the null segments.
    pub(crate) limited_segments: [bool; 2],
    /// The performance log's record of this vCPU (`perf::on`; [`Compiler::finish`]).
    pub perf: Option<Box<crate::perf::Recorder>>,
    /// The last compile's answer: how many guest bytes it read (fexc's extent, at most the bytes given), and whether a
    /// halving retry made it ([`Compiler::compile`]); the template rule of reuse inside the resident (perf chunk 10).
    read: usize,
    /// M2 reuse: the last request's answer read the x87 guess (32-bit code with x87 instructions): it is no template
    /// ([`translation`]), since the pool and the resident's templates are found without the guess.
    guess_read: bool,
    halved: bool,
    /// The template pool's writer (the run's; [`Backing::pool`]) and, with it set, the answer the last request used and the
    /// (context, gating values) pairs this vCPU already told it about ([`Compiler::note_gating`]).
    pub(crate) pool: Option<Arc<crate::publisher::Publisher>>,
    last: Option<Arc<Entry>>,
    noted: Vec<(u64, [u64; GATING])>,
    /// EL0 sampler: the run's objects file (`--profile`), which every answer served is written to once.
    pub(crate) objects: Option<Arc<crate::sampler::Objects>>,
    /// The VM's debug settings ([`crate::debug`]): `inline_gather`, `inline_string` and the probe's hidden features come
    /// from them at [`Compiler::new`]; `translation.record_requests` is read at each request ([`Compiler::record_request`]).
    pub(crate) debug: Arc<crate::debug::Settings>,
}
/// The afp row's bit in `supported` (the features fexc is told): [`Cpu::no_afp`] is its complement.
const AFP: usize = admission::index("afp");
/// fexc's x87 arguments for `cpu` (I6; SDM Vol.3 Table 2-2): every x87 form #NM under CR0.EM or CR0.TS, WAIT/FWAIT under CR0.TS
/// with CR0.MP; x87 arithmetic under its own FPCR when FCW.RC or MXCSR's flush-to-zero/DAZ differ ([`exec::x87_fpcr`]); and
/// (I5c) the MXCSR and FCW exceptions whose masks are clear, each instruction then checked for them (none as Linux runs). The
/// same state is part of `Cpu::code_context`. AFP fallback chunk 1: the FPCR words follow `cpu.no_afp`, which must agree with
/// `supported`'s afp bit (the value fexc is told: [`run`] sets the one from the other, so a disagreement is a host bug that
/// would key shared code wrongly).
#[derive(Clone, Copy, Default)]
struct X87Gating {
    x87_gated: bool,
    wait_gated: bool,
    fpcr: u64,
    simd_unmasked: u64,
    x87_unmasked: u64,
    daz: bool,
    ftz: bool,
    accurate: bool,
}

impl X87Gating {
    fn compute(cpu: &exec::Cpu, supported: u64) -> Self {
        assert_eq!(
            cpu.no_afp != 0,
            supported & 1 << AFP == 0,
            "Cpu::no_afp disagrees with the features fexc is told"
        );
        Self {
            x87_gated: cpu.cr0 & (exec::CR0_EM | exec::CR0_TS) != 0,
            wait_gated: cpu.cr0 & (exec::CR0_TS | exec::CR0_MP) == exec::CR0_TS | exec::CR0_MP,
            fpcr: u64::from(exec::x87_fpcr(cpu.fcw, cpu.mxcsr, cpu.no_afp != 0, cpu.accurate_fp)),
            simd_unmasked: u64::from(exec::simd_unmasked(cpu.mxcsr)),
            x87_unmasked: u64::from(exec::x87_unmasked(cpu.fcw)),
            daz: exec::daz_key(cpu.mxcsr, cpu.no_afp != 0) != 0,
            ftz: exec::ftz_key(cpu.mxcsr, cpu.no_afp != 0) != 0,
            accurate: exec::accurate_key(cpu.accurate_fp, cpu.no_afp) != 0,
        }
    }
    #[cfg(test)]
    fn to_args(self) -> Vec<String> {
        let mut args = vec![];
        if self.x87_gated {
            args.push("--x87-gated".into());
        }
        if self.wait_gated {
            args.push("--wait-gated".into());
        }
        if self.fpcr != 0 {
            args.extend(["--x87-fpcr".into(), format!("{:#x}", self.fpcr)]);
        }
        for (name, unmasked) in [
            ("--simd-unmasked", self.simd_unmasked),
            ("--x87-unmasked", self.x87_unmasked),
        ] {
            if unmasked != 0 {
                args.extend([name.into(), format!("{unmasked:#x}")]);
            }
        }
        for (name, on) in [("--daz", self.daz), ("--ftz", self.ftz)] {
            if on {
                args.push(name.into());
            }
        }
        if self.accurate {
            args.push("--accurate".into());
        }
        args
    }
}

#[cfg(test)]
pub(crate) fn x87_args(cpu: &exec::Cpu, supported: u64) -> Vec<String> {
    X87Gating::compute(cpu, supported).to_args()
}
/// Whether `cpu`'s controls gate SSE instructions (SDM Vol.3 Table 2-2, Vol.2 2.5: #UD with CR0.EM or without CR4.OSFXSR,
/// #NM with CR0.TS). Blocks are made under one gating state: the gating bits are part of their context
/// (`Cpu::code_context`), so a block is never found under other gating (K1).
pub(crate) fn sse_gated(cpu: &exec::Cpu) -> bool {
    cpu.cr0 & (exec::CR0_EM | exec::CR0_TS) != 0 || cpu.cr4 & exec::CR4_OSFXSR == 0
}
/// Whether `cpu`'s controls gate the VEX AVX forms (SDM Vol.2 2.8: #UD without CR4.OSXSAVE or with XCR0[2:1] != 11b, #NM
/// with CR0.TS; CR0.EM and CR4.OSFXSR do not apply). XCR0 changes by XSETBV without a flush: [`exec::Cpu::code_context`] keys it.
pub(crate) fn avx_gated(cpu: &exec::Cpu) -> bool {
    !cpu.avx_enabled() || cpu.cr0 & exec::CR0_TS != 0
}
/// The default [`Compiler::deadline`]: a large multiple of the slowest compile measured on the regression sets
/// (S3h: at most 13.4 ms, server start included, over 6,080 vCPU runs of the corpora at N = 4 and N = 2 with block size 1).
pub const COMPILE_DEADLINE: Duration = Duration::from_secs(30);
/// CPU-features plan chunk 0 (replay gate): `debug.translation.record_requests` (the old `NATEMU_FEXC_RECORD`) appends every
/// request the host sends to fexc, as u32 length + body (the bytes [`Channel::post`] gets), the format
/// `channel_replay_matches_the_pipe` reads. One file for all vCPUs: the file's mutex orders whole records, so a stream is
/// never torn; the interleaving of vCPUs is arbitrary, and the replay does not depend on order (a server's reply is a function
/// of the request alone). Each path is opened once per process; unset, a request costs nothing. A file that cannot be opened
/// or written stops the run (a silent miss would waste the boot that was meant to record).
fn record_request_to(path: &Path, body: &[u8]) {
    static OUT: std::sync::LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<std::fs::File>>>>> =
        std::sync::LazyLock::new(Default::default);
    let out = {
        let mut files = OUT.lock().unwrap_or_else(|e| e.into_inner());
        files
            .entry(path.to_owned())
            .or_insert_with(|| {
                let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
                Arc::new(Mutex::new(file.unwrap_or_else(|e| panic!("debug.translation.record_requests {}: {e}", path.display()))))
            })
            .clone()
    };
    write_record(&mut *out.lock().unwrap_or_else(|e| e.into_inner()), body)
        .expect("debug.translation.record_requests: write");
}
/// AFP fallback chunk 1 (the replay's body-rewrite hook): `body` (u32 LE length of the NUL-terminated arguments, the arguments,
/// then the guest bytes) with `add` appended to its arguments, e.g. `--feature afp=0` to replay an AFP host's recorded
/// stream as a host without AFP asks for it. Only the replay test uses it.
#[cfg(test)]
fn with_added_args(body: &[u8], add: &[&str]) -> Vec<u8> {
    let n = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    let extra: Vec<u8> = add.iter().flat_map(|a| a.bytes().chain([0])).collect();
    let mut out = ((n + extra.len()) as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body[4..4 + n]);
    out.extend(extra);
    out.extend_from_slice(&body[4 + n..]);
    out
}
/// One record in a single write (u32 LE length, then `body`).
fn write_record(out: &mut impl std::io::Write, body: &[u8]) -> std::io::Result<()> {
    let mut record = Vec::with_capacity(4 + body.len());
    record.extend((body.len() as u32).to_le_bytes());
    record.extend_from_slice(body);
    out.write_all(&record)
}

impl Compiler {
    /// Now, when the performance log records this vCPU (else 0, unread).
    fn stamp(&self) -> u64 {
        if self.perf.is_some() {
            crate::perf::now()
        } else {
            0
        }
    }
    /// Charges the time since `since` to the current request's part `k` ([`crate::perf::Recorder::add`]).
    fn charge(&mut self, k: usize, since: u64) {
        if let Some(r) = &mut self.perf {
            r.add(k, since);
        }
    }
    /// The run's end for the performance log: its server's CPU time (its stdin closed, reaped by `wait4`).
    pub fn finish(&mut self) -> Option<(u64, u64, u64)> {
        self.server.as_mut().and_then(Server::finish)
    }
    /// The compiler of the vCPU `cpu`, after the resident's setup (`enter`, which ran the startup probe: [`crate::probe`]):
    /// takes the supported features from the vCPU's registers, less `debug.translation.hide_features` (test only: the
    /// fallback gate, plan section 2.2a). `debug` are the VM's debug settings ([`Backing::debug`]): the reuse check, the page
    /// record and the inline lowerings start from them (a driver may set them after).
    pub fn new(fexc: &Path, cpu: &Vcpu, max_instructions: Option<u32>, debug: Arc<crate::debug::Settings>) -> Result<Self> {
        // The hidden features are applied inside the probe, so its line and this set agree ([`crate::probe::Probe`]).
        let supported = crate::probe::Probe::read(cpu, debug.translation.hidden()?)?.supported();
        let mut compiler = Self::with_features(fexc, supported, max_instructions);
        compiler.inline_gather = debug.translation.inline_gather;
        compiler.inline_string = debug.translation.inline_string;
        compiler.check_reuse = debug.translation.check_reuse;
        compiler.page_currency = debug.translation.page_currency.word();
        compiler.use_in_process = !debug.translation.fexc_subprocess;
        compiler.debug = debug;
        if compiler.use_in_process {
            compiler.in_process()?;
        }
        Ok(compiler)
    }
    /// Appends a request's body to `debug.translation.record_requests` when it is set ([`record_request_to`]).
    pub(crate) fn record_request(&self, body: &[u8]) {
        if let Some(path) = &self.debug.translation.record_requests {
            record_request_to(path, body);
        }
    }
    fn with_features(fexc: &Path, supported: u64, max_instructions: Option<u32>) -> Self {
        Self {
            fexc: fexc.into(),
            server: None,
            in_process: None,
            use_in_process: true,
            body_buf: Vec::with_capacity(256),
            supported,
            feature_args: admission::feature_overrides(supported)
                .iter()
                .flat_map(|f| b"--feature\0".iter().copied().chain(f.bytes()).chain([0]))
                .chain(TRANSLATION_ARGS.iter().copied())
                .collect(),
            max_instructions,
            answers: Answers::new(supported),
            vcpu: 0,
            disk: None,
            compiles: 0,
            region_compiles: 0,
            region_declined: 0,
            region_cache_hits: 0,
            region_neg_hits: 0,
            region_admission_failures: 0,
            hits: 0,
            disk_hits: 0,
            hits_by_source: [0; cache::MAX_VCPUS],
            duplicates: 0,
            recompiled: [0; 2],
            dropped_disk_hits: 0,
            lock_wait: (0, 0),
            relocated: 0,
            relocation_refused: 0,
            relocation_fallbacks: 0,
            admissions: Default::default(),
            reuse_checks: 0,
            check_reuse: false,
            page_currency: cache::PAGES_ON,
            inline_gather: true,
            fp_trap_flags: true,
            inline_string: true,
            pic: cache::PIC_USER,
            deadline: COMPILE_DEADLINE,
            slowest: Duration::ZERO,
            shape: false,
            report: false,
            sse_gated: false,
            avx_gated: false,
            alignment_gated: false,
            x87: vec![],
            x87_fast: X87Gating::default(),
            accurate_fp: false,
            cpl0: false,
            tsc: false,
            cpl3: false,
            runtime_code: false,
            bulk: false,
            push_run: true,
            x87_guess: 0,
            bits32: false,
            null_segments: [false; 4],
            limited_segments: [false; 2],
            perf: None,
            read: 0,
            guess_read: false,
            halved: false,
            pool: None,
            last: None,
            noted: Vec::new(),
            objects: None,
            debug: Arc::default(),
        }
    }
    /// The admitted block for `bytes` at `rip` (only its first instruction if `step`); else the system instruction at
    /// `rip` the resident executes, or fexc's end reason when it produced no code.
    fn compile(
        &mut self,
        bytes: &[u8],
        rip: u64,
        step: bool,
        hook: &mut impl Hook,
    ) -> Result<Code> {
        // I9 review: a block whose code is over `MAX_BLOCK_BYTES` (PDEP/PEXT, PCMPxSTRx and other long lowerings in numbers)
        // is translated again from the same RIP with half its instructions, until it fits; one instruction too large for a
        // block stops `code_too_large`. R2 review: the same for a block with a spill area (`spill_area`).
        let mut limit = if step { Some(1) } else { self.max_instructions };
        self.halved = false;
        self.last = None;
        loop {
            match self.compile_once(bytes, rip, limit, hook)? {
                Ok(code) => return Ok(code),
                // Halving the smaller of the reply's count and the limit asked: the limit falls every turn even if fexc
                // answered with more instructions than asked (the loop always ends).
                Err((n, _)) if limit.map_or(n, |l| n.min(l)) > 1 => {
                    limit = Some(limit.map_or(n, |l| n.min(l)) / 2);
                    self.halved = true;
                    if let Some(r) = &mut self.perf {
                        r.halved = true;
                    }
                }
                Err((_, reason)) => return Ok(Self::refused(reason, bytes, rip)),
            }
        }
    }
    fn set_x87(&mut self, cpu: &exec::Cpu) {
        self.x87_fast = X87Gating::compute(cpu, self.supported);
        self.x87.clear();
    }
    fn in_process(&mut self) -> Result<Option<Arc<InProcessFexc>>> {
        if !self.use_in_process {
            return Ok(None);
        }
        if self.in_process.is_none() {
            self.in_process = Some(InProcessFexc::for_binary(&self.fexc)?);
        }
        Ok(self.in_process.clone())
    }
    /// The gating arguments' values, in fexc's `FEXC_ARG_*` order: SSE, AVX, alignment, x87, WAIT, x87 FPCR, (I5c) the
    /// unmasked SIMD and x87 exceptions, (perf chunk 15) CPL 0 and the inline TSC, (perf chunk 26) bulk REP STOS, and
    /// (AFP fallback chunk 3a) DAZ and effective FTZ, (AFP accurate plan chunk 1) accurate mode, and `--push-run`. With the
    /// block limit, the RIP's half and page offset, the bytes read (the key), the features (one map per feature set) and
    /// 32-bit code's tag ([`Compiler::at`]) that is every part of a request ([`Compiler::body_with`]).
    fn gating(&self) -> [u64; GATING] {
        if self.x87.is_empty() {
            let x = self.x87_fast;
            return [
                self.sse_gated.into(),
                self.avx_gated.into(),
                self.alignment_gated.into(),
                x.x87_gated.into(),
                x.wait_gated.into(),
                x.fpcr,
                x.simd_unmasked,
                x.x87_unmasked,
                self.cpl0.into(),
                self.tsc.into(),
                self.bulk.into(),
                x.daz.into(),
                x.ftz.into(),
                x.accurate.into(),
                self.push_run.into(),
            ];
        }
        let flag = |a: &str| u64::from(self.x87.iter().any(|x| x == a));
        let value = |a: &str| {
            let v = self
                .x87
                .iter()
                .position(|x| x == a)
                .and_then(|i| self.x87.get(i + 1));
            v.and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                .unwrap_or(0)
        };
        [
            self.sse_gated.into(),
            self.avx_gated.into(),
            self.alignment_gated.into(),
            flag("--x87-gated"),
            flag("--wait-gated"),
            value("--x87-fpcr"),
            value("--simd-unmasked"),
            value("--x87-unmasked"),
            self.cpl0.into(),
            self.tsc.into(),
            self.bulk.into(),
            flag("--daz"),
            flag("--ftz"),
            flag("--accurate"),
            self.push_run.into(),
        ]
    }
    /// `rip` as the answers table holds it: 32-bit code's with the request's null segments, as [`Compiler::body_with`]
    /// sends them, and `guess` ([`tag32`]): the request's x87 guess for an answer that read it, [`GUESS_FREE`] for one that
    /// did not.
    fn at(&self, rip: u64, guess: u64) -> Result<u64> {
        if !self.bits32 {
            // (No such RIP is compiled: fexc refuses a non-canonical one.)
            return if tagged(rip) { Err(format!("RIP {rip:#x} is not canonical").into()) } else { Ok(rip) };
        }
        if rip >> 32 != 0 || self.x87_guess & GUESS_FREE != 0 {
            return Err(format!("32-bit code at {rip:#x}, x87 guess {:#x}", self.x87_guess).into());
        }
        Ok(rip | tag32(self.null_segments, self.limited_segments, guess)?)
    }
    /// fexc's `args_read` as a kept answer's `read`: its gating arguments and, for 32-bit code, the x87 guess's bit, which
    /// says under which tag the answer is kept ([`Compiler::at`]). Any other argument is an error, and the guess for 64-bit
    /// code, which is sent none: an answer that read it would be served to a request with another value of it (M2 task 4's
    /// review: the guess, then outside the key).
    fn keyed_read(&self, args_read: u32) -> Result<u32> {
        if args_read >> (GATING + usize::from(self.bits32)) != 0 {
            return Err(format!(
                "fexc read an argument kept answers are not matched by ({args_read:#x}, {}-bit code)",
                if self.bits32 { 32 } else { 64 }
            )
            .into());
        }
        Ok(args_read)
    }
    /// [`Compiler::compile`] with an instruction limit; `Err((n, why))`: the object must be translated again with fewer
    /// than its n guest instructions ([`admission::retry`]).
    fn compile_once(
        &mut self,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        hook: &mut impl Hook,
    ) -> Result<std::result::Result<Code, (u32, &'static str)>> {
        let gating = self.gating();
        let t = self.stamp();
        // 32-bit code: an answer that read no guess first (most: code without x87 instructions), then one for this guess.
        let at = [self.at(rip, GUESS_FREE)?, self.at(rip, self.x87_guess)?];
        let (mut found, waited) = self.answers.find(bytes, at[0], limit, &gating);
        self.waited(waited);
        if found.is_none() && self.bits32 {
            let waited;
            (found, waited) = self.answers.find(bytes, at[1], limit, &gating);
            self.waited(waited);
        }
        self.charge(crate::perf::LOOKUP, t);
        if let Some(e) = &found {
            if let Some(code) = self.reuse(e, bytes, rip, limit, hook, None)? {
                if self.pool.is_some() {
                    self.last = Some(e.clone());
                }
                self.hits += 1;
                self.hits_by_source[usize::from(e.owner)] += 1;
                self.read = e.prefix.len();
                self.guess_read = e.read >> GATING != 0;
                if let Some(r) = &mut self.perf {
                    r.sources[0] += 1;
                    r.read = (hash(&e.prefix), e.prefix.len() as u32);
                }
                return Ok(code);
            }
        }
        // Nothing kept at this half and page offset (64-bit code): an answer for the same bytes at another page offset,
        // moved here.
        if found.is_none() && !self.bits32 {
            let t = self.stamp();
            let moved = self.answers.find_moved(bytes, rip, limit, &gating);
            self.charge(crate::perf::LOOKUP, t);
            if let Some(e) = moved {
                if let Some(code) = self.moved_hit(&e, bytes, rip, limit, hook)? {
                    return Ok(code);
                }
            }
        }
        // Nothing kept, or an answer kept for another RIP that is not fexc's here: the persistent cache only in the first
        // case (it is keyed as memory is, so it would hold the same answer).
        let mut disk = found.is_none();
        loop {
            let (compiles, disk_hits) = (self.compiles, self.disk_hits);
            let (reply, from) = self.ask(bytes, rip, limit, disk, hook)?;
            // (Only a damaged persistent entry: the tag takes the upper half of a 32-bit answer's RIP.)
            if self.bits32 && from >> 32 != 0 {
                return Err(format!("an answer for 32-bit code at {rip:#x} was compiled at {from:#x}").into());
            }
            let disk_hit = self.disk_hits > disk_hits;
            let mut t = self.stamp();
            let (whole, end) = (
                reply.extent as usize >= bytes.len(),
                bytes.len().min(reply.extent as usize),
            );
            let (read, prefix) = (self.keyed_read(reply.read)?, bytes[..end].to_vec());
            let at = at[usize::from(read >> GATING != 0)];
            let (mut answer, mut from) = (Answer::new(reply, from)?, from);
            // A disk answer compiled at another RIP (an earlier run's: another load address) is kept as fexc's answer at this
            // RIP, relocated once here (relocation's contract: it is fexc's answer there). Its first use is then an admission
            // at its own RIP, which keeps the admitted form (option (d)), so its later hits skip relocation and admission as a
            // fresh compile's do; kept at the RIP it was compiled at, every hit was relocated and admitted again.
            if disk_hit && from != rip {
                self.charge(crate::perf::KEEP, t);
                let r = self.stamp();
                let moved = answer.at(from, rip);
                self.charge(crate::perf::RELOCATE, r);
                t = self.stamp();
                let Some(moved) = moved else {
                    // Not fexc's answer here: compiled instead, as `reuse` would.
                    self.relocation_refused += 1;
                    disk = false;
                    continue;
                };
                if self.check_reuse {
                    self.check(&moved, (read, whole, end), bytes, rip, limit, from, hook)?;
                }
                self.relocated += 1;
                (answer, from) = (moved, rip);
            }
            let entry = Arc::new(Entry {
                rip: from,
                tag: at ^ rip,
                owner: self.vcpu,
                read,
                gating,
                prefix,
                whole,
                answer,
                kept: Default::default(),
                published: AtomicU64::new(0),
            });
            let (held, waited) = self.answers.insert(limit, entry.clone(), bytes, at);
            self.waited(waited);
            // Perf chunk 13: the lookup found nothing and another vCPU kept a matching answer while this one compiled.
            if disk && self.compiles > compiles && held.is_some_and(|o| o != self.vcpu) {
                self.duplicates += 1;
            }
            // PIC study: fexc compiled again an answer the map had dropped (by this vCPU's own: `.1`).
            let mut recompiled = false;
            if self.compiles > compiles {
                if let Some(owner) = self.answers.recompiled(limit, &entry) {
                    self.recompiled[0] += 1;
                    self.recompiled[1] += u64::from(owner == self.vcpu);
                    recompiled = true;
                }
            } else if disk_hit && self.answers.recompiled(limit, &entry).is_some() {
                self.dropped_disk_hits += 1;
            }
            self.read = end;
            self.guess_read = read >> GATING != 0;
            self.charge(crate::perf::KEEP, t);
            if let Some(r) = &mut self.perf {
                r.read = (hash(&entry.prefix), entry.prefix.len() as u32);
            }
            let origin = if disk_hit {
                why::DISK
            } else if recompiled {
                why::RECOMPILED
            } else {
                why::FRESH
            };
            match self.reuse(&entry, bytes, rip, limit, hook, Some(origin))? {
                Some(code) => {
                    if self.pool.is_some() {
                        self.last = Some(entry);
                    }
                    return Ok(code);
                }
                // (An answer for another RIP that is not fexc's here; a disk answer is at `rip` by now, moved above.)
                None => disk = false,
            }
        }
    }
    /// `e`, kept at another page offset, as fexc's answer at `rip` ([`crate::relocation::object_moved`]): admitted at `rip`
    /// and kept as its own answer there, so later hits there skip admission. `None`: the move or admission refused it
    /// (logged): compile. Under the reuse check (`check_reuse`) the moved answer must equal fexc's own at `rip`, and a
    /// refusal is an error.
    fn moved_hit(
        &mut self,
        e: &Arc<Entry>,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        hook: &mut impl Hook,
    ) -> Result<Option<std::result::Result<Code, (u32, &'static str)>>> {
        let Answer::Object(o) = &e.answer else { return Ok(None) };
        let t = self.stamp();
        let Some(object) = crate::relocation::object_moved(o, e.rip, rip) else {
            return Ok(None);
        };
        self.charge(crate::perf::RELOCATE, t);
        let answer = Answer::Object(object);
        if self.check_reuse {
            self.check(&answer, (e.read, e.whole, e.prefix.len()), bytes, rip, limit, e.rip, hook)?;
        }
        let entry = Arc::new(Entry {
            rip,
            tag: 0,
            owner: self.vcpu,
            read: e.read,
            gating: self.gating(),
            prefix: e.prefix.clone(),
            whole: e.whole,
            answer,
            kept: Default::default(),
            published: AtomicU64::new(0),
        });
        let t = self.stamp();
        let code = match self.answered(&entry.answer, bytes, rip, hook, Some(&entry), Some(why::MOVED)) {
            Ok(code) => code,
            Err(err) if self.check_reuse => return Err(err),
            Err(err) => {
                eprintln!("natemu: the answer moved from {:#x} to {rip:#x} was refused ({err}); compiled at {rip:#x}", e.rip);
                return Ok(None);
            }
        };
        self.charge(crate::perf::ADMIT, t);
        let (_, waited) = self.answers.insert_with(limit, entry.clone(), bytes, rip, false);
        self.waited(waited);
        self.hits += 1;
        self.hits_by_source[usize::from(e.owner)] += 1;
        self.read = entry.prefix.len();
        self.guess_read = false;
        if let Some(r) = &mut self.perf {
            r.sources[0] += 1;
            r.read = (hash(&entry.prefix), entry.prefix.len() as u32);
        }
        if self.pool.is_some() {
            self.last = Some(entry);
        }
        Ok(Some(code))
    }
    fn waited(&mut self, ns: u64) {
        if ns > 0 {
            self.lock_wait = (self.lock_wait.0 + ns, self.lock_wait.1 + 1);
        }
    }
    /// Uses the run's `answers` (perf chunk 13: one map for its vCPUs; the first compiler makes it) when they were made for
    /// this compiler's features; else keeps its own.
    pub fn share(&mut self, answers: &std::sync::OnceLock<Arc<Answers>>) {
        let own = self.answers.clone();
        self.share_made(answers, || own, None);
    }
    /// Shares or creates the run's answer map governed by `backing`'s unified D9 [`AnswerAllowance`].
    pub fn share_for_backing(&mut self, answers: &std::sync::OnceLock<Arc<Answers>>, backing: &Backing) {
        let supported = self.supported;
        let allowance = backing.answers.clone();
        let make_allowance = allowance.clone();
        self.share_made(
            answers,
            || Answers::with_allowance(supported, CAP_ANSWERS, make_allowance),
            Some(allowance),
        );
    }
    /// Binds this compiler's private answer map to `backing`'s unified D9 [`AnswerAllowance`].
    pub fn use_backing_allowance(&mut self, backing: &Backing) {
        if !Arc::ptr_eq(&self.answers.allowance, &backing.answers) {
            self.answers = Answers::with_allowance(self.supported, CAP_ANSWERS, backing.answers.clone());
        }
    }
    fn share_made(
        &mut self,
        answers: &std::sync::OnceLock<Arc<Answers>>,
        make: impl FnOnce() -> Arc<Answers>,
        allowance: Option<Arc<AnswerAllowance>>,
    ) {
        let shared = answers.get_or_init(make);
        if shared.supported == self.supported {
            self.answers = shared.clone();
        } else {
            eprintln!(
                "natemu: vCPU {} presents other features than the run's first compiler: it keeps its own answers",
                self.vcpu
            );
            if let Some(allowance) = allowance
                && !Arc::ptr_eq(&self.answers.allowance, &allowance)
            {
                self.answers = Answers::with_allowance(self.supported, CAP_ANSWERS, allowance);
            }
            // The pool is keyed without features: with a vCPU that differs it is off for the run.
            if let Some(pool) = self.pool.take() {
                pool.disable(crate::publisher::off::FEATURES);
            }
        }
    }
    /// The template pool: the answer the last request used, published as the admitted `block` at `rip` under `context` when
    /// the host found it a `template` (once per answer, [`crate::publisher::Publisher::publish`]; `rep_exits`: the reply's).
    fn publish(
        &mut self,
        template: bool,
        context: u64,
        rip: u64,
        block: &admission::Admitted,
        rep_exits: u64,
    ) -> Option<crate::publisher::Published> {
        let (pool, entry) = (self.pool.as_ref()?, self.last.take()?);
        template.then(|| {
            pool.publish(
                &entry.published,
                &crate::publisher::Template {
                    rip,
                    context,
                    prefix: &entry.prefix,
                    block,
                    rep_exits,
                },
            )
        })
    }
    /// Publishes into (and, with `Control::pool`, reads) `backing`'s template pool, if it has one; call before [`Compiler::share`]
    /// (a compiler whose features differ then switches the pool off).
    pub fn attach_pool(&mut self, backing: &Backing) {
        self.pool = backing.pool.clone();
    }
    /// The template pool: a non-step block request under `context` with this compiler's gating values (a vCPU tells the
    /// pool each pair once). A context whose requests differ in them turns the pool off ([`crate::publisher::Publisher::note`]);
    /// under the check mode that is a host error.
    fn note_gating(&mut self, context: u64) -> Result<()> {
        let Some(pool) = &self.pool else { return Ok(()) };
        let gating = self.gating();
        if self.noted.contains(&(context, gating)) {
            return Ok(());
        }
        if !pool.note(context, &gating) && self.check_reuse {
            return Err(format!(
                "pool: gating values {gating:?} under context {context:#x} differ from an earlier request's"
            ));
        }
        if self.noted.len() == 8 {
            self.noted.remove(0);
        }
        self.noted.push((context, gating));
        Ok(())
    }
    /// The kept answer `e`, used at `rip`: as it is for its own RIP; for another, relocated (`None`: it would not be fexc's
    /// at `rip`, or admission refused the relocated object; logged; the caller compiles). `origin`: a [`why`] when this is
    /// the answer's first use, by the request that made it.
    fn reuse(
        &mut self,
        e: &Entry,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        hook: &mut impl Hook,
        origin: Option<usize>,
    ) -> Result<Option<std::result::Result<Code, (u32, &'static str)>>> {
        let t = self.stamp();
        let (from, read) = (e.rip, (e.read, e.whole, e.prefix.len()));
        let code = if from == rip {
            // The reuse check, of the key: a kept answer of 32-bit code found again at its own RIP (not its first use) is
            // fexc's answer to this request too (M2 reuse: the mode, null segments and x87 guess it is matched by).
            if self.check_reuse && self.bits32 && origin.is_none() {
                self.check(&e.answer, read, bytes, rip, limit, from, hook)?;
            }
            self.answered(&e.answer, bytes, rip, hook, Some(e), origin)?
        } else {
            let Some(answer) = e.answer.at(from, rip) else {
                self.relocation_refused += 1;
                return Ok(None);
            };
            // Admission's share of a relocated hit is timed apart from the relocation (perf chunk 7).
            self.charge(crate::perf::RELOCATE, t);
            if self.check_reuse {
                self.check(&answer, read, bytes, rip, limit, from, hook)?;
            }
            let t = self.stamp();
            match self.answered(&answer, bytes, rip, hook, Some(e), origin) {
                Ok(code) => {
                    self.relocated += 1;
                    self.charge(
                        if matches!(code, Ok(Code::Block(_))) {
                            crate::perf::ADMIT
                        } else {
                            crate::perf::DECODE
                        },
                        t,
                    );
                    return Ok(Some(code));
                }
                // The reuse check: a refusal or a kept form that is not admission's is an error, not a fallback.
                Err(e) if self.check_reuse => return Err(e),
                Err(e) => {
                    self.relocation_fallbacks += 1;
                    eprintln!(
                        "natemu: the answer relocated from {from:#x} to {rip:#x} was refused ({e}); compiled at {rip:#x}"
                    );
                    return Ok(None);
                }
            }
        };
        self.charge(
            if matches!(code, Ok(Code::Block(_))) {
                crate::perf::ADMIT
            } else {
                crate::perf::DECODE
            },
            t,
        );
        Ok(Some(code))
    }
    /// The reuse check: fexc's own answer at `rip` (no cache) equals `answer`, relocated from `from`.
    /// `read`: the kept entry's arguments read, whether its extent reached the end of its bytes, and their length to it.
    #[allow(clippy::too_many_arguments)]
    fn check(
        &mut self,
        answer: &Answer,
        read: (u32, bool, usize),
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        from: u64,
        hook: &mut impl Hook,
    ) -> Result<()> {
        let (reply, _) = self.ask(bytes, rip, limit, false, hook)?;
        // Counted as checks, not as the run's compiles.
        self.compiles -= 1;
        if let Some(r) = &mut self.perf {
            r.sources[2] -= 1;
        }
        self.reuse_checks += 1;
        let fresh = (
            self.keyed_read(reply.read)?,
            reply.extent as usize >= bytes.len(),
            bytes.len().min(reply.extent as usize),
        );
        // (Bytes cut exactly at the answer's extent, by a breakpoint or a hook's limit, make fexc's extent reach their end: `whole`
        // then differs from the kept answer's, which only matters when more bytes follow; the answer itself is compared.)
        let same_extent = fresh.0 == read.0 && fresh.2 == read.2 && (fresh.1 == read.1 || bytes.len() == read.2);
        if !same_extent || Answer::new(reply, rip)? != *answer {
            return Err(format!(
                "reuse check: the answer kept for {from:#x} is not fexc's at {rip:#x}"
            ));
        }
        Ok(())
    }
    /// Option (d): the block `e`'s kept form gives for `object` (its answer, moved to `rip`), without admission: only where
    /// the request's CPL 0, bulk and code-shape values are those admission ran under, the answer's bytes cover the block's
    /// ([`crate::relocation::kept`] for the rest). `Err`: admit it, for that [`why`].
    fn skip(&self, e: &Entry, object: &[u8], rip: u64) -> std::result::Result<admission::Admitted, usize> {
        let (Some(k), Answer::Object(from)) = (e.kept.get(), &e.answer) else {
            return Err(why::NO_KEPT);
        };
        if k.cpl0 != self.cpl0 || k.tsc != self.tsc {
            return Err(why::CPL0);
        }
        if k.bulk != self.bulk {
            return Err(why::BULK);
        }
        if k.shape != self.shape {
            return Err(why::SHAPE);
        }
        if e.prefix.len() < k.form.guest_bytes as usize {
            return Err(why::SHORT_PREFIX);
        }
        crate::relocation::kept(&k.form, from, e.rip, object, rip).ok_or(why::MOVE_REFUSED)
    }
    /// [`Compiler::compile_once`]'s use of an answer (`kept`: the entry it is, moved to `rip` or not): admitted, or decoded.
    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    fn answered(
        &self,
        answer: &Answer,
        bytes: &[u8],
        rip: u64,
        hook: &mut impl Hook,
        kept: Option<&Entry>,
        origin: Option<usize>,
    ) -> Result<std::result::Result<Code, (u32, &'static str)>> {
        Ok(match answer {
            Answer::Object(object) => match admission::retry(object) {
                Some(n) => {
                    self.admissions[why::RETRY].set(self.admissions[why::RETRY].get() + 1);
                    Err(n)
                }
                None => {
                    // The reason this answer is admitted again: its first use's `origin`, else what the kept form lacks.
                    let skipped = kept
                        .map_or(Err(why::NO_KEPT), |e| self.skip(e, object, rip))
                        .map_err(|r| origin.unwrap_or(r));
                    let n = &self.admissions[skipped.as_ref().map_or_else(|&r| r, |_| why::SKIPPED)];
                    n.set(n.get() + 1);
                    let skipped = skipped.ok();
                    #[cfg_attr(not(feature = "testing"), allow(unused_mut))]
                    let mut admitted = match skipped {
                        Some(a) if !self.check_reuse => a,
                        skipped => {
                            let a = match admission::admit_request(
                                object,
                                rip,
                                bytes,
                                self.supported,
                                self.shape,
                                self.cpl0,
                                self.tsc,
                                self.bits32,
                                admission::User32 { cpl3: self.cpl3, limited: self.limited_segments },
                            ) {
                                Ok(a) => a,
                                Err(e) => {
                                    eprint!("{}", admission::format_refused(&e, rip, self.bits32, self.cpl0, bytes, object));
                                    return Err(e.into());
                                }
                            };
                            // The reuse check: the kept form is admission's.
                            if skipped.is_some_and(|s| s != a) {
                                return Err(format!("reuse check: the kept admitted form at {rip:#x} is not admission's").into());
                            }
                            // Perf chunk 26: a bulk REP STOS only where asked for (never a step: TF traps after each iteration).
                            // (Bulk REP plan and gather plan: a bulk REP MOVS sequence or an inline gather's element load too.)
                            if a.bulk && !self.bulk {
                                let e = format!("object refused: a bulk REP STOS loop, REP MOVS sequence or inline gather in a request without --bulk at {rip:#x}");
                                eprint!("{}", admission::format_refused(&e, rip, self.bits32, self.cpl0, bytes, object));
                                return Err(e.into());
                            }
                            // Option (d): kept for the next hit, from the admission at the answer's own RIP.
                            if let Some(e) = kept.filter(|e| e.rip == rip) {
                                // (Its fields but the object, which the kept form never holds: no copy of the object.)
                                let form = admission::Admitted {
                                    object: Vec::new(),
                                    links: a.links.clone(),
                                    guest_bytes: a.guest_bytes,
                                    guest_insns: a.guest_insns,
                                    end_reason: a.end_reason,
                                    dispatch_exit: a.dispatch_exit,
                                    rep_self: a.rep_self,
                                    sti_first: a.sti_first,
                                    bulk: a.bulk,
                                    last: a.last,
                                };
                                let (cpl0, tsc, bulk, shape) = (self.cpl0, self.tsc, self.bulk, self.shape);
                                let _ = e.kept.set(Box::new(Kept { cpl0, tsc, bulk, shape, form }));
                            }
                            a
                        }
                    };
                    #[cfg(feature = "testing")]
                    hook.admitted(&mut admitted.object);
                    Ok(Code::Block(admitted))
                }
            },
            Answer::Cut {
                reason,
                cut,
                gated,
                ud,
            } => {
                // An SSE form cut by its gating (I5a): no operand matters, the resident raises #UD or #NM.
                // I6: an x87 form or WAIT (primary d8..df, 9b) cut by its gating: #NM. I8: a VEX form (fexc's map 8): #UD or #NM.
                // I9: an MMX form (fexc's `cut_gated` "mmx"): #UD or #NM by CR0.EM/TS alone. M2 task 3a: an access through a
                // null segment in 32-bit code ("null_segment"): #GP(0).
                let gated_kind = |(map, op): (u8, u8), gate: &str| {
                    let x87 = map == 0 && matches!(op, 0xd8..=0xdf | 0x9b);
                    let kind = if gate == "null_segment" {
                        exec::system::NULL_SEGMENT
                    } else if gate == "mmx" {
                        exec::system::MMX_GATED
                    } else if x87 {
                        exec::system::X87_GATED
                    } else if map == 8 {
                        exec::system::AVX_GATED
                    } else {
                        exec::system::SSE_GATED
                    };
                    // A REP string instruction through a null segment makes no access when its count is 0: the resident
                    // then completes it, so it gets the instruction's length (its prefixes and the one opcode byte).
                    let prefixes = bytes
                        .iter()
                        .take_while(|b| matches!(b, 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3))
                        .count();
                    let rep = gate == "null_segment"
                        && map == 0
                        && matches!(op, 0xa4..=0xa7 | 0xaa..=0xaf)
                        && bytes[..prefixes].iter().any(|b| matches!(b, 0xf2 | 0xf3));
                    Some(exec::System {
                        kind,
                        length: if rep { prefixes as u32 + 1 } else { 1 },
                        cr: rep.into(),
                        ..exec::System::NONE
                    })
                };
                // A system cut: the host's decode of it in the request's mode (64-bit code, or 32-bit code: M2 task 3a).
                // FEX and iced reading different instructions there is refused (logged); one that reads
                // past the bytes waits for the next page (its fetch fault comes before any #UD).
                let bitness = if self.bits32 { 32 } else { 64 };
                let decoded = match cut {
                    Some(c) if gated.is_none() && !*ud => {
                        let decoded = crate::system::decode(bytes, bitness);
                        if reason == "system_instruction" {
                            if !crate::system::cut_matches(bytes, bitness, *c) {
                                return Ok(Ok(Self::refused("system_opcode_mismatch", bytes, rip)));
                            }
                            if decoded.is_err() {
                                return Ok(Ok(Self::refused("partial_decode", bytes, rip)));
                            }
                        }
                        decoded.ok().flatten()
                    }
                    _ => None,
                };
                // I10: an encoding fexc found reserved or unadvertised: #UD whatever its operands (RIP stays at it).
                let ud = ud.then_some(exec::System {
                    kind: exec::system::UD,
                    length: 1,
                    ..exec::System::NONE
                });
                match ud.or_else(|| {
                    cut.and_then(|cut| match gated {
                        Some(gate) => gated_kind(cut, gate),
                        None => decoded,
                    })
                }) {
                    Some(s) if reason == "system_instruction" => Ok(Code::System(s)),
                    // Longer than 15 bytes with all of its first 15 fetched: #GP(0) (a fetch fault was `partial_decode`).
                    _ if reason == "instruction_too_long" => Ok(Code::System(exec::System {
                        kind: exec::system::TOO_LONG,
                        length: 1,
                        ..exec::System::NONE
                    })),
                    // X1c: a form fexc refuses at this RIP that x86 defines as an exception: a direct branch to a non-canonical
                    // target (64-bit only: 32-bit targets wrap, #GP(0) when taken), or an encoding #UD whatever its operands
                    // ([`crate::system::undefined`], bitness-aware so 32-bit SALC and 40..4F INC/DEC are not misclassified).
                    _ if reason == "unsupported_form" && cut.is_some() => {
                        let branch = (!self.bits32)
                            .then(|| crate::system::branch(bytes, rip))
                            .flatten();
                        match branch.or_else(|| {
                            crate::system::undefined(bytes, if self.bits32 { 32 } else { 64 })
                        }) {
                            Some(s) => Ok(Code::System(s)),
                            None => Ok(Self::refused(reason, bytes, rip)),
                        }
                    }
                    _ => Ok(Self::refused(reason, bytes, rip)),
                }
            }
        })
    }
    /// A no-code answer at `rip`: the fetch-limited ones (`partial_decode`, `end_of_input`: the caller fetches on or delivers the
    /// fetch fault) stay no code; every other one is an instruction natemu cannot run yet (a refused form, a system instruction
    /// the host does not decode, a decoder or dispatcher failure, a compiler limit at one instruction), which x86 would run or
    /// fault on: it is delivered as #UD at the instruction ([`exec::system::REFUSED`], the recorded deviation of the owner's rule
    /// of November 6: no instruction a guest program can execute stops the machine), never a machine stop. The first ones are
    /// logged on standard error.
    fn refused(reason: &str, bytes: &[u8], rip: u64) -> Code {
        if matches!(reason, "partial_decode" | "end_of_input") {
            return Code::None(reason.into());
        }
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        // ponytail: the first 32 per process; a per-form count would need a map behind a lock.
        if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
            let hex: String = bytes.iter().take(15).map(|b| format!("{b:02x}")).collect();
            eprintln!(
                "natemu: {reason} at {rip:#x} ({hex}): delivered as #UD (a form natemu does not run yet)"
            );
        }
        Code::System(exec::System {
            kind: exec::system::REFUSED,
            length: 1,
            ..exec::System::NONE
        })
    }
    /// The request body for `bytes` at `rip` (protocol in tools/fexc/fexc.cpp).
    #[cfg(test)]
    fn body(&self, bytes: &[u8], rip: u64, limit: Option<u32>) -> Vec<u8> {
        let mut buf = [0u8; 20];
        let mut body = Vec::with_capacity(4 + 96 + self.feature_args.len() + bytes.len());
        self.write_body_into(&mut body, bytes, fmt_hex(&mut buf, rip), limit);
        body
    }
    /// The persistent cache's key body (perf chunk 4): the request with the RIP replaced by its half and page offset, as the
    /// memory cache keys answers.
    fn disk_body(&self, bytes: &[u8], rip: u64, limit: Option<u32>) -> Vec<u8> {
        let mut buf = [0u8; 22];
        let hex = {
            let mut tmp = [0u8; 20];
            let s = fmt_hex(&mut tmp, rip & 0xfff);
            buf[0] = if rip >> 63 != 0 { b'k' } else { b'u' };
            buf[1] = b':';
            buf[2..2 + s.len()].copy_from_slice(s);
            &buf[..2 + s.len()]
        };
        let mut body = Vec::with_capacity(4 + 96 + self.feature_args.len() + bytes.len());
        self.write_body_into(&mut body, bytes, hex, limit);
        body
    }
    /// The request body: its NUL-terminated arguments' length (u32), the arguments, then `bytes`. Built for every compile
    /// and every persistent-cache key, so written straight into one buffer (the feature arguments formatted once); the bytes
    /// are the persistent cache's key, unchanged (`body_bytes_are_unchanged`).
    #[cfg(test)]
    fn body_with(&self, bytes: &[u8], rip: String, limit: Option<u32>) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + 96 + self.feature_args.len() + bytes.len());
        self.write_body_into(&mut body, bytes, rip.as_bytes(), limit);
        body
    }
    fn write_body_into(&self, body: &mut Vec<u8>, bytes: &[u8], rip: &[u8], limit: Option<u32>) {
        body.clear();
        body.extend([0; 4]);
        let arg = |body: &mut Vec<u8>, a: &[u8]| {
            body.extend_from_slice(a);
            body.push(0);
        };
        for a in [&b"--profile"[..], b"slice1", b"--rip", rip] {
            arg(body, a);
        }
        if self.bits32 {
            arg(body, b"--bitness");
            arg(body, b"32");
            for (on, a) in self.null_segments.into_iter().zip([&b"--fs-null"[..], b"--gs-null", b"--ds-null", b"--es-null"]) {
                if on {
                    arg(body, a);
                }
            }
            for (on, a) in self.limited_segments.into_iter().zip([&b"--fs-limited"[..], b"--gs-limited"]) {
                if on {
                    arg(body, a);
                }
            }
        }
        if let Some(n) = limit {
            let mut dec = [0u8; 12];
            arg(body, b"--max-insts");
            arg(body, fmt_dec(&mut dec, n));
        }
        body.extend_from_slice(&self.feature_args);
        self.write_common_body_suffix(body, bytes);
    }
    /// Stage 2 Variant C region request body: `--profile slice1 --rip <rip> --region [--region-cuts ...]`, feature
    /// overrides (without `--ext-conds`), gating flags, and the 4096-byte page snapshot.
    fn write_region_body_into(&self, body: &mut Vec<u8>, page: &[u8], rip: u64, cuts: &[u16]) {
        debug_assert!(!self.bits32, "Stage 2 Variant C regions are 64-bit only");
        body.clear();
        body.extend([0; 4]);
        let arg = |body: &mut Vec<u8>, a: &[u8]| {
            body.extend_from_slice(a);
            body.push(0);
        };
        let mut rip_buf = [0u8; 20];
        for a in [
            &b"--profile"[..],
            b"slice1",
            b"--rip",
            fmt_hex(&mut rip_buf, rip),
            b"--region",
        ] {
            arg(body, a);
        }
        if !cuts.is_empty() {
            arg(body, b"--region-cuts");
            let mut dec = [0u8; 12];
            for (i, &c) in cuts.iter().enumerate() {
                if i != 0 {
                    body.push(b',');
                }
                body.extend_from_slice(fmt_dec(&mut dec, u32::from(c)));
            }
            body.push(0);
        }
        let feature_only = &self.feature_args[..self.feature_args.len() - TRANSLATION_ARGS.len()];
        body.extend_from_slice(feature_only);
        self.write_common_body_suffix(body, page);
    }
    /// Common `fexc` CLI flag suffix, argument-length header, and raw guest payload shared by single-block
    /// (`write_body_into`) and Stage 2 Variant C region (`write_region_body_into`) requests so flags cannot drift.
    fn write_common_body_suffix(&self, body: &mut Vec<u8>, payload: &[u8]) {
        let arg = |body: &mut Vec<u8>, a: &[u8]| {
            body.extend_from_slice(a);
            body.push(0);
        };
        if self.push_run {
            arg(body, b"--push-run");
        }
        arg(body, b"--narrow-cmp");
        for (on, a) in [
            (self.sse_gated, &b"--sse-gated"[..]),
            (self.avx_gated, b"--avx-gated"),
            (self.alignment_gated, b"--alignment-gated"),
        ] {
            if on {
                arg(body, a);
            }
        }
        if self.x87.is_empty() {
            let x = self.x87_fast;
            if x.x87_gated {
                arg(body, b"--x87-gated");
            }
            if x.wait_gated {
                arg(body, b"--wait-gated");
            }
            let mut hex = [0u8; 20];
            if x.fpcr != 0 {
                arg(body, b"--x87-fpcr");
                arg(body, fmt_hex(&mut hex, x.fpcr));
            }
            for (name, unmasked) in [(&b"--simd-unmasked"[..], x.simd_unmasked), (b"--x87-unmasked", x.x87_unmasked)] {
                if unmasked != 0 {
                    arg(body, name);
                    arg(body, fmt_hex(&mut hex, unmasked));
                }
            }
            if x.daz {
                arg(body, b"--daz");
            }
            if x.ftz {
                arg(body, b"--ftz");
            }
            if x.accurate {
                arg(body, b"--accurate");
            }
        } else {
            for a in &self.x87 {
                arg(body, a.as_bytes());
            }
        }
        if self.bits32 && self.x87_guess != 0 {
            let mut hex = [0u8; 20];
            arg(body, b"--x87-guess");
            arg(body, fmt_hex(&mut hex, self.x87_guess));
        }
        for (on, a) in [
            (self.cpl0, &b"--cpl0"[..]),
            (self.tsc, b"--tsc"),
            (self.bulk, b"--bulk"),
            (!self.inline_gather, b"--no-inline-gather"),
            (self.bits32 && self.fp_trap_flags, b"--fp-trap-flags"),
            (!self.inline_string, b"--string-svc"),
        ] {
            if on {
                arg(body, a);
            }
        }
        let n = (body.len() - 4) as u32;
        body[..4].copy_from_slice(&n.to_le_bytes());
        body.extend_from_slice(payload);
    }
    /// Compiles and admits one 64-bit Stage 2 Variant C single-page region from the 4096-byte page snapshot `page`,
    /// backed by `Answers`'s sharded positive/negative `RegionAnswers` cache whenever `cuts.is_empty() && safe_32bit_window`.
    /// Returns `Ok(None)` when `fexc` declines (or on unexpected admission failure in non-test release mode) so
    /// `translation()` falls back seamlessly to single-block.
    #[cfg(test)]
    fn compile_region(
        &mut self,
        page: &[u8],
        rip: u64,
        cuts: &[u16],
        hook: &mut impl Hook,
    ) -> Result<Option<admission::Admitted>> {
        self.compile_region_inner(page, rip, cuts, true, hook)
    }
    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    fn compile_region_inner(
        &mut self,
        page: &[u8],
        rip: u64,
        cuts: &[u16],
        use_cache: bool,
        hook: &mut impl Hook,
    ) -> Result<Option<admission::Admitted>> {
        #[cfg(feature = "testing")]
        let force_subprocess = hook.needs_subprocess();
        #[cfg(not(feature = "testing"))]
        let force_subprocess = false;
        let can_cache = use_cache
            && !force_subprocess
            && cuts.is_empty()
            && page.len() == 4096
            && exec::safe_32bit_window(rip & !0xfff);
        let gating = if can_cache { self.gating() } else { [0; GATING] };
        let cache_key = can_cache.then(|| RegionKey {
            half: (rip >> 63) as u8,
            inline_flags: u8::from(self.inline_string) | (u8::from(self.inline_gather) << 1),
            page_off: (rip & 0xfff) as u16,
            page_sha256: crate::compile_cache::sha256(&[page]),
        });
        if let Some(key) = cache_key {
            if self.answers.find_region_declined(&key, &gating) {
                self.region_neg_hits += 1;
                return Ok(None);
            }
            if let Some(entry) = self.answers.find_region_admitted(&key, rip, &gating) {
                let moved_obj = if entry.rip == rip {
                    Some(entry.object.clone())
                } else {
                    crate::relocation::object(&entry.object, entry.rip, rip)
                };
                if let Some(obj) = moved_obj {
                    let kept_match = entry
                        .kept
                        .get()
                        .filter(|k| {
                            k.cpl0 == self.cpl0
                                && k.tsc == self.tsc
                                && k.bulk == self.bulk
                                && k.shape == self.shape
                        })
                        .and_then(|k| crate::relocation::kept(&k.form, &entry.object, entry.rip, &obj, rip));
                    let admitted = match kept_match {
                        Some(a) if !self.check_reuse => Ok(a),
                        skipped => {
                            let t = self.stamp();
                            let a = admission::admit_request(
                                &obj,
                                rip,
                                page,
                                self.supported,
                                self.shape,
                                self.cpl0,
                                self.tsc,
                                false,
                                admission::User32 { cpl3: self.cpl3, limited: [false; 2] },
                            )
                            .and_then(|a| {
                                if a.bulk && !self.bulk {
                                    Err(format!(
                                        "object refused: bulk loop/gather in region without --bulk at {rip:#x}"
                                    ))
                                } else {
                                    Ok(a)
                                }
                            });
                            self.charge(crate::perf::ADMIT, t);
                            if let Ok(ref a) = a {
                                if skipped.is_some_and(|s| s != *a) {
                                    return Err(format!(
                                        "reuse check: the kept admitted region form at {rip:#x} is not admission's"
                                    ));
                                }
                                if entry.rip == rip {
                                    let form = admission::Admitted {
                                        object: Vec::new(),
                                        links: a.links.clone(),
                                        guest_bytes: a.guest_bytes,
                                        guest_insns: a.guest_insns,
                                        end_reason: a.end_reason,
                                        dispatch_exit: a.dispatch_exit,
                                        rep_self: a.rep_self,
                                        sti_first: a.sti_first,
                                        bulk: a.bulk,
                                        last: a.last,
                                    };
                                    let _ = entry.kept.set(Box::new(Kept {
                                        cpl0: self.cpl0,
                                        tsc: self.tsc,
                                        bulk: self.bulk,
                                        shape: self.shape,
                                        form,
                                    }));
                                }
                            }
                            a
                        }
                    };
                    #[cfg_attr(not(feature = "testing"), allow(unused_mut))]
                    if let Ok(mut block) = admitted {
                        self.region_cache_hits += 1;
                        if entry.rip != rip {
                            self.relocated += 1;
                        }
                        #[cfg(feature = "testing")]
                        hook.admitted(&mut block.object);
                        return Ok(Some(block));
                    }
                }
            }
        }
        let mut body = std::mem::take(&mut self.body_buf);
        self.write_region_body_into(&mut body, page, rip, cuts);
        self.record_request(&body);
        let t = self.stamp();
        let lib = if force_subprocess { None } else { self.in_process()? };
        let reply = if let Some(lib) = lib {
            let began = Instant::now();
            let reply = lib.compile(&body);
            self.body_buf = body;
            let reply = reply?;
            self.slowest = self.slowest.max(began.elapsed());
            self.compiles += 1;
            self.region_compiles += 1;
            self.charge(crate::perf::FEXC, t);
            if let Some(r) = &mut self.perf {
                r.sources[2] += 1;
            }
            reply
        } else {
            if self.server.is_none() {
                self.server = Some(Server::start(&self.fexc)?);
            }
            let server = self.server.as_mut().unwrap();
            #[cfg(feature = "testing")]
            hook.before_compile(self.compiles, server.child.id());
            let began = Instant::now();
            #[cfg(feature = "testing")]
            let pid = server.child.id();
            let response = server.request_with_posted(&body, began + self.deadline, || {
                #[cfg(feature = "testing")]
                hook.compiler_posted(self.compiles, rip, pid)?;
                Ok(())
            });
            self.body_buf = body;
            let reply = match response {
                Ok(reply) => reply,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    let _ = server.child.kill();
                    return Err(format!("{}: no reply within {:?}, killed", server.failed(e), self.deadline));
                }
                Err(e) => return Err(server.failed(e)),
            };
            self.slowest = self.slowest.max(began.elapsed());
            self.compiles += 1;
            self.region_compiles += 1;
            self.charge(crate::perf::FEXC, t);
            if let Some(r) = &mut self.perf {
                r.sources[2] += 1;
            }
            reply
        };
        if reply.code >= 2 {
            return Err(format!(
                "fexc region failed at {rip:#x}: {}",
                String::from_utf8_lossy(&reply.json)
            ));
        }
        if reply.code != 0 || reply.object.is_empty() {
            self.region_declined += 1;
            if let Some(key) = cache_key {
                self.answers.insert_region_declined(key, reply.read, gating);
            }
            return Ok(None);
        }
        let t = self.stamp();
        let admitted = admission::admit_request(
            &reply.object,
            rip,
            page,
            self.supported,
            self.shape,
            self.cpl0,
            self.tsc,
            false,
            admission::User32 { cpl3: self.cpl3, limited: [false; 2] },
        )
        .and_then(|a| {
            if a.bulk && !self.bulk {
                Err(format!("object refused: bulk loop/gather in region without --bulk at {rip:#x}"))
            } else {
                Ok(a)
            }
        });
        self.charge(crate::perf::ADMIT, t);
        match admitted {
            #[cfg_attr(not(feature = "testing"), allow(unused_mut))]
            Ok(mut block) => {
                if let Some(key) = cache_key {
                    let form = admission::Admitted {
                        object: Vec::new(),
                        links: block.links.clone(),
                        guest_bytes: block.guest_bytes,
                        guest_insns: block.guest_insns,
                        end_reason: block.end_reason,
                        dispatch_exit: block.dispatch_exit,
                        rep_self: block.rep_self,
                        sti_first: block.sti_first,
                        bulk: block.bulk,
                        last: block.last,
                    };
                    let kept = std::sync::OnceLock::new();
                    let _ = kept.set(Box::new(Kept {
                        cpl0: self.cpl0,
                        tsc: self.tsc,
                        bulk: self.bulk,
                        shape: self.shape,
                        form,
                    }));
                    self.answers.insert_region_admitted(
                        key,
                        Arc::new(RegionAdmittedEntry {
                            rip,
                            read: reply.read,
                            gating,
                            object: reply.object,
                            kept,
                        }),
                    );
                }
                #[cfg(feature = "testing")]
                hook.admitted(&mut block.object);
                Ok(Some(block))
            }
            Err(e) => {
                self.region_admission_failures += 1;
                eprint!("{}", admission::format_refused(&e, rip, false, self.cpl0, page, &reply.object));
                if self.shape || cfg!(any(debug_assertions, feature = "testing")) {
                    Err(format!("region admission failed at {rip:#x}: {e}"))
                } else {
                    Ok(None)
                }
            }
        }
    }
    /// fexc's reply to the request for `bytes` at `rip` and the RIP it was compiled at: from the persistent cache when `disk`
    /// (an answer for any RIP of that half and offset, stored with its RIP), else from the server (then stored); the
    /// persistent cache only at CPL 3 (`cpl3`) and for code that is not run-time generated (`runtime_code`).
    fn ask(
        &mut self,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        disk: bool,
        _hook: &mut impl Hook,
    ) -> Result<(Reply, u64)> {
        let t = self.stamp();
        let cache = self.disk.clone().filter(|_| self.cpl3 && !self.runtime_code);
        let key = cache
            .as_ref()
            .filter(|d| disk && !d.is_empty())
            .map(|d| d.key(&self.disk_body(bytes, rip, limit)));
        let stored = key.and_then(|k| cache.as_ref().unwrap().get(&k));
        let stored = stored.and_then(|p| {
            Some((
                Reply::from_payload(p.get(8..)?)?,
                u64::from_le_bytes(p.get(..8)?.try_into().unwrap()),
            ))
        });
        self.charge(crate::perf::DISK_GET, t);
        if let Some((reply, at)) = stored.filter(|(r, _)| r.code < 2) {
            self.disk_hits += 1;
            if let Some(r) = &mut self.perf {
                r.sources[1] += 1;
            }
            return Ok((reply, at));
        }
        let mut rip_buf = [0u8; 20];
        let mut body = std::mem::take(&mut self.body_buf);
        self.write_body_into(&mut body, bytes, fmt_hex(&mut rip_buf, rip), limit);
        self.record_request(&body);
        let t = self.stamp();
        #[cfg(feature = "testing")]
        let force_subprocess = _hook.needs_subprocess();
        #[cfg(not(feature = "testing"))]
        let force_subprocess = false;
        let lib = if force_subprocess { None } else { self.in_process()? };
        let reply = if let Some(lib) = lib {
            let began = Instant::now();
            let reply = lib.compile(&body);
            self.body_buf = body;
            let reply = reply?;
            self.slowest = self.slowest.max(began.elapsed());
            self.compiles += 1;
            self.charge(crate::perf::FEXC, t);
            if let Some(r) = &mut self.perf {
                r.sources[2] += 1;
            }
            reply
        } else {
            if self.server.is_none() {
                self.server = Some(Server::start(&self.fexc)?);
            }
            let server = self.server.as_mut().unwrap();
            #[cfg(feature = "testing")]
            _hook.before_compile(self.compiles, server.child.id());
            let began = Instant::now();
            #[cfg(feature = "testing")]
            let pid = server.child.id();
            let response = server.request_with_posted(&body, began + self.deadline, || {
                #[cfg(feature = "testing")]
                _hook.compiler_posted(self.compiles, rip, pid)?;
                Ok(())
            });
            self.body_buf = body;
            let reply = match response {
                Ok(reply) => reply,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    let _ = server.child.kill();
                    return Err(format!(
                        "{}: no reply within {:?}, killed",
                        server.failed(e),
                        self.deadline
                    ));
                }
                Err(e) => return Err(server.failed(e)),
            };
            self.slowest = self.slowest.max(began.elapsed());
            self.compiles += 1;
            self.charge(crate::perf::FEXC, t);
            if let Some(r) = &mut self.perf {
                r.sources[2] += 1;
            }
            reply
        };
        if reply.code >= 2 {
            return Err(format!(
                "fexc failed at {rip:#x}: {}",
                String::from_utf8_lossy(&reply.json)
            ));
        }
        let t = self.stamp();
        if let Some(disk) = &cache {
            // Under the key the lookup made, if it made one (the writer then hashes nothing).
            disk.put(
                key.map_or_else(
                    || crate::compile_cache::Stored::Body(self.disk_body(bytes, rip, limit)),
                    crate::compile_cache::Stored::Key,
                ),
                [&rip.to_le_bytes()[..], &reply.payload()].concat(),
            );
        }
        self.charge(crate::perf::DISK_PUT, t);
        Ok((reply, rip))
    }
}
/// Lowercase `0x...` into `buf` without allocating.
fn fmt_hex(buf: &mut [u8; 20], mut v: u64) -> &[u8] {
    let mut i = buf.len();
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while v != 0 {
            i -= 1;
            let d = (v & 0xf) as u8;
            buf[i] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
            v >>= 4;
        }
    }
    i -= 2;
    buf[i..i + 2].copy_from_slice(b"0x");
    &buf[i..]
}

fn fmt_dec(buf: &mut [u8; 12], mut v: u32) -> &[u8] {
    let mut i = buf.len();
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while v != 0 {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    }
    &buf[i..]
}

/// The reply's `rep_exits`: bit i set when link point i is the self-exit of the REP string instruction that ends the block.
fn rep_exit_mask(block: &admission::Admitted) -> u64 {
    block
        .links
        .iter()
        .enumerate()
        .filter(|(_, p)| Some(p.target) == block.rep_self)
        .fold(0, |m, (k, _)| m | 1 << k)
}
/// The performance log's hash of the guest bytes an answer read.
fn hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}
/// The part of fexc's no-code report natemu reads: `guest.end`. Other fields are ignored.
#[derive(serde::Deserialize)]
struct FexcReport {
    guest: FexcGuest,
}
#[derive(serde::Deserialize)]
struct FexcGuest {
    end: FexcEnd,
}
#[derive(serde::Deserialize)]
struct FexcEnd {
    reason: String,
    // Kept loose: an odd value only means "no system cut", never a failed answer.
    #[serde(default)]
    rip: serde_json::Value,
    #[serde(default)]
    cut_opcode_map: serde_json::Value,
    #[serde(default)]
    cut_opcode: serde_json::Value,
    /// Present (whatever its value, `null` included) or absent.
    #[serde(default, deserialize_with = "present")]
    cut_gated: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present")]
    cut_ud: Option<serde_json::Value>,
}
fn present<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}
impl FexcEnd {
    /// The opcode map and opcode of the instruction fexc cut the block before, if that is the first one (at `rip`).
    fn system_cut(&self, rip: u64) -> Option<(u8, u8)> {
        let byte = |v: &serde_json::Value| u8::try_from(v.as_u64()?).ok();
        let at = u64::from_str_radix(self.rip.as_str()?.strip_prefix("0x")?, 16).ok()?;
        (at == rip).then_some((byte(&self.cut_opcode_map)?, byte(&self.cut_opcode)?))
    }
}

/// Whether the `length` bytes at `rip` lie on a page whose leaf has D set, as the resident's fetch walks for the request
/// found it (`Control::fetched`'s [`cache::LEAF_DIRTY`]: RIP's page and, when the bytes reach it, the next). D set means the
/// page was written through this mapping since its leaf was made, as a JIT's output always is and file-backed code (mapped
/// by read faults) never is ([`cache::LEAF_DIRTY`] has the edge cases): a guess at what is worth keeping on disk only, the
/// answer being fexc's either way.
fn runtime_code(area: Area, rip: u64, length: u64) -> bool {
    let fetched: u64 = area.read_record(
        cache::LOOKUP_OFFSET + cache::CONTROL + std::mem::offset_of!(cache::Control, fetched),
    );
    let pages = if (rip & 4095) + length > 4096 { 2 } else { 1 };
    (0..pages).any(|i| (fetched >> (8 * i)) as u32 & cache::LEAF_DIRTY != 0)
}
/// The guest bytes at a RIP, copied from the guest-physical pages the resident walked for the request.
struct Fetched {
    bytes: Vec<u8>,
    /// They end at the end of RIP's page and the next page was not walked yet: more may follow.
    more: bool,
    /// The fetch fault of the next page, when its walk failed (the block is cut before it).
    next_fault: Option<Fault>,
    /// The limit cut them (before the end of a page fetched).
    cut: bool,
}
/// The bytes at `state.cpu.rip` up to the end of its page, continuing through the next page when the resident walked
/// it, never past `limit` (when it lies ahead); or the vCPU's stop, when the walk of RIP's page failed.
fn fetched(
    area: Area,
    state: &State,
    limit: Option<u64>,
) -> Result<std::result::Result<Fetched, Stop>> {
    let ram = area.ram;
    let rip = state.cpu.rip;
    let fault = exec::fetch::decode(state.fetch_fault);
    if state.fetch[0] == u64::MAX {
        return match fault {
            Some(fault) => Ok(Err(Stop::FetchFault(fault))),
            // X1c: a page that is not guest RAM (a device or unassigned page): the owner decisions of October 29 give such
            // pages reads of all-ones and writes ignored, and (amendment after L3) map unassigned ones read-only and
            // non-executable; the SDM defines no exception for fetching from memory-mapped I/O. Code runs only from guest
            // RAM, so it is a typed stop (`no_code`, reason `fetch_not_ram`) at the RIP, nothing executed.
            None => Ok(Err(Stop::NoCode("fetch_not_ram".into()))),
        };
    }
    // Bytes of [va, the end of its page), cut at the limit when it lies inside or at the page's end (a limit at the next
    // page's first byte must stop the next page from being fetched or asked for); and whether it did.
    let span = |va: u64| {
        let rest = 4096 - (va & 4095);
        match limit {
            Some(l) if l > va && l - va <= rest => (l - va, true),
            _ => (rest, false),
        }
    };
    let mut bytes = Vec::with_capacity(8192);
    let mut copy = |gpa: u64, length: u64| match copy_out(&ram, gpa, length, &mut bytes) {
        true => Ok(()),
        false => Err(format!("code at {rip:#x} is outside guest RAM")),
    };
    let (length, mut cut) = span(rip);
    copy(state.fetch[0] | rip & 4095, length)?;
    // The last page of the address space has no next page.
    let next = rip.checked_add(length).filter(|_| !cut);
    if let (Some(va), true) = (next, state.fetch[1] != u64::MAX) {
        let (length, second) = span(va);
        copy(state.fetch[1], length)?;
        cut = second;
    }
    let walked = state.fetch[1] != u64::MAX || state.fetch_fault[0] != exec::fetch::NONE;
    Ok(Ok(Fetched {
        bytes,
        more: next.is_some() && !walked,
        next_fault: fault,
        cut,
    }))
}
/// Appends guest RAM's `length` bytes at `gpa` to `out` (false: not all RAM), reading naturally aligned 8-byte
/// words with atomic relaxed loads so concurrent aligned 32-bit/64-bit cross-modifying code stores (e.g. x86
/// `xchgl` -> ARM64 `SWPAL`) are never torn into mixed old/new bytes across unaligned prefix/suffix fetches.
fn copy_out(ram: &GuestRam, gpa: u64, length: u64, out: &mut Vec<u8>) -> bool {
    use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

    let Some(p) = ram.range(gpa, length) else {
        return false;
    };
    if length == 0 {
        return true;
    }
    let Some(end) = gpa.checked_add(length) else {
        return false;
    };
    let n = length as usize;
    out.reserve(n);
    let mut pos = gpa;
    while pos < end {
        let w_gpa = pos & !7;
        let start_in_w = (pos - w_gpa) as usize;
        let take = (w_gpa.checked_add(8).map_or(end, |w_end| w_end.min(end)) - pos) as usize;
        if let Some(wp) = ram.range(w_gpa, 8)
            && (wp as usize) % 8 == 0
        {
            if start_in_w == 0 && take == 8 {
                let full_words = ((end - pos) / 8) as usize;
                // SAFETY: `ram.range(gpa, length)` covers `[pos, pos + 8 * full_words)` in normal RAM and `wp` is 8-byte aligned.
                unsafe {
                    for w in 0..full_words {
                        let word = AtomicU64::from_ptr(wp.add(8 * w).cast::<u64>()).load(Relaxed);
                        out.extend_from_slice(&word.to_ne_bytes());
                    }
                }
                pos += (full_words as u64) * 8;
                continue;
            }
            // SAFETY: `ram.range(w_gpa, 8)` guarantees 8 valid RAM bytes at 8-byte-aligned `wp`.
            let word = unsafe { AtomicU64::from_ptr(wp.cast::<u64>()).load(Relaxed) };
            out.extend_from_slice(&word.to_ne_bytes()[start_in_w..start_in_w + take]);
            pos += take as u64;
        } else {
            // Sub-8-byte edge straddling end-of-RAM outside an 8-byte boundary: prefer aligned u32, else u8.
            let w4_gpa = pos & !3;
            let start_in_w4 = (pos - w4_gpa) as usize;
            let take4 = (w4_gpa.checked_add(4).map_or(end, |w_end| w_end.min(end)) - pos) as usize;
            if let Some(wp4) = ram.range(w4_gpa, 4)
                && (wp4 as usize) % 4 == 0
            {
                // SAFETY: `ram.range(w4_gpa, 4)` guarantees 4 valid RAM bytes at 4-byte-aligned `wp4`.
                let word4 = unsafe { AtomicU32::from_ptr(wp4.cast::<u32>()).load(Relaxed) };
                out.extend_from_slice(&word4.to_ne_bytes()[start_in_w4..start_in_w4 + take4]);
                pos += take4 as u64;
            } else {
                let off = (pos - gpa) as usize;
                // SAFETY: `ram.range(gpa, length)` guarantees `[pos, pos + 1)` is valid RAM.
                let byte = unsafe { AtomicU8::from_ptr(p.add(off)).load(Relaxed) };
                out.push(byte);
                pos += 1;
            }
        }
    }
    true
}

/// What [`Hook::at`] makes of the translation request at a RIP.
pub enum At {
    /// End the run there ([`Stop::Hooked`] with this code), nothing fetched or compiled.
    Stop(u32),
    /// Answer with this system reply ([`exec::REPLY_SYSTEM`]; not counted in [`Requests::decodes`]): any kind, the
    /// resident's test kinds (`SET_CPL`, `EVENT_HOOK`) included, so test drivers only (the `testing` feature).
    #[cfg(feature = "testing")]
    System(exec::System),
}
/// Which reply [`Hook::reply`] sees.
#[cfg(feature = "testing")]
pub enum ReplyKind {
    /// A translation request's reply (a block, a decode, a next page or a fetch fault), never a park.
    Translation,
    /// The classification of a non-RAM page, before the guest access.
    Page,
    /// A device access's reply (M3).
    Device,
    /// A port access's reply (L3/S3b).
    Port,
    /// First and subsequent power-drain polls, after architectural port completion.
    Power,
}
/// A driver's view into one vCPU's [`run`], at its host exits only (never in the VM). Every method defaults to doing
/// nothing; `()` is the hook of a run without one, and compiles to nothing. The test driver supplies its run-time defence
/// checks (corrupted replies and objects, a killed compile server) and its test programs' hooks (CPL switches, event
/// sources, the logging IDT) through it. Without the `testing` feature only [`Hook::at`] (ending a run) and
/// [`Hook::boundary`] exist: nothing that changes what the resident is given.
pub trait Hook {
    /// At a translation request for `rip`, after the caller's stop RIP: end the run, or answer it, or (`None`) translate.
    fn at(&mut self, _area: Area, _rip: u64) -> Result<Option<At>> {
        Ok(None)
    }
    /// The lowest RIP above `rip` [`Hook::at`] answers: blocks are fetched up to it, so it is reached at a block boundary.
    fn boundary(&self, _rip: u64) -> Option<u64> {
        None
    }
    /// Every RIP [`Hook::at`] may answer and every [`Hook::boundary`] (perf chunk 10: the resident copies no block whose
    /// fetch would reach one, so each is still the host's to answer or cut at).
    fn fences(&self) -> Vec<std::ops::Range<u64>> {
        Vec::new()
    }
    /// Each admitted object, before it is staged.
    #[cfg(feature = "testing")]
    fn admitted(&mut self, _object: &mut [u8]) {}
    /// Whether this hook needs a subprocess `fexc` server (e.g. OS signal or PID coordination).
    #[cfg(feature = "testing")]
    fn needs_subprocess(&self) -> bool {
        false
    }
    /// Before a request goes to the compile server (`server` is its process ID), after `compiles` requests reached it.
    #[cfg(feature = "testing")]
    fn before_compile(&mut self, _compiles: u64, _server: u32) {}
    /// The real channel request was posted; its response has not been consumed. Does not imply
    /// the compiler process is still computing. Test observers must remain finite and releasable.
    #[cfg(feature = "testing")]
    fn compiler_posted(&mut self, _compiles: u64, _rip: u64, _server: u32) -> std::io::Result<()> {
        Ok(())
    }
    /// Each reply, written into `state` (and the block or decode in place) but not yet seen by the resident.
    #[cfg(feature = "testing")]
    fn reply(&mut self, _kind: ReplyKind, _area: Area, _state: &mut State) {}
}
impl Hook for () {}

/// Host exits of one [`run`].
#[derive(Default)]
pub struct Requests {
    /// Translation requests answered with a block, and the distinct RIPs among them when the caller asks (`Some`; the program
    /// driver: a boot's million-entry set cost about 0.1 us a request); single-step requests not included.
    pub blocks: u64,
    /// Ordinary translation requests (`REQUEST_TRANSLATE`) answered with a block, excluding `REUSE_CHECK` verification
    /// translations (`REQUEST_CHECK_TRANSLATE`) and single-step requests (`REQUEST_STEP`).
    pub ordinary_blocks: u64,
    pub rips: Option<std::collections::HashSet<u64>>,
    pub mappings: Option<std::collections::HashSet<(u64, u64, [u64; 2])>>,
    /// M3: the VM's device ranges (shared by every vCPU thread; see [`crate::devices`]).
    pub devices: Option<std::sync::Arc<crate::devices::Devices>>,
    /// One accepted MMIO operation, retained on the host while the resident services RAM windows.
    pub pending_device: Option<crate::devices::Pending>,
    /// Deadline begins when this vCPU observes a power request; polls never block.
    pub power_started: Option<std::time::Instant>,
    /// K2: system-instruction decodes answered ([`exec::REPLY_SYSTEM`], by kind; the test hooks not included), and
    /// entropy refills asked for ([`exec::REQUEST_ENTROPY`]).
    pub decodes: std::collections::BTreeMap<u32, u64>,
    pub entropy: u64,
    /// M2 Part 2: the interpreter's decode requests answered ([`natemu_abi::interp::REQUEST_DECODE`]).
    pub interpreted: u64,
}

/// The resident's control words `run` writes from the debug settings ([`crate::debug::Settings`]): each is the value of the
/// `cache::Control` field of the same name (`store_test_watch` written only when watches are set, `pool_on` only with a pool,
/// `guard_stop` only in an `io-test-hooks` build).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControlWords {
    pub miss_fast_off: u64,
    pub guards_off: u64,
    pub low_cr3_off: u64,
    pub pcid_slots: u64,
    pub pcid_check: u64,
    pub pcid_list_max: u64,
    pub pcid_subpool: u64,
    pub guard_far_test: u64,
    pub interpreter_off: u64,
    pub l1_arena_cap: u64,
    pub writable_on_read_off: u64,
    pub ram_ipa_mode: u64,
    pub fault_around: u64,
    pub pic: u64,
    pub pic_test: u64,
    pub stop_test: u64,
    pub region_cap: u64,
    pub store_test: u64,
    pub check_block_at: u64,
    pub store_test_watch: [u64; 2],
    pub guard_stop: Option<[u64; 4]>,
    pub pool_on: bool,
    pub tier0: u64,
    pub promotion: u64,
    pub promotion_threshold: u64,
    pub promotion_budget_bytes: u64,
    pub promotion_force_rip: u64,
    pub promotion_force_set: u64,
    pub promotion_warm_threshold: u64,
    pub promotion_hot_threshold: u64,
    pub promotion_fallback_samples: u64,
    pub multiblock: u64,
    pub promotion_region_threshold: u64,
}
/// [`ControlWords`] of `d` (checked by [`crate::debug::Settings::validate`] when the backing was prepared: a value it refuses
/// cannot reach here, and the hooks' unparsable values read as off); `driver_pic` is the code sharing the driver chose
/// (`Compiler::pic`), which `debug.translation.pic` overrides.
pub(crate) fn control_words(d: &crate::debug::Settings, driver_pic: u64) -> ControlWords {
    let (t, p) = (&d.translation, &d.pcid);
    ControlWords {
        miss_fast_off: u64::from(!t.fast_miss),
        guards_off: u64::from(!t.guards),
        low_cr3_off: p.low_cr3.word(),
        pcid_slots: p.slots,
        pcid_check: u64::from(p.check),
        pcid_list_max: p.list_max,
        pcid_subpool: p.subpool_pages,
        guard_far_test: u64::from(t.guard_far_test),
        interpreter_off: u64::from(!t.interpreter),
        l1_arena_cap: t.l1_arena_cap,
        writable_on_read_off: u64::from(!d.memory.writable_on_read),
        ram_ipa_mode: d.memory.ram_ipa.word(),
        fault_around: d.memory.fault_around.word(),
        pic: t.pic.map_or(driver_pic, crate::debug::Pic::word),
        pic_test: t.pic_test.word(),
        stop_test: t.stop_at.word(),
        region_cap: d.store.region_bytes,
        store_test: u64::from(d.store.trampoline_test),
        check_block_at: u64::from(t.check_block_at),
        store_test_watch: d.store.watch_words().unwrap_or([0; 2]),
        guard_stop: t.guard_stop_words().ok().flatten(),
        pool_on: d.pool.lookup,
        tier0: u64::from(t.tier0),
        promotion: t.promotion.word(),
        promotion_threshold: t.promotion_threshold,
        promotion_budget_bytes: t.promotion_budget_bytes,
        promotion_force_rip: t.promotion_force_rip.unwrap_or(0),
        promotion_force_set: u64::from(t.promotion_force_rip.is_some()),
        promotion_warm_threshold: t.promotion_warm_threshold,
        promotion_hot_threshold: t.promotion_hot_threshold,
        promotion_fallback_samples: t.promotion_fallback_samples,
        multiblock: if t.multiblock {
            cache::store::MULTIBLOCK_ON
        } else {
            cache::store::MULTIBLOCK_OFF
        },
        promotion_region_threshold: t.promotion_region_threshold,
    }
}

#[cfg(test)]
mod control_words_tests {
    use super::*;
    use crate::debug::{FaultAround, LowCr3, Pic, PicTest, Promotion, RamIpa, Settings, StopAt};

    /// What `run` wrote with no variable set.
    #[test]
    fn control_words_of_the_defaults_are_the_unset_environment() {
        let w = control_words(&Settings::default(), cache::PIC_ALL);
        assert_eq!(
            w,
            ControlWords {
                miss_fast_off: 0,
                guards_off: 0,
                low_cr3_off: 0,
                pcid_slots: cache::PCID_SLOTS_DEFAULT,
                pcid_check: 0,
                pcid_list_max: 0,
                pcid_subpool: 0,
                guard_far_test: 0,
                interpreter_off: 0,
                l1_arena_cap: 0,
                writable_on_read_off: 0,
                ram_ipa_mode: 0,
                fault_around: natemu_abi::fault_around::DEFAULT_WINDOW,
                pic: cache::PIC_ALL,
                pic_test: 0,
                stop_test: 0,
                region_cap: 0,
                store_test: 0,
                check_block_at: 0,
                store_test_watch: [0; 2],
                guard_stop: None,
                pool_on: true,
                tier0: 0,
                promotion: cache::store::PROMOTION_OFF,
                promotion_threshold: cache::store::PROMOTION_THRESHOLD_DEFAULT,
                promotion_budget_bytes: cache::store::PROMOTION_BUDGET_DEFAULT,
                promotion_force_rip: 0,
                promotion_force_set: 0,
                promotion_warm_threshold: cache::store::PROMOTION_WARM_THRESHOLD_DEFAULT,
                promotion_hot_threshold: cache::store::PROMOTION_HOT_THRESHOLD_DEFAULT,
                promotion_fallback_samples: cache::store::PROMOTION_FALLBACK_SAMPLES_DEFAULT,
                multiblock: cache::store::MULTIBLOCK_OFF,
                promotion_region_threshold: cache::store::PROMOTION_REGION_THRESHOLD_DEFAULT,
            }
        );
        assert_eq!(control_words(&Settings::default(), cache::PIC_USER).pic, cache::PIC_USER);
    }

    #[test]
    fn control_words_follow_each_key() {
        let w = |f: &dyn Fn(&mut Settings)| {
            let mut d = Settings::default();
            f(&mut d);
            control_words(&d, cache::PIC_USER)
        };
        assert_eq!(w(&|d| d.translation.fast_miss = false).miss_fast_off, 1);
        assert_eq!(w(&|d| d.translation.guards = false).guards_off, 1);
        assert_eq!(w(&|d| d.pcid.low_cr3 = LowCr3::Off).low_cr3_off, 1);
        assert_eq!(w(&|d| d.pcid.low_cr3 = LowCr3::Always).low_cr3_off, 2);
        assert_eq!(w(&|d| d.pcid.slots = 2).pcid_slots, 2);
        assert_eq!(w(&|d| d.pcid.check = true).pcid_check, 1);
        assert_eq!(w(&|d| d.pcid.list_max = 5).pcid_list_max, 5);
        assert_eq!(w(&|d| d.pcid.subpool_pages = 100).pcid_subpool, 100);
        assert_eq!(w(&|d| d.translation.guard_far_test = true).guard_far_test, 1);
        assert_eq!(w(&|d| d.translation.interpreter = false).interpreter_off, 1);
        assert_eq!(w(&|d| d.translation.l1_arena_cap = 7).l1_arena_cap, 7);
        assert_eq!(w(&|d| d.translation.tier0 = true).tier0, 1);
        assert_eq!(w(&|d| d.translation.promotion = Promotion::Fexc).promotion, cache::store::PROMOTION_FEXC);
        assert_eq!(w(&|d| d.translation.promotion = Promotion::HotPage).promotion, cache::store::PROMOTION_HOT_PAGE);
        assert_eq!(w(&|d| d.translation.promotion_warm_threshold = 4).promotion_warm_threshold, 4);
        assert_eq!(w(&|d| d.translation.promotion_hot_threshold = 0).promotion_hot_threshold, 0);
        assert_eq!(w(&|d| d.translation.promotion_fallback_samples = 5).promotion_fallback_samples, 5);
        assert_eq!(w(&|d| d.translation.multiblock = true).multiblock, cache::store::MULTIBLOCK_ON);
        assert_eq!(w(&|d| d.translation.promotion_region_threshold = 15).promotion_region_threshold, 15);
        assert_eq!(w(&|d| d.translation.promotion_threshold = 32).promotion_threshold, 32);
        assert_eq!(w(&|d| d.translation.promotion_budget_bytes = 8 << 20).promotion_budget_bytes, 8 << 20);
        let forced = w(&|d| d.translation.promotion_force_rip = Some(0x401000));
        assert_eq!((forced.promotion_force_rip, forced.promotion_force_set), (0x401000, 1));
        assert_eq!(w(&|d| d.memory.writable_on_read = false).writable_on_read_off, 1);
        assert_eq!(w(&|d| d.memory.ram_ipa = RamIpa::Check).ram_ipa_mode, cache::RAM_IPA_CHECK);
        assert_eq!(w(&|d| d.memory.ram_ipa = RamIpa::Off).ram_ipa_mode, cache::RAM_IPA_OFF);
        assert_eq!(w(&|d| d.memory.fault_around = FaultAround(0)).fault_around, 0);
        assert_eq!(w(&|d| d.memory.fault_around = FaultAround(64)).fault_around, 64);
        assert_eq!(w(&|d| d.translation.pic = Some(Pic::User64)).pic, cache::PIC_USER64);
        assert_eq!(w(&|d| d.translation.pic = Some(Pic::Off)).pic, cache::PIC_OFF);
        assert_eq!(w(&|d| d.translation.pic_test = PicTest::ForgeHalf).pic_test, cache::PIC_TEST_FORGE_HALF);
        assert_eq!(w(&|d| d.translation.stop_at = StopAt::RepSvc).stop_test, cache::STOP_TEST_REP_SVC);
        assert_eq!(w(&|d| d.store.region_bytes = cache::MIN_REGION_CAP).region_cap, cache::MIN_REGION_CAP);
        assert_eq!(w(&|d| d.store.trampoline_test = true).store_test, 1);
        assert_eq!(w(&|d| d.translation.check_block_at = true).check_block_at, 1);
        assert_eq!(w(&|d| d.store.trampoline_watch = vec!["0x10".into(), "20".into()]).store_test_watch, [0x10, 0x20]);
        assert_eq!(w(&|d| d.store.trampoline_watch = vec!["abc".into()]).store_test_watch, [0xabc, 0]);
        assert_eq!(w(&|d| d.translation.guard_stop = Some("1,2,3,4".into())).guard_stop, Some([1, 2, 3, 4]));
        assert!(!w(&|d| d.pool.lookup = false).pool_on);
    }
}

/// `engine.fp`'s value (`--fp`): whether the floating-point mode is accurate (AFP accurate plan chunk 1) or fast (the default).
pub fn parse_fp(text: &str) -> std::result::Result<bool, String> {
    match text {
        "fast" => Ok(false),
        "accurate" => Ok(true),
        other => Err(format!("--fp {other}: fast or accurate")),
    }
}

/// Decides whether an expired guest watchdog window should force the vCPU out.
/// A vCPU parked in `HLT` (`halted_now`), one that parked at least once during the window (`halts_now != *seen_halts`),
/// or one waking from a tickless sleep (`*was_halted`) has made idle progress and gets a fresh window; only a vCPU
/// observed awake at the start and end of a full window with zero `HLT` parks fires `Stop::Watchdog`.
/// Whether a guest stay whose watchdog window just elapsed should trigger a forced [`Stop::Watchdog`] exit.
///
/// Tracks `State::halts` and `State::interrupts` (published by the resident on every `HLT` and delivered IRQ)
/// plus whether the previous check saw `Events::halted != 0`:
/// - An idle Linux vCPU parking via EL1 `wfi` without HVC exits advances `halts` (or is currently halted) and
///   never false-triggers, even if woken by a timer tick at the exact sample instant or after a tickless sleep.
/// - A warm compute-bound Linux vCPU executing >`watchdog` s in EL0/EL1 without an HVC exit or `HLT` advances
///   `interrupts` on every timer tick and never false-triggers.
/// - A bare-metal spin loop (`IF=0`), wedged EL1 resident, or hard-locked guest advances neither counter and
///   still triggers `Watchdog` after one full window.
fn watchdog_guest_expired(
    halted_now: bool,
    halts_now: u64,
    interrupts_now: u64,
    seen_halts: &mut u64,
    seen_interrupts: &mut u64,
    was_halted: &mut bool,
) -> bool {
    if halted_now || halts_now != *seen_halts || interrupts_now != *seen_interrupts {
        *seen_halts = halts_now;
        *seen_interrupts = interrupts_now;
        *was_halted = halted_now;
        return false;
    }
    if *was_halted {
        *was_halted = false;
        return false;
    }
    true
}

/// Runs the vCPU (entered at the resident, see [`enter`]) until it stops; `stop_at` is a RIP at
/// which execution stops at a block boundary (blocks are fetched up to it, and
/// never cached at it, so reaching it is a miss). A vCPU that stays in the guest
/// for `watchdog` without a host exit is forced out ([`Stop::Watchdog`]); host
/// work between exits (compiles) is not counted. `cancelled` (a peer failed) ends the
/// run at the next host exit ([`Stop::Cancelled`]; the supervisor forces the vCPU out).
pub fn run(
    cpu: &Vcpu,
    area: Area,
    compiler: &mut Compiler,
    stop_at: Option<u64>,
    watchdog: Duration,
    requests: &mut Requests,
    stops: &Stops,
    cancelled: &AtomicBool,
    hook: &mut impl Hook,
) -> Result<Stop> {
    // The resident fetches nothing at the stop RIP (the run ends there).
    let mut state: State = area.read_record(exec::STATE_OFFSET);
    state.stop_at = stop_at.unwrap_or(u64::MAX);
    // AFP fallback chunk 1 (plan section 1): `Cpu::no_afp`, once, from the same `supported` value fexc is told (after
    // `debug.translation.hide_features`), before the first lookup or compile; every vCPU's run starts here (the loader's and the
    // drivers' `Cpu` values predate the probe and carry 0).
    state.cpu.no_afp = u64::from(compiler.supported & 1 << AFP == 0);
    // AFP accurate plan chunk 1: the mode, once, in the same place (`code_context` bit 32 is it AND `no_afp`).
    state.cpu.accurate_fp = u64::from(compiler.accurate_fp);
    area.write_record(exec::STATE_OFFSET, state);
    // Perf chunk 10: reuse inside the resident, checked against the host's answers under the reuse check, and never into
    // a range the hook answers at (off when there are more of them than the resident keeps).
    let mut fences = [[0u64; 2]; 4];
    let ranges = hook.fences();
    for (f, r) in fences.iter_mut().zip(&ranges) {
        *f = [r.start, r.end];
    }
    let mode = if ranges.len() > fences.len() {
        cache::REUSE_OFF
    } else if compiler.check_reuse {
        cache::REUSE_CHECK
    } else {
        cache::REUSE_ON
    };
    let control = cache::LOOKUP_OFFSET + cache::CONTROL;
    let at = |field: usize| control + field;
    use std::mem::offset_of;
    // The resident's control words from the debug settings ([`control_words`]; `natemu::debug`).
    let d = area.debug;
    let w = control_words(d, compiler.pic);
    #[cfg(feature = "io-test-hooks")]
    if let Some(words) = w.guard_stop {
        area.write_record(at(offset_of!(cache::Control, guard_stop_test)), words);
    }
    area.write_record(at(offset_of!(cache::Control, reuse)), mode);
    area.write_record(at(offset_of!(cache::Control, pages)), compiler.page_currency);
    area.write_record(at(offset_of!(cache::Control, miss_fast_off)), w.miss_fast_off);
    area.write_record(at(offset_of!(cache::Control, guards_off)), w.guards_off);
    area.write_record(at(offset_of!(cache::Control, low_cr3_off)), w.low_cr3_off);
    area.write_record(at(offset_of!(cache::Control, pcid_slots)), w.pcid_slots);
    area.write_record(at(offset_of!(cache::Control, pcid_check)), w.pcid_check);
    area.write_record(at(offset_of!(cache::Control, pcid_list_max)), w.pcid_list_max);
    area.write_record(at(offset_of!(cache::Control, pcid_subpool)), w.pcid_subpool);
    area.write_record(at(offset_of!(cache::Control, guard_far_test)), w.guard_far_test);
    area.write_record(at(offset_of!(cache::Control, interpreter_off)), w.interpreter_off);
    area.write_record(at(offset_of!(cache::Control, l1_arena_cap)), w.l1_arena_cap);
    area.write_record(at(offset_of!(cache::Control, writable_on_read_off)), w.writable_on_read_off);
    area.write_record(at(offset_of!(cache::Control, ram_ipa_mode)), w.ram_ipa_mode);
    area.write_record(at(offset_of!(cache::Control, fault_around)), w.fault_around);
    area.write_record(at(offset_of!(cache::Control, pic)), w.pic);
    area.write_record(at(offset_of!(cache::Control, pic_test)), w.pic_test);
    area.write_record(at(offset_of!(cache::Control, stop_test)), w.stop_test);
    area.write_record(at(offset_of!(cache::Control, reuse_fences)), fences);
    // K1 `regions`: each region of the code area takes only so much code (`debug.store.region_bytes`; 0: all of it).
    if w.region_cap != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("natemu: debug.store.region_bytes = {}: code placed per region reduced (test hook)", w.region_cap));
    }
    area.write_record(at(offset_of!(cache::Control, region_cap)), w.region_cap);
    // K1 `store`: the store's test hook (`debug.store.trampoline_test`), `Control::store_test`.
    if w.store_test == 1 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("natemu: debug.store.trampoline_test: block entries go through the store's trampoline (test hook)"));
    }
    area.write_record(at(offset_of!(cache::Control, store_test)), w.store_test);
    area.write_record(at(offset_of!(cache::Control, check_block_at)), w.check_block_at);
    area.write_record(at(offset_of!(cache::Control, tier0)), w.tier0);
    area.write_record(at(offset_of!(cache::Control, promotion)), w.promotion);
    area.write_record(at(offset_of!(cache::Control, promotion_threshold)), w.promotion_threshold);
    area.write_record(at(offset_of!(cache::Control, promotion_budget_bytes)), w.promotion_budget_bytes);
    area.write_record(at(offset_of!(cache::Control, promotion_force_rip)), w.promotion_force_rip);
    area.write_record(at(offset_of!(cache::Control, promotion_force_set)), w.promotion_force_set);
    area.write_record(at(offset_of!(cache::Control, promotion_warm_threshold)), w.promotion_warm_threshold);
    area.write_record(at(offset_of!(cache::Control, promotion_hot_threshold)), w.promotion_hot_threshold);
    area.write_record(at(offset_of!(cache::Control, promotion_fallback_samples)), w.promotion_fallback_samples);
    area.write_record(at(offset_of!(cache::Control, multiblock)), w.multiblock);
    area.write_record(at(offset_of!(cache::Control, promotion_region_threshold)), w.promotion_region_threshold);
    if !d.store.trampoline_watch.is_empty() {
        area.write_record(at(offset_of!(cache::Control, store_test_watch)), w.store_test_watch);
    }
    // The template pool (chunk 3): the resident looks in it (mapped read-only at `cache::POOL_VA` by `prepare_with_pool`) unless
    // `debug.pool.lookup` is off (publication without lookup, the A/B of the pool's cost).
    if let Some(pool) = &compiler.pool {
        let layout = pool.layout();
        area.write_record(
            at(offset_of!(cache::Control, pool)),
            if w.pool_on { cache::POOL_ON } else { cache::POOL_OFF },
        );
        area.write_record(
            at(offset_of!(cache::Control, pool_layout)),
            [
                layout.index_slots as u64,
                layout.ring_bytes as u64,
                layout.control_bytes as u64,
            ],
        );
    }
    // When the vCPU last entered the guest (`perf::now`), or [`IN_HOST`] with its exit count while it is in the host: two
    // stores per exit, which the watchdog samples (perf chunk 7; a channel send at each entry and exit woke it twice per
    // exit). Dropping `done` ends it. M2 task D: the watchdog thread forces the vCPU out for its own stop (`forced`) or for an
    // inspection (`inspect`); `serve` tells them apart, and a forced exit asked for by neither (one that arrived after the vCPU
    // had left on its own and was served there) only resumes it.
    let entered = &AtomicU64::new(IN_HOST);
    let (forced, inspect) = (&AtomicBool::new(false), &AtomicBool::new(false));
    let report = compiler.report;
    let (done, ended) = std::sync::mpsc::channel::<()>();
    let id = cpu.id();
    // A halted vCPU (X2: parked in the VM by HLT) is idle, not stuck: the watchdog waits on; the driver decides when a
    // halted vCPU can never wake ([`end_when_halted`]). A scoped thread (R2 review): it borrows the words, and is joined
    // even when `serve` panics (unwinding drops `done` first, which ends it).
    let halted: &AtomicU64 = event_word(
        area.memory,
        area.vcpu,
        std::mem::offset_of!(cache::Events, halted),
    );
    // SIGINFO is taken by a thread that is not running a vCPU (its handler only counts).
    diag::block_inspect_signal();
    std::thread::scope(move |scope| {
        scope.spawn(move || {
            let limit = u64::try_from(watchdog.as_nanos()).unwrap_or(u64::MAX);
            // The entry (or host stay) last seen, when it is next checked, the wait after a check that found it still in the
            // guest (`limit`, then 100 ms: a request racing its entry into `hv_vcpu_run` might not stop it), when it was
            // first seen, when this thread meant to wake, the host stay already reported, and the inspection requests answered.
            let (mut seen, mut due, mut since, mut planned, mut told) = (0, 0, 0, u64::MAX, 0);
            let mut asked = diag::INSPECT.load(SeqCst);
            let request = || area.read_record::<u64>(exec::STATE_OFFSET + std::mem::offset_of!(State, request));
            let halts = || area.read_record::<u64>(exec::STATE_OFFSET + std::mem::offset_of!(State, halts));
            let interrupts = || area.read_record::<u64>(exec::STATE_OFFSET + std::mem::offset_of!(State, interrupts));
            let (mut seen_halts, mut seen_interrupts, mut was_halted) = (halts(), interrupts(), false);
            loop {
                let (t, now) = (entered.load(SeqCst), crate::perf::now());
                let host = t & IN_HOST != 0;
                if t != seen {
                    // In the host it is checked `limit` after it was first seen there.
                    (seen, due, since) = (t, if host { now } else { t }.saturating_add(limit), now);
                    (seen_halts, seen_interrupts, was_halted) = (halts(), interrupts(), false);
                }
                // Woken more than 1 s late (the process was stopped: SIGSTOP, a debugger, a sleeping Mac; CLOCK_UPTIME_RAW ran
                // on): the time since then is no evidence of a hang, so the check starts again.
                if now > planned.saturating_add(1_000_000_000) {
                    due = now.saturating_add(limit);
                }
                let secs = (now - since) as f64 / 1e9;
                if diag::INSPECTING.load(Relaxed) && diag::INSPECT.load(SeqCst) != asked {
                    asked = diag::INSPECT.load(SeqCst);
                    if host {
                        eprint!("{}", diag::report(area, "inspected (it runs on)", diag::At::Host { request: request(), secs }));
                    } else {
                        // `serve` reports it at the forced exit and resumes it.
                        inspect.store(true, SeqCst);
                        exit_vcpus(&mut [id]);
                    }
                } else if host && inspect.swap(false, SeqCst) {
                    // Asked in the guest, but it left before the forced exit and stays in the host: reported here.
                    eprint!("{}", diag::report(area, "inspected (it runs on)", diag::At::Host { request: request(), secs }));
                }
                let wait = if now < due {
                    due - now
                } else if host {
                    // Report only, once per stay (a slow serial sink, Ctrl-S, a full pipe are real waits): the run goes on.
                    let r = request();
                    if report
                        && told != t
                        && !matches!(
                            r,
                            exec::REQUEST_TRANSLATE
                                | exec::REQUEST_CHECK_TRANSLATE
                                | exec::REQUEST_STEP
                        )
                    {
                        told = t;
                        let what = format!("the host-side progress check: no return to the guest for {secs:.1} s (the run goes on)");
                        eprint!("{}", diag::report(area, &what, diag::At::Host { request: r, secs }));
                    }
                    due = now.saturating_add(limit);
                    limit.max(1_000_000)
                } else {
                    let again = if watchdog_guest_expired(
                        halted.load(SeqCst) != 0,
                        halts(),
                        interrupts(),
                        &mut seen_halts,
                        &mut seen_interrupts,
                        &mut was_halted,
                    ) {
                        forced.store(true, SeqCst);
                        exit_vcpus(&mut [id]);
                        100_000_000
                    } else {
                        limit
                    };
                    due = now.saturating_add(again);
                    again
                };
                let wait = if diag::INSPECTING.load(Relaxed) { wait.min(diag::INSPECT_POLL) } else { wait };
                planned = crate::perf::now().saturating_add(wait);
                if ended.recv_timeout(Duration::from_nanos(wait))
                    != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
        let stop = serve(
            cpu, area, compiler, stop_at, requests, stops, entered, forced, inspect, cancelled, hook,
        );
        // M2 task D: the stop's report; none for a power-off or reset the guest asked for, nor for a cancel (another vCPU's
        // stop, which has its own report, or the user's). A vCPU forced out of translated code (the watchdog) has the guest's
        // registers in its own; the bank is current at every other stop, but for a resident stop outside execution (stop 0).
        // A host error ends the vCPU too: reported from where the vCPU last was.
        if report {
            let (what, at) = match &stop {
                Ok(Stop::Power(_) | Stop::Cancelled) => (None, diag::At::Forced(cpu)),
                Ok(stop) => {
                    let el0 = cpu.reg(CPSR).is_ok_and(|c| c & 0xf == 0);
                    let at = match stop {
                        _ if el0 || matches!(stop, Stop::Watchdog { .. }) => diag::At::Forced(cpu),
                        Stop::Resident { stop: 0, .. } => diag::At::Stopped { exact: false },
                        _ => diag::At::Stopped { exact: true },
                    };
                    let name = match stop {
                        Stop::Resident { stop, .. } => format!(" ({})", exec::stop::name(*stop)),
                        _ => String::new(),
                    };
                    (Some(format!("stop {stop:?}{name}")), at)
                }
                Err(e) => (Some(format!("host error: {e}")), diag::At::Forced(cpu)),
            };
            if let Some(what) = what {
                eprint!("{}", diag::report(area, &what, at));
            }
        }
        // ponytail: a cancel the watchdog sent just as the guest exited stays pending on the vCPU and would end its next
        // `hv_vcpu_run` at once; harmless while a vCPU serves one run. Drain it (a zero-length run) if vCPUs get reused.
        drop(done);
        stop
    })
}
/// [`run`]'s `entered` word while the vCPU is in the host (with its exit count below, so each stay is told apart).
const IN_HOST: u64 = 1 << 63;
fn serve(
    cpu: &Vcpu,
    area: Area,
    compiler: &mut Compiler,
    stop_at: Option<u64>,
    requests: &mut Requests,
    stops: &Stops,
    entered: &AtomicU64,
    forced: &AtomicBool,
    inspect: &AtomicBool,
    cancelled: &AtomicBool,
    hook: &mut impl Hook,
) -> Result<Stop> {
    // The host's own stop, once decided: the vCPU was told to park (it drops its shadows first).
    let mut parked = None;
    let v = area.vcpu;
    let mut exits = 0u64;
    // The performance log: each part of the loop is charged to its kind (`perf::Recorder::lap`).
    let lap = |compiler: &mut Compiler, k: usize| {
        if let Some(r) = &mut compiler.perf {
            r.lap(k);
        }
    };
    loop {
        if cancelled.load(SeqCst) {
            return Ok(Stop::Cancelled);
        }
        entered.store(crate::perf::now(), SeqCst);
        stops.in_host[v].store(false, SeqCst);
        lap(compiler, crate::perf::SIGNAL);
        let exit = cpu.run_until_exit();
        lap(compiler, crate::perf::RUN);
        stops.in_host[v].store(true, SeqCst);
        exits += 1;
        entered.store(IN_HOST | exits, SeqCst);
        lap(compiler, crate::perf::SIGNAL);
        let exit = match exit? {
            vm::Exit::Hvc(immediate) => immediate,
            vm::Exit::Cancelled if cancelled.load(SeqCst) => return Ok(Stop::Cancelled),
            // M2 task D: a forced exit the watchdog did not ask for: an inspection's (reported), or a stale one. Hypervisor.framework
            // resumes the vCPU unchanged. The watchdog's own wins over an inspection asked in the same window.
            vm::Exit::Cancelled if !forced.swap(false, SeqCst) => {
                if inspect.swap(false, SeqCst) {
                    eprint!("{}", diag::report(area, "inspected (it runs on)", diag::At::Forced(cpu)));
                }
                continue;
            }
            vm::Exit::Cancelled => {
                let asked = (0..cache::MAX_VCPUS)
                    .filter(|&p| {
                        p != v
                            && record_word(area.memory, p, None).load(SeqCst) & (cache::SHADOWS | cache::DROPS) != 0
                    })
                    .fold(0, |m, p| m | 1 << p);
                return Ok(Stop::Watchdog {
                    pc: cpu.reg(PC)?,
                    el0: cpu.reg(CPSR)? & 0x1f == 0,
                    asked,
                });
            }
        };
        match exit {
            0x49 => {
                let s: Shared = area.read_record(SHARED_OFFSET);
                let state: State = area.read_record(exec::STATE_OFFSET);
                if s.status == natemu_abi::PANIC && s.detail == natemu_abi::FPTRAPS_DETAIL {
                    return Err(crate::probe::fptraps_refusal(s.fpcr_traps).unwrap_or_else(|| "resident stopped on FPCR".into()));
                }
                if !exec::entry_frame_rest_zero(&s.initial) {
                    return Err("the resident's entry frame holds a field it does not write".into());
                }
                return match parked.take() {
                    Some(stop) if state.stop == exec::stop::PARKED => Ok(stop),
                    _ if state.stop == exec::stop::PARKED => Err("vCPU parked unasked".into()),
                    _ => Ok(Stop::Resident {
                        // (The halt's record on stderr: not every driver's report carries it.)
                        stop: {
                            eprintln!(
                                "natemu: resident stop {} native {:x?}",
                                state.stop, state.native
                            );
                            state.stop
                        },
                        status: s.status,
                        detail: s.detail,
                    }),
                };
            }
            exec::TRANSLATE_HVC if parked.is_none() => {}
            other => return Err(format!("unexpected HVC immediate {other:#x}")),
        }
        refill_entropy(area);
        let mut state: State = area.read_record(exec::STATE_OFFSET);
        lap(compiler, crate::perf::EXIT);
        let (step, is_check) = match state.request {
            exec::REQUEST_TRANSLATE => (false, false),
            exec::REQUEST_CHECK_TRANSLATE => (false, true),
            exec::REQUEST_STEP => (true, false),
            // An access is accepted once; a deferred reply resumes the resident's control-only wait.
            exec::REQUEST_DEVICE => {
                // A peer failed after this exit: the device is not accessed (the vCPU ends with the access undone).
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                crate::devices::serve(
                    area,
                    &mut state,
                    requests.devices.as_deref(),
                    &mut requests.pending_device,
                );
                #[cfg(feature = "testing")]
                hook.reply(ReplyKind::Device, area, &mut state);
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::DEVICE);
                continue;
            }
            exec::REQUEST_DEVICE_POLL => {
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                crate::devices::serve_poll(area, &mut state, &mut requests.pending_device);
                #[cfg(feature = "testing")]
                hook.reply(ReplyKind::Device, area, &mut state);
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::DEVICE);
                continue;
            }
            // L3 (amendment): a read reached a non-RAM page: claimed by a device, or unassigned (all-ones shadow, counted).
            exec::REQUEST_PAGE => {
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                crate::devices::serve_page(area, &mut state, requests.devices.as_deref());
                #[cfg(feature = "testing")]
                hook.reply(ReplyKind::Page, area, &mut state);
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::PAGE);
                continue;
            }
            // L3: a port access, made once on the port bus (never parked).
            exec::REQUEST_PORT => {
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                crate::devices::serve_port(area, &mut state, requests.devices.as_deref());
                if let Some(devices) = requests.devices.as_deref().filter(|d| d.power() != 0) {
                    devices.quiesce()?;
                    requests
                        .power_started
                        .get_or_insert_with(std::time::Instant::now);
                    state.reply = exec::REPLY_PORT_POWER;
                }
                #[cfg(feature = "testing")]
                hook.reply(ReplyKind::Port, area, &mut state);
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::PORT);
                continue;
            }
            exec::REQUEST_POWER_POLL => {
                #[cfg(feature = "testing")]
                hook.reply(ReplyKind::Power, area, &mut state);
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                let start = requests
                    .power_started
                    .ok_or("power poll without completed power port access")?;
                let devices = requests
                    .devices
                    .as_deref()
                    .ok_or("power poll without devices")?;
                if devices.quiesce()? {
                    return Ok(Stop::Power(devices.power()));
                }
                // Past the disk call limit: the drain's final full sync is one disk call.
                if start.elapsed() > crate::virtio::DISK_CALL_LIMIT + Duration::from_secs(30) {
                    return Err("device shutdown drain timed out".into());
                }
                state.reply = exec::REPLY_POWER_POLL;
                area.write_record(exec::STATE_OFFSET, state);
                std::thread::yield_now();
                continue;
            }
            // L4a: an EOI broadcast or an ExtINT's INTA cycle, at the interrupt controllers (never parked).
            exec::REQUEST_IRQ => {
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                crate::irq::serve(area, &mut state, requests.devices.as_deref());
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::IRQ);
                continue;
            }
            // K2: an RDRAND found the pool empty; it was topped up above.
            exec::REQUEST_ENTROPY => {
                requests.entropy += 1;
                state.reply = exec::REPLY_ENTROPY;
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::ENTROPY);
                continue;
            }
            // M2 Part 2: the interpreter's decode of the bytes the resident sent (iced alone: no fexc, cache or admission).
            // The run's stops come first, at the instruction's linear address (CS.base + EIP): the caller's stop and the
            // hook's (a stop parks the vCPU, as at a translation request); the run ends before the next one, so the
            // resident caches no record at a stop and asks again there.
            natemu_abi::interp::REQUEST_DECODE => {
                let linear = crate::interp::linear_ip(&state);
                let stop = if Some(linear) == stop_at {
                    Some(Stop::Reached)
                } else {
                    match hook.at(area, linear)? {
                        Some(At::Stop(code)) => Some(Stop::Hooked(code)),
                        // (A test driver's event source posted its event: the instruction there runs as itself.)
                        #[cfg(feature = "testing")]
                        Some(At::System(i)) if i.kind == exec::system::EVENT_HOOK => None,
                        #[cfg(feature = "testing")]
                        Some(At::System(_)) => {
                            return Err(format!("a test hook's system answer at {linear:#x}, in interpreted code").into());
                        }
                        None => None,
                    }
                };
                if let Some(stop) = stop {
                    parked = Some(stop);
                    state.reply = exec::REPLY_PARK;
                    area.write_record(exec::STATE_OFFSET, state);
                    continue;
                }
                let next = hook.boundary(linear).into_iter().chain(stop_at).filter(|&l| l > linear).min();
                crate::interp::serve(area, &mut state, next)?;
                requests.interpreted += 1;
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::INTERPRET);
                continue;
            }
            exec::REQUEST_PROMOTE => {
                if cancelled.load(SeqCst) {
                    return Ok(Stop::Cancelled);
                }
                state.reply = promote_translation(area, compiler, &state, hook)?;
                area.write_record(exec::STATE_OFFSET, state);
                lap(compiler, crate::perf::TRANSLATE);
                continue;
            }
            _ => return Err("translation exit without a request".into()),
        };
        let (began, cr3, rip, gpa, gpa2) = (
            compiler.stamp(),
            state.cpu.cr3,
            state.cpu.rip,
            state.fetch[0],
            state.fetch[1],
        );
        state.reply =
            match translation(area, compiler, &mut state, step, is_check, stop_at, requests, hook)? {
            Ok(reply) => reply,
            Err(stop) => {
                parked = Some(stop);
                exec::REPLY_PARK
            }
        };
        #[cfg(feature = "testing")]
        if parked.is_none() {
            hook.reply(ReplyKind::Translation, area, &mut state);
        }
        area.write_record(exec::STATE_OFFSET, state);
        lap(
            compiler,
            if step {
                crate::perf::STEP
            } else {
                crate::perf::TRANSLATE
            },
        );
        if let Some(r) = &mut compiler.perf {
            r.request(
                cr3,
                rip,
                gpa,
                state.reply,
                began,
                step,
                state.generation,
                state.cpu.code_context(),
                gpa2,
            );
        }
        lap(compiler, crate::perf::LOG_LINE);
    }
}
/// Guest-physical source page frames actually used by a block of `guest_bytes` starting at `rip`:
/// `[fetch[0], u64::MAX]` when the block stays within `rip`'s 4 KiB page, `[fetch[0], fetch[1]]` when it crosses.
fn mapping_frames(rip: u64, guest_bytes: u32, fetch: [u64; 2]) -> [u64; 2] {
    let crosses = (rip & 4095) as usize + guest_bytes as usize > 4096;
    [fetch[0], if crosses { fetch[1] } else { u64::MAX }]
}
/// Collects all host-side cut page offsets in `[0, 4096)` for `page_base = rip & !0xfff` (armed code breakpoints,
/// `stop_at`, `hook.boundary`, and `hook.fences`). Uses inclusive `page_last = page_base | 0xfff` so the top canonical
/// page `0xffff_ffff_ffff_f000` never wraps. Returns `None` if a cut lands at `entry = (rip & 4095) as u16` or if a
/// large fence range spans `> 64` bytes on this page (caller falls back to ordinary single-block translation).
fn region_cuts_in_page(
    rip: u64,
    state: &State,
    stop_at: Option<u64>,
    hook: &impl Hook,
) -> Option<Vec<u16>> {
    let page_base = rip & !0xfff;
    let page_last = page_base | 0xfff;
    let entry = (rip & 4095) as u16;
    let in_page = |addr: u64| (addr >= page_base && addr <= page_last).then(|| (addr - page_base) as u16);
    let mut cuts = Vec::new();
    if state.cpu.dr[5] & 0xff != 0 {
        for b in state.cpu.code_breakpoints() {
            if let Some(o) = in_page(b) {
                cuts.push(o);
            }
        }
    }
    if let Some(o) = stop_at.and_then(in_page) {
        cuts.push(o);
    }
    for range in hook.fences() {
        if range.is_empty() || range.start > page_last || range.end <= page_base {
            continue;
        }
        let lo = if range.start < page_base { 0u16 } else { (range.start - page_base) as u16 };
        let hi = if range.end > page_last { 4096u16 } else { (range.end - page_base) as u16 };
        if (lo <= entry && entry < hi) || hi - lo > 64 {
            return None;
        }
        for o in lo..hi {
            cuts.push(o);
        }
    }
    let mut cursor = Some(page_base.saturating_sub(1));
    while let Some(c) = cursor {
        let Some(b) = hook.boundary(c) else { break };
        if b <= c || b > page_last {
            break;
        }
        if b >= page_base {
            cuts.push((b - page_base) as u16);
        }
        cursor = (b < page_last).then_some(b);
    }
    cuts.sort_unstable();
    cuts.dedup();
    if cuts.binary_search(&entry).is_ok() {
        return None;
    }
    Some(cuts)
}

/// Serves one request: stages the admitted block, or decodes the system instruction at RIP, and fills `state`'s
/// reply fields (returns the reply); or asks for the next page ([`exec::REPLY_NEXT_PAGE`]) when the bytes of RIP's
/// page ran out before the block or its first instruction ended; or returns the vCPU's stop.
fn translation(
    area: Area,
    compiler: &mut Compiler,
    state: &mut State,
    step: bool,
    is_check: bool,
    stop_at: Option<u64>,
    requests: &mut Requests,
    hook: &mut impl Hook,
) -> Result<std::result::Result<u64, Stop>> {
    let rip = state.cpu.rip;
    if Some(rip) == stop_at {
        return Ok(Err(Stop::Reached));
    }
    // (A step request may be at one: X2 steps the instruction after a shadow-setting one.)
    match hook.at(area, rip)? {
        Some(At::Stop(code)) => return Ok(Err(Stop::Hooked(code))),
        #[cfg(feature = "testing")]
        Some(At::System(system)) => {
            state.system = system;
            return Ok(Ok(exec::REPLY_SYSTEM));
        }
        None => {}
    }
    // Stage 2 Variant C direct-RAM region request path (L2): read the 4096-byte page snapshot directly from
    // `area.ram` at `state.fetch[0]` (zero memcpy through `STAGING_VA`), compile & admit, and fall back seamlessly
    // to ordinary single-block `fetched()` + `compiler.compile()` if declined or ineligible. Also serves
    // `REQUEST_CHECK_TRANSLATE` (`is_check`, bypassing `RegionAnswers`) when verifying a reused PIC region.
    if state.region_request != 0
        && !step
        && compiler.max_instructions.is_none()
        && state.cpu.code_mode() == Some(exec::CodeMode::Bits64)
        && state.fetch[0] != u64::MAX
        && state.fetch[0] & 4095 == 0
        && admission::canonical(rip)
    {
        if let Some(cuts) = region_cuts_in_page(rip, state, stop_at, hook) {
            let t = compiler.stamp();
            let mut page = Vec::with_capacity(4096);
            let ok_ram = copy_out(&area.ram, state.fetch[0], 4096, &mut page);
            compiler.charge(crate::perf::FETCH, t);
            if ok_ram {
                compiler.sse_gated = sse_gated(&state.cpu);
                compiler.avx_gated = avx_gated(&state.cpu);
                compiler.set_x87(&state.cpu);
                compiler.x87_guess = 0;
                compiler.alignment_gated = state.cpu.bit_tests_cut();
                compiler.bits32 = false;
                compiler.null_segments = [false; 4];
                compiler.limited_segments = [false; 2];
                compiler.cpl0 = state.cpu.cpl == 0;
                compiler.cpl3 = state.cpu.cpl == 3;
                compiler.tsc = (compiler.cpl0
                    || (compiler.cpl3 && state.cpu.cr4 & exec::CR4_TSD == 0))
                    && crate::clock::frequency() == 24_000_000;
                compiler.runtime_code = false;
                compiler.bulk = !compiler.alignment_gated;
                compiler.push_run = state.cpu.stack_traps < exec::STACK_TRAP_LIMIT;
                compiler.note_gating(state.cpu.code_context())?;
                if let Some(block) = compiler.compile_region_inner(&page, rip, &cuts, !is_check, hook)? {
                    state.relocatable = u64::from(cuts.is_empty() && exec::safe_32bit_window(rip & !0xfff));
                    let t = compiler.stamp();
                    area.copy(exec::STAGING_OFFSET, &block.object);
                    if let Some(objects) = &compiler.objects {
                        let span_lo = if block.object.len() >= size_of::<natemu_abi::code_object::Header>() {
                            let h: natemu_abi::code_object::Header =
                                unsafe { std::ptr::read_unaligned(block.object.as_ptr().cast()) };
                            usize::from(h.span_lo)
                        } else {
                            0
                        };
                        let hi = (span_lo + block.guest_bytes as usize).min(page.len());
                        objects.served(
                            area.vcpu,
                            false,
                            rip,
                            [state.fetch[0], u64::MAX],
                            state.cpu.code_context(),
                            &block.object,
                            &page[span_lo..hi],
                        );
                    }
                    state.system = exec::System::NONE;
                    requests.blocks += 1;
                    if let Some(rips) = &mut requests.rips {
                        rips.insert(rip);
                    }
                    if !is_check {
                        requests.ordinary_blocks += 1;
                        if let Some(mappings) = &mut requests.mappings {
                            mappings.insert((
                                rip,
                                state.cpu.code_context(),
                                [state.fetch[0], u64::MAX],
                            ));
                        }
                    }
                    state.link_points = [exec::LinkPoint::NONE; exec::MAX_LINK_POINTS];
                    state.link_points[..block.links.len()].copy_from_slice(&block.links);
                    state.dispatch_exit = block.dispatch_exit.map_or(0, u64::from);
                    state.rep_exits = 0;
                    state.sti_first = 0;
                    compiler.charge(crate::perf::STAGE, t);
                    return Ok(Ok(exec::REPLY_ADMITTED));
                }
            }
        }
    }
    // Blocks end at the stop RIP and at the hook's next RIP.
    let hooks = hook
        .boundary(rip)
        .into_iter()
        .chain(stop_at)
        .filter(|&l| l > rip)
        .min();
    // S4: and before every armed instruction breakpoint, so each is the first instruction of a block (the resident checks
    // it there); one inside an instruction on this path is never reached and is passed over.
    let mut bp_buf = [0u64; 4];
    let mut bp_len = 0;
    if state.cpu.dr[5] & 0xff != 0 {
        for b in state.cpu.code_breakpoints().filter(|&b| b > rip) {
            bp_buf[bp_len] = b;
            bp_len += 1;
        }
    }
    let (code, more, next_fault, cut, bytes_len, nop_run, call, bytes) = loop {
        let limit = bp_buf[..bp_len].iter().copied().chain(hooks).min();
        let t = compiler.stamp();
        let fetched = fetched(area, state, limit)?;
        compiler.charge(crate::perf::FETCH, t);
        let Fetched {
            bytes,
            more,
            next_fault,
            cut,
        } = match fetched {
            Ok(fetched) => fetched,
            // RIP's page faults: the resident delivers it (`state.fetch_fault`); nothing is compiled.
            Err(Stop::FetchFault(Fault::Page { .. } | Fault::Noncanonical)) => {
                return Ok(Ok(exec::REPLY_FETCH_FAULT));
            }
            Err(stop) => return Ok(Err(stop)),
        };
        compiler.sse_gated = sse_gated(&state.cpu);
        compiler.avx_gated = avx_gated(&state.cpu);
        compiler.set_x87(&state.cpu);
        // M2 task 4: 32-bit code is compiled for the x87 stack top and tags the resident found ([`exec::State::x87_guess`]).
        compiler.x87_guess = if step { 0 } else { state.x87_guess };
        compiler.alignment_gated = state.cpu.bit_tests_cut() && !(step && state.plain_step != 0);
        // M2: the code segment's mode (the resident asks only for 64-bit code and, at CPL 3, 32-bit code with flat
        // segments: `Cpu::compat_refused`), and in 32-bit code the null FS, GS, DS and ES.
        compiler.bits32 = state.cpu.code_mode() == Some(exec::CodeMode::Compat32);
        compiler.null_segments = exec::NULL_SREGS.map(|r| state.cpu.null_segment(r));
        compiler.limited_segments = exec::LIMITED_SREGS.map(|r| state.cpu.limited_segment(r));
        // (The inline CPL-0 forms are 64-bit code's: SWAPGS is #UD outside 64-bit mode; fexc refuses them with --bitness 32.)
        compiler.cpl0 = state.cpu.cpl == 0 && !step && !compiler.bits32;
        compiler.cpl3 = state.cpu.cpl == 3;
        // Perf / Direction 2: plain RDTSC is inline at CPL 0 and in 64-bit CPL 3 when CR4.TSD = 0 (24 MHz counter).
        compiler.tsc = (compiler.cpl0
            || (compiler.cpl3 && !step && !compiler.bits32 && state.cpu.cr4 & exec::CR4_TSD == 0))
            && crate::clock::frequency() == 24_000_000;
        // (64-bit code only, as measured: the prototype's Speedometer boots.)
        compiler.runtime_code = compiler.cpl3
            && !compiler.bits32
            && compiler.disk.is_some()
            && runtime_code(area, rip, bytes.len() as u64);
        compiler.bulk = !step && !compiler.alignment_gated;
        compiler.push_run = state.cpu.stack_traps < exec::STACK_TRAP_LIMIT;
        if !step {
            compiler.note_gating(state.cpu.code_context())?;
        }
        let code = compiler.compile(&bytes, rip, step, hook)?;
        match &code {
            // The instruction at RIP runs past a breakpoint the bytes were cut at.
            Code::None(reason)
                if reason == "partial_decode"
                    && limit != hooks
                    && limit == Some(rip + bytes.len() as u64) =>
            {
                let mut keep = 0;
                for i in 0..bp_len {
                    if Some(bp_buf[i]) != limit {
                        bp_buf[keep] = bp_buf[i];
                        keep += 1;
                    }
                }
                bp_len = keep;
            }
            _ => {
                // Perf chunk 12: a translate request whose block is only no-operation instructions before a system
                // instruction is answered as their run ([`exec::system::NOP_RUN`]): the resident commits it and runs the
                // system instruction in the same entry. The bytes are those fexc translated, and so is the count.
                let nop_run = match &code {
                    Code::Block(b)
                        if !step
                            && !compiler.bits32
                            && b.end_reason
                                == natemu_abi::code_object::end_reason::SYSTEM_INSTRUCTION
                            && b.guest_bytes <= exec::system::MAX_NOP_RUN =>
                    {
                        bytes
                            .get(..b.guest_bytes as usize)
                            .and_then(crate::system::nops)
                            .is_some_and(|n| n == b.guest_insns)
                            .then_some(b.guest_bytes)
                    }
                    _ => None,
                };
                // Compile-ahead measurement (log on only): the block ends in a call (e8, or ff /2), so its end is a return site.
                let call = match &code {
                    Code::Block(b) if compiler.perf.is_some() => bytes
                        .get(b.last as usize..b.guest_bytes as usize)
                        .is_some_and(|t| {
                            let (o, _) = crate::system::opcode_at(t);
                            matches!(t.get(o..), Some([0xe8, ..]))
                                || matches!(t.get(o..), Some([0xff, m, ..]) if m >> 3 & 7 == 2)
                        }),
                    _ => false,
                };
                break (code, more, next_fault, cut, bytes.len(), nop_run, call, bytes);
            }
        }
    };
    let ran_out = match &code {
        Code::Block(b) => b.end_reason == natemu_abi::code_object::end_reason::END_OF_INPUT,
        Code::None(reason) => reason == "partial_decode" || reason == "end_of_input",
        Code::System(_) => false,
    };
    if more && ran_out {
        return Ok(Ok(exec::REPLY_NEXT_PAGE));
    }
    if let Some(length) = nop_run {
        *requests.decodes.entry(exec::system::NOP_RUN).or_default() += 1;
        state.system = exec::System {
            kind: exec::system::NOP_RUN,
            length,
            ..exec::System::NONE
        };
        return Ok(Ok(exec::REPLY_SYSTEM));
    }
    let block = match code {
        Code::Block(block) => block,
        // A step request at a system instruction (X2: after a shadow-setting instruction) gets its decode too.
        Code::System(s) => {
            *requests.decodes.entry(s.kind).or_default() += 1;
            state.system = s;
            return Ok(Ok(exec::REPLY_SYSTEM));
        }
        Code::None(reason) => {
            return Ok(Err(match next_fault {
                // The instruction at RIP continues into a page whose fetch faults: delivered by the resident.
                Some(Fault::Page { .. } | Fault::Noncanonical) if reason == "partial_decode" => {
                    return Ok(Ok(exec::REPLY_FETCH_FAULT));
                }
                Some(fault) if reason == "partial_decode" => Stop::FetchFault(fault),
                _ => Stop::NoCode(reason),
            }));
        }
    };
    // A step reply is exactly one instruction (the resident refuses anything else too).
    if step && (block.guest_insns != 1 || block.guest_bytes > 15) {
        return Err(format!(
            "step at {rip:#x}: {} instructions, {} bytes",
            block.guest_insns, block.guest_bytes
        ));
    }
    // Perf chunk 10, a template for reuse inside the resident (chunk 6's count): fexc's answer here is its answer for the
    // same bytes at any RIP of this half and page offset (the relocation proof) when it depended only on bytes of the
    // block's own pages before their end (so the frames say which), no limit cut them and no halving retry made it.
    let last = rip.wrapping_add(u64::from(block.guest_bytes).max(1) - 1) >> 12;
    // (M2 reuse: 32-bit code's too, but for a unit compiled for an x87 guess: the resident's templates and the pool are found
    // by the code context, which holds the code mode and the null segments and no guess.)
    let template = !step
        && !cut
        && !compiler.guess_read
        && !compiler.halved
        && block.end_reason != natemu_abi::code_object::end_reason::UNSUPPORTED_FORM
        && compiler.read < bytes_len
        && rip.wrapping_add(compiler.read.max(1) as u64 - 1) >> 12 <= last;
    if let Some(r) = &mut compiler.perf {
        r.template = template;
        // Compile-ahead measurement: the block's exits (its link targets and a call's return site), and whether each lies
        // on a page this request fetched (RIP's, or the next one when it was walked).
        let end = rip.wrapping_add(u64::from(block.guest_bytes));
        let fetched = |t: u64| {
            t >> 12 == rip >> 12
                || (state.fetch[1] != u64::MAX && t >> 12 == (rip >> 12).wrapping_add(1))
        };
        r.block = (block.guest_bytes, call);
        for t in block
            .links
            .iter()
            .map(|l| l.target)
            .chain(call.then_some(end))
        {
            if !r.candidates.iter().any(|&(u, _)| u == t) {
                r.candidates.push((t, fetched(t)));
            }
        }
    }
    state.relocatable = u64::from(template);
    let t = compiler.stamp();
    area.copy(exec::STAGING_OFFSET, &block.object);
    if let Some(objects) = &compiler.objects {
        let source = &bytes[..(block.guest_bytes as usize).min(bytes.len())];
        objects.served(area.vcpu, step, rip, state.fetch, state.cpu.code_context(), &block.object, source);
    }
    state.system = exec::System::NONE;
    if !step {
        requests.blocks += 1;
        if let Some(rips) = &mut requests.rips {
            rips.insert(rip);
        }
        if !is_check {
            requests.ordinary_blocks += 1;
            if let Some(mappings) = &mut requests.mappings {
                mappings.insert((
                    rip,
                    state.cpu.code_context(),
                    mapping_frames(rip, block.guest_bytes, state.fetch),
                ));
            }
        }
    }
    state.link_points = [exec::LinkPoint::NONE; exec::MAX_LINK_POINTS];
    state.link_points[..block.links.len()].copy_from_slice(&block.links);
    state.dispatch_exit = block.dispatch_exit.map_or(0, u64::from);
    state.rep_exits = rep_exit_mask(&block);
    state.sti_first = u64::from(block.sti_first);
    compiler.charge(crate::perf::STAGE, t);
    // The template pool (cross-vCPU reuse plan, chunk 2): a template is published after its admission, once per answer; the
    // resident does not read the pool yet.
    compiler.publish(template, state.cpu.code_context(), rip, &block, state.rep_exits);
    Ok(Ok(exec::REPLY_ADMITTED))
}

/// Serves one [`exec::REQUEST_PROMOTE`] from the snapshot staged at [`exec::STAGING_OFFSET`] without modifying
/// `state.cpu` or translation staging, returning [`exec::REPLY_PROMOTE_READY`] or [`exec::REPLY_PROMOTE_DECLINED`].
fn promote_translation(
    area: Area,
    compiler: &mut Compiler,
    state: &State,
    hook: &mut impl Hook,
) -> Result<u64> {
    let req: exec::PromoteRequest = area.read_record(exec::STAGING_OFFSET);
    let page_off = (req.rip & 4095) as usize;
    if req.bytes_len == 0
        || req.bytes_len > 4096
        || page_off + req.bytes_len as usize > 4096
        || req.source_gpa == u64::MAX
        || !req.source_gpa.is_multiple_of(4096)
        || exec::context_bits32(req.context)
    {
        return Err(format!("malformed REQUEST_PROMOTE for {:#x}", req.rip));
    }
    if req.context != state.cpu.code_context() {
        return Ok(exec::REPLY_PROMOTE_DECLINED);
    }
    let mut limit: Option<u64> = None;
    if state.cpu.dr[5] & 0xff != 0 {
        for b in state.cpu.code_breakpoints() {
            if b == req.rip {
                return Ok(exec::REPLY_PROMOTE_DECLINED);
            }
            if b > req.rip {
                limit = Some(limit.map_or(b, |m| m.min(b)));
            }
        }
    }
    let max_bytes = req.bytes_len as usize;
    let bytes_len = limit.map_or(max_bytes, |lim| {
        lim.saturating_sub(req.rip).min(max_bytes as u64) as usize
    });
    if bytes_len == 0 {
        return Ok(exec::REPLY_PROMOTE_DECLINED);
    }

    compiler.sse_gated = sse_gated(&state.cpu);
    compiler.avx_gated = avx_gated(&state.cpu);
    compiler.set_x87(&state.cpu);
    compiler.x87_guess = 0;
    compiler.alignment_gated = state.cpu.bit_tests_cut();
    compiler.bits32 = state.cpu.code_mode() == Some(exec::CodeMode::Compat32);
    if compiler.bits32 {
        return Ok(exec::REPLY_PROMOTE_DECLINED);
    }
    compiler.null_segments = exec::NULL_SREGS.map(|r| state.cpu.null_segment(r));
    compiler.limited_segments = exec::LIMITED_SREGS.map(|r| state.cpu.limited_segment(r));
    compiler.cpl0 = state.cpu.cpl == 0 && !compiler.bits32;
    compiler.cpl3 = state.cpu.cpl == 3;
    compiler.tsc = (compiler.cpl0
        || (compiler.cpl3 && !compiler.bits32 && state.cpu.cr4 & exec::CR4_TSD == 0))
        && crate::clock::frequency() == 24_000_000;
    // Do not read Control::fetched (only populated by ordinary REQUEST_TRANSLATE fetch walks).
    compiler.runtime_code = false;
    compiler.bulk = !compiler.alignment_gated;
    compiler.push_run = state.cpu.stack_traps < exec::STACK_TRAP_LIMIT;
    compiler.note_gating(req.context)?;

    let t0 = crate::clock::now();
    let code = compiler.compile(&req.bytes[..bytes_len], req.rip, false, hook)?;
    let compile_ticks = crate::clock::now().saturating_sub(t0);

    let block = match code {
        Code::Block(b)
            if b.end_reason != natemu_abi::code_object::end_reason::END_OF_INPUT
                && b.end_reason != natemu_abi::code_object::end_reason::UNSUPPORTED_FORM
                && !b.sti_first =>
        {
            b
        }
        Code::Block(_) | Code::System(_) | Code::None(_) => {
            return Ok(exec::REPLY_PROMOTE_DECLINED);
        }
    };
    if block.guest_bytes == 0
        || page_off + block.guest_bytes as usize > 4096
        || exec::PROMOTE_OBJECT_OFFSET
            .checked_add(block.object.len())
            .is_none_or(|e| e > exec::STAGING_BYTES)
    {
        return Ok(exec::REPLY_PROMOTE_DECLINED);
    }
    let last = req.rip.wrapping_add(u64::from(block.guest_bytes) - 1) >> 12;
    let template = limit.is_none()
        && !compiler.guess_read
        && !compiler.halved
        && compiler.read < bytes_len
        && req.rip.wrapping_add(compiler.read.max(1) as u64 - 1) >> 12 <= last;
    if req.is_pic != 0 && !template {
        return Ok(exec::REPLY_PROMOTE_DECLINED);
    }

    let mut links = [exec::LinkPoint::NONE; exec::MAX_LINK_POINTS];
    links[..block.links.len()].copy_from_slice(&block.links);
    let rep_exits = rep_exit_mask(&block);
    let reply = exec::PromoteReply {
        rip: req.rip,
        context: req.context,
        source_gpa: req.source_gpa,
        page_gen: req.page_gen,
        bytes_len: req.bytes_len,
        relocatable: u32::from(template),
        sti_first: u32::from(block.sti_first),
        dispatch_exit: block.dispatch_exit.unwrap_or(0),
        object_len: block.object.len() as u32,
        rep_exits,
        compile_ticks,
        link_points: links,
    };
    area.write_record(exec::STAGING_OFFSET, reply);
    area.copy(exec::STAGING_OFFSET + exec::PROMOTE_OBJECT_OFFSET, &block.object);
    if let Some(objects) = &compiler.objects {
        let source = &req.bytes[..(block.guest_bytes as usize).min(bytes_len)];
        objects.served(
            area.vcpu,
            false,
            req.rip,
            [req.source_gpa, u64::MAX],
            req.context,
            &block.object,
            source,
        );
    }
    compiler.publish(template, req.context, req.rip, &block, rep_exits);
    Ok(exec::REPLY_PROMOTE_READY)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Test scaffolding for the S1 protocol tests: a page's generation bumped (latching `gen_wrapped` when it wraps to 0).
    fn invalidate_page_gen(gens: &[AtomicU32], gpa: u64, gen_wrapped: &mut u64) {
        if let Some(g) = gens.get((gpa >> 12) as usize)
            && g.fetch_add(1, SeqCst).wrapping_add(1) == 0
        {
            *gen_wrapped = 1;
        }
    }
    /// Test scaffolding: a table's epoch advanced as a reclamation does (`cache::reclaim_store_stopped`), the table cleared
    /// when the epoch reaches a multiple of `EPOCHS`.
    fn advance_shared_epoch(table: &natemu_abi::shared::Table<'_>, epoch: &mut u64, gen_wrapped: &mut u64) {
        *epoch = epoch.wrapping_add(1);
        if *epoch % natemu_abi::shared::EPOCHS == 0 {
            table.clear();
        }
        *gen_wrapped = 0;
    }
    use crate::publisher::Published;
    #[test]
    fn mapping_frames_excludes_unused_second_page() {
        assert_eq!(mapping_frames(0x1ff0, 16, [0x1000, 0x2000]), [0x1000, u64::MAX]);
        assert_eq!(mapping_frames(0x1ff0, 17, [0x1000, 0x2000]), [0x1000, 0x2000]);
        assert_eq!(mapping_frames(0x1fff, 0, [0x1000, 0x2000]), [0x1000, u64::MAX]);
    }
    #[test]
    fn frame_alias_entropy_selects_full_slot_and_fails_closed() {
        for word in [0, 4095, 4096, (1 << 21) - 1, 1 << 21, 1 << 30, u64::MAX] {
            let va = random_guest_state_alias(|bytes| {
                *bytes = word.to_ne_bytes();
                0
            })
            .unwrap();
            assert!(exec::guest_state_alias_valid(va));
            assert_eq!(
                va,
                exec::GUEST_STATE_SLOT.start + (word & ((1 << 39) - 4096))
            );
        }
        assert_eq!(
            random_guest_state_alias(|bytes| {
                *bytes = u64::MAX.to_ne_bytes();
                0
            })
            .unwrap(),
            exec::GUEST_STATE_SLOT.end - 4096
        );
        assert!(
            random_guest_state_alias(|bytes| {
                *bytes = [0xff; 8];
                -1
            })
            .is_err()
        );
        // Reject invalid overrides before loading a resident or allocating memory.
        for va in [
            0,
            exec::GUEST_STATE_SLOT.start + 1,
            exec::GUEST_STATE_SLOT.end,
        ] {
            assert!(
                prepare_at_alias("missing-resident", cache::CODE_BYTES, 1, cache::BLOCK, va, false, &[], shadow::POOL_MAX_PAGES, None, Arc::default())
                    .err()
                    .unwrap()
                    .starts_with("guest-state alias")
            );
        }
    }

    /// The former K1 formatter, the reference for [`K1`]'s serialization.
    fn old_k1_stats(area: Area) -> String {
        let c: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        const NAMES: [&str; 8] = ["UC", "WC", "2", "3", "WT", "WP", "WB", "UC-"];
        let types: Vec<String> = (0..8)
            .filter(|&t| c.memory_types[t] != 0)
            .map(|t| format!("\"{}\":{}", NAMES[t], c.memory_types[t]))
            .collect();
        // Perf chunk 12: system instructions by kind ([count, transaction us]) and by the resident bucket that reached them.
        let kinds: Vec<String> = (0..128)
            .filter(|&k| c.system_counts[k] != 0)
            .map(|k| {
                format!(
                    "\"{k:#x}\":[{},{}]",
                    c.system_counts[k],
                    ticks_ns(c.system_ticks[k]) / 1000
                )
            })
            .collect();
        let declined: Vec<String> = natemu_abi::execution::perf::SYS_FAST_DECLINE_NAMES
            .iter()
            .zip(c.sys_fast_declined)
            .map(|(name, count)| format!("\"{name}\":{count}"))
            .collect();
        let from: Vec<String> = (0..32)
            .filter(|&b| c.system_from[b] != 0)
            .map(|b| {
                format!(
                    "\"{}\":{}",
                    natemu_abi::execution::perf::from_name(b),
                    c.system_from[b]
                )
            })
            .collect();
        format!(
            "{{\"cr3_loads\":{},\"global_flushes\":{},\"invlpgs\":{},\"revalidated\":{},\"remapped\":{},\"capacity_flushes\":{},\"killed\":{},\"unvalidated\":{},\"tlb_us\":{},\"invlpg_us\":{},\"page_faults\":{},\"page_fault_us\":{},\"scanned\":{},\"memory_types\":{{{}}},\"uncached\":{{\"steps\":{},\"resident\":{}}},\"l1_switches\":{},\"l1_clears\":{},\"flushes\":{},\"flush_us\":{},\"full\":{:?},\"used\":[{},{}],\"peak\":{:?},\"capacity\":[{},{}],\"reuse\":{{\"copies\":{},\"refused\":{:?},\"checks\":{}}},\"slot_writes\":{},\"kept_resets\":{},\"l1_counts\":{:?},\"dispatch_misses\":0,\"systems\":{{\"kinds\":{{{}}},\"from\":{{{}}},\"chained\":{},\"declined\":{{{}}}}},\"pic\":{:?}}}",
            c.cr3_loads,
            c.global_flushes,
            c.invlpgs,
            c.revalidated,
            c.remapped,
            c.capacity_flushes,
            c.killed,
            c.unvalidated,
            ticks_ns(c.tlb_ticks) / 1000,
            ticks_ns(c.invlpg_ticks) / 1000,
            c.page_faults,
            ticks_ns(c.page_fault_ticks) / 1000,
            c.scanned,
            types.join(","),
            c.uncached_steps,
            c.uncached_resident,
            c.l1_switches,
            c.l1_clears,
            c.flushes,
            ticks_ns(c.flush_ticks) / 1000,
            c.full,
            c.store_code_used,
            c.meta_used,
            [c.peak[0].max(c.store_code_used), c.peak[1].max(c.meta_used)],
            c.store_regions * cache::store::REGION_CODE,
            cache::META_BYTES,
            c.reuse_copies,
            c.reuse_refused,
            c.reuse_checks,
            c.slot_writes,
            c.kept_resets,
            c.l1_counts,
            kinds.join(","),
            from.join(","),
            c.system_chained,
            declined.join(","),
            c.pic_counts
        )
    }

    #[test]
    fn sys_fast_declines_do_not_count_as_system_instructions() {
        use natemu_abi::execution::{perf::SysFastDecline, system};
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let ram = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let offset = cache::LOOKUP_OFFSET + cache::CONTROL;
        let mut c: cache::Control = area.read_record(offset);
        // All old aliases, including the presently unused 0x7f, remain genuine kind slots.
        for (n, kind) in [
            system::MASKMOV,
            system::ROTATE,
            system::DOUBLE_SHIFT16,
            0x7f,
        ]
        .into_iter()
        .enumerate()
        {
            c.system_counts[kind as usize] = 10 + n as u64;
        }
        let counts = c.system_counts;
        for (n, reason) in [
            SysFastDecline::NotCurrent,
            SysFastDecline::Boundary,
            SysFastDecline::Other,
            SysFastDecline::After,
        ]
        .into_iter()
        .enumerate()
        {
            for _ in 0..=n {
                // This is the same increment used by the perf resident's declined() path.
                c.record_sys_fast_decline(reason);
            }
            assert_eq!(c.system_counts, counts);
            assert_eq!(c.system_ticks, [0; 128]);
        }
        assert_eq!(c.sys_fast_declined, [1, 2, 3, 4]);
        area.write_record(offset, c);
        let output = serde_json::to_string(&k1_stats(area)).unwrap();
        let systems = &serde_json::from_str::<serde_json::Value>(&output).unwrap()["systems"];
        assert_eq!(
            serde_json::to_string(&systems["kinds"]).unwrap(),
            r#"{"0x7c":[10,0],"0x7d":[11,0],"0x7e":[12,0],"0x7f":[13,0]}"#
        );
        // In the names' order (serde_json's map would sort them).
        assert!(
            output.contains(r#""declined":{"not_current":1,"boundary":2,"other":3,"after":4}"#)
        );
    }

    #[test]
    fn k1_matches_the_former_format() {
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let ram = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let empty: serde_json::Value = serde_json::from_str(&old_k1_stats(area)).unwrap();
        let mut now = serde_json::to_value(k1_stats(area)).unwrap();
        now.as_object_mut().unwrap().remove("pool");
        assert_eq!(now.as_object_mut().unwrap().remove("tail"), Some(serde_json::to_value([0_u64; cache::tail::COUNTS]).unwrap()));
        // The code-size study's record is newer than the reference formatter: it counts live blocks with code of their own,
        // and no block exists here.
        assert_eq!(now.as_object_mut().unwrap().remove("code_size").unwrap(), serde_json::json!([0, 0, 0, 0, 0]));
        now.as_object_mut().unwrap().remove("segments");
        // (So are the page-fault scan's counters, `perf` builds only.)
        for k in ["page_fault_scanned", "scanned_instances", "scanned_stale", "chain_dropped", "relisted", "ctr_el0", "barrier_epoch", "barrier_requests", "barrier_joins"] {
            assert_eq!(now.as_object_mut().unwrap().remove(k), Some(serde_json::json!(0)), "{k}");
        }
        // (And the regions' record: no store regions, no fill point.)
        assert_eq!(now.as_object_mut().unwrap().remove("regions"), Some(serde_json::json!([0, 0])));
        // (And the store's: no regions, the test hook's counts zero.)
        assert_eq!(now.as_object_mut().unwrap().remove("store"), Some(serde_json::json!([0, 0, 0, 0])));
        // (And U2/U3's counters, always written: `k1_always_reports_every_unified_counter`.)
        assert!(now.as_object_mut().unwrap().remove("unified").is_some());
        assert_eq!(empty, now);
        let offset = cache::LOOKUP_OFFSET + cache::CONTROL;
        let mut c: cache::Control = area.read_record(offset);
        let mut n = 0;
        let mut next = || {
            n += 1_000_003;
            n
        };
        for field in [
            &mut c.cr3_loads,
            &mut c.global_flushes,
            &mut c.invlpgs,
            &mut c.revalidated,
            &mut c.remapped,
            &mut c.capacity_flushes,
            &mut c.killed,
            &mut c.unvalidated,
            &mut c.tlb_ticks,
            &mut c.invlpg_ticks,
            &mut c.page_faults,
            &mut c.page_fault_ticks,
            &mut c.scanned,
            &mut c.uncached_steps,
            &mut c.uncached_resident,
            &mut c.l1_switches,
            &mut c.l1_clears,
            &mut c.flushes,
            &mut c.flush_ticks,
            &mut c.store_code_used,
            &mut c.meta_used,
            &mut c.store_regions,
            &mut c.reuse_copies,
            &mut c.reuse_checks,
            &mut c.slot_writes,
            &mut c.kept_resets,
            &mut c.system_chained,
        ] {
            *field = next();
        }
        c.tails = std::array::from_fn(|_| next());
        c.full = [1, 0, 1];
        c.peak = [u64::MAX, 0];
        c.reuse_refused = [1, 2, 3, 4, 5];
        c.sys_fast_declined = [9, 0, 8, 7];
        (c.memory_types[0], c.memory_types[6], c.memory_types[7]) = (3, 4, 5);
        (
            c.system_counts[0x0f],
            c.system_ticks[0x0f],
            c.system_counts[0x7f],
        ) = (6, 240_000, 1);
        (c.system_from[0], c.system_from[5], c.system_from[31]) = (2, 3, 4);
        area.write_record(offset, c);
        let old: serde_json::Value = serde_json::from_str(&old_k1_stats(area)).unwrap();
        let mut new = serde_json::to_value(k1_stats(area)).unwrap();
        assert_eq!(new.as_object_mut().unwrap().remove("tail"), Some(serde_json::json!(c.tails)));
        // (The pool's counters are newer than the reference formatter.)
        assert_eq!(new.as_object_mut().unwrap().remove("pool").unwrap()["probes"], 0);
        // (So is the code-size record: no block record exists here, so every count is 0.)
        assert_eq!(new.as_object_mut().unwrap().remove("code_size").unwrap(), serde_json::json!([0, 0, 0, 0, 0]));
        new.as_object_mut().unwrap().remove("segments");
        for k in ["page_fault_scanned", "scanned_instances", "scanned_stale", "chain_dropped", "relisted", "ctr_el0", "barrier_epoch", "barrier_requests", "barrier_joins"] {
            assert_eq!(new.as_object_mut().unwrap().remove(k), Some(serde_json::json!(0)), "{k}");
        }
        new.as_object_mut().unwrap().remove("regions");
        new.as_object_mut().unwrap().remove("store");
        new.as_object_mut().unwrap().remove("unified");
        assert_eq!(old, new);
    }

    /// Page-currency chunk 0: the study's counters appear in the K1 stats only when a `page-study` resident wrote some (so every
    /// other build's stats keep their form), by caller, in the order `natemu_abi::page_study::Counts` documents.
    #[test]
    fn k1_always_reports_every_unified_counter() {
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let ram = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let offset = cache::LOOKUP_OFFSET + cache::CONTROL;
        let v = serde_json::to_value(k1_stats(area)).unwrap();
        let u = v.get("unified").expect("unified, with every counter zero");
        for name in [
            "adoptions", "adoption_refills", "lost_cases", "admit_stale", "admit_flushed", "refusals", "refusals_debug", "spec_misses", "kills",
            "kill_kicks", "drains", "drained_entries", "ctlb_drained", "gen16_wraps", "lin_walked", "pool_calls",
            "pool_calls_after_reset", "link_trips", "links_local", "links_guarded", "links_checked", "links_deferred_synced",
            "links_armed", "links_lost", "links_far", "guard_misses", "guard_miss_dead",
        ] {
            assert_eq!(u[name], 0, "{name}");
        }
        for cause in cache::unified::EMPTIED {
            assert_eq!(u["l1_emptied"][cause], 0, "{cause}");
        }
        for cause in cache::unified::RESETS {
            assert_eq!(u["resets"][cause], 0, "{cause}");
        }
        for form in cache::unified::FORMS {
            assert_eq!(u["transfers"][form], serde_json::json!([0, 0]), "{form}");
        }
        let mut c: cache::Control = area.read_record(offset);
        c.unified.adoptions = 3;
        c.unified.resets[cache::unified::RESET_L2] = 2;
        c.unified.transfers[cache::unified::GUARDED] = [4, 5];
        area.write_record(offset, c);
        let v = serde_json::to_value(k1_stats(area)).unwrap();
        assert_eq!(v["unified"]["adoptions"], 3);
        assert_eq!(v["unified"]["resets"]["l2"], 2);
        assert_eq!(v["unified"]["transfers"]["guarded"], serde_json::json!([4, 5]));
    }
    #[test]
    fn k1_reports_the_page_study_counters_only_when_written() {
        use natemu_abi::page_study::{B_ALL, B_GLOBAL, C_USER, PLACE, REVAL};
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let ram = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        assert!(
            serde_json::to_value(k1_stats(area)).unwrap().get("page_study").is_none(),
            "a plain resident writes none"
        );
        let offset = cache::LOOKUP_OFFSET + cache::CONTROL;
        let mut c: cache::Control = area.read_record(offset);
        c.page_study.calls = [7, 3];
        c.page_study.hit_4k[REVAL] = 5;
        c.page_study.class_hits[PLACE][C_USER] = 2;
        c.page_study.disagree_frame = 1;
        c.page_study.blocks[B_ALL] = 4;
        c.page_study.blocks_hit[B_GLOBAL] = 1;
        c.page_study.walk_count[PLACE][1] = 9;
        area.write_record(offset, c);
        let k = serde_json::to_value(k1_stats(area)).unwrap();
        let p = &k["page_study"];
        assert_eq!((p["calls"][0].as_u64(), p["calls"][1].as_u64()), (Some(7), Some(3)));
        assert_eq!(p["hit_4k"][0].as_u64(), Some(5));
        assert_eq!(p["class_hits"][1][2].as_u64(), Some(2));
        assert_eq!(p["disagree_frame"].as_u64(), Some(1));
        assert_eq!((p["blocks"][0].as_u64(), p["blocks_hit"][1].as_u64()), (Some(4), Some(1)));
        assert_eq!(p["walk_count"][1][1].as_u64(), Some(9));
    }

    #[test]
    fn sys_l2_saturation_and_k1_systems_dropped() {
        use super::runtime_cache_s1::{is_sys_l2_kind, sys_l2_find_in, sys_l2_insert_in};
        use std::cell::UnsafeCell;

        for kind in [
            exec::system::SYSCALL,
            exec::system::SYSRET,
            exec::system::SYSENTER,
            exec::system::INT,
            exec::system::IRET,
        ] {
            assert!(is_sys_l2_kind(kind), "syscall-class kind {kind} should enter SYS_L2");
        }
        for kind in [
            exec::system::RDMSR,
            exec::system::WRMSR,
            exec::system::CPUID,
            exec::system::INVLPG,
            exec::system::MOV_TO_CR,
            exec::system::MOV_FROM_CR,
        ] {
            assert!(!is_sys_l2_kind(kind), "non-syscall kind {kind} must not pollute SYS_L2");
        }

        let max = cache::SYS_L2_MAX;
        let mut table = vec![[0u64; 2]; cache::SYS_L2_ENTRIES];
        let mut entries = 0u64;
        let mut dropped = 0u64;
        let context = 7u64;
        let gens: Vec<AtomicU32> = (0..4).map(|_| AtomicU32::new(1)).collect();
        let mut blocks: Vec<UnsafeCell<cache::Block>> = (0..=max + 2)
            .map(|_| UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0)))
            .collect();

        for i in 1..=max {
            let rip = 0x7f00_0000_0000 + ((i as u64) << 4);
            let id = i as u32;
            *blocks[i].get_mut() = test_block(rip, 1 << 12, u64::MAX, context, cache::SYSTEM, [1, 0], cache::BLOCK_READY);
            sys_l2_insert_in(&mut table, &mut entries, &mut dropped, rip, context, id);
        }
        assert_eq!(entries, max as u64);
        assert_eq!(dropped, 0);

        // Re-inserting an existing (rip, id) is a no-op even at SYS_L2_MAX.
        let sample_rip = 0x7f00_0000_0010u64;
        sys_l2_insert_in(&mut table, &mut entries, &mut dropped, sample_rip, context, 1);
        assert_eq!(entries, max as u64);
        assert_eq!(dropped, 0);

        // Overflowing past SYS_L2_MAX increments sys_l2_dropped without inserting into SYS_L2.
        let overflow_rip = 0x7f00_1000_0000u64;
        let overflow_id = (max + 1) as u32;
        *blocks[overflow_id as usize].get_mut() =
            test_block(overflow_rip, 1 << 12, u64::MAX, context, cache::SYSTEM, [1, 0], cache::BLOCK_READY);
        sys_l2_insert_in(&mut table, &mut entries, &mut dropped, overflow_rip, context, overflow_id);
        sys_l2_insert_in(&mut table, &mut entries, &mut dropped, overflow_rip + 16, context, (max + 2) as u32);
        assert_eq!(entries, max as u64);
        assert_eq!(dropped, 2);

        let hit = sys_l2_find_in(
            &table,
            sample_rip,
            context,
            |id| unsafe { &*blocks[id as usize].get() },
            &gens,
            0,
        );
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().rip, sample_rip);
        assert!(sys_l2_find_in(
            &table,
            overflow_rip,
            context,
            |id| unsafe { &*blocks[id as usize].get() },
            &gens,
            0,
        )
        .is_none());

        // Global flush / generation invalidation misses in sys_l2_find_in.
        gens[1].fetch_add(1, std::sync::atomic::Ordering::Release);
        assert!(sys_l2_find_in(
            &table,
            sample_rip,
            context,
            |id| unsafe { &*blocks[id as usize].get() },
            &gens,
            0,
        )
        .is_none());
        table.fill([0, 0]);
        assert!(sys_l2_find_in(
            &table,
            sample_rip,
            context,
            |id| unsafe { &*blocks[id as usize].get() },
            &[const { AtomicU32::new(1) }; 4],
            0,
        )
        .is_none());

        // K1Systems JSON serialization omits "dropped" when 0 and emits it when nonzero.
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let ram = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let zero_json = serde_json::to_value(k1_stats(area)).unwrap();
        assert!(zero_json["systems"].get("dropped").is_none());

        let offset = cache::LOOKUP_OFFSET + cache::CONTROL;
        let mut c: cache::Control = area.read_record(offset);
        c.sys_l2_dropped = dropped;
        area.write_record(offset, c);
        let nonzero_json = serde_json::to_value(k1_stats(area)).unwrap();
        assert_eq!(nonzero_json["systems"].get("dropped"), Some(&serde_json::json!(2)));
    }

    #[test]
    fn reset_sys_l2_preserves_dropped_across_resets() {
        use super::runtime_cache_s1::reset_sys_l2;

        let mut c: cache::Control = unsafe { std::mem::zeroed() };
        let mut table_bytes = vec![0xa5u8; cache::SYS_L2_ENTRIES * 16];
        c.sys_l2_entries = 3;
        c.sys_l2_dropped = 7;

        reset_sys_l2(&mut c, &mut table_bytes);
        assert_eq!(c.sys_l2_entries, 0);
        assert_eq!(c.sys_l2_dropped, 7);
        assert!(table_bytes.iter().all(|&b| b == 0));

        table_bytes[0] = 0x5a;
        reset_sys_l2(&mut c, &mut table_bytes);
        assert_eq!(c.sys_l2_entries, 0);
        assert_eq!(c.sys_l2_dropped, 7);
        assert_eq!(table_bytes[0], 0x5a);
    }

    /// Changes every answer `c` keeps (no other reference is held between compiles).
    fn edit(c: &mut Compiler, f: impl Fn(&mut Entry)) {
        // (The moved index's references go: the answers are changed in place.)
        for m in &c.answers.moved {
            m.lock().unwrap().clear();
        }
        for s in &c.answers.shards {
            let s = &mut *s.lock().unwrap();
            for e in s.cache.values_mut().flatten() {
                f(Arc::get_mut(&mut e.entry).unwrap());
            }
        }
    }
    fn hit(
        a: &Answers,
        bytes: &[u8],
        rip: u64,
        limit: Option<u32>,
        gating: &[u64; GATING],
    ) -> Option<Arc<Entry>> {
        a.find(bytes, rip, limit, gating).0
    }
    /// Option (d): an answer's kept admitted form is reused, without admission, only where it is admission's decision.
    /// `supported = 0` makes admission refuse every object, so an `Ok` after it is a reuse (the control: it refuses).
    mod kept_form {
        use super::*;
        const USER: &[u8] = include_bytes!("../tests/relocation/user.src");
        const A: (&[u8], u64) = (include_bytes!("../tests/relocation/user-7f1234567100.obj"), 0x7f12_3456_7100);
        const B: (&[u8], u64) = (include_bytes!("../tests/relocation/user-7f1234568100.obj"), 0x7f12_3456_8100);

        fn compiler() -> Compiler {
            let mut c = Compiler::with_features(Path::new("/nonexistent"), u64::MAX, None);
            c.shape = true;
            c
        }
        fn kept_entry(prefix: usize) -> Entry {
            Entry {
                rip: A.1,
                tag: 0,
                owner: 0,
                read: 0,
                gating: [0; GATING],
                prefix: USER[..prefix].into(),
                whole: false,
                answer: Answer::Object(A.0.to_vec()),
                kept: Default::default(),
                published: AtomicU64::new(0),
            }
        }
        fn block(c: &Compiler, answer: &Answer, e: &Entry, rip: u64) -> Result<admission::Admitted> {
            match c.answered(answer, USER, rip, &mut (), Some(e), None)? {
                Ok(Code::Block(b)) => Ok(b),
                _ => panic!("not a block"),
            }
        }
        fn fresh(c: &Compiler, object: &[u8], rip: u64) -> admission::Admitted {
            admission::admit(object, rip, USER, u64::MAX, c.shape, c.cpl0).unwrap()
        }

        #[test]
        fn same_rip_hit_reuses_the_kept_form() {
            let mut c = compiler();
            let e = kept_entry(USER.len());
            let first = block(&c, &e.answer, &e, A.1).unwrap();
            assert!(e.kept.get().is_some());
            assert_eq!(first, fresh(&c, A.0, A.1));
            c.supported = 0;
            assert!(admission::admit(A.0, A.1, USER, 0, true, false).is_err(), "control");
            assert_eq!(block(&c, &e.answer, &e, A.1).unwrap(), first);
        }

        #[test]
        fn other_cpl0_bulk_shape_or_a_short_prefix_admit() {
            let mut c = compiler();
            let e = kept_entry(USER.len());
            block(&c, &e.answer, &e, A.1).unwrap();
            let short = kept_entry(1);
            block(&c, &short.answer, &short, A.1).unwrap();
            assert!((short.prefix.len() as u32) < short.kept.get().unwrap().form.guest_bytes);
            c.supported = 0;
            assert!(block(&c, &short.answer, &short, A.1).is_err(), "short prefix");
            // The boundary: a prefix of exactly the block's guest bytes reuses, one byte less does not.
            let g = e.kept.get().unwrap().form.guest_bytes as usize;
            let (exact, less) = (kept_entry(g), kept_entry(g - 1));
            for x in [&exact, &less] {
                c.supported = u64::MAX;
                block(&c, &x.answer, x, A.1).unwrap();
            }
            c.supported = 0;
            assert!(block(&c, &exact.answer, &exact, A.1).is_ok(), "prefix == guest bytes");
            assert!(block(&c, &less.answer, &less, A.1).is_err(), "prefix < guest bytes");
            let flips: [fn(&mut Compiler); 3] = [|c| c.cpl0 = true, |c| c.bulk = true, |c| c.shape = false];
            for flip in flips {
                let mut d = compiler();
                d.supported = 0;
                flip(&mut d);
                assert!(block(&d, &e.answer, &e, A.1).is_err());
            }
            assert!(block(&c, &e.answer, &e, A.1).is_ok(), "control");
        }

        /// An entry whose kept form is wrong (one more guest instruction than admission gives).
        fn forged(c: &Compiler) -> Entry {
            let e = kept_entry(USER.len());
            block(c, &e.answer, &e, A.1).unwrap();
            let k = e.kept.get().unwrap();
            let form = admission::Admitted { guest_insns: k.form.guest_insns + 1, ..k.form.clone() };
            let f = kept_entry(USER.len());
            f.kept.set(Box::new(Kept { cpl0: k.cpl0, tsc: k.tsc, bulk: k.bulk, shape: k.shape, form })).ok().unwrap();
            f
        }

        /// A form kept from another RIP's admission is never used: only the answer's own RIP keeps one.
        #[test]
        fn only_the_answers_own_rip_keeps_a_form() {
            let mut c = compiler();
            let e = kept_entry(USER.len());
            let moved = e.answer.at(A.1, B.1).unwrap();
            block(&c, &moved, &e, B.1).unwrap();
            assert!(e.kept.get().is_none());
            c.supported = 0;
            assert!(block(&c, &e.answer, &e, A.1).is_err());
        }

        /// Under the reuse check a kept form that is not admission's is an error, at its RIP and at another.
        #[test]
        fn reuse_check_catches_a_forged_kept_form() {
            let mut c = compiler();
            let e = forged(&c);
            // Used without the check, the forged form is what comes out (the control: the check is what catches it).
            c.supported = 0;
            assert_ne!(block(&c, &e.answer, &e, A.1).unwrap(), fresh(&c, A.0, A.1));
            c.supported = u64::MAX;
            c.check_reuse = true;
            assert!(block(&c, &e.answer, &e, A.1).is_err());
            let moved = e.answer.at(A.1, B.1).unwrap();
            assert!(block(&c, &moved, &e, B.1).is_err());
            // The honest form passes the check.
            let honest = kept_entry(USER.len());
            block(&c, &honest.answer, &honest, A.1).unwrap();
            assert!(block(&c, &honest.answer, &honest, A.1).is_ok());
        }

        /// The same through `reuse`, whose other-RIP arm would take the error for a relocation fallback (needs fexc, as the
        /// reuse check asks it for its own answer).
        #[test]
        fn reuse_at_another_rip_under_the_check_is_an_error() {
            let Some(fexc) = std::env::var_os("FEXC") else {
                return;
            };
            let mut c = Compiler::with_features(Path::new(&fexc), u64::MAX, None);
            c.shape = true;
            c.check_reuse = true;
            c.compile(USER, A.1, false, &mut ()).unwrap();
            let honest = c.answers.find(USER, A.1, None, &c.gating()).0.unwrap();
            assert!(honest.kept.get().is_some());
            assert!(matches!(c.reuse(&honest, USER, B.1, None, &mut (), None), Ok(Some(_))));
            let k = honest.kept.get().unwrap();
            let form = admission::Admitted { guest_insns: k.form.guest_insns + 1, ..k.form.clone() };
            let f = Entry {
                rip: honest.rip,
                tag: 0,
                owner: 0,
                read: honest.read,
                gating: honest.gating,
                prefix: honest.prefix.clone(),
                whole: honest.whole,
                answer: honest.answer.clone(),
                kept: Default::default(),
                published: AtomicU64::new(0),
            };
            f.kept.set(Box::new(Kept { cpl0: k.cpl0, tsc: k.tsc, bulk: k.bulk, shape: k.shape, form })).ok().unwrap();
            assert!(c.reuse(&f, USER, B.1, None, &mut (), None).is_err());
        }

        /// Every object answer is counted under one reason, and the reasons sum to the answers handled.
        #[test]
        fn admissions_are_counted_by_reason_and_sum_to_the_object_answers() {
            let mut c = compiler();
            let mut calls = 0;
            let mut run = |c: &Compiler, e: &Entry, answer: &Answer, rip, origin| {
                calls += 1;
                let _ = c.answered(answer, USER, rip, &mut (), Some(e), origin);
            };
            let e = kept_entry(USER.len());
            run(&c, &e, &e.answer, A.1, Some(why::FRESH));
            run(&c, &e, &e.answer, A.1, None); // reused
            let flips: [fn(&mut Compiler); 3] = [|c| c.cpl0 = true, |c| c.bulk = true, |c| c.shape = false];
            for flip in flips {
                let (cpl0, bulk, shape) = (c.cpl0, c.bulk, c.shape);
                flip(&mut c);
                run(&c, &e, &e.answer, A.1, None);
                (c.cpl0, c.bulk, c.shape) = (cpl0, bulk, shape);
            }
            let short = kept_entry(1);
            run(&c, &short, &short.answer, A.1, Some(why::DISK));
            run(&c, &short, &short.answer, A.1, None);
            let moved = e.answer.at(A.1, B.1).unwrap();
            run(&c, &e, &moved, B.1, None); // reused, moved
            run(&c, &e, &Answer::Object(B.0.to_vec()), B.1 + 8, None); // not movable
            let fresh = kept_entry(USER.len());
            run(&c, &fresh, &fresh.answer, A.1, None);
            let again = kept_entry(USER.len());
            run(&c, &again, &again.answer, A.1, Some(why::RECOMPILED));
            let mut spill = A.0.to_vec();
            let at = std::mem::offset_of!(natemu_abi::code_object::Header, spill_bytes);
            spill[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
            let retry = Entry { answer: Answer::Object(spill), ..kept_entry(USER.len()) };
            run(&c, &retry, &retry.answer, A.1, None);
            let counts: Vec<u64> = c.admissions.iter().map(|n| n.get()).collect();
            assert_eq!(counts, [2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0], "{:?}", why::NAMES);
            assert_eq!(counts.iter().sum::<u64>(), calls);
        }

        #[test]
        fn another_rip_goes_through_relocations_check() {
            let mut c = compiler();
            let e = kept_entry(USER.len());
            block(&c, &e.answer, &e, A.1).unwrap();
            let moved = e.answer.at(A.1, B.1).unwrap();
            let want = fresh(&c, B.0, B.1);
            c.supported = 0;
            assert_eq!(block(&c, &moved, &e, B.1).unwrap(), want);
            // relocate_code refuses another page offset: admitted (and refused here, as admission is).
            let off = Answer::Object(B.0.to_vec());
            assert!(block(&c, &off, &e, B.1 + 8).is_err());
        }
    }


    fn entry(rip: u64, owner: u8, prefix: &[u8], read: u32, gating: [u64; GATING]) -> Arc<Entry> {
        Arc::new(Entry {
            rip,
            tag: 0,
            owner,
            read,
            gating,
            prefix: prefix.into(),
            whole: false,
            answer: Answer::Object(prefix.into()),
            kept: Default::default(),
                published: AtomicU64::new(0),
        })
    }

    #[test]
    fn answers_report_matches_the_former_format() {
        let a = Answers::new(u64::MAX);
        a.insert(
            None,
            entry(0x1100, 0, &[1, 2, 3], 0, [0; GATING]),
            &[1, 2, 3],
            0x1100,
        );
        a.waits[1][0].store(12_345, Relaxed);
        a.waits[1][1].store(6, Relaxed);
        let w: Vec<String> = a
            .waits
            .iter()
            .map(|[ns, n]| format!("[{},{}]", ns.load(Relaxed), n.load(Relaxed)))
            .collect();
        let (bytes, answers) = a.kept();
        // The former fields, in their order, then the cap and the sweeps.
        let old = format!(
            "answers {{\"lock_waits\":[{}],\"kept_bytes\":{bytes},\"kept_answers\":{answers},\"cap_bytes\":{},\"sweeps\":[0,0,0,0]}}",
            w.join(","),
            a.cap.0
        );
        assert_eq!(a.report(), old, "byte for byte");
    }

    /// M2 reuse: an answer is found only under its own code mode, null segments and x87 guess.
    #[test]
    fn answers_of_another_tag_are_never_found() {
        // M2 reuse: the same bytes at the same address (and at another of its page offset) under 64-bit code, 32-bit code,
        // a null segment, an x87 guess and a limited FS or GS are six entries; each is found only under its own tag, at any of its RIPs.
        let a = Answers::new(u64::MAX);
        let g = [0; GATING];
        let tags = [
            0,
            tag32([false; 4], [false; 2], 0).unwrap(),
            tag32([false, false, true, false], [false; 2], 0).unwrap(),
            tag32([false; 4], [false; 2], 0x1000).unwrap(),
            tag32([false; 4], [true, false], 0).unwrap(),
            tag32([false; 4], [false, true], 0).unwrap(),
        ];
        for (owner, &tag) in tags.iter().enumerate() {
            assert_eq!(a.find(&[1, 2, 3], 0x40_1100 | tag, None, &g).0.map(|e| e.owner), None);
            let e = Entry { tag, ..Arc::into_inner(entry(0x40_1100, owner as u8, &[1, 2, 3], 0, g)).unwrap() };
            a.insert(None, Arc::new(e), &[1, 2, 3], 0x40_1100 | tag);
        }
        for (owner, &tag) in tags.iter().enumerate() {
            for rip in [0x40_1100, 0x5655_5100] {
                let found = a.find(&[1, 2, 3], rip | tag, None, &g).0.unwrap();
                assert_eq!((found.owner, found.rip, found.tag), (owner as u8, 0x40_1100, tag));
            }
        }
        assert!(tags[1..].iter().all(|&t| tagged(t | 0xffff_ffff) && !exec::canonical(t) && untagged(t | 0x1234) == 0x1234));
        assert!(!tagged(0x7fff_ffff_f000) && !tagged(0xffff_8000_0000_0000) && tag32([false; 4], [false; 2], 0x2000).is_err());
    }

    /// Perf chunk 13: entries under one key (same limit, half, page offset and lead bytes) are told apart by the rest of
    /// what fexc read (later bytes, consulted gating values), never confused with another half, offset or limit; the
    /// answer kept for the requested RIP comes first.
    #[test]
    fn shared_answers_keep_colliding_keys_apart() {
        let a = Answers::new(u64::MAX);
        let g = [0; GATING];
        let mut sse = [0; GATING];
        sse[0] = 1;
        a.insert(
            None,
            entry(0x1100, 0, &[1, 2, 3, 4, 5], 0, g),
            &[1, 2, 3, 4, 5],
            0x1100,
        );
        a.insert(
            None,
            entry(0x2100, 1, &[1, 2, 3, 4, 6], 0, g),
            &[1, 2, 3, 4, 6],
            0x2100,
        );
        a.insert(
            None,
            entry(0x3100, 2, &[1, 2, 3, 4, 7], 1, sse),
            &[1, 2, 3, 4, 7],
            0x3100,
        ); // read SSE gating 1
        let owner = |bytes: &[u8], rip, limit, gating: &[u64; GATING]| {
            hit(&a, bytes, rip, limit, gating).map(|e| (e.owner, e.rip))
        };
        assert_eq!(
            owner(&[1, 2, 3, 4, 5, 9], 0x9100, None, &g),
            Some((0, 0x1100))
        );
        assert_eq!(owner(&[1, 2, 3, 4, 6], 0x9100, None, &g), Some((1, 0x2100)));
        assert_eq!(owner(&[1, 2, 3, 4, 7], 0x9100, None, &g), None); // other SSE gating
        assert_eq!(
            owner(&[1, 2, 3, 4, 7], 0x9100, None, &sse),
            Some((2, 0x3100))
        );
        assert_eq!(owner(&[1, 2, 3, 4, 8], 0x9100, None, &g), None);
        assert_eq!(owner(&[1, 2, 3, 4, 5], 0x9200, None, &g), None); // another page offset
        assert_eq!(owner(&[1, 2, 3, 4, 5], 1 << 63 | 0x1100, None, &g), None); // the other half
        assert_eq!(owner(&[1, 2, 3, 4, 5], 0x1100, Some(1), &g), None); // another limit
        // A second answer for the same bytes kept for the requested RIP is preferred; a duplicate's insert names the holder.
        let (held, _) = a.insert(
            None,
            entry(0x9100, 3, &[1, 2, 3, 4, 5], 0, g),
            &[1, 2, 3, 4, 5],
            0x9100,
        );
        assert_eq!(held, Some(0));
        assert_eq!(owner(&[1, 2, 3, 4, 5], 0x9100, None, &g), Some((3, 0x9100)));
        assert_eq!(owner(&[1, 2, 3, 4, 5], 0x5100, None, &g), Some((0, 0x1100)));
    }

    /// Perf chunk 13: an answer dropped from the map by later inserts (sweeps of its shard) between a lookup and its use stays
    /// whole for the holder; the map no longer finds it.
    #[test]
    fn an_answer_evicted_between_lookup_and_use_stays_whole() {
        const CAP: usize = 64;
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * CAP);
        let g = [0; GATING];
        a.insert(
            None,
            entry(0x1100, 0, &[0xaa; 32], 0, g),
            &[0xaa; 32],
            0x1100,
        );
        let held = hit(&a, &[0xaa; 32], 0x1100, None, &g).unwrap();
        // Same limit and page offset: the same shard; distinct bytes.
        for i in 0..8 * CAP {
            let b = (i as u64).to_le_bytes();
            a.insert(
                None,
                entry(0x1100 + (i as u64 + 1) * 0x1000, 1, &b, 0, g),
                &b,
                0x1100,
            );
        }
        assert!(hit(&a, &[0xaa; 32], 0x1100, None, &g).is_none());
        assert_eq!(
            (held.rip, held.prefix.as_slice(), Arc::strong_count(&held)),
            (0x1100, &[0xaa; 32][..], 1)
        );
        assert!(matches!(&held.answer, Answer::Object(o) if o == &[0xaa; 32]));
    }

    /// Perf chunk 13: four threads insert and look up in one hot shard (every RIP at one page offset) while it flips
    /// generations many times: every answer found is one kept for the bytes asked, answers kept by other threads are found,
    /// a reference held across the flips stays whole, and the shard stays within its bound.
    #[test]
    fn shared_answers_under_concurrent_insert_lookup_and_eviction() {
        let bound = 1024;
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * bound);
        let g = [0; GATING];
        // The lead bytes are the count's, so the keys differ (no long bucket); the thread's number follows.
        let bytes = |t: u64, i: u64| [i.to_le_bytes(), t.to_le_bytes()].concat();
        let rip = |t: u64, i: u64| 0x7f00_0000_0100 + (t << 32) + (i << 12);
        let n = 3 * bound as u64;
        let cross = AtomicU64::new(0);
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let (a, cross) = (&a, &cross);
                s.spawn(move || {
                    let mut held = None;
                    for i in 0..n {
                        let b = bytes(t, i);
                        a.insert(None, entry(rip(t, i), t as u8, &b, 0, g), &b, rip(t, i));
                        // Another thread's answer at about the same point of its run, looked up at this thread's RIP.
                        let (o, j) = ((t + 1) % 4, i.saturating_sub(8));
                        let ob = bytes(o, j);
                        if let Some(e) = hit(a, &ob, rip(t, j), None, &g) {
                            assert!(
                                e.matches(&ob, &g)
                                    && e.prefix == ob
                                    && e.owner == o as u8
                                    && e.rip == rip(o, j)
                            );
                            cross.fetch_add(1, Relaxed);
                            held.get_or_insert(e);
                        }
                    }
                    let e = held.expect("no cross-thread hit");
                    assert!(
                        e.owner == ((t + 1) % 4) as u8
                            && matches!(&e.answer, Answer::Object(o) if *o == e.prefix)
                    );
                });
            }
        });
        let (_, kept) = a.kept();
        // 4n = 12 bounds inserted into one shard: it swept many times and never kept more than its bound.
        assert!(
            cross.load(Relaxed) > 0 && kept <= bound && kept < 4 * n as usize,
            "{} {kept}",
            cross.load(Relaxed)
        );
        let k = key(None, rip(0, 0), &[]);
        let one = std::hash::BuildHasher::hash_one(&a.pick, (k.0, k.1)) as usize % SHARDS;
        let s = a.shards[one].lock().unwrap();
        // Each sweep leaves three quarters of the bound; the shard holds at least that since its last one.
        assert!(
            s.sweeps >= 8 && s.count <= bound && s.count >= bound / 4 * 3 && s.count == kept,
            "{} {}",
            s.sweeps,
            s.count
        );
    }

    /// The sweep drops the answers never found before one found since it was kept, though that one is older.
    #[test]
    fn a_found_answer_outlives_answers_never_found() {
        const CAP: usize = 64;
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * CAP);
        let g = [0; GATING];
        // Same limit and page offset: one shard.
        let put = |i: u64| {
            let b = [i.to_le_bytes(), [0x5a; 8]].concat();
            a.insert(None, entry(0x1100 + (i << 12), 0, &b, 0, g), &b, 0x1100);
            b
        };
        let found = put(0);
        assert!(hit(&a, &found, 0x1100, None, &g).is_some());
        let never = put(1);
        for i in 2..=CAP as u64 {
            put(i);
        }
        // CAP + 1 kept: the sweep keeps three quarters.
        let s = a.sweeps();
        assert_eq!(s, (1, (CAP + 1 - CAP / 4 * 3) as u64));
        assert!(hit(&a, &found, 0x1100, None, &g).is_some(), "the answer found was dropped");
        assert!(hit(&a, &never, 0x1100, None, &g).is_none(), "an older answer never found was kept");
    }

    /// With bytes the bound that binds (answers of unequal sizes, no answer bound): a sweep drops exactly the oldest answers
    /// never found until three quarters of the bytes are left, keeps the one found and the newest; and a found answer not
    /// found again goes too once a generation of newer answers outranks its bonus.
    #[test]
    fn a_found_answer_outlives_a_byte_bound_sweep() {
        let g = [0; GATING];
        // Same limit and page offset: one shard. Prefixes of 8 to 72 bytes, so sizes differ.
        let bytes = |i: u64| [&i.to_le_bytes()[..], &[0x5a; 64][..(i % 9 * 8) as usize]].concat();
        let rip = |i: u64| 0x1100 + (i << 12);
        let size = |i: u64| entry(rip(i), 0, &bytes(i), 0, g).size();
        const N: u64 = 40;
        let shard_cap: usize = (0..N).map(size).sum::<usize>() - 1; // the N-th answer passes it
        let a = Answers::with_cap(u64::MAX, SHARDS * shard_cap, usize::MAX);
        let put = |i: u64| {
            a.insert(None, entry(rip(i), 0, &bytes(i), 0, g), &bytes(i), 0x1100);
        };
        put(0);
        assert!(hit(&a, &bytes(0), 0x1100, None, &g).is_some());
        for i in 1..N {
            put(i);
        }
        // The expected sweep: answers 1, 2, ... go (0 was found) until three quarters of the cap are left.
        let (mut kept, mut gone) = ((0..N).map(size).sum::<usize>(), 0u64);
        for i in 1..N {
            if kept <= shard_cap / 4 * 3 {
                break;
            }
            (kept, gone) = (kept - size(i), gone + 1);
        }
        assert_eq!(a.sweeps(), (1, gone));
        assert_eq!(a.kept().0, kept);
        assert!(hit(&a, &bytes(1), 0x1100, None, &g).is_none(), "the oldest answer never found was kept");
        assert!(hit(&a, &bytes(N - 1), 0x1100, None, &g).is_some(), "the newest answer was dropped");
        assert!(hit(&a, &bytes(0), 0x1100, None, &g).is_some(), "the answer found was dropped");
        // Found at the clock's N; its bonus is half the answers kept. Four generations later, never found again, it is gone.
        for i in N..5 * N {
            put(i);
        }
        assert!(a.sweeps().0 >= 4);
        assert!(hit(&a, &bytes(0), 0x1100, None, &g).is_none(), "a found answer outlived every newer one");
    }

    /// An answer's size counts its bookkeeping, and the moved index's for one that can move.
    #[test]
    fn the_byte_cap_counts_the_bookkeeping() {
        let g = [0; GATING];
        let own = size_of::<Entry>() + 2 * 16 + size_of::<Kept>() + exec::MAX_LINK_POINTS * size_of::<exec::LinkPoint>();
        let movable_one = entry(0x1100, 0, &[7; 16], 0, g);
        assert!(movable(&movable_one));
        assert_eq!(movable_one.size(), own + BOOKKEEPING + MOVED_BOOKKEEPING);
        let across = entry(0x1ff8, 0, &[7; 16], 0, g); // its prefix leaves the page: never moved
        assert!(!movable(&across));
        assert_eq!(across.size(), own + BOOKKEEPING);
    }

    /// The cap: a quarter of the guest's RAM, at most what the guest and the reserve leave of the host's memory, never less
    /// than the old bound; the old bound outside a boot.
    #[test]
    fn answer_cap_from_host_and_guest_memory() {
        const G: u64 = 1 << 30;
        const M: usize = 1 << 20;
        let cases = [
            (16 * G, Some(8 * G), 2048 * M), // the Mac mini M4's desktop guest: a quarter of it
            (16 * G, Some(4 * G), 1024 * M),
            (8 * G, Some(4 * G), 1024 * M), // the M3 with its usual guest: a quarter, also what the host leaves
            (8 * G, Some(2 * G), 512 * M),
            (8 * G, Some(5 * G), 512 * M), // the host leaves nothing: the old bound
            (16 * G, Some(2 * G), 1024 * M), // the default 2 GiB guest: the old bound, not less
            (16 * G, Some(12 * G), 1024 * M), // what the host leaves
            (64 * G, Some(32 * G), 8192 * M), // no ceiling but the host's
            (16 * G, None, 1024 * M), // outside a boot: the old bound
            (8 * G, None, 512 * M),
        ];
        for (host, guest, cap) in cases {
            assert_eq!(answer_cap(host, guest), cap, "{host} {guest:?}");
        }
    }

    /// The bytes kept stay within the byte cap, sweeping to three quarters of it.
    #[test]
    fn the_byte_cap_bounds_the_kept_bytes() {
        let g = [0; GATING];
        let size = entry(0x1100, 0, &[0; 16], 0, g).size();
        let cap = SHARDS * 20 * size;
        let a = Answers::with_cap(u64::MAX, cap, usize::MAX);
        for i in 0..200u64 {
            let b = [i.to_le_bytes(), [7; 8]].concat();
            a.insert(None, entry(0x1100 + (i << 12), 0, &b, 0, g), &b, 0x1100);
            let (bytes, _) = a.kept();
            assert!(bytes <= cap / SHARDS, "{bytes} kept, cap {}", cap / SHARDS);
        }
        let (bytes, n) = a.kept();
        assert!(a.sweeps().0 >= 5 && bytes >= cap / SHARDS / 4 * 3 - size && n >= 14, "{bytes} {n}");
        // The default: at most 1 GiB, and at least a sixteenth of an 8 GiB host's memory.
        assert!(cap_bytes(None) <= 1 << 30 && cap_bytes(None) >= 512 << 20, "{}", cap_bytes(None));
    }

    #[test]
    fn parse_answer_cache_mb_handles_zero_16_and_saturating_boundaries() {
        assert_eq!(parse_answer_cache_mb("0"), Some(0));
        assert_eq!(parse_answer_cache_mb("16"), Some(16 << 20));
        assert_eq!(
            parse_answer_cache_mb("17592186044415"),
            Some(17_592_186_044_415u64 << 20)
        );
        assert_eq!(parse_answer_cache_mb("17592186044416"), Some(u64::MAX));
        assert_eq!(parse_answer_cache_mb("bad"), None);
    }

    #[test]
    fn store_test_rejects_stop_test() {
        let with = |store: bool, stop: crate::debug::StopAt| {
            let mut d = crate::debug::Settings::default();
            (d.store.trampoline_test, d.translation.stop_at) = (store, stop);
            d
        };
        use crate::debug::StopAt::{None as NoStop, Tail};
        assert_eq!(control_words(&with(true, NoStop), 0).store_test, 1);
        assert_eq!(control_words(&with(false, Tail), 0).store_test, 0);
        assert!(with(true, Tail).validate().unwrap_err().contains("debug.translation.stop_at"));
    }

    #[test]
    fn shared_mode_rejects_mismatched_abi_version() {
        assert_eq!(exec::MODE, 70);
        assert!(!exec::mode_accepted(69));
        assert!(!exec::mode_accepted(68));
        assert!(!exec::mode_accepted(67));
        assert!(!exec::mode_accepted(66));
        assert!(!exec::mode_accepted(65));
        assert!(!exec::mode_accepted(64));
        assert!(!exec::mode_accepted(63));
        assert!(!exec::mode_accepted(62));
        assert!(!exec::mode_accepted(61));
        assert!(!exec::mode_accepted(60));
        assert!(!exec::mode_accepted(55));
        assert!(!exec::mode_accepted(52));
        assert!(!exec::mode_accepted(53));
        assert!(!exec::mode_accepted(38));
        assert!(!exec::mode_accepted(45));
        assert!(!exec::mode_accepted(47));
        assert!(!exec::mode_accepted(0));
        assert!(exec::mode_accepted(exec::MODE));
    }

    fn test_block(
        rip: u64,
        gpa0: u64,
        gpa1: u64,
        context: u64,
        flags: u32,
        gens: [u32; 2],
        state: u32,
    ) -> cache::Block {
        // SAFETY: `cache::Block` is `#[repr(C, align(16))]` plain integer fields and arrays.
        let mut b: cache::Block = unsafe { core::mem::zeroed() };
        b.rip = rip;
        b.context = context;
        b.source_gpa = [gpa0, gpa1];
        b.guest_bytes = 16;
        b.flags = flags;
        b.state = state;
        b.page_generations = gens;
        b
    }

    #[test]
    fn shared_table_template_and_translation_coexist() {
        use super::runtime_cache_s1::{
            ExecuteStep, Mapped, MappedPage, PublishOutcome, execute_match, find_executable,
            find_template, mark_block_dead, publish_probe, publish_record,
            shared_at_ok, template_match,
        };
        use natemu_abi::shared::{Probe, Table};
        use std::cell::UnsafeCell;

        let slots: Vec<AtomicU64> = (0..1024).map(|_| AtomicU64::new(0)).collect();
        let gens: Vec<AtomicU32> = (0..256).map(|_| AtomicU32::new(1)).collect();
        let blocks: Vec<UnsafeCell<cache::Block>> = (0..24)
            .map(|_| UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0)))
            .collect();
        let set_block = |id: u32, b: cache::Block| unsafe { *blocks[id as usize].get() = b };
        let block_by_id = |id: u32| unsafe { &*blocks[id as usize].get() };
        let block_ptr_by_id = |id: u32| blocks[id as usize].get();

        let mut gen_wrapped = 0u64;
        let table = Table {
            slots: &slots,
            epoch: 1,
            window: 64,
        };

        let gpa0 = 16 << 12;
        let gpa1 = 17 << 12;
        let gpa1_alt = 19 << 12;
        let context = 3; // Ring 3 64-bit user context
        let rip_a = 0x0000_0000_1000_0120u64;
        let rip_b = 0x0000_0000_2000_0120u64; // Same page offset & high bit, different linear page
        let gpa_only_trans = 20 << 12;
        let rip_trans_only = 0x0000_0000_3000_0240u64;
        let cross_gpa0 = 30 << 12;
        let cross_rip = 0x0000_0000_5000_0ff8u64;

        // 1) Coexistence: publish BOTH a PIC `TRANSLATION` and a `RELOCATABLE` absolute copy at `(gpa0, rip_a, context)`.
        let trans_id = 1u32;
        set_block(
            trans_id,
            test_block(
                rip_a,
                gpa0,
                u64::MAX,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        let abs_id = 2u32;
        set_block(
            abs_id,
            test_block(
                rip_a,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        let trans_only_id = 3u32;
        set_block(
            trans_only_id,
            test_block(
                rip_trans_only,
                gpa_only_trans,
                u64::MAX,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        let cross_id = 5u32;
        set_block(
            cross_id,
            test_block(
                cross_rip,
                cross_gpa0,
                gpa1,
                context,
                cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );

        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                trans_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("unexpected retire for trans_id"),
            ),
            PublishOutcome::Ready(trans_id)
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                abs_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("unexpected retire for abs_id"),
            ),
            PublishOutcome::Ready(abs_id)
        );

        // Executable lookup at `rip_a` must hit `abs_id` (not `trans_id`), and `rip_b` has no executable hit.
        assert_eq!(
            find_executable(&table, block_by_id, rip_a, gpa0, context, &gens, &|| gen_wrapped, &mut |_| {
                Mapped::Yes(0)
            }),
            Ok((Some((abs_id, 0)), false))
        );
        assert_eq!(
            find_executable(&table, block_by_id, rip_b, gpa0, context, &gens, &|| gen_wrapped, &mut |_| {
                Mapped::Yes(0)
            }),
            Ok((None, false))
        );

        // Template lookup at `rip_b` prefers `TRANSLATION` (`trans_id`), and with sharing disabled (`PIC_OFF`) falls back to `abs_id`.
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                rip_b,
                gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Unknown,
                Some(abs_id),
                true,
            ),
            (Some(trans_id), false)
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                rip_b,
                gpa0,
                context,
                cache::PIC_OFF,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Unknown,
                Some(abs_id),
                true,
            ),
            (Some(abs_id), false)
        );

        // 2) `TRANSLATION`-only slot MUST NEVER match `find_executable` (NC1).
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                trans_only_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| {},
            ),
            PublishOutcome::Ready(trans_only_id)
        );
        assert_eq!(
            find_executable(
                &table,
                block_by_id,
                rip_trans_only,
                gpa_only_trans,
                context,
                &gens,
                &|| gen_wrapped,
                &mut |_| Mapped::Yes(0),
            ),
            Ok((None, false)),
            "TRANSLATION record must never satisfy execute lookup"
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                0x0000_0001_4000_0240,
                gpa_only_trans,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Unknown,
                None,
                true,
            ),
            (Some(trans_only_id), false)
        );
        assert!(shared_at_ok(block_by_id(trans_only_id), 0x0000_0001_4000_0240, 0));
        assert!(!shared_at_ok(
            block_by_id(trans_only_id),
            0x0000_0001_4000_0240,
            cache::WALK_GLOBAL
        ));

        // 3) NC3a: Early `shared::Table` slot holding a crossing `BLOCK_UNREADY` record must be skipped BEFORE
        // reading payload or calling `page1` (and before falling through to the later live record).
        let unready_exec_gpa0 = 40 << 12;
        let unready_exec_rip = 0x0000_0000_7000_0ff8u64;
        let unready_exec_id = 6u32;
        let live_exec_id = 7u32;
        set_block(
            unready_exec_id,
            test_block(
                unready_exec_rip,
                unready_exec_gpa0,
                99 << 12,
                context,
                cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        set_block(
            live_exec_id,
            test_block(
                unready_exec_rip,
                unready_exec_gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        assert_eq!(
            table.publish(
                natemu_abi::fkeys::hash_at(unready_exec_gpa0, unready_exec_rip, context),
                unready_exec_id,
                |_| Probe::Other,
            ),
            natemu_abi::shared::Published::Here
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                live_exec_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("must not retire live_exec_id"),
            ),
            PublishOutcome::Ready(live_exec_id)
        );
        assert_eq!(
            find_executable(
                &table,
                block_by_id,
                unready_exec_rip,
                unready_exec_gpa0,
                context,
                &gens,
                &|| gen_wrapped,
                &mut |snap| {
                    assert_ne!(
                        snap.id, unready_exec_id,
                        "NC3a violated: mapped called on BLOCK_UNREADY executable record"
                    );
                    Mapped::Yes(0)
                },
            ),
            Ok((Some((live_exec_id, 0)), false))
        );

        let unready_trans_gpa0 = 41 << 12;
        let unready_trans_rip = 0x0000_0000_7100_0ff8u64;
        let unready_trans_id = 8u32;
        let live_trans_id = 9u32;
        set_block(
            unready_trans_id,
            test_block(
                unready_trans_rip,
                unready_trans_gpa0,
                98 << 12,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        set_block(
            live_trans_id,
            test_block(
                unready_trans_rip,
                unready_trans_gpa0,
                u64::MAX,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        assert_eq!(
            table.publish(
                natemu_abi::fkeys::hash(unready_trans_gpa0, unready_trans_rip, context),
                unready_trans_id,
                |_| Probe::Other,
            ),
            natemu_abi::shared::Published::Here
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                live_trans_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("must not retire live_trans_id"),
            ),
            PublishOutcome::Ready(live_trans_id)
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                0x0000_0000_7200_0ff8,
                unready_trans_gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| panic!("NC3a violated: page1 walked on BLOCK_UNREADY translation record"),
                None,
                true,
            ),
            (Some(live_trans_id), false)
        );
        assert_eq!(
            execute_match(
                block_by_id,
                unready_exec_id,
                unready_exec_rip,
                unready_exec_gpa0,
                context,
                &gens,
                &|| gen_wrapped,
                &mut |_| panic!("NC3a: direct execute_match walked page1 on BLOCK_UNREADY"),
            ),
            ExecuteStep::Other { remapped: false }
        );
        let mut best_abs = None;
        let mut saw_wrong_page1 = false;
        assert_eq!(
            template_match(
                block_by_id,
                unready_trans_id,
                0x0000_0000_7200_0ff8,
                unready_trans_gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| panic!("NC3a: direct template_match walked page1 on BLOCK_UNREADY"),
                &mut best_abs,
                &mut saw_wrong_page1,
                true,
            ),
            Probe::Other
        );
        assert_eq!(best_abs, None);
        assert_eq!(
            publish_probe(
                block_by_id(live_exec_id),
                block_by_id(unready_exec_id),
                &gens,
                gen_wrapped
            ),
            Probe::Other
        );

        // 4) 2-page `k1-cross` handling, dual cross-page `TRANSLATION`s differing only in `gpa1`,
        // record-specific `BLOCK_DEAD` retirement falling back from `TRANSLATION` to `best_abs`, and NC2 invalidation.
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                cross_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| {},
            ),
            PublishOutcome::Ready(cross_id)
        );
        assert_eq!(
            find_executable(&table, block_by_id, cross_rip, cross_gpa0, context, &gens, &|| gen_wrapped, &mut |snap| {
                if snap.paddr2 == gpa1 {
                    Mapped::Yes(cache::WALK_LARGE)
                } else {
                    Mapped::No
                }
            }),
            Ok((Some((cross_id, cache::WALK_LARGE)), false))
        );
        assert_eq!(
            find_executable(&table, block_by_id, cross_rip, cross_gpa0, context, &gens, &|| gen_wrapped, &mut |snap| {
                if snap.paddr2 == (18 << 12) {
                    Mapped::Yes(0)
                } else {
                    Mapped::No
                }
            }),
            Ok((None, true))
        );
        assert_eq!(
            find_executable(&table, block_by_id, cross_rip, cross_gpa0, context, &gens, &|| gen_wrapped, &mut |_| {
                Mapped::No
            }),
            Ok((None, true))
        );
        assert_eq!(
            find_executable(&table, block_by_id, cross_rip, cross_gpa0, context, &gens, &|| gen_wrapped, &mut |_| {
                Mapped::Unknown
            }),
            Err(super::runtime_cache_s1::LookupBail)
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                0x0000_0000_6000_0ff8,
                cross_gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Ok(18 << 12, 0),
                Some(cross_id),
                true,
            ),
            (None, true)
        );

        // Two live cross-page `TRANSLATION`s differing ONLY in `source_gpa[1]` coexist at the same `hash`.
        let cross_t1 = 10u32;
        let cross_t2 = 11u32;
        set_block(
            cross_t1,
            test_block(
                cross_rip,
                cross_gpa0,
                gpa1,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        set_block(
            cross_t2,
            test_block(
                cross_rip,
                cross_gpa0,
                gpa1_alt,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                cross_t1,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("unexpected retire for cross_t1"),
            ),
            PublishOutcome::Ready(cross_t1)
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                cross_t2,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("unexpected retire for cross_t2"),
            ),
            PublishOutcome::Ready(cross_t2)
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                0x0000_0000_6000_0ff8,
                cross_gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Ok(gpa1, 0),
                Some(cross_id),
                true,
            ),
            (Some(cross_t1), false)
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                0x0000_0000_6000_0ff8,
                cross_gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Ok(gpa1_alt, 0),
                Some(cross_id),
                true,
            ),
            (Some(cross_t2), true)
        );

        // Retiring `TRANSLATION` `trans_id` via `BLOCK_DEAD` falls back to live absolute template `abs_id` even with `PIC_USER`.
        unsafe { mark_block_dead(block_ptr_by_id(trans_id)) };
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                rip_b,
                gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Unknown,
                Some(abs_id),
                true,
            ),
            (Some(abs_id), false)
        );

        // Bump `PAGE_GENS` on `gpa0` and `gpa1`: both `find_executable` and `find_template` must reject stale generations (NC2).
        invalidate_page_gen(&gens, gpa0, &mut gen_wrapped);
        invalidate_page_gen(&gens, gpa1, &mut gen_wrapped);
        assert_eq!(
            find_executable(&table, block_by_id, rip_a, gpa0, context, &gens, &|| gen_wrapped, &mut |_| {
                Mapped::Yes(0)
            }),
            Ok((None, false)),
            "stale PAGE_GENS must suppress execute_match"
        );
        assert_eq!(
            find_template(
                &table,
                block_by_id,
                rip_b,
                gpa0,
                context,
                cache::PIC_USER,
                &gens,
                &|| gen_wrapped,
                |_| MappedPage::Unknown,
                Some(abs_id),
                true,
            ),
            (None, false),
            "stale PAGE_GENS must suppress template_match"
        );
        assert_eq!(
            find_executable(&table, block_by_id, cross_rip, cross_gpa0, context, &gens, &|| gen_wrapped, &mut |snap| {
                if snap.paddr2 == gpa1 {
                    Mapped::Yes(0)
                } else {
                    Mapped::No
                }
            }),
            Ok((None, false)),
            "stale page1 PAGE_GENS must suppress cross-page execute_match"
        );

        // Post-walk PAGE_GENS invalidation on page1 INSIDE `mapped` must be caught by post-walk re-acquisition.
        let cross_post_id = 12u32;
        let cross_post_gpa0 = 31 << 12;
        let cross_post_gpa1 = 32 << 12;
        let cross_post_rip = 0x0000_0000_5100_0ff8u64;
        set_block(
            cross_post_id,
            test_block(
                cross_post_rip,
                cross_post_gpa0,
                cross_post_gpa1,
                context,
                cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        assert_eq!(
            publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                cross_post_id,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || {},
                |_| {},
                |_| panic!("unexpected retire for cross_post_id"),
            ),
            PublishOutcome::Ready(cross_post_id)
        );
        let gw_post = AtomicU64::new(gen_wrapped);
        assert_eq!(
            find_executable(
                &table,
                block_by_id,
                cross_post_rip,
                cross_post_gpa0,
                context,
                &gens,
                &|| gw_post.load(core::sync::atomic::Ordering::Acquire),
                &mut |snap| {
                    assert_eq!(snap.id, cross_post_id);
                    assert_eq!(snap.paddr2, cross_post_gpa1);
                    let mut gw = gw_post.load(core::sync::atomic::Ordering::Acquire);
                    invalidate_page_gen(&gens, cross_post_gpa1, &mut gw);
                    gw_post.store(gw, core::sync::atomic::Ordering::SeqCst);
                    Mapped::Yes(0)
                },
            ),
            Ok((None, false)),
            "post-walk page1 PAGE_GENS mutation inside mapped must reject execute_match"
        );
    }

    #[test]
    fn publish_readiness_and_generation_protocol() {
        use super::runtime_cache_s1::{
            Mapped, MappedPage, PublishOutcome, drain_pending_with_rollover,
            find_executable, find_template, gens_live_in, mark_block_dead,
            publish_record, state_acquire,
        };
        use natemu_abi::shared::{EPOCHS, Table};
        use std::cell::UnsafeCell;
        use std::sync::{Condvar, Mutex};

        let slots: Vec<AtomicU64> = (0..256).map(|_| AtomicU64::new(0)).collect();
        let gens: Vec<AtomicU32> = (0..128).map(|_| AtomicU32::new(1)).collect();
        struct SyncBlockCell(UnsafeCell<cache::Block>);
        // SAFETY: tests serialize non-atomic writes via `set_block` before concurrent `Acquire`/`Release` probing.
        unsafe impl Sync for SyncBlockCell {}
        let blocks: Vec<SyncBlockCell> = (0..16)
            .map(|_| SyncBlockCell(UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0))))
            .collect();
        let set_block = |id: u32, b: cache::Block| unsafe { *blocks[id as usize].0.get() = b };
        let block_by_id = |id: u32| unsafe { &*blocks[id as usize].0.get() };
        let block_ptr_by_id = |id: u32| blocks[id as usize].0.get();

        let mut shared_epoch = 1u64;
        let mut gen_wrapped = 0u64;

        let gpa0 = 10 << 12;
        let context = 3;
        let rip = 0x0000_0000_1111_0040u64;

        // 1) NC3b: if `drain_epoch() != placed_epoch` or `drain_epoch() != missed`, return `Flushed` BEFORE touching `new_id`.
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            for (placed, missed, drained) in [
                (shared_epoch, shared_epoch, shared_epoch + 1),
                (shared_epoch + 1, shared_epoch, shared_epoch + 1),
            ] {
                let out = publish_record(
                    &table,
                    |id| panic!("NC3b violated: read block {id} after epoch flush"),
                    |id| panic!("NC3b violated: touched block ptr {id} after epoch flush"),
                    &gens,
                    &|| gen_wrapped,
                    1,
                    placed,
                    missed,
                    |_| true,
                    || true,
                    || drained,
                    || panic!("must not commit after flush"),
                    |_| panic!("must not call on_ready after flush"),
                    |_| panic!("must not retire unowned id after flush"),
                );
                assert_eq!(out, PublishOutcome::Flushed);
            }
        }

        // 1b) NC3b paused-producer readiness boundary: observe raw `Table::slots` empty and record `BLOCK_UNREADY`
        // while producer is paused inside `on_commit` immediately before `store_ready` and `table.publish`.
        {
            let paused_slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
            let paused_id = 7u32;
            set_block(
                paused_id,
                test_block(
                    rip,
                    gpa0,
                    u64::MAX,
                    context,
                    cache::RELOCATABLE,
                    [1, 0],
                    cache::BLOCK_UNREADY,
                ),
            );
            let gate = (Mutex::new((false, false)), Condvar::new());
            let table = Table {
                slots: &paused_slots,
                epoch: shared_epoch,
                window: 64,
            };
            std::thread::scope(|scope| {
                let prod = scope.spawn(|| {
                    publish_record(
                        &table,
                        block_by_id,
                        block_ptr_by_id,
                        &gens,
                        &|| gen_wrapped,
                        paused_id,
                        shared_epoch,
                        shared_epoch,
                        |_| true,
                        || true,
                        || shared_epoch,
                        || {
                            let mut st = gate.0.lock().unwrap();
                            st.0 = true;
                            gate.1.notify_all();
                            while !st.1 {
                                st = gate.1.wait(st).unwrap();
                            }
                        },
                        |_| {},
                        |_| panic!("paused live publish must not retire"),
                    )
                });
                let (raw_empty, blk_state, found) = {
                    let mut st = gate.0.lock().unwrap();
                    while !st.0 {
                        st = gate.1.wait(st).unwrap();
                    }
                    let raw_empty = paused_slots.iter().all(|s| s.load(Acquire) == 0);
                    let blk_state = state_acquire(block_by_id(paused_id));
                    let found = find_executable(
                        &table,
                        block_by_id,
                        rip,
                        gpa0,
                        context,
                        &gens,
                        &|| gen_wrapped,
                        &mut |_| Mapped::Yes(0),
                    );
                    st.1 = true;
                    gate.1.notify_all();
                    (raw_empty, blk_state, found)
                };
                let joined = prod.join().unwrap();
                assert!(raw_empty, "raw slot must remain unpublished before BLOCK_READY");
                assert_eq!(blk_state, cache::BLOCK_UNREADY);
                assert_eq!(found, Ok((None, false)));
                assert_eq!(joined, PublishOutcome::Ready(paused_id));
            });
            assert_eq!(state_acquire(block_by_id(paused_id)), cache::BLOCK_READY);
            assert!(paused_slots.iter().any(|s| s.load(Acquire) != 0));
            assert_eq!(
                find_executable(
                    &table,
                    block_by_id,
                    rip,
                    gpa0,
                    context,
                    &gens,
                    &|| gen_wrapped,
                    &mut |_| Mapped::Yes(0),
                ),
                Ok((Some((paused_id, 0)), false))
            );
        }

        // 2) NC3c: invalidation between byte-read sample and commit (`PAGE_GENS` bump or mark drop)
        // must retire `new_id`, leave `state == BLOCK_UNREADY`, skip `on_commit`, and never publish to `table`.
        let stale_id = 1u32;
        set_block(
            stale_id,
            test_block(
                rip,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        invalidate_page_gen(&gens, gpa0, &mut gen_wrapped); // sampled 1, now 2
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let mut retired = None;
            let mut committed = false;
            let out = publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                stale_id,
                shared_epoch,
                shared_epoch,
                |_| true,
                || true,
                || shared_epoch,
                || committed = true,
                |_| {},
                |id| retired = Some(id),
            );
            assert_eq!(out, PublishOutcome::Stale);
            assert!(!committed, "stale publish must not commit");
            assert_eq!(retired, Some(stale_id));
            assert_eq!(
                state_acquire(block_by_id(stale_id)),
                cache::BLOCK_UNREADY,
                "stale publish must never set BLOCK_READY"
            );
            assert_eq!(
                find_executable(&table, block_by_id, rip, gpa0, context, &gens, &|| gen_wrapped, &mut |_| Mapped::Yes(0)),
                Ok((None, false))
            );
        }

        // Unmarked page between sample and commit must also reject and leave BLOCK_UNREADY.
        let unmarked_id = 2u32;
        let cur_gen = gens[(gpa0 >> 12) as usize].load(Acquire);
        set_block(
            unmarked_id,
            test_block(
                rip,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [cur_gen, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let mut retired = None;
            let mut committed = false;
            let out = publish_record(
                &table,
                block_by_id,
                block_ptr_by_id,
                &gens,
                &|| gen_wrapped,
                unmarked_id,
                shared_epoch,
                shared_epoch,
                |_| false,
                || true,
                || shared_epoch,
                || committed = true,
                |_| {},
                |id| retired = Some(id),
            );
            assert_eq!(out, PublishOutcome::Stale);
            assert!(!committed);
            assert_eq!(retired, Some(unmarked_id));
            assert_eq!(state_acquire(block_by_id(unmarked_id)), cache::BLOCK_UNREADY);
        }

        // 3) Live publish commits, sets `BLOCK_READY`, and wins lookup; duplicate race adopts live winner.
        let live_id = 3u32;
        set_block(
            live_id,
            test_block(
                rip,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [cur_gen, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let mut committed = false;
            assert_eq!(
                publish_record(
                    &table,
                    block_by_id,
                    block_ptr_by_id,
                    &gens,
                    &|| gen_wrapped,
                    live_id,
                    shared_epoch,
                    shared_epoch,
                    |_| true,
                    || true,
                    || shared_epoch,
                    || committed = true,
                    |_| {},
                    |_| panic!("live publish must not retire"),
                ),
                PublishOutcome::Ready(live_id)
            );
            assert!(committed);
            assert_eq!(state_acquire(block_by_id(live_id)), cache::BLOCK_READY);
        }

        let dup_id = 4u32;
        set_block(
            dup_id,
            test_block(
                rip,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [cur_gen, 0],
                cache::BLOCK_UNREADY,
            ),
        );
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let mut retired = None;
            assert_eq!(
                publish_record(
                    &table,
                    block_by_id,
                    block_ptr_by_id,
                    &gens,
                    &|| gen_wrapped,
                    dup_id,
                    shared_epoch,
                    shared_epoch,
                    |_| true,
                    || true,
                    || shared_epoch,
                    || {},
                    |_| {},
                    |id| retired = Some(id),
                ),
                PublishOutcome::Ready(live_id)
            );
            assert_eq!(retired, Some(dup_id));
        }

        // `mark_block_dead` sets `BLOCK_DEAD` while keeping `BLOCK_READY`, making `live_id` invisible.
        unsafe { mark_block_dead(block_ptr_by_id(live_id)) };
        assert_ne!(state_acquire(block_by_id(live_id)) & cache::BLOCK_DEAD, 0);
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            assert_eq!(
                find_executable(&table, block_by_id, rip, gpa0, context, &gens, &|| gen_wrapped, &mut |_| Mapped::Yes(0)),
                Ok((None, false))
            );
        }

        // 4) Second-page walk causing `u32` `PAGE_GENS` rollover on an UNRELATED page C sets `gen_wrapped = 1`
        // and must make both `find_executable` and `find_template` reject the hit (reload `gen_wrapped` post-walk).
        let gpa_a = 14 << 12;
        let gpa_b = 15 << 12;
        let roll_page = 12usize;
        let cross_exec = 5u32;
        let cross_trans = 6u32;
        let cross_rip = 0x0000_0000_2222_0ff8u64;
        set_block(
            cross_exec,
            test_block(
                cross_rip,
                gpa_a,
                gpa_b,
                context,
                cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        set_block(
            cross_trans,
            test_block(
                cross_rip,
                gpa_a,
                gpa_b,
                context,
                cache::TRANSLATION | cache::RELOCATABLE,
                [1, 1],
                cache::BLOCK_UNREADY,
            ),
        );
        let trans_slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        {
            let exec_table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let trans_table = Table {
                slots: &trans_slots,
                epoch: shared_epoch,
                window: 64,
            };
            for (table, id) in [(&exec_table, cross_exec), (&trans_table, cross_trans)] {
                assert_eq!(
                    publish_record(
                        table,
                        block_by_id,
                        block_ptr_by_id,
                        &gens,
                        &|| gen_wrapped,
                        id,
                        shared_epoch,
                        shared_epoch,
                        |_| true,
                        || true,
                        || shared_epoch,
                        || {},
                        |_| {},
                        |_| panic!("unexpected retire for cross block"),
                    ),
                    PublishOutcome::Ready(id)
                );
            }
            let gw_cell = AtomicU64::new(0);
            gens[roll_page].store(u32::MAX, SeqCst);
            assert_eq!(
                find_executable(
                    &exec_table,
                    block_by_id,
                    cross_rip,
                    gpa_a,
                    context,
                    &gens,
                    &|| gw_cell.load(Acquire),
                    &mut |snap| {
                        assert_eq!(snap.paddr2, gpa_b);
                        let mut gw = gw_cell.load(Acquire);
                        invalidate_page_gen(&gens, (roll_page as u64) << 12, &mut gw);
                        gw_cell.store(gw, SeqCst);
                        Mapped::Yes(0)
                    },
                ),
                Ok((None, false)),
                "rollover on unrelated page during page1 walk must reject executable hit"
            );
            assert_eq!(gw_cell.load(Acquire), 1);

            gw_cell.store(0, SeqCst);
            gens[roll_page].store(u32::MAX, SeqCst);
            assert_eq!(
                find_template(
                    &trans_table,
                    block_by_id,
                    0x0000_0000_3333_0ff8,
                    gpa_a,
                    context,
                    cache::PIC_USER,
                    &gens,
                    &|| gw_cell.load(Acquire),
                    |_| {
                        let mut gw = gw_cell.load(Acquire);
                        invalidate_page_gen(&gens, (roll_page as u64) << 12, &mut gw);
                        gw_cell.store(gw, SeqCst);
                        MappedPage::Ok(gpa_b, 0)
                    },
                    None,
                    true,
                ),
                (None, false),
                "rollover on unrelated page during page1 walk must reject template hit"
            );
            assert_eq!(gw_cell.load(Acquire), 1);
        }

        // 5) `GEN_ROLLED` (`u32::MAX`) is rejected by `gens_live_in`, while private rollover through drain
        // (`invalidate_page_gen` -> `drain_pending_with_rollover` -> `advance_shared_epoch`) during `publish_record`
        // triggers `PublishOutcome::Flushed` without touching `new_id`, and clears `table` on `% EPOCHS == 0`.
        gens[roll_page].store(cache::store::GEN_ROLLED, SeqCst);
        let rolled_block = test_block(
            rip,
            (roll_page as u64) << 12,
            u64::MAX,
            context,
            cache::RELOCATABLE,
            [cache::store::GEN_ROLLED, 0],
            cache::BLOCK_READY,
        );
        assert!(!gens_live_in(&gens, &rolled_block, gen_wrapped));
        gens[roll_page].store(cache::store::GEN_ROLLED - 1, SeqCst);
        let roll_block = test_block(
            rip,
            (roll_page as u64) << 12,
            u64::MAX,
            context,
            cache::RELOCATABLE,
            [cache::store::GEN_ROLLED - 1, 0],
            cache::BLOCK_READY,
        );
        assert!(gens_live_in(&gens, &roll_block, gen_wrapped));
        gens[roll_page].store(u32::MAX, SeqCst);
        {
            let mut drain_epoch_val = shared_epoch;
            let gw = AtomicU64::new(gen_wrapped);
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            let out = publish_record(
                &table,
                |id| panic!("rollover drain flush must not read block {id}"),
                |id| panic!("rollover drain flush must not touch block ptr {id}"),
                &gens,
                &|| gw.load(Acquire),
                9,
                shared_epoch,
                shared_epoch,
                |_| true,
                || true,
                || {
                    let mut latched = gw.load(Acquire);
                    invalidate_page_gen(&gens, (roll_page as u64) << 12, &mut latched);
                    let pending = drain_pending_with_rollover(cache::PAGES, latched);
                    assert_ne!(pending & cache::FLUSH, 0);
                    let t = Table {
                        slots: &slots,
                        epoch: drain_epoch_val,
                        window: 64,
                    };
                    advance_shared_epoch(&t, &mut drain_epoch_val, &mut latched);
                    gw.store(latched, SeqCst);
                    drain_epoch_val
                },
                || panic!("rollover drain flush must not commit"),
                |_| panic!("rollover drain flush must not call on_ready"),
                |_| panic!("rollover drain flush must not retire"),
            );
            shared_epoch = drain_epoch_val;
            gen_wrapped = gw.load(Acquire);
            assert_eq!(out, PublishOutcome::Flushed);
            assert_eq!(shared_epoch, 2);
            assert_eq!(gens[roll_page].load(Acquire), 0);
            assert_eq!(gen_wrapped, 0);
            assert!(!gens_live_in(&gens, &roll_block, 1));
            assert!(slots.iter().any(|s| s.load(Acquire) != 0));
        }

        shared_epoch = EPOCHS - 1;
        {
            let table = Table {
                slots: &slots,
                epoch: shared_epoch,
                window: 64,
            };
            advance_shared_epoch(&table, &mut shared_epoch, &mut gen_wrapped);
            assert_eq!(shared_epoch, EPOCHS);
            assert!(slots.iter().all(|s| s.load(Acquire) == 0));
        }
    }

    #[test]
    fn carry_walk_discarded_across_tlb_epoch_bump() {
        use super::runtime_cache_s1::carry_walk_current;

        let rip = 0x0000_7f00_0000_1000;
        let context = 3;
        let cr3 = 0x10_0000;
        let generation = 42;
        let epoch_before = 7;
        let invlpg_before = 11;

        let mut carry_ok = Some((rip, context, cr3, generation, epoch_before, invlpg_before, Ok::<(u64, u32), [u64; 3]>((0x5000, 0))));
        let mut carry_err = Some((rip, context, cr3, generation, epoch_before, invlpg_before, Err::<(u64, u32), [u64; 3]>([14, 0, rip])));

        assert!(carry_walk_current(
            (rip, context, cr3, generation, epoch_before, invlpg_before),
            (rip, context, cr3, generation, epoch_before, invlpg_before),
        ));
        let kept_ok = carry_ok
            .take()
            .filter(|&(r, c, p, g, ep, inv, _)| {
                carry_walk_current(
                    (r, c, p, g, ep, inv),
                    (rip, context, cr3, generation, epoch_before, invlpg_before),
                )
            })
            .map(|(_, _, _, _, _, _, w)| w);
        assert_eq!(kept_ok, Some(Ok((0x5000, 0))));

        // After `io_checkpoint` calls `tlb(s, true)`, `epoch` advances even when `(rip, context, cr3, generation, invlpg_serial)` match.
        let epoch_after = epoch_before + 1;
        assert!(!carry_walk_current(
            (rip, context, cr3, generation, epoch_before, invlpg_before),
            (rip, context, cr3, generation, epoch_after, invlpg_before),
        ));
        let mut carry_ok = Some((rip, context, cr3, generation, epoch_before, invlpg_before, Ok::<(u64, u32), [u64; 3]>((0x5000, 0))));
        let discarded_ok = carry_ok
            .take()
            .filter(|&(r, c, p, g, ep, inv, _)| {
                carry_walk_current(
                    (r, c, p, g, ep, inv),
                    (rip, context, cr3, generation, epoch_after, invlpg_before),
                )
            })
            .map(|(_, _, _, _, _, _, w)| w);
        let discarded_err = carry_err
            .take()
            .filter(|&(r, c, p, g, ep, inv, _)| {
                carry_walk_current(
                    (r, c, p, g, ep, inv),
                    (rip, context, cr3, generation, epoch_after, invlpg_before),
                )
            })
            .map(|(_, _, _, _, _, _, w)| w);
        assert_eq!(discarded_ok, None, "cached page result must be discarded after tlb_epoch bump");
        assert_eq!(discarded_err, None, "cached fault must be discarded after tlb_epoch bump");

        // After `cache::invlpg` bumps `invlpg_serial` (with unchanged `tlb_epoch`, `cr3`, `generation`, `rip`, `context`),
        // both cached results and cached faults must also be discarded.
        let invlpg_after = invlpg_before + 1;
        assert!(!carry_walk_current(
            (rip, context, cr3, generation, epoch_before, invlpg_before),
            (rip, context, cr3, generation, epoch_before, invlpg_after),
        ));
        let mut carry_ok_inv = Some((rip, context, cr3, generation, epoch_before, invlpg_before, Ok::<(u64, u32), [u64; 3]>((0x5000, 0))));
        let mut carry_err_inv = Some((rip, context, cr3, generation, epoch_before, invlpg_before, Err::<(u64, u32), [u64; 3]>([14, 0, rip])));
        let discarded_ok_inv = carry_ok_inv
            .take()
            .filter(|&(r, c, p, g, ep, inv, _)| {
                carry_walk_current(
                    (r, c, p, g, ep, inv),
                    (rip, context, cr3, generation, epoch_before, invlpg_after),
                )
            })
            .map(|(_, _, _, _, _, _, w)| w);
        let discarded_err_inv = carry_err_inv
            .take()
            .filter(|&(r, c, p, g, ep, inv, _)| {
                carry_walk_current(
                    (r, c, p, g, ep, inv),
                    (rip, context, cr3, generation, epoch_before, invlpg_after),
                )
            })
            .map(|(_, _, _, _, _, _, w)| w);
        assert_eq!(discarded_ok_inv, None, "cached page result must be discarded after invlpg_serial bump");
        assert_eq!(discarded_err_inv, None, "cached fault must be discarded after invlpg_serial bump");
    }

    #[test]
    fn pooled_entry_flush_precedes_bytes_mismatch() {
        use super::runtime_cache_s1::{PooledCurrency, verify_pooled_bytes_and_currency};

        let missed = 10u64;
        let generation = 10u64;
        let mut host_translation_requests = 0u64;
        let mut state = (generation, false);
        let out = verify_pooled_bytes_and_currency(
            &mut state,
            true,
            true,
            false,
            generation,
            missed,
            |(cur_gen, _)| {
                *cur_gen += 1; // peer flush bumped `s.generation` during `apply_second` mark
                (*cur_gen, false)
            },
            |(_, same_bytes_called)| {
                *same_bytes_called = true;
                false
            },
            |(cur_gen, _)| *cur_gen,
        );
        assert_eq!(out, PooledCurrency::Flushed);
        assert!(!state.1, "flush after apply_second must short-circuit before same_bytes");
        if out != PooledCurrency::Flushed {
            host_translation_requests += 1;
        }
        assert_eq!(host_translation_requests, 0);

        // Also when `fetch[1]` remained `u64::MAX` (`still_unmapped == true`) after a flush in `apply_second`,
        // `Flushed` must precede `Refused(BYTES)`.
        let out_unmapped = verify_pooled_bytes_and_currency(
            &mut (),
            true,
            true,
            false,
            generation,
            missed,
            |_| (generation + 1, true),
            |_| panic!("must not reach same_bytes after flush"),
            |_| generation + 1,
        );
        assert_eq!(out_unmapped, PooledCurrency::Flushed);

        // When no flush occurred in `apply_second`, trailing-byte mismatch with no drain flush returns `Refused(BYTES)`,
        // while a post-`same_bytes` `take_invalidations` flush returns `Flushed` EVEN when `same_bytes` returned `false`
        // (zero host translation requests).
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                false,
                generation,
                missed,
                |_| (generation, false),
                |_| false,
                |_| generation,
            ),
            PooledCurrency::Refused(cache::pool_refusal::BYTES),
        );
        let mut combined_host_requests = 0u64;
        let out_combined = verify_pooled_bytes_and_currency(
            &mut (),
            false,
            false,
            false,
            generation,
            missed,
            |_| (generation, false),
            |_| false,
            |_| generation + 1,
        );
        assert_eq!(out_combined, PooledCurrency::Flushed);
        if out_combined != PooledCurrency::Flushed {
            combined_host_requests += 1;
        }
        assert_eq!(combined_host_requests, 0);
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                false,
                generation,
                missed,
                |_| (generation, false),
                |_| true,
                |_| generation + 1,
            ),
            PooledCurrency::Flushed,
        );

        // `apply_second` returning `(generation, true)` (`still_unmapped == true`) must still call `drain_generation`
        // before deciding `BYTES`: a pending flush returns `Flushed`, while an unchanged generation returns `Refused(BYTES)`.
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                false,
                generation,
                missed,
                |_| (generation, true),
                |_| panic!("must not invoke same_bytes when still_unmapped"),
                |_| generation + 1,
            ),
            PooledCurrency::Flushed,
        );
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                false,
                generation,
                missed,
                |_| (generation, true),
                |_| panic!("must not invoke same_bytes when still_unmapped"),
                |_| generation,
            ),
            PooledCurrency::Refused(cache::pool_refusal::BYTES),
        );

        // `fetch_fault0_set == true` must also call `drain_generation` before returning `Refused(BYTES)`.
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                true,
                generation,
                missed,
                |_| panic!("must not invoke apply_second when fetch_fault0_set"),
                |_| panic!("must not invoke same_bytes when fetch_fault0_set"),
                |_| generation + 1,
            ),
            PooledCurrency::Flushed,
        );
        assert_eq!(
            verify_pooled_bytes_and_currency(
                &mut (),
                true,
                true,
                true,
                generation,
                missed,
                |_| panic!("must not invoke apply_second when fetch_fault0_set"),
                |_| panic!("must not invoke same_bytes when fetch_fault0_set"),
                |_| generation,
            ),
            PooledCurrency::Refused(cache::pool_refusal::BYTES),
        );
    }

    #[test]
    fn remap_index_no_duplicate_keys_and_tag_mismatch() {
        use super::runtime_cache_s1::{
            has_lookup_candidate_remap_in, pack_remap_slot, remap_check_in, remap_hash,
            remap_record_in, remap_set_and_tag, tlb_flush_state,
        };
        use std::cell::{Cell, UnsafeCell};

        let context = 3u64;
        let target_rip = 0x0000_1000_0000_0100u64;
        let (target_set, _) = remap_set_and_tag(target_rip, context);
        let mut rips = vec![target_rip];
        let mut probe_page = 0x2000u64;
        while rips.len() < 5 {
            let cand = (probe_page << 12) | 0x100;
            if remap_set_and_tag(cand, context).0 == target_set {
                rips.push(cand);
            }
            probe_page += 1;
        }
        assert_eq!(rips.len(), 5);
        let tags: Vec<u32> = rips.iter().map(|&r| remap_set_and_tag(r, context).1).collect();

        let gens: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(1)).collect();
        let mut blocks: Vec<UnsafeCell<cache::Block>> = (0..16)
            .map(|_| UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0)))
            .collect();
        let mut ways = [0u64; cache::REMAP_INDEX_WAYS];
        let meta_used = 16u64 << 4;

        // Clear way 0, then re-record key 1 -> must update way 1 in place without duplicating into way 0.
        for (idx, ((rip, tag32), id)) in [(rips[0], tags[0], 1u32), (rips[1], tags[1], 2u32)]
            .into_iter()
            .map(|(r, t, i)| ((r, t), i))
            .enumerate()
        {
            *blocks[id as usize].get_mut() =
                test_block(rip, 1 << 12, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
            let b_ref = unsafe { &*blocks[id as usize].get() };
            remap_record_in(
                &mut ways,
                b_ref.rip,
                b_ref.context,
                tag32,
                id,
                meta_used,
                |i| unsafe { &*blocks[i as usize].get() },
                &gens,
                0,
            );
            assert_eq!(ways[idx], pack_remap_slot(tag32, id));
        }
        ways[0] = 0;
        {
            blocks[2].get_mut().flags |= cache::DEAD;
            *blocks[6].get_mut() =
                test_block(rips[1], 1 << 12, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
            let b_ref = unsafe { &*blocks[6].get() };
            remap_record_in(
                &mut ways,
                b_ref.rip,
                b_ref.context,
                tags[1],
                6,
                meta_used,
                |i| unsafe { &*blocks[i as usize].get() },
                &gens,
                0,
            );
        }
        assert_eq!(ways[0], 0, "early empty way must not duplicate key in later way");
        assert_eq!(ways[1], pack_remap_slot(tags[1], 6));

        // Evicting a dead or stale-gen way on 5th colliding key prefers that victim first.
        ways = [0; cache::REMAP_INDEX_WAYS];
        for (idx, (&rip, &tag32)) in rips.iter().zip(tags.iter()).take(4).enumerate() {
            let id = (idx + 7) as u32;
            *blocks[id as usize].get_mut() =
                test_block(rip, 1 << 12, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
            let b_ref = unsafe { &*blocks[id as usize].get() };
            remap_record_in(
                &mut ways,
                b_ref.rip,
                b_ref.context,
                tag32,
                id,
                meta_used,
                |i| unsafe { &*blocks[i as usize].get() },
                &gens,
                0,
            );
        }
        gens[1].store(2, core::sync::atomic::Ordering::SeqCst);
        *blocks[11].get_mut() =
            test_block(rips[4], 2 << 12, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
        let b_ref = unsafe { &*blocks[11].get() };
        remap_record_in(
            &mut ways,
            b_ref.rip,
            b_ref.context,
            tags[4],
            11,
            meta_used,
            |i| unsafe { &*blocks[i as usize].get() },
            &gens,
            0,
        );
        assert_eq!(ways[0], pack_remap_slot(tags[4], 11));
        gens[1].store(1, core::sync::atomic::Ordering::SeqCst);

        // `tlb_flush_state` updates epochs/counts cleanly.
        let (mut epoch, mut global_epoch, mut global_flushes) = (1u64, 1u64, 0u64);
        tlb_flush_state(false, &mut epoch, &mut global_epoch, &mut global_flushes);
        assert_eq!((epoch, global_epoch, global_flushes), (2, 1, 0));
        tlb_flush_state(true, &mut epoch, &mut global_epoch, &mut global_flushes);
        assert_eq!((epoch, global_epoch, global_flushes), (3, 3, 1));

        // Crossing a 2^32 epoch boundary across intervening local flushes changes `global_epoch >> 32`
        // even when `global_epoch & 0xffff_ffff != 0`, whereas `lin_first` ignores stale pre-wrap heads.
        let (mut w_epoch, mut w_global, mut w_flushes) = (0xffff_fffe_u64, 0xffff_fffe_u64, 0u64);
        let stale_head = runtime_cache_s1::lin_head(w_global, 7);
        for _ in 0..4 {
            tlb_flush_state(false, &mut w_epoch, &mut w_global, &mut w_flushes);
        }
        assert_eq!((w_epoch, w_global), (0x1_0000_0002, 0xffff_fffe));
        let old_global = w_global;
        tlb_flush_state(true, &mut w_epoch, &mut w_global, &mut w_flushes);
        assert_eq!(w_global, 0x1_0000_0003);
        assert_ne!(w_global & 0xffff_ffff, 0);
        assert_ne!(old_global >> 32, w_global >> 32);
        assert_eq!(runtime_cache_s1::lin_first(stale_head, w_global), 0);

        // First-frame remap sequence + O(1) `remap_check_in` + `has_lookup_candidate_remap_in`.
        let mut remap_ways = [0u64; cache::REMAP_INDEX_WAYS];
        let remap_rip = 0x0000_3000_0000_0400u64;
        let (_, remap_tag) = remap_set_and_tag(remap_rip, context);
        let gpa0_a = 4u64 << 12;
        let gpa0_b = 5u64 << 12;
        *blocks[14].get_mut() =
            test_block(remap_rip, gpa0_a, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
        remap_record_in(
            &mut remap_ways,
            remap_rip,
            context,
            remap_tag,
            14,
            meta_used,
            |i| unsafe { &*blocks[i as usize].get() },
            &gens,
            0,
        );
        assert!(remap_check_in(
            &remap_ways,
            remap_rip,
            context,
            remap_tag,
            gpa0_b,
            meta_used,
            |i| unsafe { &*blocks[i as usize].get() },
            &gens,
            0,
        ));
        assert!(!remap_check_in(
            &remap_ways,
            remap_rip,
            context,
            remap_tag,
            gpa0_a,
            meta_used,
            |i| unsafe { &*blocks[i as usize].get() },
            &gens,
            0,
        ));
        assert!(has_lookup_candidate_remap_in(
            &remap_ways,
            remap_tag,
            meta_used,
            |id| id == 14,
        ));
        *blocks[15].get_mut() =
            test_block(remap_rip, gpa0_b, u64::MAX, context, 0, [1, 0], cache::BLOCK_READY);
        remap_record_in(
            &mut remap_ways,
            remap_rip,
            context,
            remap_tag,
            15,
            meta_used,
            |i| unsafe { &*blocks[i as usize].get() },
            &gens,
            0,
        );
        assert_eq!(remap_ways, [pack_remap_slot(remap_tag, 15), 0, 0, 0]);

        // Tag mismatch never dereferences `block_by_id`.
        let rip = 0x0000_4000_0000_1234u64;
        let ctx2 = 7u64;
        let h = remap_hash(rip, ctx2);
        let (set_idx, tag32) = remap_set_and_tag(rip, ctx2);
        assert_eq!(set_idx, (h as usize) & (cache::REMAP_INDEX_SETS - 1));
        assert_eq!(tag32, (h >> 32) as u32);
        let mismatch_tag = tag32 ^ 1;
        let dummy = test_block(rip, 1 << 12, u64::MAX, ctx2, 0, [1, 0], cache::BLOCK_READY);
        let calls = Cell::new(0usize);
        let counting_block_by_id = |_id: u32| -> &cache::Block {
            calls.set(calls.get() + 1);
            &dummy
        };
        let mut m_ways = [
            pack_remap_slot(mismatch_tag, 1),
            pack_remap_slot(mismatch_tag, 2),
            pack_remap_slot(mismatch_tag, 3),
            0,
        ];
        assert!(!remap_check_in(
            &m_ways,
            rip,
            ctx2,
            tag32,
            2 << 12,
            meta_used,
            counting_block_by_id,
            &gens,
            0,
        ));
        assert!(!has_lookup_candidate_remap_in(&m_ways, tag32, meta_used, |id| {
            let _ = counting_block_by_id(id);
            true
        }));
        remap_record_in(
            &mut m_ways,
            rip,
            ctx2,
            tag32,
            4,
            meta_used,
            counting_block_by_id,
            &gens,
            0,
        );
        assert_eq!(m_ways[3], pack_remap_slot(tag32, 4));
        assert_eq!(calls.get(), 0, "tag mismatch must not dereference block_by_id");
    }

    #[test]
    fn answer_allowance_enforces_aggregate_cap_retires_evicts_moved_and_bounds_dropped() {
        use std::sync::Condvar;
        let g = [0; GATING];
        let sample = entry(0x7f00_0000_1100, 0, &[0x11; 16], 0, g);
        let size = sample.size();
        assert!(movable(&sample));

        // 1a. Paused-winner contention & refused distinct key (nothing reclaimable):
        let allow_pause = AnswerAllowance::new(size);
        let map_p = Answers::with_allowance(u64::MAX, usize::MAX, allow_pause.clone());
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let entered = entered.clone();
            let release = release.clone();
            *map_p.on_after_reserve.lock().unwrap() = Some(Arc::new(move || {
                *entered.0.lock().unwrap() = true;
                entered.1.notify_all();
                let mut rel = release.0.lock().unwrap();
                while !*rel {
                    rel = release.1.wait(rel).unwrap();
                }
            }));
        }
        let map_t = map_p.clone();
        let t_a = std::thread::spawn(move || {
            let e = entry(0x7f00_0000_1100, 0, &[0xaa; 16], 0, g);
            map_t.insert(None, e, &[0xaa; 16], 0x7f00_0000_1100);
        });
        {
            let mut started = entered.0.lock().unwrap();
            while !*started {
                started = entered.1.wait(started).unwrap();
            }
        }
        assert_eq!(allow_pause.used(), size);
        let k_refused = entry(0x7f00_0000_2100, 1, &[0xbb; 16], 0, g);
        assert!(movable(&k_refused));
        map_p.insert(None, k_refused, &[0xbb; 16], 0x7f00_0000_2100);
        assert!(hit(&map_p, &[0xbb; 16], 0x7f00_0000_2100, None, &g).is_none());
        assert!(map_p.find_moved(&[0xbb; 16], 0x7f00_0000_2100, None, &g).is_none());
        {
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
        }
        t_a.join().unwrap();
        *map_p.on_after_reserve.lock().unwrap() = None;
        assert_eq!(allow_pause.used(), map_p.kept().0);
        assert_eq!(allow_pause.used(), map_p.own_bytes.load(Acquire));

        // 1b. Late split reclaim across two registered maps evicts moved index and preserves exact byte invariant:
        // Use a deterministic hash key so each of the `SHARDS` shards deterministically gets 2 page-contained RIPs (`off < 4080`).
        let cap_split = SHARDS * 2 * size;
        let allow_split = AnswerAllowance::new(cap_split);
        let fixed_pick = Universal([0, 1u128 << (128 - SHARDS.trailing_zeros()), 0, 0]);
        let m1 = Answers::with_allowance_and_pick(u64::MAX, usize::MAX, allow_split.clone(), fixed_pick.clone());
        let m2 = Answers::with_allowance_and_pick(u64::MAX, usize::MAX, allow_split.clone(), fixed_pick);
        let mut shard_rips: [Vec<u64>; SHARDS] = std::array::from_fn(|_| Vec::new());
        for off in 0..4080u64 {
            if shard_rips.iter().all(|v| v.len() >= 2) {
                break;
            }
            let candidate = 0x7f00_0000_0000 + off;
            let k = key(None, candidate, &[]);
            let idx = std::hash::BuildHasher::hash_one(&m1.pick, (k.0, k.1)) as usize % SHARDS;
            if shard_rips[idx].len() < 2 {
                shard_rips[idx].push(candidate);
            }
        }
        assert!(shard_rips.iter().all(|v| v.len() == 2));
        let mut old_bytes_vec = [0u8; 16];
        let mut old_rip = 0u64;
        let mut seq = 0u64;
        for (s, rips) in shard_rips.iter().enumerate() {
            for (slot, &rip) in rips.iter().enumerate() {
                let mut b = [0u8; 16];
                b[..8].copy_from_slice(&seq.to_le_bytes());
                b[8..].copy_from_slice(&(seq + 1).to_le_bytes());
                if s == 0 && slot == 0 {
                    old_bytes_vec = b;
                    old_rip = rip;
                }
                m1.insert(None, entry(rip, 0, &b, 0, g), &b, rip);
                seq += 1;
            }
        }
        assert_eq!(allow_split.used(), cap_split);
        let probe_rip = 0x7f00_0005_2000 | (old_rip & 0xfff);
        assert!(m1.find_moved(&old_bytes_vec, probe_rip, None, &g).is_some());
        let e_new = entry(0x7f00_0000_3100, 1, &[0xcc; 16], 0, g);
        m2.insert(None, e_new, &[0xcc; 16], 0x7f00_0000_3100);
        assert_eq!(m2.kept().0, size, "m2 must retain the newly inserted replacement after cross-map reclaim");
        assert!(m1.find_moved(&old_bytes_vec, probe_rip, None, &g).is_none(), "reclaimed entry must leave moved index");
        let sum_kept = m1.kept().0 + m2.kept().0;
        let sum_own = m1.own_bytes.load(Acquire) + m2.own_bytes.load(Acquire);
        assert_eq!(allow_split.used(), sum_kept);
        assert_eq!(allow_split.used(), sum_own);
        assert!(allow_split.used() <= cap_split);

        // 2. Drop retirement strict-ordering check:
        let allow_drop = AnswerAllowance::new(SHARDS * 4 * size);
        let map_d = Answers::with_allowance(u64::MAX, usize::MAX, allow_drop.clone());
        let e_drop = entry(0x7f00_0000_4100, 0, &[0xdd; 16], 0, g);
        let s_bytes = e_drop.size();
        let weak_entry = Arc::downgrade(&e_drop);
        map_d.insert(None, e_drop, &[0xdd; 16], 0x7f00_0000_4100);
        let hook_ran = Arc::new(AtomicBool::new(false));
        {
            let weak_entry = weak_entry.clone();
            let hook_ran = hook_ran.clone();
            *map_d.on_before_refund.lock().unwrap() = Some(Arc::new(move |al: &AnswerAllowance| {
                assert_eq!(weak_entry.strong_count(), 0, "all owned Arc<Entry> must be dropped before refund");
                assert_eq!(al.used(), s_bytes, "allowance.used must still reflect own_bytes before refund");
                assert_eq!(al.maps(), 0);
                hook_ran.store(true, SeqCst);
            }));
        }
        drop(map_d);
        assert!(hook_ran.load(SeqCst));
        assert_eq!((allow_drop.used(), allow_drop.maps()), (0, 0));
        let map_d2 = Answers::with_allowance(u64::MAX, usize::MAX, allow_drop.clone());
        let e_drop2 = entry(0x7f00_0000_5100, 0, &[0xee; 16], 0, g);
        map_d2.insert(None, e_drop2, &[0xee; 16], 0x7f00_0000_5100);
        assert_eq!((allow_drop.used(), allow_drop.maps()), (s_bytes, 1));

        // 3. Interleaved eviction + recompiled() consumption + reinsertion churn (>= 131,073 cycles)
        //    plus explicit consume -> reinsert -> pump eviction of stale queue entry check:
        let allow_churn = AnswerAllowance::new(SHARDS * 4 * size);
        let map_c = Answers::with_allowance(u64::MAX, usize::MAX, allow_churn.clone());
        let mut tracked = None;
        let mut recompiled_hits = 0usize;
        for i in 0..131_073u64 {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&i.to_le_bytes());
            b[8..].copy_from_slice(&(i ^ 0x5555_5555).to_le_bytes());
            let e = entry(0x1100 + (i << 12), 0, &b, 0, g);
            if i == 0 {
                tracked = Some((e.clone(), b));
            }
            if i % 2 == 0 {
                let _ = map_c.recompiled(None, &e);
            }
            map_c.insert(None, e, &b, 0x1100);
            if i == 65_000 {
                if let Some((ref te, _)) = tracked {
                    if map_c.recompiled(None, te).is_some() {
                        recompiled_hits += 1;
                    }
                }
            }
        }
        assert!(recompiled_hits >= 1, "expected at least one real recompiled hit after churn eviction");
        assert!(allow_churn.used() <= SHARDS * 4 * size);
        {
            let d = map_c.dropped.lock().unwrap();
            assert!(d.map.len() <= DROPPED_CAP, "dropped.map len {}", d.map.len());
            assert!(d.order.len() <= DROPPED_CAP, "dropped.order len {}", d.order.len());
        }
        // Verify consuming fp (leaving stale queue entry), reinserting fp, and popping the stale queue entry preserves the fresh fp:
        let mut dropped_test = Dropped::default();
        let target_fp = 0xdead_beef_cafe_0001u64;
        dropped_test.insert(target_fp, 1);
        assert_eq!(dropped_test.remove(target_fp), Some(1));
        for k in 1..=(DROPPED_CAP as u64 - 2) {
            dropped_test.insert(0x1000_0000_0000 + k, 0);
        }
        // Reinsert target_fp (now order.len() == DROPPED_CAP, stale first occurrence still at front of `order`!):
        dropped_test.insert(target_fp, 2);
        // One more distinct insert pops the stale first occurrence of target_fp while fresh (2, seq) is live in `map`:
        dropped_test.insert(0x2000_0000_0001, 0);
        assert_eq!(dropped_test.remove(target_fp), Some(2));
        assert!(dropped_test.map.len() <= DROPPED_CAP && dropped_test.order.len() <= DROPPED_CAP);
    }

    /// The moved index finds an answer's bytes at another page offset when they lie in the page there, under the
    /// same limit and half; never an answer cut by the end of its bytes or of 32-bit code; a sweep's dropped answer leaves it.
    #[test]
    fn the_moved_index_finds_bytes_at_another_page_offset_within_the_page() {
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * 64);
        let g = [0; GATING];
        let b: Vec<u8> = (1..=20).collect();
        a.insert(None, entry(0x7f00_0000_1100, 0, &b, 0, g), &b, 0x7f00_0000_1100);
        let at = |bytes: &[u8], rip, limit| a.find_moved(bytes, rip, limit, &g).map(|e| (e.owner, e.rip));
        assert_eq!(at(&b, 0x7f00_0005_2340, None), Some((0, 0x7f00_0000_1100)));
        assert_eq!(at(&b, 0x7f00_0005_2ff0, None), None, "20 bytes from 0xff0 cross the page");
        assert!(at(&[&b[..], &[9, 9]].concat(), 0x7f00_0005_2340, None).is_some());
        let mut other = b.clone();
        other[17] ^= 1;
        assert_eq!(at(&other, 0x7f00_0005_2340, None), None);
        assert_eq!(at(&b, 0xffff_8000_0000_2340, None), None);
        assert_eq!(at(&b, 0x7f00_0005_2340, Some(3)), None);
        a.insert(None, entry(0x7f00_0000_3200, 1, &[0xc3], 0, g), &[0xc3], 0x7f00_0000_3200);
        assert_eq!(at(&[0xc3, 0, 0], 0x7f00_0005_4567, None), Some((1, 0x7f00_0000_3200)));
        let whole = Entry { whole: true, ..Arc::into_inner(entry(0x7f00_0000_5100, 2, &[7; 8], 0, g)).unwrap() };
        a.insert(None, Arc::new(whole), &[7; 8], 0x7f00_0000_5100);
        assert_eq!(at(&[7; 8], 0x7f00_0005_6200, None), None);
        let tag = tag32([false; 4], [false; 2], 0).unwrap();
        let e32 = Entry { tag, ..Arc::into_inner(entry(0x40_7100, 2, &[6; 8], 0, g)).unwrap() };
        a.insert(None, Arc::new(e32), &[6; 8], 0x40_7100 | tag);
        assert_eq!(at(&[6; 8], 0x7f00_0005_6200, None), None);
        for i in 0..4 * 64u64 {
            let x = [i.to_le_bytes(), [1; 8]].concat();
            a.insert(None, entry(0x7f00_0000_1100 + ((i + 1) << 12), 3, &x, 0, g), &x, 0x7f00_0000_1100);
        }
        assert!(hit(&a, &b, 0x7f00_0000_1100, None, &g).is_none(), "still kept");
        assert_eq!(at(&b, 0x7f00_0005_2340, None), None, "the index kept a dropped answer");
    }

    /// Colliding movable entries sharing a `MovedKey` promote `Small -> Large` above 8 slots, remain findable
    /// across first/middle/last/non-member removals (`swap_remove` index updates), demote `Large -> Small` at 4 slots
    /// (shrinking capacity to 4), drop the empty bucket, and account `MOVED_BOOKKEEPING` in `Answers::insert`.
    #[test]
    fn moved_bucket_lazily_indexes_and_removes_colliding_entries() {
        assert!(size_of::<MovedBucket>() <= 32);
        assert!(
            size_of::<MovedKey>() + size_of::<MovedBucket>() + size_of::<MovedSlot>()
                <= MOVED_BOOKKEEPING
        );

        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * 64);
        let g = [0; GATING];
        let probe_rip = 0x7f00_0005_2340;
        let lead = [0x90u8; MOVED_LEAD];
        let k = moved_key(None, 0, &lead);
        let shard = a.moved_shard(&k);

        let prefixes: Vec<Vec<u8>> = (0..20u64).map(|i| [&lead[..], &i.to_le_bytes()].concat()).collect();
        let entries: Vec<Arc<Entry>> = prefixes
            .iter()
            .enumerate()
            .map(|(i, p)| entry(0x7f00_0000_1100 + ((i as u64) << 12), i as u8, p, 0, g))
            .collect();

        for (i, e) in entries.iter().enumerate() {
            a.moved_add(None, e);
            let m = a.moved[shard].lock().unwrap();
            let b = m.get(&k).expect("bucket present");
            assert_eq!(b.slots().len(), i + 1);
            if i + 1 <= 8 {
                assert!(matches!(b, MovedBucket::Small(_)), "len {} must stay Small", i + 1);
            } else {
                assert!(matches!(b, MovedBucket::Large(_)), "len {} must promote to Large", i + 1);
            }
        }

        for i in 0..entries.len() {
            let found = a.find_moved(&prefixes[i], probe_rip, None, &g).expect("entry found");
            assert!(Arc::ptr_eq(&found, &entries[i]));
        }

        // Removing a non-member with the same MovedKey is a no-op.
        let outsider_prefix = [&lead[..], &999u64.to_le_bytes()].concat();
        let outsider = entry(0x7f00_000f_0100, 99, &outsider_prefix, 0, g);
        a.moved_remove(None, &outsider);
        assert_eq!(a.moved[shard].lock().unwrap().get(&k).unwrap().slots().len(), entries.len());

        let mut live = vec![true; entries.len()];
        // Remove first, middle, and last (plus an already-removed idempotent check).
        for idx in [0usize, 10, 19, 10] {
            a.moved_remove(None, &entries[idx]);
            live[idx] = false;
            for i in 0..entries.len() {
                let got = a.find_moved(&prefixes[i], probe_rip, None, &g);
                if live[i] {
                    assert!(Arc::ptr_eq(&got.expect("remaining entry found"), &entries[i]));
                } else {
                    assert!(got.is_none(), "removed entry {i} still found");
                }
            }
        }

        // Remove remaining entries one by one and verify Large -> Small demotion on 5 -> 4 transition.
        let mut remaining = live.iter().filter(|&&v| v).count();
        for idx in 1..19 {
            if !live[idx] {
                continue;
            }
            if remaining == 5 {
                let m = a.moved[shard].lock().unwrap();
                assert!(matches!(m.get(&k).unwrap(), MovedBucket::Large(_)), "5 slots must stay Large");
            }
            a.moved_remove(None, &entries[idx]);
            live[idx] = false;
            remaining -= 1;
            if remaining == 4 {
                let m = a.moved[shard].lock().unwrap();
                let MovedBucket::Small(slots) = m.get(&k).unwrap() else {
                    panic!("4 slots must demote from Large to Small");
                };
                assert_eq!(slots.len(), 4);
                assert!(slots.capacity() <= 4, "demoted Small vec capacity {} must shrink to <= 4", slots.capacity());
            }
            for i in 0..entries.len() {
                let got = a.find_moved(&prefixes[i], probe_rip, None, &g);
                if live[i] {
                    assert!(Arc::ptr_eq(&got.expect("survivor found"), &entries[i]));
                } else {
                    assert!(got.is_none());
                }
            }
        }
        assert!(!a.moved[shard].lock().unwrap().contains_key(&k), "empty bucket must be removed");

        // Verify Answers::insert byte reservation/cap accounting (`Entry::size()` / `MOVED_BOOKKEEPING`)
        // across singleton, colliding Large promotion, eviction, and drop refund.
        let non_movable = entry(0x7f00_0000_1ff8, 0, &prefixes[0], 0, g);
        assert!(!movable(&non_movable));
        assert!(movable(&entries[0]));
        let sample_size = entries[0].size();
        assert_eq!(sample_size, non_movable.size() + MOVED_BOOKKEEPING);

        let allow = AnswerAllowance::new(SHARDS * 10 * sample_size);
        let capped = Answers::with_allowance(u64::MAX, usize::MAX, allow.clone());
        let cap_shard = capped.moved_shard(&k);

        capped.insert(None, entry(entries[0].rip, 0, &prefixes[0], 0, g), &prefixes[0], entries[0].rip);
        assert_eq!(allow.used(), sample_size);
        assert_eq!(capped.own_bytes.load(Acquire), sample_size);
        assert_eq!(capped.kept().0, sample_size);
        {
            let m = capped.moved[cap_shard].lock().unwrap();
            let MovedBucket::Small(slots) = m.get(&k).expect("singleton bucket present") else {
                panic!("singleton must stay Small");
            };
            assert_eq!(slots.len(), 1);
        }

        for i in 1..10 {
            let rip = 0x7f00_0000_1100 + ((i as u64) << 12);
            capped.insert(None, entry(rip, i as u8, &prefixes[i], 0, g), &prefixes[i], rip);
        }
        assert_eq!(allow.used(), 10 * sample_size);
        assert_eq!(capped.own_bytes.load(Acquire), 10 * sample_size);
        assert_eq!(capped.kept().0, 10 * sample_size);
        assert!(matches!(
            capped.moved[cap_shard].lock().unwrap().get(&k).unwrap(),
            MovedBucket::Large(_)
        ));

        // 11th insert exceeds shard cap and triggers sweep + moved_remove + refund, keeping byte accounting exact.
        let rip_11 = 0x7f00_0000_1100 + (10u64 << 12);
        capped.insert(None, entry(rip_11, 10, &prefixes[10], 0, g), &prefixes[10], rip_11);
        assert!(allow.used() < 10 * sample_size);
        assert_eq!(allow.used(), capped.own_bytes.load(Acquire));
        assert_eq!(allow.used(), capped.kept().0);
        assert!(capped.sweeps().0 >= 1);

        drop(capped);
        assert_eq!(allow.used(), 0);
    }

    #[test]
    fn moved_bucket_shrinks_proportionally_after_bulk_eviction() {
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * 64);
        let g = [0; GATING];
        let probe_rip = 0x7f00_0005_2340;
        let lead = [0x90u8; MOVED_LEAD];
        let k = moved_key(None, 0, &lead);
        let shard = a.moved_shard(&k);

        let prefixes: Vec<Vec<u8>> = (0..1024u64)
            .map(|i| [&lead[..], &i.to_le_bytes()].concat())
            .collect();
        let entries: Vec<Arc<Entry>> = prefixes
            .iter()
            .enumerate()
            .map(|(i, p)| entry(0x7f00_0000_1100 + ((i as u64) << 12), (i & 0xff) as u8, p, 0, g))
            .collect();

        for e in &entries {
            a.moved_add(None, e);
        }
        for e in &entries[..1019] {
            a.moved_remove(None, e);
        }

        {
            let m = a.moved[shard].lock().unwrap();
            let MovedBucket::Large(large) = m.get(&k).expect("5 slots must stay Large") else {
                panic!("expected Large bucket at 5 slots");
            };
            assert_eq!(large.slots.len(), 5);
            assert!(
                large.slots.capacity() <= 32,
                "slots capacity {} must shrink <= 32",
                large.slots.capacity()
            );
            assert!(
                large.index.capacity() <= 64,
                "index capacity {} must shrink <= 64",
                large.index.capacity()
            );
        }

        for i in 0..1019 {
            assert!(a.find_moved(&prefixes[i], probe_rip, None, &g).is_none());
        }
        for i in 1019..1024 {
            let got = a
                .find_moved(&prefixes[i], probe_rip, None, &g)
                .expect("remaining entry must match");
            assert!(Arc::ptr_eq(&got, &entries[i]));
        }

        a.moved_remove(None, &entries[1019]);
        {
            let m = a.moved[shard].lock().unwrap();
            let MovedBucket::Small(slots) = m.get(&k).expect("4 slots must demote to Small") else {
                panic!("expected Small bucket at 4 slots");
            };
            assert_eq!(slots.len(), 4);
            assert!(slots.capacity() <= 4);
        }
        for i in 1020..1024 {
            let got = a
                .find_moved(&prefixes[i], probe_rip, None, &g)
                .expect("remaining entry must match");
            assert!(Arc::ptr_eq(&got, &entries[i]));
        }

        for e in &entries[1020..] {
            a.moved_remove(None, e);
        }
        assert!(!a.moved[shard].lock().unwrap().contains_key(&k));
    }

    /// The lookup filters: the lookup finds answers of every lead length at one key, and among answers with the same lead the one
    /// whose later bytes are the request's (the inline tail), before and after sweeps.
    #[test]
    fn the_lookup_finds_every_lead_length_and_tells_later_bytes_apart() {
        let a = Answers::with_cap(u64::MAX, usize::MAX, SHARDS * 64);
        let g = [0; GATING];
        let put = |owner: u8, prefix: &[u8], rip: u64| a.insert(None, entry(rip, owner, prefix, 0, g), prefix, rip);
        for n in 1..=4u8 {
            put(n, &(1..=n).collect::<Vec<u8>>(), 0x1100 + (u64::from(n) << 12));
        }
        // Same lead (5, 6, 7, 8), differing at byte 9 (in the tail word) and at byte 13 (past it).
        put(20, &[5, 6, 7, 8, 9, 9, 9, 9, 9, 1, 0, 0, 0, 0], 0x9100);
        put(21, &[5, 6, 7, 8, 9, 9, 9, 9, 9, 2, 0, 0, 0, 0], 0xa100);
        put(22, &[5, 6, 7, 8, 9, 9, 9, 9, 9, 2, 0, 0, 0, 7], 0xb100);
        let owner = |bytes: &[u8]| hit(&a, bytes, 0x1100, None, &g).map(|e| e.owner);
        for round in 0..2 {
            assert_eq!(owner(&[1]), Some(1));
            assert_eq!(owner(&[1, 2, 0xff]), Some(2));
            assert_eq!(owner(&[1, 2, 3, 0xff]), Some(3));
            assert_eq!(owner(&[1, 2, 3, 4, 5, 6, 7]), Some(4));
            assert_eq!(owner(&[5, 6, 7, 8, 9, 9, 9, 9, 9, 1, 0, 0, 0, 0, 5]), Some(20));
            assert_eq!(owner(&[5, 6, 7, 8, 9, 9, 9, 9, 9, 2, 0, 0, 0, 7]), Some(22));
            assert_eq!(owner(&[5, 6, 7, 8, 9, 9, 9, 9, 9, 3, 0, 0, 0, 0]), None);
            assert_eq!(owner(&[2, 2]), None);
            if round == 0 {
                // Past the shard's cap with answers never found: one sweep, and the ones found above stay.
                for i in 0..60u64 {
                    let x = [[0xee; 4], (i as u32).to_le_bytes()].concat();
                    put(30, &x, 0x1100 + ((i + 20) << 12));
                }
                assert_eq!(a.sweeps().0, 1);
            }
        }
    }

    /// With `FEXC` set: an answer kept at one page offset serves another, moved, admitted there and kept, under the reuse
    /// check (fexc's own compile there must equal it); one whose bytes would cross the page there is compiled.
    #[test]
    fn answers_move_to_another_page_offset() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let answers = std::sync::OnceLock::new();
        // The block (it ends at its call) and bytes after it, as a page's rest: its answer did not read to the end of its bytes.
        let user = [&include_bytes!("../tests/relocation/user.src")[..], &[0xcc; 16]].concat();
        let run = |v: u8, rip: u64| {
            let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            (c.vcpu, c.check_reuse) = (v, true);
            c.share(&answers);
            let Code::Block(b) = c.compile(&user, rip, false, &mut ()).unwrap() else {
                panic!("no block")
            };
            let n: Vec<u64> = c.admissions.iter().map(|n| n.get()).collect();
            (b, c.compiles, c.hits, c.reuse_checks, n)
        };
        let (a, ..) = std::thread::scope(|s| s.spawn(|| run(0, 0x7f12_3456_7100)).join().unwrap());
        let (b, compiles, hits, checks, n) =
            std::thread::scope(|s| s.spawn(|| run(1, 0x7f12_3456_8340)).join().unwrap());
        assert_eq!(
            (b.guest_insns, compiles, hits, checks, n[why::MOVED]),
            (a.guest_insns, 0, 1, 1, 1)
        );
        assert_ne!(a.object, b.object);
        // Kept at its new RIP: found there again, its kept form reused (no admission).
        let (_, compiles, hits, _, n) =
            std::thread::scope(|s| s.spawn(|| run(1, 0x7f12_3456_8340)).join().unwrap());
        assert_eq!((compiles, hits, n[why::MOVED], n[why::SKIPPED]), (0, 1, 0, 1));
        let (_, compiles, _, _, n) =
            std::thread::scope(|s| s.spawn(|| run(2, 0x7f12_3456_9ff0)).join().unwrap());
        assert_eq!((compiles, n[why::MOVED]), (1, 0));
    }

    /// With `FEXC` set: fexc decides a guest-RIP-addressed access's checks from its address, so an answer moves to another
    /// page offset only where those come out alike (`relocation::object_moved`), under the reuse check: a misaligned MOVAPS
    /// operand (its alignment stub) that would be aligned there, and an 8-byte store that crosses a page (its split check)
    /// and would not, are compiled; a store aligned alike and inside its page at both RIPs is moved.
    #[test]
    fn moved_answers_keep_the_checks_of_rip_relative_accesses() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        // `insn` (7 bytes, its disp32 last) at `from` addressing `target`, then `ret` and bytes after it (an answer that did
        // not read to the end of its bytes); compiled at `from`, then asked at `to`: (compiles, moved) of the second.
        let case = |insn: [u8; 3], from: u64, target: u64, to: u64| {
            let disp = (target.wrapping_sub(from + 7) as i64 as i32).to_le_bytes();
            let code = [&insn[..], &disp, &[0xc3], &[0xcc; 16]].concat();
            let answers = std::sync::OnceLock::new();
            let run = |v: u8, rip: u64| {
                let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
                (c.vcpu, c.check_reuse) = (v, true);
                c.share(&answers);
                assert!(matches!(c.compile(&code, rip, false, &mut ()).unwrap(), Code::Block(_)));
                (c.compiles, c.admissions[why::MOVED].get())
            };
            std::thread::scope(|s| s.spawn(|| run(0, from)).join().unwrap());
            std::thread::scope(|s| s.spawn(|| run(1, to)).join().unwrap())
        };
        let (movaps, store) = ([0x0f, 0x28, 0x05], [0x48, 0x89, 0x05]); // movaps xmm0, [rip+d]; mov [rip+d], rax
        // Misaligned at 0x7f12_3456_8008; 0x1238 further, aligned.
        assert_eq!(case(movaps, 0x7f12_3456_7100, 0x7f12_3456_8008, 0x7f12_3456_8338), (1, 0));
        // Crossing at 0x...8ffc; 0x1240 further (a multiple of 32), inside its page.
        assert_eq!(case(store, 0x7f12_3456_7100, 0x7f12_3456_8ffc, 0x7f12_3456_8340), (1, 0));
        // Inside its page at both.
        assert_eq!(case(store, 0x7f12_3456_7100, 0x7f12_3456_8100, 0x7f12_3456_8340), (0, 1));
    }

    /// With `FEXC` set (perf chunk 13): two compilers sharing one map on two threads: the second's request at another RIP is
    /// the first's answer, relocated and admitted at its own RIP (checked against its own compile), counted by source.
    #[test]
    fn compilers_share_answers_across_threads() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let answers = std::sync::OnceLock::new();
        let user = include_bytes!("../tests/relocation/user.src");
        let run = |v: u8, rip: u64| {
            let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            (c.vcpu, c.check_reuse) = (v, true);
            c.share(&answers);
            let Code::Block(b) = c.compile(user, rip, false, &mut ()).unwrap() else {
                panic!("no block")
            };
            (b, c.compiles, c.relocated, c.reuse_checks, c.hits_by_source)
        };
        let (a, ..) = std::thread::scope(|s| s.spawn(|| run(0, 0x7f12_3456_7100)).join().unwrap());
        let (b, compiles, relocated, checks, by) =
            std::thread::scope(|s| s.spawn(|| run(1, 0x7f12_3456_8100)).join().unwrap());
        assert_eq!(
            (a.guest_insns, b.guest_insns, compiles, relocated, checks),
            (4, 4, 0, 1, 1)
        );
        assert_eq!(by[0], 1);
        assert!(by[1..].iter().all(|&n| n == 0));
        assert_ne!(a.object, b.object);
        assert_eq!(answers.get().unwrap().kept().1, 1);
    }
    /// With `FEXC` set (R2 review): an answer with a spill area is not a host error. The block is translated again with half
    /// its instructions; a spill area at one instruction is delivered as #UD (`REFUSED`, no-stop change; it was the typed stop
    /// `spill_area`). fexc spills on none of the corpora,
    /// so the cached answers are given a spill area (header `spill_bytes`).
    #[test]
    fn spill_areas_retry_then_stop() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        let code = [0x48, 0x01, 0xd8, 0x48, 0x01, 0xd8, 0x48, 0x01, 0xd8, 0xc3]; // add rax, rbx x3; ret
        let spill = |c: &mut super::Compiler| {
            edit(c, |e| {
                if let Answer::Object(o) = &mut e.answer {
                    o[60..64].copy_from_slice(&8u32.to_le_bytes());
                }
            })
        };
        let insns =
            |c: &mut super::Compiler| match c.compile(&code, 0x1000, false, &mut ()).unwrap() {
                Code::Block(b) => Ok(b.guest_insns),
                Code::None(reason) => Err(reason),
                Code::System(s) if s.kind == exec::system::REFUSED => Err("refused".into()),
                Code::System(_) => panic!("system"),
            };
        assert_eq!(insns(&mut c), Ok(4));
        spill(&mut c);
        assert_eq!(insns(&mut c), Ok(2)); // translated again at 2
        c.compile(&code, 0x1000, true, &mut ()).unwrap(); // the step translation (limit 1) cached too
        spill(&mut c);
        assert_eq!(insns(&mut c), Err("refused".into()));
    }

    /// With `FEXC` set: a repeated request is answered from the cache, a different RIP, bytes or block limit is compiled.
    /// The request body (and so every persistent-cache key) is byte for byte what the per-argument `String` version built.
    /// The recorder's records are what `channel_replay_matches_the_pipe` reads: u32 length, then the body as posted.
    #[test]
    fn recorded_requests_read_back_as_the_replay_reads_them() {
        let mut out = Vec::new();
        for body in [&b"\x05\0\0\0abcde+code"[..], b"x"] {
            super::write_record(&mut out, body).unwrap();
        }
        let mut at = 0;
        let mut seen = Vec::new();
        while at < out.len() {
            let n = u32::from_le_bytes(out[at..at + 4].try_into().unwrap()) as usize;
            seen.push(&out[at + 4..at + 4 + n]);
            at += 4 + n;
        }
        assert_eq!(seen, [&b"\x05\0\0\0abcde+code"[..], b"x"]);
    }

    #[test]
    fn added_replay_arguments_keep_the_body_well_formed() {
        let c = Compiler::with_features(Path::new("/nonexistent"), u64::MAX, None);
        let body = c.body_with(&[0x90, 0xc3], "0x1234".into(), Some(4));
        assert_eq!(with_added_args(&body, &[]), body);
        let added = with_added_args(&body, &["--feature", "afp=0"]);
        let args = |b: &[u8]| {
            let n = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
            (b[4..4 + n].to_vec(), b[4 + n..].to_vec())
        };
        let ((old, bytes), (new, bytes2)) = (args(&body), args(&added));
        assert_eq!((bytes, new), (bytes2, [&old[..], b"--feature\0afp=0\0"].concat()));
    }
    #[test]
    fn translation_options_are_always_requested() {
        let c = Compiler::with_features(Path::new("/nonexistent"), u64::MAX, None);
        let body = c.body_with(&[0x90], "0x1234".into(), None);
        for a in [&b"--ext-conds\x004\0"[..], b"--push-run\0", b"--narrow-cmp\0"] {
            assert!(body.windows(a.len()).any(|w| w == a));
        }
    }
    #[test]
    fn body_bytes_are_unchanged() {
        fn reference(c: &Compiler, bytes: &[u8], rip: String, limit: Option<u32>) -> Vec<u8> {
            let mut args = vec!["--profile".to_string(), "slice1".into(), "--rip".into(), rip];
            if let Some(n) = limit {
                args.extend(["--max-insts".into(), n.to_string()]);
            }
            for feature in admission::feature_overrides(c.supported) {
                args.extend(["--feature".into(), feature]);
            }
            args.extend(["--ext-conds", "4"].map(String::from));
            if c.push_run {
                args.push("--push-run".into());
            }
            args.push("--narrow-cmp".into());
            for (on, a) in [(c.sse_gated, "--sse-gated"), (c.avx_gated, "--avx-gated"), (c.alignment_gated, "--alignment-gated")] {
                if on {
                    args.push(a.into());
                }
            }
            args.extend(c.x87.iter().cloned());
            for (on, a) in [(c.cpl0, "--cpl0"), (c.tsc, "--tsc"), (c.bulk, "--bulk"), (!c.inline_gather, "--no-inline-gather"), (c.bits32 && c.fp_trap_flags, "--fp-trap-flags"), (!c.inline_string, "--string-svc")] {
                if on {
                    args.push(a.into());
                }
            }
            let args: Vec<u8> = args.iter().flat_map(|a| a.bytes().chain([0])).collect();
            let mut body = (args.len() as u32).to_le_bytes().to_vec();
            body.extend(args);
            body.extend(bytes);
            body
        }
        for supported in [0, u64::MAX, 0b1011] {
            let mut c = Compiler::with_features(Path::new("/nonexistent"), supported, None);
            for flags in 0..256u32 {
                (c.sse_gated, c.avx_gated, c.alignment_gated) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                (c.cpl0, c.tsc, c.bulk) = (flags & 8 != 0, flags & 16 != 0, flags & 32 != 0);
                c.inline_gather = flags & 64 == 0;
                c.fp_trap_flags = flags & 128 == 0;
                c.push_run = flags % 5 != 0;
                c.x87 = if flags % 3 == 0 { vec![] } else { vec!["--x87".into(), "mode".into()] };
                for limit in [None, Some(1), Some(64)] {
                    let bytes = [0x90, 0xc3, flags as u8];
                    assert_eq!(c.body_with(&bytes, "0x1234".into(), limit), reference(&c, &bytes, "0x1234".into(), limit));
                    assert_eq!(c.disk_body(&bytes, 0xffff_8000_0000_1234, limit), reference(&c, &bytes, "k:0x234".into(), limit));
                }
            }
        }
        let mut c32 = Compiler::with_features(Path::new("/nonexistent"), 0, None);
        c32.bits32 = true;
        for fp_trap_flags in [false, true] {
            c32.fp_trap_flags = fp_trap_flags;
            let body = c32.body_with(&[0x90], "0x1234".into(), None);
            let args = String::from_utf8_lossy(&body[4..body.len() - 1]);
            assert_eq!(args.contains("--fp-trap-flags"), fp_trap_flags);
        }
    }
    /// M2, with `FEXC` set: a request for 32-bit code asks fexc for `--bitness 32` (with `--push-run`, task 4), is admitted under
    /// the 32-bit rules, and its answer is kept and moved to other EIPs as 64-bit code's is (M2 reuse), apart from a 64-bit
    /// request's for the same bytes and from one under other null segments or another x87 guess it read.
    #[test]
    fn answers_for_32_bit_code_are_kept_by_mode_segments_and_guess() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        c.bits32 = true;
        let body = c.body(&[0x90], 0x1000, None);
        let args = String::from_utf8_lossy(&body[4..body.len() - 1]).replace('\0', " ");
        assert!(args.contains("--bitness 32") && args.contains("--push-run"), "{args}");
        let code = [0x40, 0x01, 0xd8, 0xc3]; // inc eax; add eax, ebx; ret (64-bit code: REX add; ret)
        let insns = |c: &mut super::Compiler, code: &[u8], rip| match c.compile(code, rip, false, &mut ()).unwrap() {
            Code::Block(b) => b.guest_insns,
            _ => panic!("no block"),
        };
        // M2 reuse: kept by code mode, under the reuse check (a relocated answer is fexc's at the new EIP, a kept form
        // admission's). The same bytes are another answer in 64-bit code, at the same RIP and at another.
        c.check_reuse = true;
        assert_eq!(insns(&mut c, &code, 0x1000), 3);
        assert_eq!(insns(&mut c, &code, 0x1000), 3);
        assert_eq!(insns(&mut c, &code, 0x2000), 3);
        assert_eq!((c.compiles, c.hits, c.relocated, c.disk_hits), (1, 2, 1, 0));
        c.bits32 = false;
        assert_eq!(insns(&mut c, &code, 0x1000), 2);
        assert_eq!(insns(&mut c, &code, 0x3000), 2);
        assert_eq!((c.compiles, c.hits, c.relocated), (2, 3, 2));
        c.bits32 = true;
        assert_eq!(insns(&mut c, &code, 0x3000), 3);
        assert_eq!((c.compiles, c.hits, c.relocated), (2, 4, 3));
        // Guest-EIP constants (a CALL's return address and target, a branch's two exits, the PC-thunk CALL to the next
        // instruction) at library and program addresses: relocated, the moves in their 32-bit form.
        let pic = [0x40, 0xe8, 0x00, 0x00, 0x00, 0x00]; // inc eax; call $+5
        let jcc = [0x40, 0x75, 0x10, 0x90]; // inc eax; jne $+0x12; ...
        let far = [0x40, 0xe8, 0x00, 0x10, 0xff, 0xff]; // inc eax; call $-0xf000+6
        for code in [&pic[..], &jcc, &far] {
            let (compiles, relocated) = (c.compiles, c.relocated);
            for rip in [0xf7d1_2340u64, 0xf7c5_6340, 0x5655_5340, 0x5661_2340] {
                insns(&mut c, code, rip);
            }
            assert_eq!((c.compiles - compiles, c.relocated - relocated), (1, 3), "{code:x?}");
        }
        // Refused, so compiled: anything that wraps at 4 GiB at either end (the target below 0; the return address at 4
        // GiB). A value with a zero half (once another word count) moves: 32-bit code's one form.
        let (refused, relocated) = (c.relocation_refused, c.relocated);
        insns(&mut c, &pic, 0x0000_2340); // 0x2346
        assert_eq!((c.relocation_refused, c.relocated), (refused, relocated + 1));
        insns(&mut c, &far, 0x0000_e340); // the target wraps below 0
        let fwd = [0x40, 0xe8, 0x00, 0x10, 0x00, 0x00]; // inc eax; call $+0x1006
        insns(&mut c, &fwd, 0x5655_5340);
        insns(&mut c, &fwd, 0xffff_f340); // the target wraps past 4 GiB
        assert_eq!(c.relocation_refused, refused + 2);
        // The null segments are the answer's, and the x87 guess where the compile read it (x87 code): another value is
        // another answer. An answer that read no guess is one entry under every guess, and says so (`guess_read`).
        let fld = [0xd9, 0xe8, 0xd9, 0xe8, 0xde, 0xc1, 0xdd, 0x1b, 0xc3]; // fld1; fld1; faddp; fstp qword [ebx]; ret
        let same = |c: &mut super::Compiler, code: &[u8], rip| {
            let n = c.compiles;
            insns(c, code, rip);
            c.compiles == n
        };
        c.x87_guess = 0x1000;
        assert!(!same(&mut c, &fld, 0x5655_5800) && same(&mut c, &fld, 0xf7c5_6800));
        assert!(c.guess_read);
        assert!(same(&mut c, &code, 0x4000) && !c.guess_read, "no x87: one answer under every guess");
        // A FISTP m64 that starts its unit compares its own RIP with the kept integer's: a relocation, moved with the block
        // (a plain constant before, which the libm32 campaign's reuse check found).
        let fistp = [0xdf, 0x7c, 0x24, 0x20, 0xc3]; // fistp qword [esp + 0x20]; ret
        assert!(!same(&mut c, &fistp, 0x5655_5800) && same(&mut c, &fistp, 0xf7c5_6800));
        c.x87_guess = 0x1701;
        assert!(!same(&mut c, &fld, 0x5655_5800) && same(&mut c, &fld, 0xf7c5_6800));
        c.x87_guess = 0;
        assert!(!same(&mut c, &fld, 0x5655_5800));
        c.x87_guess = 0x1000;
        assert!(same(&mut c, &fld, 0x5655_5800));
        c.null_segments = [true, false, false, false];
        assert!(!same(&mut c, &fld, 0x5655_5800) && !same(&mut c, &code, 0x4000));
        c.null_segments = [false; 4];
        assert!(same(&mut c, &code, 0x4000));
        c.x87_guess = 0;
        // The tag is the table's alone: an entry's RIP is its address, and no tagged RIP is a canonical one.
        let at = c.at(0x5655_5340, 0).unwrap();
        assert!(super::tagged(at) && !exec::canonical(at) && super::untagged(at) == 0x5655_5340);
        assert_eq!(at, 0x4000_0000_5655_5340);
        assert_eq!(c.at(0x5655_5340, super::GUESS_FREE).unwrap(), 0x4000_8000_5655_5340);
        c.null_segments = [true, false, false, true];
        c.x87_guess = 0x17ff;
        assert_eq!(c.at(0xffff_ffff, c.x87_guess).unwrap(), 0x4001_7ff9_ffff_ffff);
        assert!(c.at(1 << 32, 0).is_err());
        // (No guess has the bit that marks an answer without one.)
        c.x87_guess = 0x1800;
        assert!(c.at(0x1000, 0).is_err());
        (c.null_segments, c.x87_guess, c.bits32) = ([false; 4], 0, false);
        assert_eq!(c.at(0x40_0000, 0).unwrap(), 0x40_0000);
        assert!(c.at(at, 0).is_err() && c.at(0xffff_8000_0000_0000, 0).is_ok());
        // An argument beyond the key: the guess is 32-bit code's (in its tag), nothing above it is anyone's.
        assert_eq!((c.keyed_read(0x7fff), c.keyed_read(0x8000).is_err(), c.keyed_read(0x1_0000).is_err()), (Ok(0x7fff), true, true));
        c.bits32 = true;
        assert_eq!((c.keyed_read(0x8081), c.keyed_read(0x1_0000).is_err()), (Ok(0x8081), true));
        c.check_reuse = false;
        c.cpl3 = true; // (32-bit code is user code: admission refuses an FS or GS operand of any other request)
        // M2 task 3a: system cuts are decoded in 32-bit mode (40 is INC EAX before the INT, not a REX prefix), and an
        // access through a null FS or GS is the #GP cut; the other segment's, and 64-bit code's, are translated.
        let kind = |c: &mut super::Compiler, code: &[u8]| match c.compile(code, 0x1000, false, &mut ()).unwrap() {
            Code::System(s) => Some((s.kind, s.cr)),
            _ => None,
        };
        assert_eq!(kind(&mut c, &[0xcd, 0x80]), Some((exec::system::INT, 0x80)));
        assert_eq!(kind(&mut c, &[0x8e, 0xe8]).map(|k| k.0), Some(exec::system::MOV_TO_SREG)); // mov gs, eax
        let load = [0x64, 0x8b, 0x03, 0xc3]; // mov eax, fs:[ebx]; ret
        assert_eq!(kind(&mut c, &load), None);
        c.null_segments = [false, true, true, true];
        assert_eq!(kind(&mut c, &load), None);
        assert_eq!(kind(&mut c, &load[1..]), Some((exec::system::NULL_SEGMENT, 0))); // mov eax, [ebx]: DS
        // The resident checks the based source and implicit ES destination after testing ECX.
        match c.compile(&[0x65, 0xf3, 0xa5, 0x90], 0x1000, false, &mut ()).unwrap() {
            Code::System(s) => {
                assert_eq!((s.kind, s.length, s.size), (exec::system::MOVS, 3, 4));
                assert_eq!(s.segment, exec::SREG_GS as u32);
                assert_eq!((s.prefixes, s.cr), (exec::system::ADDRESS32 | exec::system::REP, 0));
            }
            _ => panic!("rep movsd with a GS source must use the resident string path"),
        }
        assert_eq!(kind(&mut c, &[0xa5, 0x90]), Some((exec::system::NULL_SEGMENT, 0)));
        c.null_segments = [true, false, false, false];
        let args = String::from_utf8_lossy(&c.body(&load, 0x1000, None)).replace('\0', " ");
        assert!(args.contains("--fs-null") && !args.contains("--gs-null") && !args.contains("--ds-null"), "{args}");
        assert_eq!(kind(&mut c, &load), Some((exec::system::NULL_SEGMENT, 0)));
        assert_eq!(kind(&mut c, &load[1..]), None);
        c.bits32 = false;
        assert_eq!(kind(&mut c, &load), None);
        assert!(!String::from_utf8_lossy(&c.body(&load, 0x1000, None)).contains("--fs-null"));
    }
    /// M2 reuse, with `FEXC` set: 32-bit code's one move form (`movz w; movk w, lsl #16; nop`) moves between any two EIPs
    /// below 4 GiB, each moved answer compared with fexc's compile at the new EIP by the reuse check: values that once took
    /// FEX's one-word `movn`, `orr #bitmask` and lone `movz` forms and other word counts (zero halves, a target of 0) all
    /// move; a block ending at 4 GiB is refused.
    #[test]
    fn the_one_move_form_of_32_bit_code_moves_as_fexc_compiles_it() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.bits32, c.check_reuse) = (true, true);
        let jcc = [0x40, 0x75, 0x10, 0x90]; // inc eax; jne $+0x12; ...
        let pic = [0x40, 0xe8, 0x00, 0x00, 0x00, 0x00]; // inc eax; call $+5
        let zero = [0x40, 0xe9, 0xba, 0xec, 0xff, 0xff]; // inc eax; jmp 0 (at 0x1340)
        // (code, EIP, relocated, refused): in order; an answer is moved from the first kept one of its bytes.
        let steps: [(&[u8], u64, u64, u64); 12] = [
            (&jcc, 0xffff_1340, 0, 0),
            (&jcc, 0xffff_8340, 1, 0), // once movn to movn
            (&jcc, 0x5655_5340, 1, 0), // once movn to movz + movk
            (&pic, 0x0ffe_fffa, 0, 0), // 0x0ffff000: once orr #bitmask
            (&pic, 0x00fe_fffa, 1, 0), // 0x00fff000: once another bitmask
            (&pic, 0x0f0f_fffa, 1, 0), // 0x0f100000: once one movz
            (&pic, 0x5655_5ffa, 1, 0), // 0x56556000
            (&pic, 0xffff_fffa, 0, 1), // ends at 4 GiB: the return address is 0
            (&pic, 0xffff_fffa, 0, 0), // (its own answer, found again and checked)
            (&zero, 0x0000_1340, 0, 0), // the target is 0
            (&zero, 0x5655_5340, 1, 0), // 0x56554000
            (&zero, 0x0000_1340, 0, 0),
        ];
        for (i, (code, rip, relocated, refused)) in steps.into_iter().enumerate() {
            let before = (c.relocated, c.relocation_refused);
            let Code::Block(b) = c.compile(code, rip, false, &mut ()).unwrap() else {
                panic!("step {i}: no block");
            };
            assert_eq!((c.relocated - before.0, c.relocation_refused - before.1), (relocated, refused), "step {i} at {rip:#x}");
            // Every move is the one form, the `nop` after it.
            let h: natemu_abi::code_object::Header = crate::relocation::read(&b.object, 0).unwrap();
            let word = |at: u32| u32::from_le_bytes(b.object[(h.code_offset + at) as usize..][..4].try_into().unwrap());
            for k in 0..h.relocs_count as usize {
                let r: natemu_abi::code_object::Reloc = crate::relocation::read(&b.object, h.relocs_offset as usize + 16 * k).unwrap();
                if r.kind == natemu_abi::code_object::RELOC_GUEST_RIP_MOVE {
                    let [z, m] = exec::guest_rip_move32(r.value, r.register.into());
                    assert_eq!([word(r.offset), word(r.offset + 4), word(r.offset + 8)], [z, m, exec::NOP], "step {i}");
                }
            }
        }
        assert_eq!((c.compiles, c.reuse_checks), (4, 8));
    }
    /// The exactness of 32-bit sharing, with `FEXC` set: a block compiled at A on the last page below 4 GiB, whose call
    /// target wraps to page 1, rewritten position-independent, is at B's page base word for word fexc's compile at B (the
    /// static proof against B's admitted code, its link targets moved modulo 2^32); not with targets moved by a 64-bit add,
    /// and not against A's code.
    #[test]
    fn a_shared_32_bit_template_is_fexcs_compile_at_another_base() {
        use natemu_abi::execution::{LinkPoint, MAX_LINK_POINTS, pack_reloc};
        use natemu_abi::pic;
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let code = [0x40, 0xe8, 0xfa, 0x1f, 0x00, 0x00]; // inc eax; call $+0x2000 (and the pushed return address)
        let admitted = |rip: u64| {
            let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            c.bits32 = true;
            let Code::Block(b) = c.compile(&code, rip, false, &mut ()).unwrap() else {
                panic!("no block at {rip:#x}");
            };
            let h: natemu_abi::code_object::Header = crate::relocation::read(&b.object, 0).unwrap();
            let bytes = b.object[h.code_offset as usize..][..h.code_size as usize].to_vec();
            let mut relocs: Vec<u32> = (0..h.relocs_count as usize)
                .flat_map(|i| pack_reloc(&crate::relocation::read(&b.object, h.relocs_offset as usize + 16 * i).unwrap(), h.code_size).unwrap())
                .collect();
            relocs.sort();
            let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
            links[..b.links.len()].copy_from_slice(&b.links);
            (bytes, relocs, links)
        };
        let (a, b) = (0xffff_f340u64, 0x5655_5340u64);
        let (original, relocs, mut links) = admitted(a);
        assert!(links.iter().any(|p| p.offset != 0 && p.target == 0x1340), "the call's target wraps: {links:x?}");
        assert!(relocs.iter().filter(|&&r| r & exec::RELOC_MOVE != 0).count() >= 2, "{relocs:x?}");
        let mut shared = original.clone();
        assert_eq!(pic::rewrite(&mut shared, &relocs, &mut links, a, true), Ok(()));
        let w = |c: &[u8]| {
            let c = c.to_vec();
            move |o: usize| u32::from_le_bytes(c[o..o + 4].try_into().unwrap())
        };
        assert!(pic::proved(w(&original), w(&shared), shared.len(), &relocs, &links, a, 0, true));
        let (there, relocs_b, _) = admitted(b);
        assert_eq!(relocs_b, relocs);
        let (mut at_b, mut unmasked) = (links, links);
        for (m, u) in at_b.iter_mut().zip(&mut unmasked).filter(|(m, _)| m.offset != 0) {
            (m.target, u.target) = (pic::moved(m.target, a, b, true), pic::moved(u.target, a, b, false));
        }
        assert!(pic::proved(w(&there), w(&shared), shared.len(), &relocs, &at_b, b, 0, true));
        assert!(!pic::proved(w(&there), w(&shared), shared.len(), &relocs, &unmasked, b, 0, true));
        assert!(!pic::proved(w(&original), w(&shared), shared.len(), &relocs, &at_b, b, 0, true));
    }
    #[test]
    fn compiler_keys_answers_by_what_fexc_read() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        let code = [0x48, 0x01, 0xd8, 0xc3];
        let object = |c: &mut super::Compiler, code: &[u8], rip| match c
            .compile(code, rip, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => b.object,
            _ => panic!("no block"),
        };
        let first = object(&mut c, &code, 0x1000);
        assert_eq!((c.compiles, c.hits), (1, 0));
        assert_eq!(object(&mut c, &code, 0x1000), first);
        assert_eq!((c.compiles, c.hits), (1, 1));
        // Perf chunk 4: the same bytes at another RIP of the half and page offset: the answer relocated (no moves here).
        assert_eq!(
            object(&mut c, &code, 0x2000)[24..32],
            0x2000u64.to_le_bytes()
        );
        assert_eq!((c.compiles, c.hits, c.relocated), (1, 2, 1));
        object(&mut c, &[0x48, 0x29, 0xd8, 0xc3], 0x1000);
        c.max_instructions = Some(1);
        object(&mut c, &code, 0x1000);
        assert_eq!((c.compiles, c.hits), (3, 2));
        // A system instruction at the RIP is decoded (and cached with fexc's answer); one later in the block cuts it.
        let mov_cr3 = [0x0f, 0x22, 0xd8, 0x90];
        let decoded = |c: &mut super::Compiler, rip| match c
            .compile(&mov_cr3, rip, false, &mut ())
            .unwrap()
        {
            Code::System(s) => Some(s),
            _ => None,
        };
        let s = decoded(&mut c, 0x3000).unwrap();
        assert_eq!(
            (s.kind, s.cr, s.reg, s.length),
            (exec::system::MOV_TO_CR, 3, 0, 3)
        );
        assert_eq!(decoded(&mut c, 0x3000), Some(s));
        assert_eq!((c.compiles, c.hits), (4, 3));
        assert!(
            matches!(c.compile(&[0xf4], 0x3000, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::HLT)
        ); // X2
        // SYSENTER is decoded since X1c (the resident delivers its fault); this test predates it (it expected no code).
        assert!(
            matches!(c.compile(&[0x0f, 0x34], 0x3000, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::SYSENTER)
        );
        // Longer than 15 bytes (fexc series28): #GP(0) through the resident.
        let long = [
            &[0x66; 4][..],
            &[0x4a, 0xc7, 0x84, 0x83, 0, 1, 0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert!(
            matches!(c.compile(&long, 0x3000, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::TOO_LONG)
        );
        assert!(matches!(
            c.compile(&[0x90, 0x0f, 0x22, 0xd8], 0x3000, false, &mut ())
                .unwrap(),
            Code::Block(_)
        ));
        // P3: an answer is kept by what fexc read. Bytes after the block's end (`ret`) and a gating argument its forms do not
        // consult leave the request the same; the bytes of a block that ran to the end of its input, or an SSE form under other
        // SSE gating, do not.
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        let tail = |t: u8| [&code[..], &[t; 64]].concat();
        let first = object(&mut c, &tail(0x90), 0x1000);
        assert_eq!(object(&mut c, &tail(0xcc), 0x1000), first);
        c.sse_gated = true;
        c.x87 = vec!["--x87-gated".into()];
        assert_eq!(object(&mut c, &tail(0x0f), 0x1000), first);
        assert_eq!((c.compiles, c.hits), (1, 2));
        object(&mut c, &code[..3], 0x1000);
        object(&mut c, &[&code[..3], &[0x90]].concat(), 0x1000);
        assert_eq!((c.compiles, c.hits), (3, 2));
        let movaps = [0x0f, 0x28, 0xc1, 0xc3];
        assert!(
            matches!(c.compile(&movaps, 0x2000, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::SSE_GATED)
        );
        c.sse_gated = false;
        object(&mut c, &movaps, 0x2000);
        assert_eq!((c.compiles, c.hits), (5, 2));
    }

    /// With `FEXC` set (perf chunk 15): at CPL 0 the one-byte CLI is translated inline anywhere and STI where it is not the
    /// last instruction of its block (its exit to its own RIP a link point; perf chunk 25: first too, the block marked
    /// `sti_first`); a prefix, a following system
    /// instruction, REP string or LOCK NEG keeps it the resident's; a CPL-3 request cuts both, and never reuses a CPL-0
    /// answer that read the flag; admission refuses the inline forms outside a CPL-0 block.
    /// Perf chunk 26: `--bulk` gives REP STOS (64-bit addressing) its bulk loop and nothing else changes; without it no loop;
    /// the answer is keyed by the flag (fexc reads it only for such a REP STOS), and a bulk object admitted for a request
    /// without the flag (a step, or under alignment gating) is refused.
    /// Perf chunk 26: MOV r64, CR2 of a CPL-0 request is translated (a load of CR2's guest-state field, also into R9 by REX.B);
    /// with REX.R (CR10), another control register, a 66 prefix, or at CPL 3 it stays the resident's; admission refuses the
    /// field's load in an object admitted as a CPL-3 request's.
    #[test]
    fn cpl0_translates_mov_from_cr2() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.shape, c.cpl0) = (true, true);
        let compile =
            |c: &mut super::Compiler, code: &[u8]| c.compile(code, 0x1000, false, &mut ()).unwrap();
        for code in [
            &[0x0f, 0x20, 0xd0, 0xc3][..],
            &[0x41, 0x0f, 0x20, 0xd1, 0xc3],
            &[0x48, 0x0f, 0x20, 0xd0, 0xc3],
        ] {
            assert!(
                matches!(compile(&mut c, code), Code::Block(b) if b.guest_insns == 2),
                "{code:02x?}"
            );
        }
        for code in [
            &[0x44, 0x0f, 0x20, 0xd0, 0xc3][..],
            &[0x0f, 0x20, 0xd8, 0xc3],
            &[0x66, 0x0f, 0x20, 0xd0, 0xc3],
        ] {
            assert!(
                matches!(compile(&mut c, code), Code::System(_)),
                "{code:02x?}"
            );
        }
        let code = [0x0f, 0x20, 0xd0, 0xc3];
        let Answer::Object(o) = c
            .answers
            .find(&code, 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        assert!(admission::admit(&o, 0x1000, &code, u64::MAX, true, true).is_ok());
        assert!(
            admission::admit(&o, 0x1000, &code, u64::MAX, false, false)
                .err()
                .unwrap()
                .contains("frame access")
        );
        // Inline MOV r64, CR8 and MOV CR8, r64 (--cpl0), and inline RDTSCP (--tsc).
        for code in [
            &[0x44, 0x0f, 0x20, 0xc0, 0xc3][..],
            &[0x4c, 0x0f, 0x20, 0xc0, 0xc3],
            &[0x45, 0x0f, 0x20, 0xc0, 0xc3],
            &[0x44, 0x0f, 0x22, 0xc0, 0xc3],
            &[0x4d, 0x0f, 0x22, 0xc1, 0xc3],
        ] {
            assert!(
                matches!(compile(&mut c, code), Code::Block(b) if b.guest_insns == 2),
                "{code:02x?}"
            );
            let Answer::Object(o) = c
                .answers
                .find(code, 0x1000, None, &c.gating())
                .0
                .unwrap()
                .answer
                .clone()
            else {
                panic!()
            };
            assert!(admission::admit(&o, 0x1000, code, u64::MAX, true, true).is_ok());
            assert!(admission::admit(&o, 0x1000, code, u64::MAX, false, false).is_err());
        }
        c.tsc = true;
        let rdtscp = [0x0f, 0x01, 0xf9, 0xc3];
        assert!(matches!(compile(&mut c, &rdtscp), Code::Block(b) if b.guest_insns == 2));
        let Answer::Object(o) = c
            .answers
            .find(&rdtscp, 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        assert!(admission::admit(&o, 0x1000, &rdtscp, u64::MAX, true, true).is_ok());
        assert!(
            admission::admit(&o, 0x1000, &rdtscp, u64::MAX, true, false)
                .err()
                .unwrap()
                .contains("RDTSC")
        );
        c.tsc = false;
        assert!(matches!(compile(&mut c, &rdtscp), Code::System(_)));
        c.cpl0 = false;
        assert!(matches!(compile(&mut c, &code), Code::System(_)));
    }

    #[test]
    fn cpl0_translates_verw_inline() {
        // Perf P2: VERW m16 (a REX allowed) after another instruction of a CPL-0 request is translated, its exit to its own RIP a
        // link point; first in its block, the register form, with a legacy prefix, VERR, or at CPL 3 it is the resident's.
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.shape, c.cpl0) = (true, true);
        let compile =
            |c: &mut super::Compiler, code: &[u8]| c.compile(code, 0x1000, false, &mut ()).unwrap();
        for code in [
            &[0x90, 0x0f, 0x00, 0x28, 0xc3][..],
            &[0x90, 0x41, 0x0f, 0x00, 0x29, 0xc3],
            &[0x90, 0x0f, 0x00, 0x2d, 0x10, 0, 0, 0, 0xc3],
            &[0x90, 0x42, 0x0f, 0x00, 0x2c, 0x8b, 0xc3],
            &[0x90, 0x48, 0x0f, 0x00, 0x6e, 0x08, 0xc3],
        ] {
            assert!(
                matches!(compile(&mut c, code), Code::Block(b) if b.guest_insns == 3 && b.links.iter().any(|p| p.target == 0x1001)),
                "{code:02x?}"
            );
        }
        for code in [
            &[0x90, 0x66, 0x0f, 0x00, 0xe8, 0xc3][..],
            &[0x90, 0x64, 0x0f, 0x00, 0x28, 0xc3],
            &[0x90, 0x67, 0x0f, 0x00, 0x28, 0xc3],
            &[0x90, 0xf3, 0x0f, 0x00, 0x28, 0xc3],
            &[0x90, 0x0f, 0x00, 0x20, 0xc3],
            &[0x90, 0x0f, 0x00, 0xe8, 0xc3],
            &[0x90, 0x41, 0x0f, 0x00, 0xe9, 0xc3],
        ] {
            assert!(
                matches!(compile(&mut c, code), Code::Block(b) if b.guest_insns == 1),
                "{code:02x?}"
            );
        }
        assert!(matches!(
            compile(&mut c, &[0x0f, 0x00, 0x28, 0xc3]),
            Code::System(_)
        ));
        let code = [0x90, 0x0f, 0x00, 0x28, 0xc3];
        let Answer::Object(o) = c
            .answers
            .find(&code, 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        assert!(admission::admit(&o, 0x1000, &code, u64::MAX, true, true).is_ok());
        assert!(
            admission::admit(&o, 0x1000, &code, u64::MAX, false, false)
                .err()
                .unwrap()
                .contains("VERW")
        );
        c.cpl0 = false;
        assert!(matches!(compile(&mut c, &code), Code::Block(b) if b.guest_insns == 1));
    }

    #[test]
    fn bulk_rep_stos_only_when_asked() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        let block = |c: &mut super::Compiler, code: &[u8]| match c
            .compile(code, 0x1000, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => b,
            _ => panic!("{code:02x?}"),
        };
        let stos = [0xf3, 0x48, 0xab];
        c.bulk = true;
        assert!(
            block(&mut c, &stos).bulk
                && block(&mut c, &[0x66, 0xf3, 0xab]).bulk
                && block(&mut c, &[0xf3, 0xaa]).bulk
        );
        // 0x67 (EDI/ECX), MOVSD (no bulk REP plan loop), and other code: no loop.
        for code in [
            &[0x67, 0xf3, 0x48, 0xab][..],
            &[0xf3, 0xa5],
            &[0x48, 0xab, 0xc3],
            &[0x90, 0xc3],
        ] {
            assert!(!block(&mut c, code).bulk, "{code:02x?}");
        }
        let Answer::Object(o) = c
            .answers
            .find(&stos, 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        c.bulk = false;
        assert!(!block(&mut c, &stos).bulk);
        let e = c
            .answered(&Answer::Object(o), &stos, 0x1000, &mut (), None, None)
            .err()
            .unwrap();
        assert!(e.contains("--bulk"), "{e}");
    }

    /// Bulk REP plan (9.1, section 14): with `--bulk`, REP MOVSB and MOVSQ in 64-bit code get the bulk loops, with four sites:
    /// the `ldp` a 16-byte load-pair site with read intent on RSI's register, the `stp` the store pair after it on RDI's, then
    /// the element loop's load and store of one element. None for MOVSW,
    /// MOVSD, 0x67, FS or GS, F2 (REP for MOVS too, not this cut), F2 and F3 both, no REP, 32-bit code, or without the flag;
    /// a bulk object is refused for a request without it. (DS, ES, CS and SS prefixes do nothing in 64-bit mode: the loop.)
    #[test]
    fn bulk_rep_movs_only_when_asked() {
        use natemu_abi::code_object::{self as object, Header, Site};
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        let block = |c: &mut super::Compiler, code: &[u8]| match c
            .compile(code, 0x1000, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => b,
            _ => panic!("{code:02x?}"),
        };
        // (F2 MOVS is not translated as a block at all: no loop either.)
        let bulk = |c: &mut super::Compiler, code: &[u8]| {
            matches!(c.compile(code, 0x1000, false, &mut ()).unwrap(), Code::Block(b) if b.bulk)
        };
        let answer_of = |c: &super::Compiler, code: &[u8]| {
            let Answer::Object(o) = c.answers.find(code, 0x1000, None, &c.gating()).0.unwrap().answer.clone() else {
                panic!()
            };
            o
        };
        let sites = |o: &[u8]| -> Vec<Site> {
            let h: Header = unsafe { std::ptr::read_unaligned(o.as_ptr().cast()) };
            (0..h.sites_count as usize)
                .map(|i| unsafe {
                    std::ptr::read_unaligned(o[h.sites_offset as usize + i * std::mem::size_of::<Site>()..].as_ptr().cast())
                })
                .collect()
        };
        let (movsb, movsq) = ([0xf3, 0xa4], [0xf3, 0x48, 0xa5]);
        c.bulk = true;
        for code in [&movsb[..], &movsq, &[0x66, 0xf3, 0x48, 0xa5], &[0x3e, 0xf3, 0xa4], &[0xf3, 0x41, 0xa4]] {
            assert!(block(&mut c, code).bulk, "{code:02x?}");
            let ss = sites(&answer_of(&c, code));
            let i = ss
                .iter()
                .position(|s| s.kind == object::kind::LOAD_PAIR)
                .unwrap_or_else(|| panic!("{code:02x?}: no load-pair site"));
            // Section 14: the rounds' pair, then the element loop's load and store (the element's width).
            let w = if code.last() == Some(&0xa4) { 1 } else { 8 };
            let (l, st, el, es) = (ss[i], ss[i + 1], ss[i + 2], ss[i + 3]);
            assert!(
                (l.width, l.intent, l.data_class) == (16, object::INTENT_READ, object::CLASS_GPR)
                    && (st.kind, st.width, st.intent) == (object::kind::STORE_PAIR, 16, object::INTENT_WRITE)
                    && (el.kind, el.width, el.intent) == (object::kind::LOAD, w, object::INTENT_READ)
                    && (es.kind, es.width, es.intent) == (object::kind::STORE, w, object::INTENT_WRITE)
                    && st.native_offset == l.native_offset + 4
                    && es.native_offset == el.native_offset + 4
                    && (l.base_reg, st.base_reg, el.base_reg, es.base_reg) == (10, 11, 10, 11),
                "{code:02x?}"
            );
        }
        for code in [
            &[0x66, 0xf3, 0xa5][..],
            &[0xf3, 0xa5],
            &[0x67, 0xf3, 0xa4],
            &[0x64, 0xf3, 0xa4],
            &[0x65, 0xf3, 0x48, 0xa5],
            &[0xf2, 0xa4],
            &[0xf2, 0xf3, 0xa4],
            &[0xa4, 0xc3],
        ] {
            assert!(!bulk(&mut c, code), "{code:02x?}");
        }
        c.bits32 = true;
        assert!(!bulk(&mut c, &[0xf3, 0xa4]));
        c.bits32 = false;
        let o = answer_of(&c, &movsq);
        c.bulk = false;
        assert!(!block(&mut c, &movsb).bulk && !block(&mut c, &movsq).bulk);
        let e = c
            .answered(&Answer::Object(o), &movsq, 0x1000, &mut (), None, None)
            .err()
            .unwrap();
        assert!(e.contains("--bulk"), "{e}");
    }

    /// Gather plan (2.5, 4), with `FEXC` set: a `--bulk` request translates an AVX2 gather inside its block (a bulk object, one
    /// GATHER_ELEMENT load site per element), a request without it (a step, an alignment-gated block) and one with
    /// `inline_gather` off (fexc's `--no-inline-gather`) leave it the resident's (`system::GATHER`), and an inline gather's
    /// object answered for a request without `--bulk` is refused. The flag is part of the request, so answers made with and
    /// without it are not shared.
    #[test]
    fn gathers_inline_only_when_asked() {
        use natemu_abi::code_object::{self as object, Header, Site};
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        // vpgatherdd ymm0, [rdi + ymm1*4], ymm2; vpgatherqq ymm0, [ymm1*8 + 0x40], ymm2 (no base); vpgatherqd xmm0, [rdi +
        // xmm1*4], xmm2 (two elements)
        let forms: [(&[u8], usize); 3] = [
            (&[0xc4, 0xe2, 0x6d, 0x90, 0x04, 0x8f], 8),
            (&[0xc4, 0xe2, 0xed, 0x91, 0x04, 0xcd, 0x40, 0, 0, 0], 4),
            (&[0xc4, 0xe2, 0x69, 0x91, 0x04, 0x8f], 2),
        ];
        let sites = |o: &[u8]| -> Vec<Site> {
            let h: Header = unsafe { std::ptr::read_unaligned(o.as_ptr().cast()) };
            (0..h.sites_count as usize)
                .map(|i| unsafe {
                    std::ptr::read_unaligned(o[h.sites_offset as usize + i * std::mem::size_of::<Site>()..].as_ptr().cast())
                })
                .collect()
        };
        let system = |c: &mut super::Compiler, code: &[u8]| {
            matches!(c.compile(code, 0x1000, false, &mut ()).unwrap(), Code::System(i) if i.kind == exec::system::GATHER)
        };
        c.bulk = true;
        for (code, n) in forms {
            let Code::Block(b) = c.compile(code, 0x1000, false, &mut ()).unwrap() else {
                panic!("{code:02x?}: no block")
            };
            assert!(b.bulk, "{code:02x?}");
            let Answer::Object(o) = c.answers.find(code, 0x1000, None, &c.gating()).0.unwrap().answer.clone() else {
                panic!()
            };
            assert_eq!(sites(&o).iter().filter(|s| object::gather_element(s)).count(), n, "{code:02x?}");
            assert!(system(&mut c, &[&[0x67][..], code].concat()) && system(&mut c, &[&[0x64][..], code].concat()));
            c.bulk = false;
            assert!(system(&mut c, code), "{code:02x?} without --bulk");
            let e = c.answered(&Answer::Object(o), code, 0x1000, &mut (), None, None).err().unwrap();
            assert!(e.contains("--bulk"), "{e}");
            c.bulk = true;
        }
        // The same checks in 32-bit mode: `--bulk` inlines gathers, while `--no-inline-gather`, FS, and !bulk stay cut,
        // and `0x67` (16-bit addressing, illegal with VSIB) is never inlined.
        c.bits32 = true;
        for (code, n) in forms {
            let Code::Block(b) = c.compile(code, 0x1000, false, &mut ()).unwrap() else {
                panic!("{code:02x?}: no 32-bit block")
            };
            assert!(b.bulk, "32-bit {code:02x?}");
            let Answer::Object(o) = c.answers.find(code, 0x1000, None, &c.gating()).0.unwrap().answer.clone() else {
                panic!()
            };
            assert_eq!(sites(&o).iter().filter(|s| object::gather_element(s)).count(), n, "32-bit {code:02x?}");
            assert!(
                !matches!(c.compile(&[&[0x67][..], code].concat(), 0x1000, false, &mut ()).unwrap(), Code::Block(_)),
                "32-bit 0x67 {code:02x?} inlined"
            );
            assert!(system(&mut c, &[&[0x64][..], code].concat()), "32-bit FS {code:02x?}");
            c.bulk = false;
            assert!(system(&mut c, code), "32-bit {code:02x?} without --bulk");
            c.bulk = true;
        }
        c.bits32 = false;
        // (A fresh compiler: the answers kept in memory are not keyed by the flag, which is fixed for the process.)
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.shape, c.bulk, c.inline_gather) = (true, true, false);
        let body = c.body(forms[0].0, 0x1000, None);
        assert!(String::from_utf8_lossy(&body).contains("--no-inline-gather\0--bulk") || String::from_utf8_lossy(&body).contains("--bulk\0--no-inline-gather"));
        for (code, _) in forms {
            assert!(system(&mut c, code), "{code:02x?} with inline_gather off");
            c.bits32 = true;
            assert!(system(&mut c, code), "32-bit {code:02x?} with inline_gather off");
            c.bits32 = false;
        }
    }

    #[test]
    fn cpl0_translates_cli_and_sti_inline() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.shape, c.cpl0) = (true, true);
        let block = |c: &mut super::Compiler, code: &[u8]| match c
            .compile(code, 0x1000, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => Ok(b),
            Code::System(s) => Err(s.kind),
            Code::None(r) => panic!("{r}"),
        };
        let inline = block(&mut c, &[0x90, 0xfa, 0xfb, 0x48, 0xff, 0xc0, 0xc3]).unwrap(); // nop; cli; sti; inc rax; ret
        assert_eq!(inline.guest_insns, 5);
        assert!(
            inline.links.iter().any(|p| p.target == 0x1002),
            "the STI's exit to its own RIP"
        );
        assert_eq!(block(&mut c, &[0xfa, 0xc3]).unwrap().guest_insns, 2); // CLI first
        assert_eq!(
            block(&mut c, &[0x90, 0xfb, 0xfa, 0xc3])
                .unwrap()
                .guest_insns,
            4
        ); // sti; cli
        // Perf chunk 25: STI first (sti; nop; ret): inline, the block marked, its exit to its own start a link point.
        let first = block(&mut c, &[0xfb, 0x90, 0xc3]).unwrap();
        assert!(
            first.guest_insns == 3
                && first.sti_first
                && first.links.iter().any(|p| p.target == 0x1000)
        );
        assert!(!inline.sti_first && !block(&mut c, &[0xfa, 0xc3]).unwrap().sti_first);
        // Admission's PC table starts at guest offset 0: an object whose entries at offset 0 (the block entry and the STI)
        // name the NOP after the STI instead (which would leave the STI unseen and the block unmarked) is refused.
        let Answer::Object(mut o) = c
            .answers
            .find(&[0xfb, 0x90, 0xc3], 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        let h: natemu_abi::code_object::Header = unsafe {
            o.as_ptr()
                .cast::<natemu_abi::code_object::Header>()
                .read_unaligned()
        };
        assert!(
            admission::admit(&o, 0x1000, &[0xfb, 0x90, 0xc3], u64::MAX, true, true)
                .is_ok_and(|a| a.sti_first)
        );
        let _ = h;
        o = admission::with_pc_entries(&o, |pcs| {
            for p in pcs.iter_mut().filter(|p| p.guest_offset == 0) {
                p.guest_offset = 1;
            }
        });
        assert!(
            admission::admit(&o, 0x1000, &[0xfb, 0x90, 0xc3], u64::MAX, true, true)
                .err()
                .unwrap()
                .contains("PC table")
        );
        for kept in [
            &[0x90, 0xfb, 0xf4][..],
            &[0x90, 0xfb, 0xf3, 0xaa],
            &[0x90, 0xfb, 0xf0, 0xf7, 0x18],
            &[0x90, 0x66, 0xfb, 0x90, 0xc3],
            &[0x90, 0xfb],
        ] {
            assert_eq!(block(&mut c, kept).unwrap().guest_insns, 1, "{kept:02x?}"); // sti; hlt / rep stosb / lock neg / 66 sti / last
        }
        // First, but before a system instruction, a self-exit, or alone: still the resident's.
        for kept in [
            &[0xfb, 0xf4][..],
            &[0xfb, 0xf3, 0xaa],
            &[0xfb, 0xf0, 0xf7, 0x18],
            &[0xfb],
        ] {
            assert_eq!(
                block(&mut c, kept).err(),
                Some(exec::system::STI),
                "{kept:02x?}"
            );
        }
        // RDTSC with `--tsc` (CPL 0, a 24 MHz counter), first or not; with REX, or without the flag, the resident's.
        c.tsc = true;
        assert_eq!(block(&mut c, &[0x0f, 0x31, 0xc3]).unwrap().guest_insns, 2);
        assert_eq!(
            block(&mut c, &[0x90, 0x0f, 0x31, 0xfb, 0x90, 0xc3])
                .unwrap()
                .guest_insns,
            5
        ); // rdtsc; sti inline too
        assert_eq!(
            block(&mut c, &[0x48, 0x0f, 0x31, 0xc3]).err(),
            Some(exec::system::RDTSC)
        );
        let Answer::Object(o) = c
            .answers
            .find(&[0x0f, 0x31, 0xc3], 0x1000, None, &c.gating())
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        assert!(
            admission::admit(&o, 0x1000, &[0x0f, 0x31, 0xc3], u64::MAX, true, false)
                .err()
                .unwrap()
                .contains("RDTSC")
        );
        // A vCPU without FEAT_ECV (feature 22, `ecv`): fexc reads the count by `isb; mrs cntvct_el0`, admitted with the shape.
        let mut d = super::Compiler::with_features(
            std::path::Path::new(&fexc),
            u64::MAX & !(1 << 22),
            None,
        );
        (d.shape, d.cpl0, d.tsc) = (true, true, true);
        assert_eq!(block(&mut d, &[0x0f, 0x31, 0xc3]).unwrap().guest_insns, 2);
        c.tsc = false;
        assert_eq!(
            block(&mut c, &[0x0f, 0x31, 0xc3]).err(),
            Some(exec::system::RDTSC)
        );
        c.cpl0 = false;
        assert_eq!(
            block(&mut c, &[0x90, 0xfa, 0xfb, 0x48, 0xff, 0xc0, 0xc3])
                .unwrap()
                .guest_insns,
            1
        );
        c.tsc = true;
        assert_eq!(block(&mut c, &[0x0f, 0x31, 0xc3]).unwrap().guest_insns, 2);
        assert_eq!(block(&mut c, &[0xfa, 0xc3]).err(), Some(exec::system::CLI));
        assert_eq!(
            block(&mut c, &[0xfb, 0x90, 0xc3]).err(),
            Some(exec::system::STI)
        );
        c.tsc = false;
        assert_eq!(
            block(&mut c, &[0x0f, 0x31, 0xc3]).err(),
            Some(exec::system::RDTSC)
        );
        assert_eq!(block(&mut c, &[0xfa, 0xc3]).err(), Some(exec::system::CLI));
        assert_eq!(
            block(&mut c, &[0xfb, 0x90, 0xc3]).err(),
            Some(exec::system::STI)
        ); // a CPL-3 STI first: never the CPL-0 answer
        let Answer::Object(o) = c
            .answers
            .find(
                &[0x90, 0xfa, 0xfb, 0x48, 0xff, 0xc0, 0xc3],
                0x1000,
                None,
                &{
                    let mut g = c.gating();
                    g[8] = 1;
                    g[9] = 0;
                    g
                },
            )
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        let source = [0x90, 0xfa, 0xfb, 0x48, 0xff, 0xc0, 0xc3];
        assert!(admission::admit(&o, 0x1000, &source, u64::MAX, true, true).is_ok());
        assert!(
            admission::admit(&o, 0x1000, &source, u64::MAX, false, false)
                .err()
                .unwrap()
                .contains("CLI/STI")
        );
    }

    /// With `FEXC` set (perf chunk 25): STMXCSR m32 and VSTMXCSR m32 are translated (their stores access sites; the MXCSR
    /// field's load admitted with the code shape), at either CPL; under the SSE or AVX gating or as LDMXCSR/VLDMXCSR they
    /// stay the resident's, and with a 66/F2/F3 prefix (not STMXCSR) fexc makes no code.
    #[test]
    fn stmxcsr_is_translated() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        let block = |c: &mut super::Compiler, code: &[u8]| match c
            .compile(code, 0x1000, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => Ok(b),
            Code::System(s) => Err(s.kind),
            Code::None(r) => panic!("{r}"),
        };
        // stmxcsr [rax]; ret / stmxcsr fs:[rbx + 8*rcx + 0x40]; ret / addss xmm0, xmm1; stmxcsr [rsp - 4]; ret / vstmxcsr [rdi]; ret
        for code in [
            &[0x0f, 0xae, 0x18, 0xc3][..],
            &[0x64, 0x0f, 0xae, 0x5c, 0xcb, 0x40, 0xc3],
            &[0xf3, 0x0f, 0x58, 0xc1, 0x0f, 0xae, 0x5c, 0x24, 0xfc, 0xc3],
            &[0xc5, 0xf8, 0xae, 0x1f, 0xc3],
        ] {
            let b = block(&mut c, code).unwrap();
            assert!(b.guest_insns >= 2, "{code:02x?}");
            let Answer::Object(o) = c
                .answers
                .find(code, 0x1000, None, &c.gating())
                .0
                .unwrap()
                .answer
                .clone()
            else {
                panic!()
            };
            for cpl0 in [false, true] {
                assert!(
                    admission::admit(&o, 0x1000, code, u64::MAX, true, cpl0).is_ok(),
                    "{code:02x?}"
                );
            }
        }
        // 66, F3 or F2 before 0f ae /3 m: not STMXCSR (no code: delivered as #UD, the no-stop change's REFUSED), whatever map
        // FEX files it under.
        for code in [
            &[0x66, 0x0f, 0xae, 0x18, 0xc3][..],
            &[0xf3, 0x0f, 0xae, 0x18, 0xc3],
            &[0xf2, 0x0f, 0xae, 0x18, 0xc3],
        ] {
            assert!(
                matches!(c.compile(code, 0x1000, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::REFUSED),
                "{code:02x?}"
            );
        }
        for (code, gated) in [
            (&[0x0f, 0xae, 0x10, 0xc3][..], false),
            (&[0xc5, 0xf8, 0xae, 0x17, 0xc3], true),
        ] {
            let b = block(&mut c, code).unwrap();
            assert!(b.guest_insns >= 2, "{code:02x?}");
            let Answer::Object(o) = c
                .answers
                .find(code, 0x1000, None, &c.gating())
                .0
                .unwrap()
                .answer
                .clone()
            else {
                panic!()
            };
            for cpl0 in [false, true] {
                assert!(
                    admission::admit(&o, 0x1000, code, u64::MAX, true, cpl0).is_ok(),
                    "{code:02x?}"
                );
            }
            if !gated {
                c.sse_gated = true;
                assert_eq!(block(&mut c, code).err(), Some(exec::system::SSE_GATED));
                c.sse_gated = false;
            } else {
                c.avx_gated = true;
                assert_eq!(block(&mut c, code).err(), Some(exec::system::AVX_GATED));
                c.avx_gated = false;
            }
        }
        c.sse_gated = true;
        assert_eq!(
            block(&mut c, &[0x0f, 0xae, 0x18, 0xc3]).err(),
            Some(exec::system::SSE_GATED)
        );
        assert!(block(&mut c, &[0xc5, 0xf8, 0xae, 0x1f, 0xc3]).is_ok());
        c.sse_gated = false;
        c.avx_gated = true;
        assert_eq!(
            block(&mut c, &[0xc5, 0xf8, 0xae, 0x1f, 0xc3]).err(),
            Some(exec::system::AVX_GATED)
        );
    }

    /// With `FEXC` set (perf chunk 17, fexc patch 0033): at CPL 0 the plain SWAPGS is translated inline, first or not, twice in
    /// one block, and as the instruction after an inline STI; with REX, LOCK or 66 it is the resident's, and a CPL-3 request
    /// cuts it (never reusing the CPL-0 answer). Admission refuses the inline form, and its accesses to the KERNEL_GS_BASE
    /// field, outside a CPL-0 block.
    #[test]
    fn cpl0_translates_swapgs_inline() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.shape, c.cpl0) = (true, true);
        let block = |c: &mut super::Compiler, code: &[u8]| match c
            .compile(code, 0x1000, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => Ok(b),
            Code::System(s) => Err(s.kind),
            Code::None(r) => panic!("{r}"),
        };
        // endbr64; swapgs; mov rax, gs:[16]; swapgs; nop dword [rax]; ret (Linux's entry and exit shapes)
        let linux = [
            0xf3, 0x0f, 0x1e, 0xfa, 0x0f, 0x01, 0xf8, 0x65, 0x48, 0x8b, 0x04, 0x25, 0x10, 0, 0, 0,
            0x0f, 0x01, 0xf8, 0x0f, 0x1f, 0x00, 0xc3,
        ];
        assert_eq!(block(&mut c, &linux).unwrap().guest_insns, 6);
        assert_eq!(
            block(&mut c, &[0x0f, 0x01, 0xf8, 0xc3])
                .unwrap()
                .guest_insns,
            2
        ); // first
        assert_eq!(
            block(&mut c, &[0x90, 0xfb, 0x0f, 0x01, 0xf8, 0xc3])
                .unwrap()
                .guest_insns,
            4
        ); // sti; swapgs: both inline
        for kept in [
            &[0x48, 0x0f, 0x01, 0xf8, 0xc3][..],
            &[0x66, 0x0f, 0x01, 0xf8, 0xc3],
        ] {
            assert_eq!(
                block(&mut c, kept).err(),
                Some(exec::system::SWAPGS),
                "{kept:02x?}"
            );
        }
        // LOCK SWAPGS: kept too, and #UD (no instruction).
        assert_eq!(
            block(&mut c, &[0xf0, 0x0f, 0x01, 0xf8, 0xc3]).err(),
            Some(exec::system::UD)
        );
        c.cpl0 = false;
        assert_eq!(
            block(&mut c, &[0x0f, 0x01, 0xf8, 0xc3]).err(),
            Some(exec::system::SWAPGS)
        );
        assert_eq!(block(&mut c, &linux).unwrap().guest_insns, 1); // endbr64, cut before the SWAPGS
        let Answer::Object(o) = c
            .answers
            .find(&linux, 0x1000, None, &{
                let mut g = c.gating();
                g[8] = 1;
                g
            })
            .0
            .unwrap()
            .answer
            .clone()
        else {
            panic!()
        };
        assert!(admission::admit(&o, 0x1000, &linux, u64::MAX, true, true).is_ok());
        assert!(
            admission::admit(&o, 0x1000, &linux, u64::MAX, false, false)
                .err()
                .unwrap()
                .contains("SWAPGS")
        );
    }

    /// With `FEXC` set (perf chunk 4): answers are reused at other RIPs of the same half and page offset, under the reuse
    /// check (each also compiled and compared); the relocator's refusals are compiled, the reverse canonical case included.
    #[test]
    fn answers_are_reused_across_addresses() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.check_reuse = true;
        let block = |c: &mut super::Compiler, code: &[u8], rip| match c
            .compile(code, rip, false, &mut ())
            .unwrap()
        {
            Code::Block(b) => b,
            _ => panic!("no block"),
        };
        let user = include_bytes!("../tests/relocation/user.src");
        let a = block(&mut c, user, 0x7f12_3456_7100);
        let b = block(&mut c, user, 0x7f12_3456_8100);
        assert_eq!(
            (
                a.guest_insns,
                b.guest_insns,
                c.compiles,
                c.relocated,
                c.reuse_checks
            ),
            (4, 4, 1, 1, 1)
        ); // the check's compile is not counted
        assert_ne!(a.object, b.object); // other RIP values
        block(&mut c, user, 0x7f12_0000_0100); // move length: refused, compiled
        assert_eq!((c.compiles, c.relocated, c.relocation_refused), (2, 1, 1));
        // add rax, rbx; jmp +0x7fffffff: cut before the jmp at the half's top; the whole block 15 MiB lower.
        let cut = include_bytes!("../tests/relocation/cut.src");
        assert_eq!(block(&mut c, cut, 0x7fff_ff00_0100).guest_bytes, 3);
        assert_eq!(block(&mut c, cut, 0x7ff0_ff00_0100).guest_bytes, 8);
        assert_eq!((c.compiles, c.relocated, c.relocation_refused), (4, 1, 2));
        // A system instruction (no code from fexc, decided from the bytes): reused, decoded at the new RIP.
        let mov_cr3 = [0x0f, 0x22, 0xd8, 0x90];
        for rip in [0x7f00_0000_3000, 0x7f00_1234_5000] {
            assert!(
                matches!(c.compile(&mov_cr3, rip, false, &mut ()).unwrap(), Code::System(s) if s.kind == exec::system::MOV_TO_CR)
            );
        }
        assert_eq!((c.compiles, c.relocated, c.reuse_checks), (5, 2, 2));
    }

    /// With `FEXC` set, the reuse check's negative control: a kept object whose guest-RIP literal value is tampered with
    /// relocates (the relocator does not judge values) but is not fexc's answer at the new RIP: under the check a host
    /// error; without it admission refuses the relocated object and the request is compiled (a counted fallback).
    #[test]
    fn reuse_check_catches_a_tampered_relocation() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let user = include_bytes!("../tests/relocation/user.src");
        for check in [true, false] {
            let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            c.check_reuse = check;
            assert!(matches!(
                c.compile(user, 0x7f12_3456_7100, false, &mut ()),
                Ok(Code::Block(_))
            ));
            edit(&mut c, |e| {
                // The edited answer is no longer the one its kept form (option (d)) was admitted from.
                e.kept = Default::default();
                if let Answer::Object(o) = &mut e.answer {
                    let word = |o: &[u8], at: usize| {
                        u32::from_le_bytes(o[at..at + 4].try_into().unwrap()) as usize
                    };
                    let (at, n) = (word(o, 80), word(o, 84));
                    let literal = (0..n)
                        .map(|i| at + 16 * i)
                        .find(|&r| o[r + 4] == natemu_abi::code_object::RELOC_GUEST_RIP_LITERAL)
                        .unwrap();
                    let v = u64::from_le_bytes(o[literal + 8..literal + 16].try_into().unwrap());
                    o[literal + 8..literal + 16].copy_from_slice(&(v + 0x10).to_le_bytes());
                }
            });
            let r = c.compile(user, 0x7f12_3456_8100, false, &mut ());
            if check {
                assert!(
                    r.as_ref().is_err_and(|e| e.contains("reuse check")),
                    "{:?}",
                    r.err()
                );
            } else {
                assert!(matches!(r, Ok(Code::Block(_))));
                assert_eq!((c.compiles, c.relocated, c.relocation_fallbacks), (2, 0, 1));
            }
        }
    }

    /// With `FEXC` set: the persistent cache answers a later compiler (no request reaches its fexc); an entry forged under a
    /// request's key (here: an object whose code jumps through x28, the resident's state register) is refused by admission,
    /// never staged.
    #[test]
    fn persistent_cache_answers_and_forgeries_are_refused() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let (fexc, dir) = (
            std::path::PathBuf::from(fexc),
            std::env::temp_dir().join(format!("natemu-pc-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let open = |d: &str| {
            Some(std::sync::Arc::new(
                crate::compile_cache::DiskCache::open(&dir.join(d), &fexc, 1 << 30).unwrap(),
            ))
        };
        let code = [0x48, 0x01, 0xd8, 0xc3];
        let new = |disk| super::Compiler {
            disk,
            cpl3: true,
            ..super::Compiler::with_features(&fexc, u64::MAX, None)
        };
        let block = |c: &mut super::Compiler| match c.compile(&code, 0x5000, false, &mut ()) {
            Ok(Code::Block(b)) => Ok(b.object),
            Ok(_) => Err("no block".to_string()),
            Err(e) => Err(e),
        };
        let mut c = new(open("good"));
        let first = block(&mut c).unwrap();
        let body = c.disk_body(&code, 0x5000, None);
        drop(c); // writes the pack
        let mut c = new(open("good"));
        assert_eq!(
            (block(&mut c).unwrap(), c.compiles, c.disk_hits),
            (first, 0, 1)
        );
        // Perf chunk 4: kept on disk with the RIP it was compiled at, used at another of its half and page offset.
        let mut moved = new(open("good"));
        assert!(
            matches!(moved.compile(&code, 0x9000, false, &mut ()), Ok(Code::Block(b)) if b.object[24..32] == 0x9000u64.to_le_bytes())
        );
        assert_eq!(
            (moved.compiles, moved.disk_hits, moved.relocated),
            (0, 1, 1)
        );
        // Moved once, when read: kept at 0x9000, the answer's second use there is a memory hit that reuses the form its first
        // use's admission kept (no relocation, no admission).
        assert!(
            matches!(moved.compile(&code, 0x9000, false, &mut ()), Ok(Code::Block(b)) if b.object[24..32] == 0x9000u64.to_le_bytes())
        );
        let n = |w: usize| moved.admissions[w].get();
        assert_eq!(
            (moved.compiles, moved.disk_hits, moved.relocated, moved.hits),
            (0, 1, 1, 1)
        );
        assert_eq!((n(why::DISK), n(why::SKIPPED), n(why::NO_KEPT)), (1, 1, 0));
        // M2 reuse: 32-bit code's answers too, under their own key (the request's `--bitness 32`, null segments and guess):
        // stored, then served at another EIP, relocated; never to a 64-bit request for the same bytes, nor under a null DS.
        let call = [0x40, 0xe8, 0x00, 0x00, 0x00, 0x00]; // inc eax; call $+5 (64-bit code: a REX call)
        let mut c32 = super::Compiler { bits32: true, ..new(open("good")) };
        assert!(matches!(c32.compile(&call, 0x5655_5000, false, &mut ()), Ok(Code::Block(b)) if b.guest_insns == 2));
        assert_eq!((c32.compiles, c32.disk_hits), (1, 0));
        drop(c32);
        let mut c32 = super::Compiler { bits32: true, check_reuse: true, ..new(open("good")) };
        assert!(
            matches!(c32.compile(&call, 0xf7c5_6000, false, &mut ()), Ok(Code::Block(b)) if b.object[24..32] == 0xf7c5_6000u64.to_le_bytes())
        );
        assert_eq!((c32.compiles, c32.disk_hits, c32.relocated), (0, 1, 1));
        c32.null_segments = [false, false, true, false];
        c32.compile(&call, 0xf7c5_7000, false, &mut ()).unwrap();
        assert_eq!((c32.compiles, c32.disk_hits), (1, 1));
        // M2 checkpoint C: nor under a limited FS or GS, at the same EIP (the request's `--fs-limited`, the answer's tag).
        c32.null_segments = [false; 4];
        for (n, limited) in [[true, false], [false, true], [true, true]].into_iter().enumerate() {
            c32.limited_segments = limited;
            c32.compile(&call, 0xf7c5_6000, false, &mut ()).unwrap();
            assert_eq!((c32.compiles, c32.disk_hits), (2 + n as u64, 1), "{limited:?}");
            c32.compile(&call, 0xf7c5_6000, false, &mut ()).unwrap();
            assert_eq!((c32.compiles, c32.disk_hits), (2 + n as u64, 1), "{limited:?}: its own answer is kept");
        }
        c32.limited_segments = [false; 2];
        c32.bits32 = false;
        assert!(matches!(c32.compile(&call, 0x5655_5000, false, &mut ()), Ok(Code::Block(b)) if b.guest_insns == 1));
        assert_eq!((c32.compiles, c32.disk_hits), (5, 1));
        drop(c32);
        let disk = c.disk.clone().unwrap();
        let stored = disk.get(&disk.key(&body)).unwrap();
        assert_eq!(stored[..8], 0x5000u64.to_le_bytes()); // the RIP it was compiled at
        let mut reply = super::Reply::from_payload(&stored[8..]).unwrap();
        let word =
            |o: &[u8], at: usize| u32::from_le_bytes(o[at..at + 4].try_into().unwrap()) as usize;
        let at = word(&reply.object, 40) + word(&reply.object, 48);
        reply.object[at..at + 4].copy_from_slice(&0xd61f_0380u32.to_le_bytes()); // br x28
        let forged = open("forged").unwrap();
        forged.put(crate::compile_cache::Stored::Body(body.clone()), [&stored[..8], &reply.payload()[..]].concat());
        drop(forged);
        let mut c = new(open("forged"));
        let e = block(&mut c).unwrap_err();
        assert!(e.contains("refused") && c.compiles == 0, "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Perf chunk 27: only CPL-3 requests use the persistent cache. A CPL-0 one is neither stored nor looked up (it reaches
    /// fexc even when a CPL-3 request stored the same answer); a CPL-3 one is stored and answered from the cache.
    #[test]
    fn persistent_cache_serves_cpl3_requests_only() {
        let empty = format!(
            "struct.pack_into('<IIIIII', m, REP, 1, 0, 0, 0, 0, 0); struct.pack_into('<II', m, 68, 20, {})",
            Channel::MAGIC
        );
        let fexc = fake_server("cpl3", &empty);
        let dir = std::env::temp_dir().join(format!("natemu-cpl3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ask = |cpl3| {
            let disk = Some(std::sync::Arc::new(
                crate::compile_cache::DiskCache::open(&dir, &fexc, 1 << 30).unwrap(),
            ));
            let mut c = super::Compiler {
                disk,
                cpl3,
                use_in_process: false,
                ..super::Compiler::with_features(&fexc, u64::MAX, None)
            };
            c.ask(&[0x90], 0x1000, None, true, &mut ()).unwrap();
            (c.compiles, c.disk_hits) // dropped: the cache writes what it was given
        };
        assert_eq!([ask(false), ask(false)], [(1, 0), (1, 0)]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0); // nothing stored
        assert_eq!([ask(true), ask(true), ask(false)], [(1, 0), (0, 1), (1, 0)]);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_file(fexc).unwrap();
    }

    /// With `FEXC` set (perf plan §2): finishing reaps the server by `wait4` with its CPU time; a compiler that never
    /// started one has none.
    #[test]
    fn finishing_reaps_the_server_with_its_cpu_time() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = super::Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.use_in_process = false;
        assert_eq!(c.finish(), None);
        assert!(matches!(
            c.compile(&[0x48, 0x01, 0xd8, 0xc3], 0x1000, false, &mut ())
                .unwrap(),
            Code::Block(_)
        ));
        let (user, system, rss) = c.finish().unwrap();
        assert!(user + system > 0 && rss > 0, "{user} {system} {rss}");
        assert!(c.server.as_ref().unwrap().reaped);
    }

    /// With `FEXC` set beside `libfexc.dylib`, in-process compilation skips spawning `Server`, produces the exact
    /// same admitted object as the subprocess `Server`, and respects `use_in_process = false` opt-in.
    #[test]
    fn in_process_matches_server_and_falls_back() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let fexc = Path::new(&fexc);
        let guest = [0x48, 0x01, 0xd8, 0xc3];
        let mut c_in = super::Compiler::with_features(fexc, u64::MAX, None);
        let mut c_sub = super::Compiler::with_features(fexc, u64::MAX, None);
        c_sub.use_in_process = false;
        let Code::Block(sub_blk) = c_sub.compile(&guest, 0x1000, false, &mut ()).unwrap() else {
            panic!("subprocess did not return block");
        };
        let Code::Block(in_blk) = c_in.compile(&guest, 0x1000, false, &mut ()).unwrap() else {
            panic!("in-process did not return block");
        };
        assert_eq!(in_blk.object, sub_blk.object);
        assert!(c_sub.server.is_some());
        assert!(c_in.server.is_none());
        assert_eq!(c_in.finish(), None);
    }

    #[test]
    fn missing_libfexc_errors_unless_subprocess_opted_in() {
        let empty = format!(
            "struct.pack_into('<IIIIII', m, REP, 1, 0, 0, 0, 0, 0); struct.pack_into('<II', m, 68, 20, {})",
            Channel::MAGIC
        );
        let fexc = fake_server("missing-dylib", &empty);
        let mut c = super::Compiler::with_features(&fexc, u64::MAX, None);
        let err = c.ask(&[0x90], 0x1000, None, true, &mut ()).err().unwrap();
        assert!(
            err.contains("libfexc.dylib") && err.contains("debug.translation.fexc_subprocess=true"),
            "{err}"
        );
        assert!(c.server.is_none());
        c.use_in_process = false;
        assert!(c.ask(&[0x90], 0x1000, None, true, &mut ()).is_ok());
        assert!(c.server.is_some());
        let _ = c.finish();
        std::fs::remove_file(fexc).unwrap();
    }

    #[test]
    fn x87_fast_matches_x87_args() {
        for no_afp in [0u8, 1] {
            let supported = if no_afp != 0 { u64::MAX & !(1 << super::AFP) } else { u64::MAX };
            for cr0 in [0u64, exec::CR0_EM, exec::CR0_TS, exec::CR0_TS | exec::CR0_MP] {
                for (fcw, mxcsr, accurate_fp) in [
                    (0x037fu16, 0x1f80u32, false),
                    (0x077f, 0x9fc0, false),
                    (0x037f, 0x9f80, true),
                ] {
                    let mut cpu = test_cpu(0);
                    cpu.no_afp = u64::from(no_afp);
                    cpu.cr0 = cr0;
                    cpu.fcw = u64::from(fcw);
                    cpu.mxcsr = u64::from(mxcsr);
                    cpu.accurate_fp = u64::from(accurate_fp);
                    let mut fast = super::Compiler::with_features(Path::new("/nonexistent"), supported, None);
                    fast.set_x87(&cpu);
                    let mut slow = super::Compiler::with_features(Path::new("/nonexistent"), supported, None);
                    slow.x87 = super::x87_args(&cpu, supported);
                    assert_eq!(fast.gating(), slow.gating());
                    assert_eq!(fast.body(&[0x90], 0x1234, None), slow.body(&[0x90], 0x1234, None));
                }
            }
        }
    }

    /// Perf chunk 21: a stand-in for `fexc --serve --channel FD` (a Python script; no wakes, so the host sees each reply
    /// at its next slice) that answers request 1 with `reply` (Python statements on `m`, the mapping, and `n`, the
    /// request number) and request 2 and later with a well-formed empty reply. It exits once orphaned, so a test process that
    /// dies (a negative control's crash) leaves no stand-in behind.
    fn fake_server(name: &str, reply: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("natemu-fake-fexc-{name}-{}.py", std::process::id()));
        let script = format!(
            "#!/usr/bin/python3\nimport mmap, os, signal, struct, sys, time\nassert sys.argv[1:3] == ['--serve', '--channel'] and len(sys.argv) == 4, sys.argv\n\
             m = mmap.mmap(int(sys.argv[3]), {bytes})\nREP = {rep}\nassert struct.unpack_from('<I', m, 8)[0] == {magic}\n\
             struct.pack_into('<I', m, 72, {magic})\nfor n in range(1, 1 << 30):\n    while struct.unpack_from('<I', m, 0)[0] >> 1 != n: time.sleep(0.0002); os.getppid() == 1 and sys.exit(1)\n\
             \x20   if struct.unpack_from('<I', m, 4)[0] == 0: sys.exit(0)\n    if n == 1:\n{reply}\n    else:\n\
             \x20       struct.pack_into('<IIIIII', m, REP, 1, 0, 0, 0, 0, 0); struct.pack_into('<II', m, 68, 20, {magic})\n\
             \x20   struct.pack_into('<I', m, 64, n << 1)\n",
            bytes = Channel::BYTES,
            rep = Channel::REPLY,
            magic = Channel::MAGIC,
            reply = reply
                .lines()
                .map(|l| format!("        {l}\n"))
                .collect::<String>()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        path
    }

    #[test]
    fn channel_posted_observer_leaves_reply_unconsumed_on_error() {
        let path = fake_server(
            "posted-observer",
            "struct.pack_into('<IIIIII', m, REP, 1, 0, 0, 0, 0, 0); struct.pack_into('<I', m, 68, 20)",
        );
        let mut server = Server::start(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut called = 0;
        let error = server
            .request_with_posted(&[0; 4], deadline, || {
                called += 1;
                Err(std::io::Error::other("observer stopped"))
            })
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "observer stopped");
        assert_eq!(called, 1);
        // The observer ran after posting, and its failure did not consume or replace the response.
        let stdout = &mut server.stdout;
        let reply = server
            .channel
            .reply(deadline, || Server::alive(stdout))
            .unwrap();
        assert_eq!(reply.len(), 20);
        assert_eq!(u32::from_le_bytes(reply[..4].try_into().unwrap()), 1);
        assert!(server.finish().is_some());
        std::fs::remove_file(path).unwrap();
    }

    /// Perf chunk 21: the channel's reply is untrusted input. A length past the reply area or under the header, a header
    /// whose JSON and object lengths do not add up to it, or a wrong layout magic is refused (an error, nothing read beyond
    /// the area); the server's stray output on stdout is refused too; a well-formed reply after a refused one is read as usual.
    #[test]
    fn channel_refuses_malformed_replies() {
        let cases = [
            ("over", format!("struct.pack_into('<I', m, 68, {})", Channel::REPLY_CAP + 1), "length"),
            ("huge", "struct.pack_into('<I', m, 68, 0xffffffff)".to_string(), "length"),
            ("short", "struct.pack_into('<I', m, 68, 19)".to_string(), "length"),
            ("sum", "struct.pack_into('<IIIIII', m, REP, 0, 8, 8, 0, 0, 0); struct.pack_into('<I', m, 68, 28)".to_string(), "malformed fexc reply"),
            ("wrap", "struct.pack_into('<IIIIII', m, REP, 0, 0xfffffff0, 0x20, 0, 0, 0); struct.pack_into('<I', m, 68, 36)".to_string(), "malformed fexc reply"),
            ("stdout", "os.write(1, b'x'); time.sleep(0.05); struct.pack_into('<I', m, 68, 20)".to_string(), "wrote to its stdout"),
            ("magic", "struct.pack_into('<IIIIII', m, REP, 1, 0, 0, 0, 0, 0); struct.pack_into('<II', m, 68, 20, 0)".to_string(), "channel magic"),
        ];
        for (name, reply, want) in cases {
            let path = fake_server(name, &reply);
            let mut server = Server::start(&path).unwrap();
            let e = server
                .request(b"\0\0\0\0", Instant::now() + Duration::from_secs(10))
                .err()
                .unwrap();
            assert!(e.to_string().contains(want), "{name}: {e}");
            if name != "stdout" {
                let r = server
                    .request(b"\0\0\0\0", Instant::now() + Duration::from_secs(10))
                    .unwrap();
                assert_eq!((r.code, r.json.len(), r.object.len()), (1, 0, 0), "{name}");
                assert!(
                    server.finish().is_some(),
                    "{name}: the empty request ends it"
                );
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Perf chunk 21: the host posts nothing empty (the empty request ends the server) and nothing over the request area.
    #[test]
    fn channel_caps_requests() {
        let mut c = Channel::new().unwrap();
        assert_eq!(c.word(8).load(Relaxed), Channel::MAGIC);
        for len in [0, Channel::REQUEST_CAP + 1] {
            assert!(
                c.post(&vec![7; len])
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("does not fit"),
                "{len}"
            );
        }
        c.post(&vec![7; Channel::REQUEST_CAP]).unwrap();
        assert_eq!(
            (c.word(0).load(Relaxed), c.word(4).load(Relaxed) as usize),
            (2, Channel::REQUEST_CAP)
        );
    }

    /// Perf chunk 21: both wakes, with the real server. A server asleep (idle past its 20 us spin; its own sleeps end every
    /// 100 ms) answers a request within 10 ms, so the host woke it; a host asleep (fork mode's compiles take about 0.5 ms,
    /// past the host's 30 us spin; its sleeps end every 5 ms) has each reply within 2.5 ms (median), so the server woke it.
    /// A request of the whole request area reaches the server (an error reply: no arguments).
    #[test]
    fn channel_wakes_both_sides() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let c = super::Compiler::with_features(Path::new(&fexc), u64::MAX, None);
        let body = c.body(&[0x48, 0x01, 0xd8, 0xc3], 0x1000, None);
        let deadline = || Instant::now() + Duration::from_secs(10);
        let mut server = Server::start(Path::new(&fexc)).unwrap();
        assert_eq!(server.request(&body, deadline()).unwrap().code, 0);
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(30));
            let t = Instant::now();
            assert_eq!(server.request(&body, deadline()).unwrap().code, 0);
            assert!(
                t.elapsed() < Duration::from_millis(10),
                "a sleeping server answered in {:?}",
                t.elapsed()
            );
        }
        let mut whole = vec![0; Channel::REQUEST_CAP];
        whole[..4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(server.request(&whole, deadline()).unwrap().code, 2);
        let mut fork = Server::spawn(Path::new(&fexc), &["--serve-mode", "fork"]).unwrap();
        assert_eq!(fork.request(&body, deadline()).unwrap().code, 0);
        let mut took: Vec<Duration> = (0..11)
            .map(|_| {
                let t = Instant::now();
                assert_eq!(fork.request(&body, deadline()).unwrap().code, 0);
                t.elapsed()
            })
            .collect();
        took.sort();
        assert!(
            took[5] < Duration::from_micros(2500),
            "a sleeping host had its replies in {took:?}"
        );
    }

    /// Perf chunk 21: a server that dies holding a request fails it promptly (stdout's EOF, seen within a slice), well
    /// before the deadline; one that never answers fails it at the deadline.
    #[test]
    fn channel_detects_a_dead_or_hung_server() {
        let path = fake_server("killed", "os.kill(os.getpid(), signal.SIGKILL)");
        let mut server = Server::start(&path).unwrap();
        let t = Instant::now();
        let e = server
            .request(b"\0\0\0\0", t + Duration::from_secs(30))
            .err()
            .unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof, "{e}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(server.failed(e).contains("signal: 9"));
        std::fs::remove_file(path).unwrap();
        let path = fake_server("hung", "while os.getppid() != 1: time.sleep(0.05)");
        let mut server = Server::start(&path).unwrap();
        let t = Instant::now();
        let e = server
            .request(b"\0\0\0\0", t + Duration::from_millis(300))
            .err()
            .unwrap();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
        assert!(
            (Duration::from_millis(300)..Duration::from_secs(2)).contains(&t.elapsed()),
            "{:?}",
            t.elapsed()
        );
        std::fs::remove_file(path).unwrap();
    }

    /// Perf chunk 21's identity gate (`NATEMU_REPLAY` = a recorded request stream, u32 length + body as the host wrote
    /// them; `NATEMU_REPLAY_OLD` = a compiler run over the pipe, `FEXC` = one run over the channel as the host runs it;
    /// `NATEMU_REPLAY_ARGS`: server options for both, e.g. `--report`; `NATEMU_REPLAY_ADD_ARGS`: request arguments added to
    /// each body sent to `FEXC` only, e.g. `--feature afp=0`, a replay in M2 emulation, where the replies differ from the
    /// recorded host's by design): every reply identical (code, JSON, object, extent, args_read: the whole payload).
    #[test]
    #[ignore]
    fn channel_replay_matches_the_pipe() {
        use std::io::Write;
        let (Some(stream), Some(old), Some(new)) = (
            std::env::var_os("NATEMU_REPLAY"),
            std::env::var_os("NATEMU_REPLAY_OLD"),
            std::env::var_os("FEXC"),
        ) else {
            panic!("NATEMU_REPLAY, NATEMU_REPLAY_OLD and FEXC")
        };
        let extra = std::env::var("NATEMU_REPLAY_ARGS").unwrap_or_default();
        let extra: Vec<&str> = extra.split_whitespace().collect();
        // `NATEMU_REPLAY_ADD_ARGS`: request arguments added to every replayed body for the new compiler (`FEXC`) only, e.g.
        // `--feature afp=0` (the old compiler gets the recorded bodies), so a recorded stream replays as a host without AFP.
        let add = std::env::var("NATEMU_REPLAY_ADD_ARGS").unwrap_or_default();
        let add: Vec<&str> = add.split_whitespace().collect();
        // `NATEMU_REPLAY_OLD_ADD_ARGS`: the same for the old compiler, so two compilers are compared under the same added
        // arguments (AFP fallback chunk 3a: the common mode of M2 emulation, afp=0, against the previous compiler's).
        let old_add = std::env::var("NATEMU_REPLAY_OLD_ADD_ARGS").unwrap_or_default();
        let old_add: Vec<&str> = old_add.split_whitespace().collect();
        let mut pipe = Command::new(old)
            .arg("--serve")
            .args(&extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut to, mut from) = (pipe.stdin.take().unwrap(), pipe.stdout.take().unwrap());
        let mut server = Server::spawn(Path::new(&new), &extra).unwrap();
        let mut input =
            std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(stream).unwrap());
        let (mut n, mut differ, mut other, mut word) = (0u64, 0u64, 0u64, [0u8; 4]);
        while input.read_exact(&mut word).is_ok() {
            let mut body = vec![0; u32::from_le_bytes(word) as usize];
            input.read_exact(&mut body).unwrap();
            let recorded = if old_add.is_empty() { body.clone() } else { with_added_args(&body, &old_add) };
            to.write_all(&(recorded.len() as u32).to_le_bytes()).unwrap();
            to.write_all(&recorded).unwrap();
            from.read_exact(&mut word).unwrap();
            let mut want = vec![0; u32::from_le_bytes(word) as usize];
            from.read_exact(&mut want).unwrap();
            let sent = if add.is_empty() { body } else { with_added_args(&body, &add) };
            let sent_copy = sent.clone();
            let r = server
                .request(&sent, Instant::now() + COMPILE_DEADLINE)
                .unwrap();
            let got: Vec<u8> = [
                r.code as u32,
                r.json.len() as u32,
                r.object.len() as u32,
                r.extent,
                r.read,
            ]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .chain(r.json)
            .chain(r.object)
            .collect();
            n += 1;
            if got != want {
                differ += 1;
                // `NATEMU_REPLAY_DUMP`: a directory that gets each differing request (`N.req`: the body sent) and both replies
                // (`N.old`, `N.new`: the whole payload, as compared), to classify the differences. A dump run never fails:
                // read the count from the printed `replay:` line.
                if let Some(dir) = std::env::var_os("NATEMU_REPLAY_DUMP") {
                    let dir = Path::new(&dir);
                    std::fs::write(dir.join(format!("{n}.req")), &sent_copy).unwrap();
                    std::fs::write(dir.join(format!("{n}.old")), &want).unwrap();
                    std::fs::write(dir.join(format!("{n}.new")), &got).unwrap();
                }
                // (the word at 16..20 is args_read: a compiler that reads more arguments differs there alone)
                other += u64::from(got[..16] != want[..16] || got[20..] != want[20..]);
                if differ <= 10 {
                    eprintln!(
                        "request {n}: pipe {:02x?} channel {:02x?}",
                        &want[..20.min(want.len())],
                        &got[..20]
                    );
                }
            }
        }
        drop(to);
        pipe.wait().unwrap();
        eprintln!("replay: {n} requests, {differ} differences ({other} beyond args_read)");
        // With added arguments the replies differ from the recorded host's by design (M2 emulation): only the count gates,
        // unless the old compiler got the same arguments: then only args_read may differ (a compiler reading more arguments
        // of the same request, e.g. 3a's --daz and --ftz without AFP; the code, JSON and object are the gate).
        assert!(n > 0 && (std::env::var_os("NATEMU_REPLAY_DUMP").is_some() || differ == 0 || (!add.is_empty() && (add != old_add || other == 0))));
    }

    #[test]
    fn configured_capacity_limits() {
        for n in [0, cache::MAX_VCPUS + 1] {
            let e = super::prepare("/nonexistent", cache::CODE_BYTES, n, 4 << 20)
                .err()
                .unwrap();
            assert!(e.contains(&format!("{n} vCPUs")), "{e}");
        }
        assert_eq!(cache::MAX_VCPUS, 64);
        // M1: guest RAM is a nonzero 2 MiB multiple up to 3 GiB.
        for ram in [0, 3 << 20, exec::MAX_GUEST_RAM_BYTES + (2 << 20)] {
            let e = super::prepare("/nonexistent", cache::CODE_BYTES, 1, ram)
                .err()
                .unwrap();
            assert!(e.contains("guest RAM"), "{e}");
        }
    }

    /// Regions: the host maps a vCPU's code area as a row of regions, in both aliases, through level-2 tables of the
    /// vCPU's own block linked from the window's level-1 table above the window: every region begins with the head (the
    /// code backing's first 2 MiB, mapped again) and goes on with code of its own, no block of the backing mapped by two
    /// regions; executable alias EL0 execute-only, writable alias EL1 read/write; nothing mapped past the row's end. One
    /// region is the area as before regions (the same backing size and `Control::code_bytes`).
    /// The store (shared-code plan chunk 2): one span for the VM after the last vCPU's block, mapped in every vCPU at the
    /// same addresses: each code region's first 2 MiB that vCPU's own head (EL0 execute-only), the rest the store's code,
    /// the same backing in every vCPU, in both aliases (the writable one EL1 read/write, its head aliases unmapped); the
    /// records and lookup spans EL1 read/write; nothing past any part's end. The header names the size and every slot
    /// context free; `Control::store_regions` too. The override in whole regions and its bounds; without it the rule's.
    #[test]
    fn the_store_is_one_span_behind_every_vcpus_own_head() {
        use cache::store as st;
        const GIB: u64 = 1 << 30;
        let path = std::env::temp_dir().join(format!("natemu-store-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let resident = path.to_str().unwrap();
        let ram = 4 << 20;
        for bad in [0, 16 * 126 + 1] {
            let e = prepare_with_firmware(resident, cache::CODE_BYTES, 1, ram, false, &[], shadow::POOL_MAX_PAGES, Some(bad), Arc::default()).err().unwrap();
            assert!(e.contains("from 1 to 2016 MiB"), "{e}");
        }
        let auto_regions = store_budget_with_answer_mb(ram, 2, cache::CODE_BYTES, shadow::POOL_MAX_PAGES, 0, None, None).unwrap().store_regions;
        for (mib, regions, n, ans_mb, exp_ans) in [
            (Some(252), 2, 3, None, None),
            (Some(1), 1, 2, None, None),
            (Some(16 * 126), 16, 2, None, None),
            (None, auto_regions, 2, None, None),
            // (Nothing fits beside that answer cap: the smallest store, over budget.)
            (None, 1, 1, parse_answer_cache_mb("17592186044416"), Some(usize::MAX)),
            (Some(252), 2, 1, parse_answer_cache_mb("17592186044416"), Some(usize::MAX)),
        ] {
            let b = prepare_at_alias_with_answer_mb(resident, cache::CODE_BYTES, n, ram, exec::GUEST_STATE_SLOT.start, false, &[], shadow::POOL_MAX_PAGES, mib, ans_mb, Arc::default()).unwrap();
            if let Some(exp) = exp_ans {
                assert_eq!(b.answer_cap(), exp);
            }
            assert_eq!(b.store_offset, n * b.stride);
            let l = b.store;
            assert_eq!((l.regions, l, b.store_offset), (regions, st::Layout::new(regions, 4 << 30), n * b.stride));
            assert!(b.store_offset + l.backing_bytes() as usize + exec::ram_end(ram as u64) as usize <= b.memory.1, "before guest RAM");
            let h: st::Header = b.memory.read_record(b.store_offset + l.lookup_at() as usize);
            assert_eq!((h.regions, h.guest_pages, h.test_writer, h.test_ready), (regions, l.guest_pages, 0, 0));
            assert_eq!(h.away, [1; cache::MAX_VCPUS]);
            assert!(h.slot_contexts.iter().all(|&c| c == cache::NO_CONTEXT));
            let store = b.store_offset;
            for v in 0..n {
                let base = v * b.stride;
                let c: cache::Control = b.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                assert_eq!(c.store_regions, regions);
                assert_eq!(c.away, 1);
                assert_eq!((c.shadow_generation, c.barrier_epoch, c.barrier_requests, c.barrier_joins), (0, 0, 0, 0));
                let word = |offset: usize| u64::from_le_bytes(b.memory.read::<8>(base + offset));
                // The descriptor that maps `va` in this vCPU (0: none), after its level-1 entry is checked.
                let descriptor = |va: u64| {
                    let l1 = word(0x12000 + 8 * (1 + ((va - PRIVATE) / GIB) as usize));
                    let table = st::table(va);
                    if l1 == 0 {
                        return 0;
                    }
                    assert_eq!(l1, crate::IPA + (base + table) as u64 + 3, "{va:#x}: a table of the vCPU's own block");
                    word(table + ((va % GIB) / cache::BLOCK as u64 * 8) as usize)
                };
                let target = |va: u64, rights: (u64, u64)| {
                    let d = descriptor(va);
                    assert_eq!((d & 3, d >> 10 & 3), (1, 3), "{va:#x}: a block, accessed, not global");
                    assert_eq!((d >> 53 & 3, d >> 6 & 3), rights, "{va:#x}: its rights");
                    (d & 0x0000_ffff_ffe0_0000) as usize - crate::IPA as usize
                };
                let (code, data) = ((1, 2), (3, 0));
                for at in (0..st::ROW_BYTES).step_by(cache::BLOCK) {
                    let (x, end) = (st::in_region(at), at >= l.code_end());
                    if end {
                        assert_eq!((descriptor(st::CODE_VA + at), descriptor(st::CODE_WRITE_VA + at)), (0, 0), "{at:#x}: past the row");
                    } else if x < cache::REGION_HEAD {
                        assert_eq!(target(st::CODE_VA + at, code), base + cache::CODE_OFFSET + x as usize, "{at:#x}: the vCPU's own head");
                        assert_eq!(descriptor(st::CODE_WRITE_VA + at), 0, "{at:#x}: no head in the writable alias");
                    } else {
                        let t = store + st::backing(at) as usize;
                        assert_eq!((target(st::CODE_VA + at, code), target(st::CODE_WRITE_VA + at, data)), (t, t), "{at:#x}: the store's code");
                        assert!(t + cache::BLOCK <= store + l.records_at() as usize);
                    }
                }
                for (va, span, at, max) in [(st::RECORDS_VA, l.records_span(), l.records_at(), st::RECORDS_MAX), (st::LOOKUP_VA, l.lookup_span(), l.lookup_at(), st::LOOKUP_MAX)] {
                    for o in (0..max).step_by(cache::BLOCK) {
                        if o < span {
                            assert_eq!(target(va + o, data), store + (at + o) as usize, "{:#x}", va + o);
                        } else {
                            assert_eq!(descriptor(va + o), 0, "{:#x}: past the span", va + o);
                        }
                    }
                }
            }
        }
        // An answer cap of 0 and 16 MiB through `prepare_at_alias`:
        for (mb_str, exp_cap) in [("0", 0usize), ("16", 16usize << 20)] {
            let b = prepare_at_alias_with_answer_mb(
                resident,
                cache::CODE_BYTES,
                1,
                ram,
                exec::GUEST_STATE_SLOT.start,
                false,
                &[],
                shadow::POOL_MAX_PAGES,
                None,
                parse_answer_cache_mb(mb_str),
                Arc::default(),
            )
            .unwrap();
            assert_eq!(b.answer_cap(), exp_cap);
        }
        std::fs::remove_file(&path).ok();
    }
    /// S4a perf plan (1): each vCPU's private code row is its head alone, one mapping block, at both aliases (EL0
    /// execute-only and EL1 read/write) in the first table of each, and nothing else of the row is mapped. Whatever
    /// code a launch asks for sizes the store, never the private row; more than the largest store holds is refused.
    #[test]
    fn the_private_row_is_the_head_alone() {
        const GIB: usize = 1 << 30;
        let path = std::env::temp_dir().join(format!("natemu-store-rows-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let resident = path.to_str().unwrap();
        let most = (cache::store::MAX_REGIONS * cache::store::REGION_CODE) as usize;
        let e = prepare(resident, most + 1, 1, 4 << 20).err().unwrap();
        assert!(e.contains("code cache"), "{e}");
        for (code, n) in [(cache::CODE_BYTES, 2), (cache::CODE_BYTES_MAX - cache::HEAD_BYTES, 1), (most, 1)] {
            let b = prepare_at_alias_with_answer_mb(
                resident,
                code,
                n,
                64 << 20,
                exec::GUEST_STATE_SLOT.start,
                false,
                &[],
                shadow::POOL_MAX_PAGES,
                None,
                Some(1 << 30),
                Arc::default(),
            )
            .unwrap();
            assert_eq!(b.stride, exec::BACKING_BYTES + cache::PRIVATE_CODE_BYTES, "the head's one mapping block");
            assert!(b.store.regions >= 1);
            for v in 0..n {
                let base = v * b.stride;
                let c: cache::Control = b.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                assert_eq!(c.store_regions, b.store.regions);
                let word = |offset: usize| u64::from_le_bytes(b.memory.read::<8>(base + offset));
                for (write, va) in [(false, cache::CODE_VA), (true, cache::CODE_WRITE_VA)] {
                    for g in 0..cache::ROW_GIBS {
                        let l1 = word(0x12000 + 8 * (1 + (va - PRIVATE) as usize / GIB + g));
                        let table = cache::region_table(write, g);
                        if g != 0 {
                            assert_eq!(l1, 0, "no table past the head");
                            continue;
                        }
                        assert_eq!(l1, crate::IPA + (base + table) as u64 + 3, "a table of the vCPU's own block");
                        for i in 0..512 {
                            let d = word(table + i * 8);
                            if i != 0 {
                                assert_eq!(d, 0, "block {i}: past the head");
                                continue;
                            }
                            assert_eq!((d & 3, d >> 10 & 3), (1, 3), "a block descriptor, accessed, not global");
                            let rights = if write { (3, 0) } else { (1, 2) };
                            assert_eq!((d >> 53 & 3, d >> 6 & 3), rights, "EL1 read/write never executable, or EL0 execute-only");
                            assert_eq!((d & 0x0000_ffff_ffe0_0000) as usize - crate::IPA as usize - base, cache::CODE_OFFSET);
                        }
                    }
                }
            }
        }
        std::fs::remove_file(&path).unwrap();
        // The test hook: a multiple of 16 that holds whatever is placed at once.
        let region_cap_from = |v: u64| {
            let mut d = crate::debug::Settings::default();
            d.store.region_bytes = v;
            d.validate().map(|()| control_words(&d, 0).region_cap)
        };
        assert_eq!(region_cap_from(0), Ok(0));
        assert_eq!(region_cap_from(262144), Ok(262144));
        assert_eq!(region_cap_from(cache::REGION_BYTES), Ok(cache::REGION_BYTES));
        for bad in [65536, 262152, 134217744] {
            assert!(region_cap_from(bad).is_err(), "{bad}");
        }
    }

    /// The shadow pool's launch size, host and resident in agreement: every vCPU's control record holds the size the launch
    /// set (the whole reservation by default), the host maps the whole reservation (EL1 read/write blocks of the vCPU's own
    /// block of the backing), and a space made as the resident makes it (`tables::space`: `shadow::pool_pages` of that
    /// field, the window at the vCPU's block) fills exactly that many pages, all inside the reservation's first ones; sizes
    /// outside `POOL_MIN_PAGES..=POOL_MAX_PAGES` are refused before anything is allocated.
    #[test]
    fn the_launch_sets_the_shadow_pool_and_the_host_maps_the_reservation() {
        struct Quiet;
        impl shadow::Maintenance for Quiet {
            fn publish(&mut self) {}
            fn invalidate(&mut self, _: u64) {}
            fn invalidate_all(&mut self) {}
        }
        let path = std::env::temp_dir().join(format!("natemu-shadow-pool-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let resident = path.to_str().unwrap();
        for bad in [0, shadow::POOL_MIN_PAGES - 1, shadow::POOL_MAX_PAGES + 1] {
            let e = prepare_with_firmware(resident, cache::CODE_BYTES, 1, 4 << 20, false, &[], bad, None, Arc::default()).err().unwrap();
            assert!(e.contains(&format!("{bad}: from 285 to 16384 pages")), "{e}");
        }
        assert_eq!(parse_shadow_pool_pages("285"), Ok(285));
        for bad in ["284", "16385", "x", "-1", ""] {
            assert!(parse_shadow_pool_pages(bad).is_err(), "{bad}");
        }
        let default = prepare(resident, cache::CODE_BYTES, 1, 4 << 20).unwrap();
        let c: cache::Control = default.vcpu(0).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        assert_eq!(c.shadow_pool_pages, shadow::POOL_MAX_PAGES as u64);
        drop(default);
        for (n, pages) in [(1, shadow::POOL_MAX_PAGES), (2, shadow::POOL_MIN_PAGES), (2, 1000)] {
            let b = prepare_with_firmware(resident, cache::CODE_BYTES, n, 4 << 20, false, &[], pages, None, Arc::default()).unwrap();
            for v in 0..n {
                let base = v * b.stride;
                let c: cache::Control = b.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                assert_eq!(c.shadow_pool_pages, pages as u64);
                // The reservation's blocks, whatever the size: the private region's first GiB, one level-2 entry each.
                for block in (shadow::POOL_OFFSET..shadow::POOL_END).step_by(cache::BLOCK) {
                    let d = u64::from_le_bytes(b.memory.read::<8>(base + crate::memory::PRIVATE_L2 + block / cache::BLOCK * 8));
                    assert_eq!(d & 3, 1, "a block descriptor");
                    assert_eq!(d & 0x0000_ffff_ffe0_0000, crate::IPA + (base + block) as u64);
                    assert_eq!((d >> 53 & 3, d >> 6 & 3), (3, 0), "never executable, EL1 read/write, no EL0 access");
                }
                let mut space = shadow::Space {
                    window: unsafe { b.memory.0.add(base) },
                    ipa: crate::IPA + base as u64,
                    pool_pages: shadow::pool_pages(c.shadow_pool_pages),
                    upper: true,
                    user: false,
                    tlb: Quiet,
                };
                // A page past the vCPU's own window, text block and pool (none of those is ever a target).
                let target = crate::IPA + (base + shadow::OWN_END) as u64;
                let mut regions = 0u64;
                let full = loop {
                    match space.map((1 << 39) + regions * cache::BLOCK as u64, target, true) {
                        Ok(()) => regions += 1,
                        Err(e) => break e,
                    }
                };
                assert_eq!((full, space.used()), (shadow::Error::Capacity, pages));
                // Every table the fill linked: a level-0 entry, its level-1 table's entries, their level-2 tables' entries.
                let word = |offset: usize| u64::from_le_bytes(b.memory.read::<8>(base + offset));
                let table = |d: u64| (d & 0x0000_ffff_ffff_f000) as usize - crate::IPA as usize - base;
                let l1 = table(word(shadow::LOWER_ROOT + 8));
                let mut tables = vec![l1];
                for i in (0..512).filter(|&i| word(l1 + i * 8) & 1 != 0) {
                    let l2 = table(word(l1 + i * 8));
                    tables.push(l2);
                    tables.extend((0..512).filter(|&j| word(l2 + j * 8) & 1 != 0).map(|j| table(word(l2 + j * 8))));
                }
                assert_eq!(tables.len(), pages);
                let end = shadow::POOL_OFFSET + pages * 4096;
                assert!(tables.iter().all(|&t| (shadow::POOL_OFFSET..end).contains(&t)), "vCPU {v}: a table past the pool");
            }
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// The template pool's backing (cross-vCPU reuse plan, N7): its span follows the last vCPU's block and precedes guest RAM
    /// (RAM stays the backing's last bytes, shifted by exactly the span), every vCPU maps it at `cache::POOL_VA` read-only and
    /// never executable, and the pool starts empty and on. Without a pool nothing changes: RAM follows the last block and
    /// the pool's address range is unmapped.
    #[test]
    fn the_pool_is_backed_before_guest_ram_and_mapped_read_only() {
        let path =
            std::env::temp_dir().join(format!("natemu-pool-backing-{}.elf", std::process::id()));
        std::fs::write(
            &path,
            crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)]),
        )
        .unwrap();
        let resident = path.to_str().unwrap();
        let ram = 4usize << 20;
        let entry = (cache::POOL_VA - PRIVATE) as usize % (1 << 30) / cache::BLOCK * 8;
        for pool in [false, true] {
            let b = prepare_with_pool(resident, cache::CODE_BYTES, 2, ram, pool).unwrap();
            let span = if pool { cache::POOL_BYTES } else { 0 };
            // (After the two vCPUs' blocks and the store.)
            let pool_offset = 2 * b.stride + b.store.backing_bytes() as usize;
            let ram_offset = pool_offset + span;
            assert_eq!(b.memory.1, ram_offset + exec::ram_end(ram as u64) as usize);
            // Guest RAM's alias starts at the end of the span, whatever is before it.
            assert_eq!(
                b.ram.range(0, 8).unwrap() as usize,
                b.memory.0 as usize + ram_offset
            );
            assert_eq!(b.pool.is_some(), pool);
            for v in 0..2 {
                let window = v * b.stride;
                let descriptor = |table: usize, index: usize| {
                    u64::from_le_bytes(b.memory.read::<8>(window + table + index * 8))
                };
                // The pool's block descriptors (the first, a middle one, the last), in the window's second GiB.
                let blocks = cache::POOL_BYTES / cache::BLOCK;
                for k in [0, blocks / 2, blocks - 1] {
                    let d = descriptor(exec::RAM_TABLES_OFFSET, entry / 8 + k);
                    if !pool {
                        assert_eq!(d, 0);
                        continue;
                    }
                    assert_eq!(d & 3, 1, "a block descriptor");
                    assert_eq!(
                        d & 0x0000_ffff_ffe0_0000,
                        crate::IPA + (pool_offset + k * cache::BLOCK) as u64
                    );
                    assert_eq!(d >> 53 & 3, 3, "never executable (PXN, UXN)");
                    assert_eq!(d >> 6 & 3, 2, "AP: EL1 read-only, no EL0 access");
                }
                // Guest RAM's first block, in the third GiB, targets the shifted offset.
                assert_eq!(
                    descriptor(exec::RAM_TABLES_OFFSET + 4096, 0) & 0x0000_ffff_ffe0_0000,
                    crate::IPA + ram_offset as u64
                );
            }
            if let Some(p) = &b.pool {
                let pool = p.pool();
                assert!(pool.enabled() && pool.tail() == 0);
                // The writer's span is the one the windows map: its first word is the switch, in the pool's first block.
                assert_eq!(
                    b.memory.read::<8>(pool_offset),
                    1u64.to_le_bytes(),
                    "the switch"
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    /// Compiles with the real fexc (`FEXC`): the answer a vCPU compiles is published once, whichever vCPU's request used
    /// it; the pool holds the block's code at the RIP it was admitted at with the bytes it read.
    #[test]
    fn answers_are_published_once_whichever_vcpu_uses_them() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let layout = natemu_abi::pool::PRODUCTION;
        let memory = Arc::new(Memory::with_size(layout.span_bytes()).unwrap());
        let publisher = Arc::new(crate::publisher::Publisher::new(memory, 0));
        let answers = std::sync::OnceLock::new();
        let compiler = |vcpu| {
            let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            c.vcpu = vcpu;
            c.pool = Some(publisher.clone());
            c.share(&answers);
            c
        };
        let (mut c0, mut c1) = (compiler(0), compiler(1));
        let mut bytes = vec![0x48, 0x01, 0xd8, 0xc3];
        bytes.resize(64, 0x90);
        let context = 7;
        let block = |c: &mut Compiler, rip| {
            c.note_gating(context).unwrap();
            let Code::Block(b) = c.compile(&bytes, rip, false, &mut ()).unwrap() else {
                panic!()
            };
            let mask = rep_exit_mask(&b);
            (c.publish(true, context, rip, &b, mask), b)
        };
        let (first, b0) = block(&mut c0, 0x40_1000);
        let Some(Published::Done(at)) = first else {
            panic!("{first:?}")
        };
        // Another vCPU's request, at another RIP of the half and page offset, is a hit of that answer: already published.
        let (second, b1) = block(&mut c1, 0x50_1000);
        assert_eq!(second, Some(Published::Already));
        assert_eq!((c1.hits, c1.compiles, c0.compiles), (1, 0, 1));
        // A request the host did not find a template (the answer is in hand, `last` set): not published, and `last` is spent.
        let Code::Block(again) = c0.compile(&bytes, 0x40_1000, false, &mut ()).unwrap() else {
            panic!()
        };
        assert!(c0.last.is_some());
        assert_eq!(c0.publish(false, context, 0x40_1000, &again, 0), None);
        assert!(c0.last.is_none());
        // The same hit as a template: the answer is in the ring already (and published nowhere twice).
        let Code::Block(again) = c0.compile(&bytes, 0x40_1000, false, &mut ()).unwrap() else {
            panic!()
        };
        assert_eq!(
            c0.publish(true, context, 0x40_1000, &again, 0),
            Some(Published::Already)
        );
        let pool = publisher.pool();
        let mut staging = vec![0; natemu_abi::pool::MAX_ENTRY_BYTES];
        let e = pool.fetch(at, &mut staging).unwrap();
        assert_eq!((e.rip, e.context, e.guest_bytes), (0x40_1000, context, b0.guest_bytes));
        let h: natemu_abi::code_object::Header =
            crate::relocation::read(&b0.object, 0).unwrap();
        assert_eq!(
            e.code,
            &b0.object[h.code_offset as usize..][..h.code_size as usize]
        );
        assert!(e.prefix.len() >= 4 && e.prefix.len() < bytes.len() && e.prefix == &bytes[..e.prefix.len()]);
        let key = natemu_abi::pool::Key::new(context, 0x7000_1000, &bytes, natemu_abi::pool::LEAD);
        assert!(pool.probe(&key).contains(&at));
        // Published by the admitted block at `rip`, whichever vCPU: the other RIP's block has other literals but the same size.
        assert_eq!(b1.object.len(), b0.object.len());
        // Gating: another vCPU's requests of the same context with other values turn the pool off (a host error under the check).
        c1.sse_gated = true;
        c1.check_reuse = true;
        assert!(c1.note_gating(context).is_err());
        assert!(publisher.is_off() && !pool.enabled());
        let (third, _) = {
            c1.check_reuse = false;
            block(&mut c0, 0x60_1000)
        };
        assert_eq!(third, Some(Published::Skipped(crate::publisher::Why::Off)));
    }

    /// AFP fallback plan section 4 (the M4 byte-identity gate the replay cannot see: these are built by the host): with AFP on
    /// (`no_afp` 0), `code_context`, `fpcr`, `x87_fpcr`, `mxcsr_flags` and `x87_args` are what they were before `no_afp` existed,
    /// for every MXCSR value (all 16 bits), every FCW.RC and every combination of FCW's six mask bits. The `old_*` functions are
    /// verbatim copies of the pre-change ones (the commit before chunk 1); `fpsr` runs over every flag byte.
    mod before_no_afp {
        use super::*;
        pub const fn fpcr(mxcsr: u64) -> u64 {
            let rmode = [0, 2, 1, 3][(mxcsr >> 13 & 3) as usize];
            1 << 1 | 1 << 2 | (mxcsr >> 6 & 1) | (mxcsr >> 15 & mxcsr >> 11 & 1) << 24 | rmode << 22
        }
        pub const fn x87_fpcr(fcw: u64, mxcsr: u64) -> u64 {
            // (M2 task 4: no keyed x87 word while every x87 exception is masked: x87 runs make it from FCW.RC.)
            if !fcw & 0x3f == 0 {
                return 0;
            }
            let x87 = 1 << 1 | 1 << 2 | [0, 2, 1, 3][(fcw >> 10 & 3) as usize] << 22;
            if x87 == fpcr(mxcsr) { 0 } else { x87 }
        }
        pub const fn mxcsr_flags(fpsr: u64, mxcsr: u64) -> u64 {
            let de = if mxcsr & exec::MXCSR_DAZ == 0 {
                fpsr >> 7 & 1
            } else {
                0
            };
            (fpsr & 1)
                | de << 1
                | (fpsr >> 1 & 1) << 2
                | (fpsr >> 2 & 1) << 3
                | (fpsr >> 3 & 1) << 4
                | (fpsr >> 4 & 1) << 5
        }
        pub fn code_context(c: &Cpu) -> u64 {
            let bit = |on: bool, n: u32| u64::from(on) << n;
            let word = c.cpl & 3
                | bit(true, 2)
                | bit(c.cr0 & exec::CR0_EM != 0, 9)
                | bit(c.cr0 & exec::CR0_TS != 0, 10)
                | bit(c.cr4 & exec::CR4_OSFXSR != 0, 11)
                | bit(c.bit_tests_cut(), 12)
                | bit(c.cr0 & exec::CR0_MP != 0, 13)
                | (x87_fpcr(c.fcw, c.mxcsr) != 0) as u64 * (1 | (c.fcw >> 10 & 3) << 1) << 14
                | bit(c.avx_enabled(), 17)
                | exec::simd_unmasked(c.mxcsr) << 18
                | exec::x87_unmasked(c.fcw) << 24;
            word
        }
        pub fn x87_args(cpu: &Cpu) -> Vec<String> {
            let mut args = vec![];
            if cpu.cr0 & (exec::CR0_EM | exec::CR0_TS) != 0 {
                args.push("--x87-gated".into());
            }
            if cpu.cr0 & (exec::CR0_TS | exec::CR0_MP) == exec::CR0_TS | exec::CR0_MP {
                args.push("--wait-gated".into());
            }
            match x87_fpcr(cpu.fcw, cpu.mxcsr) {
                0 => {}
                fpcr => args.extend(["--x87-fpcr".into(), format!("{fpcr:#x}")]),
            }
            for (name, unmasked) in [
                ("--simd-unmasked", exec::simd_unmasked(cpu.mxcsr)),
                ("--x87-unmasked", exec::x87_unmasked(cpu.fcw)),
            ] {
                if unmasked != 0 {
                    args.extend([name.into(), format!("{unmasked:#x}")]);
                }
            }
            args
        }
    }
    #[test]
    fn with_afp_on_the_fp_words_are_unchanged_for_every_mxcsr_and_fcw() {
        let afp = u64::MAX; // `supported` with the afp bit set
        let mut cpu = test_cpu(0x1000);
        assert_eq!(cpu.no_afp, 0);
        cpu.cr0 |= exec::CR0_MP;
        let (mut tested, mut keyed) = (0u64, 0u64);
        let mut compilers = [(); 2].map(|_| {
            let one = || Compiler::with_features(Path::new("fexc"), afp, None);
            (one(), one())
        });
        for mxcsr in 0..1u64 << 16 {
            for fpsr in 0..=0xffu64 {
                assert_eq!(
                    exec::mxcsr_flags(fpsr, mxcsr, false),
                    before_no_afp::mxcsr_flags(fpsr, mxcsr),
                    "mxcsr_flags {fpsr:#x} {mxcsr:#x}"
                );
            }
            assert_eq!(exec::fpcr(mxcsr, false), before_no_afp::fpcr(mxcsr), "fpcr {mxcsr:#x}");
            // AFP accurate plan chunk 3: the trap enables are accurate mode without AFP only; with AFP, in either mode, the FPCR a block is
            // entered with is the old one (the `accurate` argument is `accurate_key`, 0 with AFP).
            for accurate_fp in 0..8 {
                assert_eq!(exec::fpcr_run(mxcsr, false, accurate_fp), before_no_afp::fpcr(mxcsr), "fpcr_run {mxcsr:#x}");
            }
            cpu.mxcsr = mxcsr;
            // AFP fallback chunk 3a: the DAZ and FTZ keys exist only without AFP (the context bits and fexc's `--daz`/`--ftz`);
            // with AFP the words compared below (no key bit, no argument) are the old ones.
            let off = Cpu { no_afp: 1, ..cpu };
            let args = x87_args(&off, u64::MAX & !(1 << AFP));
            assert_eq!(args.iter().any(|a| a == "--daz"), mxcsr >> 6 & 1 == 1, "{mxcsr:#x}");
            assert_eq!(args.iter().any(|a| a == "--ftz"), mxcsr >> 15 & mxcsr >> 11 & 1 == 1, "{mxcsr:#x}");
            assert_eq!(off.code_context() >> 30, mxcsr >> 6 & 1 | (mxcsr >> 15 & mxcsr >> 11 & 1) << 1, "{mxcsr:#x}");
            assert_eq!(cpu.code_context() >> 30, 0);
            assert!(!x87_args(&cpu, afp).iter().any(|a| a == "--daz" || a == "--ftz"));
            // FCW: every RC (bits 11:10) with every combination of the six masks (5:0); precision control and the rest fixed.
            for rc in 0..4u64 {
                for masks in 0..1u64 << 6 {
                    let fcw = (exec::FCW_INIT & !(0x3f | 3 << 10)) | rc << 10 | masks;
                    cpu.fcw = fcw;
                    assert_eq!(
                        exec::x87_fpcr(fcw, mxcsr, false, 0),
                        before_no_afp::x87_fpcr(fcw, mxcsr),
                        "x87_fpcr {fcw:#x} {mxcsr:#x}"
                    );
                    assert_eq!(
                        cpu.code_context(),
                        before_no_afp::code_context(&cpu),
                        "code_context {fcw:#x} {mxcsr:#x}"
                    );
                    assert_eq!(
                        x87_args(&cpu, afp),
                        before_no_afp::x87_args(&cpu),
                        "x87_args {fcw:#x} {mxcsr:#x}"
                    );
                    // AFP accurate plan chunk 1: accurate mode on an AFP host changes nothing: the context, the block request's and
                    // the step request's arguments and the gating values are those of fast mode (and so the old ones). `fpcr`,
                    // `x87_fpcr` and `mxcsr_flags` take no mode (their signatures are the proof; compared above).
                    let accurate = Cpu { accurate_fp: 1, ..cpu };
                    assert_eq!(accurate.code_context(), cpu.code_context(), "code_context {fcw:#x} {mxcsr:#x}");
                    for (step, (fast_c, accurate_c)) in [false, true].into_iter().zip(&mut compilers) {
                        let args = x87_args(&cpu, afp);
                        assert_eq!(x87_args(&accurate, afp), args, "step {step}: x87_args {fcw:#x} {mxcsr:#x}");
                        (fast_c.x87, accurate_c.x87) = (args, x87_args(&accurate, afp));
                        assert_eq!(fast_c.gating(), accurate_c.gating(), "step {step}: gating {fcw:#x} {mxcsr:#x}");
                    }
                    tested += 1;
                    keyed += u64::from(exec::x87_fpcr(fcw, mxcsr, false, 0) != 0);
                }
            }
        }
        assert_eq!(tested, 65536 * 256);
        assert!(keyed > 0 && keyed < tested, "both keyed and unkeyed cases ran");
    }
    /// The same inputs without AFP: every x87 word is the AFP-less one (AH, NEP and FIZ never set), `x87_args` agrees with
    /// `supported`'s afp bit (and panics when it does not), and `code_context` keys the x87 rounding exactly when `--x87-fpcr`
    /// is sent.
    #[test]
    fn without_afp_x87_args_follow_the_bit_and_must_agree_with_supported() {
        let no_afp = u64::MAX & !(1 << AFP);
        let mut cpu = Cpu { no_afp: 1, ..test_cpu(0x1000) };
        for mxcsr in [0x1f80u64, 0x1f80 | 3 << 13, 0x1f80 | 1 << 15, 0x1f80 | 1 << 6, 0x1f80 | 3 << 13 | 1 << 15 | 1 << 6, 0] {
            for fcw in [exec::FCW_INIT, exec::FCW_INIT | 1 << 10, exec::FCW_INIT | 3 << 10, 0x3f | 2 << 10] {
                (cpu.mxcsr, cpu.fcw) = (mxcsr, fcw);
                let args = x87_args(&cpu, no_afp);
                let fpcr = exec::x87_fpcr(fcw, mxcsr, true, 0);
                assert_eq!(fpcr & 7, 0, "no AH, NEP or FIZ");
                assert_eq!(args.iter().any(|a| a == "--x87-fpcr"), fpcr != 0);
                assert_eq!(cpu.code_context() >> 14 & 1, u64::from(fpcr != 0));
                // AFP fallback chunk 3a: DAZ and effective FTZ are sent exactly when keyed.
                assert_eq!(args.iter().any(|a| a == "--daz"), cpu.code_context() >> 30 & 1 == 1);
                assert_eq!(args.iter().any(|a| a == "--ftz"), cpu.code_context() >> 31 & 1 == 1);
            }
        }
        // The default 1F80H with RC nearest: nothing is sent and nothing is keyed, as on an AFP host.
        (cpu.mxcsr, cpu.fcw) = (exec::MXCSR_RESET, exec::FCW_INIT);
        assert_eq!(x87_args(&cpu, no_afp), Vec::<String>::new());
        assert_eq!(cpu.code_context(), Cpu { no_afp: 0, ..cpu }.code_context());
        for (bit, supported) in [(0, no_afp), (1, u64::MAX)] {
            let cpu = Cpu { no_afp: bit, ..cpu };
            let e = std::panic::catch_unwind(|| x87_args(&cpu, supported)).unwrap_err();
            let e = e.downcast_ref::<String>().cloned().unwrap_or_default();
            assert!(e.contains("disagrees"), "{e}");
        }
    }

    /// AFP accurate plan chunk 1: without AFP, accurate mode sets `code_context` bit 32 and sends `--accurate`
    /// exactly then; fast mode and accurate mode on an AFP host send and set neither; and the two modes share
    /// no compiled code: the context, the request body (the persistent cache's key and the in-memory answers' gating), the
    /// pool's key differ.
    #[test]
    fn without_afp_accurate_mode_sets_bit_32_and_the_arguments_exactly_then() {
        let no_afp = u64::MAX & !(1 << AFP);
        let afp = u64::MAX;
        let mut cpu = Cpu { no_afp: 1, ..test_cpu(0x1000) };
        for mxcsr in [0x1f80u64, 0x1f80 | 3 << 13, 0x1f80 | 1 << 15 | 1 << 6, 0] {
            for fcw in [exec::FCW_INIT, exec::FCW_INIT | 3 << 10, 0x3f | 2 << 10] {
                (cpu.mxcsr, cpu.fcw) = (mxcsr, fcw);
                let (fast, accurate) = (Cpu { accurate_fp: 0, ..cpu }, Cpu { accurate_fp: 1, ..cpu });
                // Bit 32 alone is the difference, and no other bit moves.
                assert_eq!(fast.code_context() >> 32, 0);
                assert_eq!(accurate.code_context() >> 32, 1);
                // (Chunk 3: but the x87 rounding bits 14-16 and `--x87-fpcr`, which accurate mode's UFE makes an x87 block switch to.)
                const X87_BITS: u64 = 7 << 14;
                assert_eq!(accurate.code_context() & !(1 << 32 | X87_BITS), fast.code_context() & !X87_BITS);
                let strip = |mut v: Vec<String>| {
                    if let Some(i) = v.iter().position(|x| x == "--x87-fpcr") {
                        v.drain(i..i + 2);
                    }
                    v
                };
                {
                    let (f, a) = (x87_args(&fast, no_afp), strip(x87_args(&accurate, no_afp)));
                    let f = strip(f);
                    let mut with = f.clone();
                    with.push("--accurate".into());
                    assert_eq!(a, with, "the mode's argument follows the rest");
                    assert!(!f.iter().any(|x| x == "--accurate"));
                    // The two modes' requests differ, so a persistent-cache key and an in-memory answer differ.
                    let compiler = |args: Vec<String>| {
                        let mut c = Compiler::with_features(Path::new("fexc"), no_afp, None);
                        c.x87 = args;
                        c
                    };
                    let (cf, ca) = (compiler(f), compiler(a));
                    assert_ne!(cf.body_with(&[0x90], "0x1000".into(), None), ca.body_with(&[0x90], "0x1000".into(), None));
                    assert_ne!(cf.gating(), ca.gating());
                    // The accurate-mode flag is the gating argument before the last (`--push-run`).
                    assert_eq!(ca.gating()[GATING - 2], 1);
                    assert_eq!(cf.gating()[GATING - 2], 0);
                }
                // The pool's key and the publication tag hash the whole 64-bit word.
                let key = |c: &Cpu| natemu_abi::pool::Key::new(c.code_context(), 0x1000, &[0x90], 1);
                assert_ne!(key(&fast), key(&accurate));
                assert_ne!(crate::publisher::context_tag_of(fast.code_context()), crate::publisher::context_tag_of(accurate.code_context()));
                // Accurate mode on an AFP host, and fast mode anywhere, send and set nothing of the mode.
                let on_afp = Cpu { no_afp: 0, accurate_fp: 1, ..cpu };
                assert_eq!(on_afp.code_context() >> 32, 0);
                assert!(!x87_args(&on_afp, afp).iter().any(|x| x == "--accurate"));
            }
        }
    }

    /// A CPL-3 CPU at `rip` as the fetch tests use.
    fn test_cpu(rip: u64) -> Cpu {
        Cpu {
            gpr: [0; 16],
            rip,
            rflags: 2,
            cr0: 0,
            cr3: 0,
            cr4: 0,
            efer: 0,
            cpl: 3,
            cr2: 0,
            cr8: 0,
            dr: exec::DR_RESET,
            seg: exec::flat_segments(3),
            ldtr: exec::LDTR_RESET,
            tr: exec::TR_RESET,
            gdtr: exec::TABLE_RESET,
            idtr: exec::TABLE_RESET,
            mov_ss: 0,
            xmm: [[0; 2]; 16],
            mxcsr: exec::MXCSR_RESET,
            fcw: exec::FCW_INIT,
            xcr0: 1,
            no_afp: 0,
            accurate_fp: 0,
            stack_traps: 0,
        }
    }

    /// Run-time code and the persistent cache: [`runtime_code`] reads the D bit of the leaves the request's fetch walks found
    /// (`Control::fetched`'s [`cache::LEAF_DIRTY`], byte i for page i), of RIP's page and of the next only when the bytes
    /// reach it.
    #[test]
    fn run_time_code_is_code_on_a_dirty_leaf() {
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: unsafe { GuestRam::new(0, 0, memory.0 as u64) },
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let fetched = cache::LOOKUP_OFFSET + cache::CONTROL + std::mem::offset_of!(cache::Control, fetched);
        let dirty = u64::from(cache::LEAF_DIRTY);
        let at = |flags: u64, rip: u64, length: u64| {
            area.write_record(fetched, flags);
            runtime_code(area, rip, length)
        };
        let g = u64::from(cache::WALK_GLOBAL);
        assert!(!at(0, 0x40_1000, 64) && !at(g, 0x40_1000, 64) && at(dirty | g, 0x40_1000, 64));
        // The next page's leaf counts only when the bytes reach into it.
        assert!(!at(dirty << 8, 0x40_1000, 4096) && at(dirty << 8, 0x40_1ffc, 5) && !at(dirty << 8, 0x40_1ffc, 4));
    }

    /// A code page executed, then written (with the real fexc, `FEXC`): while its leaf is clean its code is stored in the
    /// persistent cache, and a later compiler is answered from it; once the guest wrote the page (the resident's next fetch
    /// walk finds D set, `Control::fetched`) the code there, the new code or the old bytes again, is neither looked up nor
    /// stored.
    #[test]
    fn code_on_a_written_page_stays_out_of_the_persistent_cache() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let (fexc, dir) = (
            std::path::PathBuf::from(fexc),
            std::env::temp_dir().join(format!("natemu-rtc-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram =
            unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let fetched = cache::LOOKUP_OFFSET + cache::CONTROL + std::mem::offset_of!(cache::Control, fetched);
        let (old, new) = ([0x48, 0x01, 0xd8, 0xc3], [0x48, 0x29, 0xd8, 0xc3]); // add rax, rbx; ret / sub rax, rbx; ret
        let new_compiler = || Compiler {
            disk: Some(Arc::new(
                crate::compile_cache::DiskCache::open(&dir, &fexc, 1 << 30).unwrap(),
            )),
            ..Compiler::with_features(&fexc, u64::MAX, None)
        };
        // A translate request at CPL 3 for `code` at 0x40_1000 (guest-physical 0x5000), its leaf's flags as the walk found them.
        let request = |c: &mut Compiler, code: &[u8], leaf: u32| {
            assert!(ram.copy_in(0x5000, code));
            area.write_record(fetched, u64::from(leaf));
            let mut s = State::new(0, test_cpu(0x40_1000));
            s.fetch = [0x5000, u64::MAX];
            let reply = translation(area, c, &mut s, false, false, None, &mut Requests::default(), &mut ());
            assert_eq!(reply.unwrap().unwrap(), exec::REPLY_ADMITTED);
            (c.compiles, c.disk_hits)
        };
        // Executed: stored. Written, then executed: compiled, not stored.
        let mut c = new_compiler();
        assert_eq!(request(&mut c, &old, 0), (1, 0));
        assert_eq!(request(&mut c, &new, cache::LEAF_DIRTY), (2, 0));
        drop(c); // writes the pack
        // A later run: the clean page's code is answered from disk; on a dirty leaf the same bytes are not looked up.
        let mut c = new_compiler();
        assert_eq!(c.disk.as_ref().unwrap().entries, 1, "only the clean page's code was stored");
        assert_eq!(request(&mut c, &old, 0), (0, 1));
        let mut c = new_compiler();
        assert_eq!(request(&mut c, &old, cache::LEAF_DIRTY), (1, 0));
        assert_eq!(request(&mut c, &new, cache::LEAF_DIRTY | cache::WALK_GLOBAL), (2, 0));
        drop(c);
        assert_eq!(new_compiler().disk.as_ref().unwrap().entries, 1, "nothing stored from a dirty leaf");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The template pool through the request path (`translation`, with the real fexc, `FEXC`): a template request is
    /// published after its block is staged and its context's gating values are noted; a step, a block cut at a limit and a block
    /// whose answer read to the end of the bytes are not published (a step is not even noted); a context whose gating
    /// differs turns the pool off, or is a host error under the check mode.
    #[test]
    fn translation_publishes_templates_only_and_notes_gating() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram =
            unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let mut code = vec![0x48, 0x01, 0xd8, 0xc3];
        code.resize(64, 0x90);
        assert!(ram.copy_in(0x5000, &code) && ram.copy_in(0x5ffc, &code[..4]));
        let fresh = || {
            let layout = natemu_abi::pool::Layout {
                index_slots: 64,
                ring_bytes: 1 << 20,
                control_bytes: 128,
            };
            let m = Arc::new(Memory::with_size(layout.span_bytes()).unwrap());
            let p = Arc::new(crate::publisher::Publisher::with_layout(m, 0, layout));
            let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
            c.pool = Some(p.clone());
            (c, p)
        };
        let published = |p: &crate::publisher::Publisher| {
            let r: serde_json::Value =
                serde_json::from_str(p.report().strip_prefix("pool ").unwrap()).unwrap();
            r["published"].as_u64().unwrap()
        };
        let request = |c: &mut Compiler, rip: u64, step: bool, stop_at: Option<u64>| {
            let mut s = State::new(0, test_cpu(rip));
            s.fetch = [0x5000, u64::MAX];
            let reply = translation(area, c, &mut s, step, false, stop_at, &mut Requests::default(), &mut ());
            (reply.unwrap().unwrap(), s.cpu.code_context())
        };
        // A template: published, its context noted.
        let (mut c, p) = fresh();
        let (reply, context) = request(&mut c, 0x40_1000, false, None);
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert_eq!(published(&p), 1);
        assert!(p.gating_of(context).is_some(), "a block request notes its context's gating");
        // A step request (its gating values are another vector's) is neither noted nor published.
        let (mut c, p) = fresh();
        let (reply, context) = request(&mut c, 0x40_1000, true, None);
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert_eq!((published(&p), p.gating_of(context)), (0, None));
        // A block cut at a limit (the stop RIP inside its bytes) is no template; the request is still noted.
        let (mut c, p) = fresh();
        let (reply, context) = request(&mut c, 0x40_1000, false, Some(0x40_1008));
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert_eq!(published(&p), 0);
        assert!(p.gating_of(context).is_some());
        // The answer read to the end of the bytes the walk gave (the block ends at its page's end, the next not walked).
        let (mut c, p) = fresh();
        let (reply, _) = request(&mut c, 0x40_1ffc, false, None);
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert_eq!(published(&p), 0);
        // The same request, the first template again: a hit published once (by whichever request reaches it first).
        let (mut c, p) = fresh();
        request(&mut c, 0x40_1000, false, None);
        request(&mut c, 0x50_1000, false, None);
        assert_eq!((published(&p), c.hits), (1, 1));
        // M2 reuse: 32-bit code's templates are published too, under their own context (the code mode is in it), once for
        // every x87 guess; a unit compiled for a guess (x87 code, whatever the guess) is no template.
        let request32 = |c: &mut Compiler, code: &[u8], rip: u64, guess: u64| {
            let mut bytes = code.to_vec();
            bytes.resize(64, 0x90);
            assert!(ram.copy_in(0x6000, &bytes));
            let mut cpu = test_cpu(rip);
            let cs = &mut cpu.seg[exec::SREG_CS].attributes;
            *cs = *cs & !exec::ATTR_L | exec::ATTR_D;
            let mut s = State::new(0, cpu);
            (s.fetch, s.x87_guess) = ([0x6000, u64::MAX], guess);
            let reply = translation(area, c, &mut s, false, false, None, &mut Requests::default(), &mut ());
            assert_eq!(reply.unwrap().unwrap(), exec::REPLY_ADMITTED);
            (s.cpu.code_context(), s.relocatable)
        };
        let (mut c, p) = fresh();
        let plain = [0x40, 0x01, 0xd8, 0xc3]; // inc eax; add eax, ebx; ret
        let x87 = [0xd9, 0xe8, 0xdd, 0x1b, 0xc3]; // fld1; fstp qword [ebx]; ret
        let (context32, template) = request32(&mut c, &plain, 0x5655_6000, 0x1000);
        assert_eq!((published(&p), template, c.compiles), (1, 1, 1));
        assert_ne!(context32, test_context());
        assert_eq!(request32(&mut c, &plain, 0xf7c5_6000, 0x1701).1, 1);
        assert_eq!((published(&p), c.compiles, c.relocated), (1, 1, 1));
        for guess in [0x1000, 0] {
            assert_eq!(request32(&mut c, &x87, 0x5655_6000, guess).1, 0, "guess {guess:#x}");
        }
        assert_eq!((published(&p), c.compiles), (1, 3));
        assert!(p.gating_of(context32).is_some() && !p.is_off(), "one gating vector for the context under every guess");
        // Another vector under a context the pool knows: off (the reply is still the block); a host error under the check.
        let (mut c, p) = fresh();
        let (_, context) = request(&mut c, 0x40_1000, false, None);
        assert!(p.note(context, &[1; GATING]) == false && p.is_off());
        let (mut c, p) = fresh();
        let context = test_context();
        assert!(p.note(context, &[1; GATING]));
        c.check_reuse = true;
        let mut s = State::new(0, test_cpu(0x40_1000));
        s.fetch = [0x5000, u64::MAX];
        let e = translation(area, &mut c, &mut s, false, false, None, &mut Requests::default(), &mut ())
            .err()
            .unwrap();
        assert!(e.contains("pool: gating values"), "{e}");
        c.check_reuse = false;
        c.noted.clear();
        let (reply, _) = request(&mut c, 0x40_1000, false, None);
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert!(p.is_off());
        assert_eq!(published(&p), 0);
    }

    /// Stage 2 Slice 2 (L2): host direct-RAM `REQUEST_TRANSLATE` region path (`state.region_request = 1`) reads the
    /// 4 KiB page directly from `Area::ram`, compiles and admits with `RELOCATABLE = 0` (never publishing to the
    /// template pool), and falls back seamlessly to ordinary single-block `fexc` on decline (`NOP_RUN` / straight-line /
    /// cut at entry). Also covers top canonical page `0xffff_ffff_ffff_f040` and `region_cuts_in_page`.
    #[test]
    fn translation_direct_ram_region_and_fallback() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram =
            unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let mut page = vec![0x90u8; 4096];
        // `lo < A` loop: H at 0x10, A at 0x40.
        let h_code: &[u8] = &[
            0x0f, 0xb6, 0x07, // movzx eax, byte [rdi]
            0x48, 0x83, 0xc7, 0x01, // add rdi, 1
            0x48, 0x01, 0xc2, // add rdx, rax
            0x48, 0x39, 0xf7, // cmp rdi, rsi
            0x72, 0xf1, // jb 0x10
            0xc3, // ret
        ];
        page[0x10..0x10 + h_code.len()].copy_from_slice(h_code);
        let a_code: &[u8] = &[
            0x48, 0x39, 0xf7, // cmp rdi, rsi
            0x72, 0xcb, // jb 0x10
            0xc3, // ret
        ];
        page[0x40..0x40 + a_code.len()].copy_from_slice(a_code);
        assert!(ram.copy_in(0x5000, &page));

        // Straight-line page at 0x6000 (fexc --region declines with `no_multiblock_gain` -> seamless single-block fallback).
        let mut plain = vec![0x90u8; 4096];
        plain[..4].copy_from_slice(&[0x48, 0x01, 0xd8, 0xc3]); // add rax, rbx; ret
        assert!(ram.copy_in(0x6000, &plain));

        // `nop; hlt` page at 0x7000 -> region declines, fallback preserves `NOP_RUN` (`REPLY_SYSTEM`).
        let mut nop_hlt = vec![0x90u8; 4096];
        nop_hlt[..2].copy_from_slice(&[0x90, 0xf4]);
        assert!(ram.copy_in(0x7000, &nop_hlt));

        let mut c = Compiler::with_features(Path::new(&fexc), u64::MAX, None);
        c.shape = true;
        let layout = natemu_abi::pool::Layout {
            index_slots: 64,
            ring_bytes: 1 << 20,
            control_bytes: 128,
        };
        let pool_mem = Arc::new(Memory::with_size(layout.span_bytes()).unwrap());
        let pool = Arc::new(crate::publisher::Publisher::with_layout(pool_mem, 0, layout));
        c.pool = Some(pool.clone());

        // 1. Direct-RAM region compile on `0x40_1040` (zero bytes staged into STAGING_OFFSET beforehand!).
        area.copy(exec::STAGING_OFFSET, &[0u8; 256]);
        let mut s = State::new(0, test_cpu(0x40_1040));
        s.fetch = [0x5000, u64::MAX];
        s.region_request = 1;
        let reply = translation(area, &mut c, &mut s, false, false, None, &mut Requests::default(), &mut ())
            .unwrap()
            .unwrap();
        assert_eq!(reply, exec::REPLY_ADMITTED);
        assert_eq!(s.relocatable, 0, "REGION must set RELOCATABLE = 0");
        assert!(s.dispatch_exit != 0);
        assert_eq!((c.region_compiles, c.region_declined, c.region_admission_failures), (1, 0, 0));
        let staged: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
        assert_eq!(staged.settings & natemu_abi::code_object::SETTING_REGION, natemu_abi::code_object::SETTING_REGION);
        assert_eq!(staged.span_lo, 0x10);
        assert!(staged.stops_count >= 1);
        let report: serde_json::Value =
            serde_json::from_str(pool.report().strip_prefix("pool ").unwrap()).unwrap();
        assert_eq!(report["published"].as_u64().unwrap(), 0, "REGION must never publish to template pool");

        // 2. Top canonical page `0xffff_ffff_ffff_f040` with direct-RAM region compile.
        let mut s_top = State::new(0, test_cpu(0xffff_ffff_ffff_f040));
        s_top.fetch = [0x5000, u64::MAX];
        s_top.region_request = 1;
        let reply_top = translation(area, &mut c, &mut s_top, false, false, None, &mut Requests::default(), &mut ())
            .unwrap()
            .unwrap();
        assert_eq!(reply_top, exec::REPLY_ADMITTED);
        let staged_top: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
        assert_eq!(staged_top.settings & natemu_abi::code_object::SETTING_REGION, natemu_abi::code_object::SETTING_REGION);
        assert_eq!(staged_top.guest_rip, 0xffff_ffff_ffff_f040);

        // 3. Decline (`no_multiblock_gain`) falls back seamlessly to ordinary single-block `fexc`.
        let mut s_plain = State::new(0, test_cpu(0x40_2000));
        s_plain.fetch = [0x6000, u64::MAX];
        s_plain.region_request = 1;
        let reply_plain = translation(area, &mut c, &mut s_plain, false, false, None, &mut Requests::default(), &mut ())
            .unwrap()
            .unwrap();
        assert_eq!(reply_plain, exec::REPLY_ADMITTED);
        assert_eq!(c.region_declined, 1);
        let staged_plain: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
        assert_eq!(staged_plain.settings & natemu_abi::code_object::SETTING_REGION, 0);

        // 4. Decline on `nop; hlt` preserves `NOP_RUN` (`REPLY_SYSTEM`).
        let mut s_nop = State::new(0, test_cpu(0x40_3000));
        s_nop.fetch = [0x7000, u64::MAX];
        s_nop.region_request = 1;
        let reply_nop = translation(area, &mut c, &mut s_nop, false, false, None, &mut Requests::default(), &mut ())
            .unwrap()
            .unwrap();
        assert_eq!(reply_nop, exec::REPLY_SYSTEM);
        assert_eq!(s_nop.system.kind, exec::system::NOP_RUN);
        assert_eq!(s_nop.system.length, 1);

        // 5. Armed breakpoint at `0x40_1010` (loop header H) passed via `--region-cuts` cuts the loop -> declines and falls back!
        let mut s_bp = State::new(0, test_cpu(0x40_1040));
        s_bp.fetch = [0x5000, u64::MAX];
        s_bp.region_request = 1;
        s_bp.cpu.dr[0] = 0x40_1010;
        s_bp.cpu.dr[5] = 1; // DR7 L0 armed, exec breakpoint
        let declined_before = c.region_declined;
        let reply_bp = translation(area, &mut c, &mut s_bp, false, false, None, &mut Requests::default(), &mut ())
            .unwrap()
            .unwrap();
        assert_eq!(reply_bp, exec::REPLY_ADMITTED);
        assert_eq!(c.region_declined, declined_before + 1);
        let staged_bp: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
        assert_eq!(staged_bp.settings & natemu_abi::code_object::SETTING_REGION, 0);
    }

    #[test]
    fn region_cuts_in_page_handles_top_canonical_page_and_hooks() {
        struct FenceHook {
            fences: Vec<std::ops::Range<u64>>,
            bounds: Vec<u64>,
        }
        impl Hook for FenceHook {
            fn boundary(&self, rip: u64) -> Option<u64> {
                self.bounds.iter().copied().filter(|&b| b > rip).min()
            }
            fn fences(&self) -> Vec<std::ops::Range<u64>> {
                self.fences.clone()
            }
        }
        let base = 0xffff_ffff_ffff_f000u64;
        let mut s = State::new(0, test_cpu(base + 0x40));
        s.cpu.dr[0] = base + 0x10;
        s.cpu.dr[1] = base + 0xfff;
        s.cpu.dr[5] = 0b0101; // L0 and L1 exec breakpoints
        let hook = FenceHook {
            fences: vec![base + 0x20..base + 0x23],
            bounds: vec![base + 0x00, base + 0x80],
        };
        let cuts = region_cuts_in_page(base + 0x40, &s, Some(base + 0x50), &hook).unwrap();
        assert_eq!(cuts, vec![0x00, 0x10, 0x20, 0x21, 0x22, 0x50, 0x80, 0xfff]);
        // Cut right at `entry` (`0x40`) bails out (`None`) so `translation()` falls back to single-block.
        assert_eq!(region_cuts_in_page(base + 0x40, &s, Some(base + 0x40), &hook), None);
        // Oversized fence (> 64 bytes) on the page also bails out (`None`).
        let big_hook = FenceHook {
            fences: vec![base + 0x100..base + 0x200],
            bounds: vec![],
        };
        assert_eq!(region_cuts_in_page(base + 0x40, &s, None, &big_hook), None);
    }
    fn test_context() -> u64 {
        test_cpu(0).code_context()
    }

    /// The pool's backing with guest RAM above the PC hole: the high alias is mapped at the shifted offset too, and the span
    /// is before all RAM (only touched pages are ever backed).
    #[test]
    fn high_guest_ram_follows_the_pool_too() {
        let path =
            std::env::temp_dir().join(format!("natemu-pool-high-{}.elf", std::process::id()));
        std::fs::write(
            &path,
            crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)]),
        )
        .unwrap();
        let ram = exec::LOW_RAM_END as usize + (2 << 20);
        for pool in [false, true] {
            let b = prepare_with_pool(path.to_str().unwrap(), cache::CODE_BYTES, 1, ram, pool)
                .unwrap();
            let span = if pool { cache::POOL_BYTES } else { 0 };
            // (The store lies between the vCPU's block and the pool.)
            let ram_offset = b.stride + b.store.backing_bytes() as usize + span;
            assert_eq!(b.memory.1, ram_offset + exec::ram_end(ram as u64) as usize);
            // The high alias's first block: the third GiB table is RAM's low part, the high part starts 4 GiB up.
            let high = (exec::GUEST_RAM_VA - PRIVATE + exec::HIGH_RAM_START) as usize;
            let d = u64::from_le_bytes(b.memory.read::<8>(
                exec::RAM_TABLES_OFFSET + ((high >> 30) - 1) * 4096 + (high % (1 << 30)) / cache::BLOCK * 8,
            ));
            assert_eq!(
                d & 0x0000_ffff_ffe0_0000,
                crate::IPA + (ram_offset + exec::HIGH_RAM_START as usize) as u64
            );
            // And the host's own view: a page written through `ram` above the hole lands there.
            assert!(b.ram.copy_in(exec::HIGH_RAM_START, &[0x5a; 8]));
            assert_eq!(
                b.memory.read::<8>(ram_offset + exec::HIGH_RAM_START as usize),
                [0x5a; 8]
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    /// `Backing::machine`'s table rule: no region publishes nothing (`seq` stays 0, the default launch); regions publish
    /// each entry disabled with its alias and length, so `seq` is nonzero before any vCPU runs.
    #[test]
    fn regions_are_published_before_any_vcpu() {
        let table: Box<cache::MappedRegions> = Box::new(unsafe { std::mem::zeroed() });
        publish_disabled(&table, &crate::vm::mapping_plan(1 << 30, &[]));
        assert_eq!(table.read(), (0, [cache::MappedRegion::default(); exec::MAX_MAPPED_REGIONS]));
        let plan = crate::vm::mapping_plan(1 << 30, &[2 << 20, 4 << 20]);
        publish_disabled(&table, &plan);
        let (seq, entries) = table.read();
        assert_ne!(seq, 0);
        for (i, e) in entries.iter().enumerate() {
            let want = plan.aliases.get(i).map_or(cache::MappedRegion::default(), |&(alias, len)| cache::MappedRegion {
                base: 0,
                len,
                alias,
                enabled: 0,
            });
            assert_eq!(*e, want);
        }
    }

    /// The mapped regions' alias (`exec::MAPPED_VA`, the const assert's bound: up to `MAX_MAPPED_BYTES` in the 3-4 GiB
    /// hole's slots, below the firmware image's) in a backing with RAM above 3 GiB and the largest firmware image: no RAM
    /// or firmware alias entry lies in its slots before it is written, and writing it changes no other entry of any
    /// window's alias tables; each of its entries is an EL1 read/write, never executable block onto the region's IPA.
    #[test]
    fn alias_fits_the_hole_slots() {
        let path = std::env::temp_dir().join(format!("natemu-mapped-alias-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let ram = exec::LOW_RAM_END as usize + cache::BLOCK;
        let image = vec![0xcc; exec::MAX_FIRMWARE_BYTES as usize];
        let b = prepare_with_firmware(path.to_str().unwrap(), cache::CODE_BYTES, 2, ram, false, &image, shadow::POOL_MAX_PAGES, None, Arc::default()).unwrap();
        std::fs::remove_file(path).unwrap();
        let plan = crate::vm::mapping_plan(IPA + b.memory.1 as u64, &[exec::MAX_MAPPED_BYTES / 8; 8]);
        let tables = exec::RAM_TABLES_OFFSET..exec::RAM_TABLES_OFFSET + (exec::PRIVATE_GIBS - 1) * 4096;
        // The table word of private offset `at` (2 MiB blocks, one level-2 table per GiB after the first).
        let word = |at: usize| exec::RAM_TABLES_OFFSET + ((at >> 30) - 1) * 4096 + (at % (1 << 30)) / cache::BLOCK * 8;
        let slots: Vec<usize> = plan
            .aliases
            .iter()
            .flat_map(|&(va, len)| ((va - PRIVATE) as usize..(va - PRIVATE + len) as usize).step_by(cache::BLOCK))
            .collect();
        assert_eq!(slots.len() * cache::BLOCK, exec::MAX_MAPPED_BYTES as usize);
        let read = |window: usize, at: usize| u64::from_le_bytes(b.memory.read::<8>(window + at));
        let snapshot = |window: usize| -> Vec<u64> { tables.clone().step_by(8).map(|at| read(window, at)).collect() };
        let before: Vec<Vec<u64>> = (0..b.n).map(|v| snapshot(v * b.stride)).collect();
        let firmware = word((exec::GUEST_RAM_VA - PRIVATE + exec::FIRMWARE_END - exec::MAX_FIRMWARE_BYTES) as usize);
        for v in 0..b.n {
            let window = v * b.stride;
            assert_ne!(read(window, firmware), 0, "the firmware alias is there");
            assert_ne!(read(window, word((exec::GUEST_RAM_VA - PRIVATE + exec::HIGH_RAM_START) as usize)), 0, "high RAM");
            for &at in &slots {
                assert_eq!(read(window, word(at)), 0, "a RAM or firmware alias entry at {at:#x}");
                assert!(word(at) < firmware);
            }
        }
        b.map_mapped(&plan);
        let (pxn, uxn, ap) = (1u64 << 53, 1u64 << 54, 3u64 << 6);
        for v in 0..b.n {
            let window = v * b.stride;
            let mut expected = before[v].clone();
            for (k, &at) in slots.iter().enumerate() {
                let d = read(window, word(at));
                assert_eq!((d & 3, d & (pxn | uxn), d & ap), (1, pxn | uxn, 0), "{d:#x}");
                assert_eq!(d & 0x0000_ffff_ffe0_0000, plan.maps[0].0 + (k * cache::BLOCK) as u64);
                expected[(word(at) - tables.start) / 8] = d;
            }
            assert_eq!(snapshot(window), expected, "window {v}: only the region slots changed");
        }
    }

    /// Shadow-cost fix (docs/work/shadow-fault-cost.md): the resident computes a guest-RAM page's IPA as a constant
    /// plus its address (`Control::ram_ipa`). That holds because `prepare` maps the alias's low and high RAM spans
    /// IPA-linearly: every 2 MiB alias descriptor of `[0, min(R, 3 GiB))` and `[4 GiB, 4 GiB + R - 3 GiB)` is a block
    /// whose output is `IPA + ram_offset + off`, in every vCPU's window, with and without a firmware image.
    #[test]
    fn ram_alias_is_ipa_linear() {
        let path = std::env::temp_dir().join(format!("natemu-ram-ipa-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let image = vec![0xcc; 64 << 10];
        let word = |at: usize| exec::RAM_TABLES_OFFSET + ((at >> 30) - 1) * 4096 + (at % (1 << 30)) / cache::BLOCK * 8;
        for ram in [4 << 20, exec::LOW_RAM_END as usize, exec::LOW_RAM_END as usize + (4 << 20)] {
            for firmware in [&[][..], &image[..]] {
                let b = prepare_with_firmware(path.to_str().unwrap(), cache::CODE_BYTES, 2, ram, false, firmware, shadow::POOL_MAX_PAGES, None, Arc::default())
                    .unwrap();
                let ram_offset = b.ram.range(0, 1).unwrap() as usize - b.memory.0 as usize;
                let low = 0..ram.min(exec::LOW_RAM_END as usize);
                let high = exec::HIGH_RAM_START as usize..exec::HIGH_RAM_START as usize + ram.saturating_sub(exec::LOW_RAM_END as usize);
                let mut blocks = 0;
                for v in 0..b.n {
                    let window = v * b.stride;
                    for off in low.clone().step_by(cache::BLOCK).chain(high.clone().step_by(cache::BLOCK)) {
                        let alias = (exec::GUEST_RAM_VA - PRIVATE) as usize + off;
                        let d = u64::from_le_bytes(b.memory.read::<8>(window + word(alias)));
                        assert_eq!(d & 3, 1, "R {ram:#x}, firmware {}: a block descriptor at {off:#x}", firmware.len());
                        assert_eq!(
                            d & 0x0000_ffff_ffe0_0000,
                            crate::IPA + (ram_offset + off) as u64,
                            "R {ram:#x}, firmware {}: the alias of {off:#x} in window {v}",
                            firmware.len()
                        );
                        blocks += 1;
                    }
                }
                assert_eq!(blocks, b.n * (low.len() + high.len()) / cache::BLOCK);
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    /// The legacy ROM page (SMBIOS's entry point at F0000H) in a prepared backing: the bytes land in the hole's backing,
    /// where the resident's alias of guest-physical F0000H (the address its read-only shadows take, `mmio::rom`) reads
    /// them back through the window's own block descriptor, while the host's guest RAM still leaves the hole out; every
    /// vCPU's `Control::legacy_rom` names the page. Refused outside the hole, twice, or with a firmware image.
    #[test]
    fn legacy_rom_reads_back_through_the_resident_alias() {
        let path = std::env::temp_dir().join(format!("natemu-legacy-rom-{}.elf", std::process::id()));
        std::fs::write(&path, crate::memory::tests::resident_elf(&[(crate::PRIVATE, 4)])).unwrap();
        let resident = path.to_str().unwrap();
        let entry: Vec<u8> = (0..24u8).map(|k| k.wrapping_mul(37) ^ 0x5f).collect();
        for (n, pool) in [(1, false), (2, true)] {
            let b = prepare_with_pool(resident, cache::CODE_BYTES, n, 4 << 20, pool).unwrap();
            for v in 0..n {
                let c: cache::Control = b.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                assert_eq!(c.legacy_rom, (0, 0), "none until written");
            }
            b.write_legacy_rom(0xf_0000, &entry);
            for v in 0..n {
                let window = v * b.stride;
                let c: cache::Control = b.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                assert_eq!(c.legacy_rom, (0xf_0000, 0xf_1000));
                // The alias address the resident shadows for gpa F0000H: GUEST_RAM_VA + F0000H, in the window's third GiB
                // (its level-2 table, `RAM_TABLES_OFFSET` + 4096), block 0. Its output address is the backing's IPA.
                let alias = (exec::GUEST_RAM_VA - PRIVATE) as usize + 0xf_0000;
                let table = exec::RAM_TABLES_OFFSET + ((alias >> 30) - 1) * 4096;
                let d = u64::from_le_bytes(b.memory.read::<8>(window + table + (alias % (1 << 30)) / cache::BLOCK * 8));
                assert_eq!(d & 3, 1, "a block descriptor");
                let at = (d & 0x0000_ffff_ffe0_0000) - crate::IPA + (alias % cache::BLOCK) as u64;
                assert_eq!(b.memory.read::<24>(at as usize).to_vec(), entry);
                assert_eq!(b.memory.read::<8>(at as usize + 24), [0; 8], "the rest of the page is zero");
            }
            // The host's guest RAM (loaders, devices) cannot reach the hole; nor can the readable view.
            assert_eq!((b.ram.range(0xf_0000, 1), b.readable.range(0xf_0000, 1)), (None, None));
            let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.write_legacy_rom(0xf_0000, &entry)));
            assert!(again.is_err(), "a second range");
        }
        let b = prepare_with_pool(resident, cache::CODE_BYTES, 1, 4 << 20, false).unwrap();
        for (gpa, len) in [(0x9_f000, 0x2000), (0xf_f000, 0x1001), (0x10_0000, 1), (0xf_0000, 0)] {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.write_legacy_rom(gpa, &vec![1; len])));
            assert!(r.is_err(), "{gpa:#x}+{len:#x}");
        }
        let fw = prepare_with_firmware(resident, cache::CODE_BYTES, 1, 4 << 20, false, &[0xcc; 4096], shadow::POOL_MAX_PAGES, None, Arc::default()).unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fw.write_legacy_rom(0xf_0000, &entry))).is_err());
        std::fs::remove_file(path).unwrap();
    }

    /// Diagnostic (not a gate): how often the resident's placement re-check ([`natemu_abi::execution::relocate_code`]) refuses a
    /// pool entry, by reason and by how far the RIP moves, over the blocks of a real x86-64 program. Needs `FEXC` and `SURVEY_ELF`
    /// (a static x86-64 ELF, e.g. busybox); `SURVEY_BLOCKS` blocks (default 20000):
    /// `FEXC=... SURVEY_ELF=... cargo test -p natemu --release pool_relocation_survey -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn pool_relocation_survey() {
        use natemu_abi::execution::{LinkPoint, MAX_LINK_POINTS, link_point, pack_reloc, refusal, relocate_code};
        let (Some(fexc), Some(elf)) = (std::env::var_os("FEXC"), std::env::var_os("SURVEY_ELF")) else {
            return;
        };
        let data = std::fs::read(elf).unwrap();
        let u = |at: usize, n: usize| u64::from_le_bytes({
            let mut b = [0; 8];
            b[..n].copy_from_slice(&data[at..at + n]);
            b
        });
        // The executable PT_LOAD.
        let (phoff, phnum) = (u(32, 8) as usize, u(56, 2) as usize);
        let mut text = &data[..0];
        for i in 0..phnum {
            let h = phoff + 56 * i;
            if u(h, 4) == 1 && u(h + 4, 4) & 1 != 0 {
                let (off, sz) = (u(h + 8, 8) as usize, u(h + 32, 8) as usize);
                if sz > text.len() {
                    text = &data[off..off + sz];
                }
            }
        }
        let blocks: usize = std::env::var("SURVEY_BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(20000);
        let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        c.cpl3 = true;
        // Moves: [same RIP, +1 page, a library-like base, a PIE-like base]; per refusal kind and the reply checks.
        let moves = |from: u64| [from, from + 0x1000, 0x7f12_3440_0000 + (from & 0xf_ffff), 0x5555_5555_4000 + (from & 0xfff) + (from & 0xf_f000)];
        let names = ["same", "+1 page", "lib base", "PIE base"];
        let mut refused = [[0u64; 6]; 4]; // by `refusal::*` (1 place, 2 literal, 3 move, 4 link); [5] the total
        let (mut seen, mut templates, mut reply_bad, mut no_move_link) = (0u64, 0u64, 0u64, 0u64);
        // (The program's text is compiled at a high base, as a PIE or a library runs: below 4 GiB FEX's RIP moves are the 32-bit
        // form, which relocation refuses.)
        let base = std::env::var("SURVEY_BASE").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok()).unwrap_or(0x7f12_3440_0000);
        let (vaddr, end) = (base, base + text.len() as u64);
        let mut rip = vaddr;
        while seen < blocks as u64 && rip + 16 < end {
            let at = (rip - vaddr) as usize;
            let bytes = &text[at..text.len().min(at + 8192)];
            let code = match c.compile(bytes, rip, false, &mut ()) {
                Ok(Code::Block(b)) => b,
                Ok(Code::System(s)) => {
                    rip += u64::from(s.length.max(1));
                    continue;
                }
                _ => {
                    rip += 1;
                    continue;
                }
            };
            seen += 1;
            let next = rip + u64::from(code.guest_bytes);
            let last = rip.wrapping_add(u64::from(code.guest_bytes).max(1) - 1) >> 12;
            let template = !c.halved
                && code.end_reason != natemu_abi::code_object::end_reason::UNSUPPORTED_FORM
                && c.read < bytes.len()
                && rip.wrapping_add(c.read.max(1) as u64 - 1) >> 12 <= last;
            if template {
                templates += 1;
                let o = &code.object;
                let h: natemu_abi::code_object::Header = crate::relocation::read(o, 0).unwrap();
                let code_bytes = &o[h.code_offset as usize..][..h.code_size as usize];
                let mut relocs = vec![];
                let mut packable = h.relocs_count <= cache::MAX_RELOCS;
                for i in 0..h.relocs_count as usize {
                    let r: natemu_abi::code_object::Reloc = crate::relocation::read(o, h.relocs_offset as usize + 16 * i).unwrap();
                    match pack_reloc(&r, h.code_size) {
                        Some(p) => relocs.extend(p),
                        None => packable = false,
                    }
                }
                relocs.sort();
                let mut links0 = [LinkPoint::NONE; MAX_LINK_POINTS];
                links0[..code.links.len()].copy_from_slice(&code.links);
                let word = |at: u64| u32::from_le_bytes(code_bytes[at as usize..at as usize + 4].try_into().unwrap());
                // The resident's reply checks on the entry as published.
                if code.links.iter().any(|p| !link_point(word, h.code_size, p, false))
                    || code.dispatch_exit.is_some_and(|d| word(u64::from(d)) != natemu_abi::execution::DISPATCH_PLACEHOLDER)
                {
                    reply_bad += 1;
                }
                // Every link point has a move relocation at its offset (relocate_code requires it).
                if code.links.iter().any(|p| !relocs.iter().any(|&r| r & natemu_abi::execution::RELOC_MOVE != 0 && (r >> 6) * 4 == p.offset)) {
                    no_move_link += 1;
                }
                if packable {
                    for (m, to) in moves(rip).into_iter().enumerate() {
                        let mut code2 = code_bytes.to_vec();
                        let mut links = links0;
                        refused[m][5] += 1;
                        if let Err(k) = relocate_code(&mut code2, &relocs, &mut links, rip, to, code.guest_bytes) {
                            refused[m][k.min(4)] += 1;
                        }
                    }
                }
            }
            rip = next.max(rip + 1);
        }
        eprintln!("{seen} blocks, {templates} templates, {reply_bad} fail the reply checks as published, {no_move_link} with a link point lacking a move relocation");
        for (m, r) in refused.iter().enumerate() {
            eprintln!(
                "{:9}: of {} relocated: place {} literal {} move {} link {}",
                names[m], r[5], r[refusal::PLACE], r[refusal::LITERAL], r[refusal::MOVE], r[refusal::LINK]
            );
        }
    }

    /// Diagnostic (not a gate): of the blocks of a real i386 program compiled as 32-bit user code where a library runs,
    /// how many templates the resident would share position-independent ([`natemu_abi::pic::eligible`] of 32-bit code;
    /// its refusals by kind; `share`'s other refusal, the x87 run test), and fexc's code bytes. Needs `FEXC` and
    /// `SURVEY_ELF` (an i386 ELF, e.g. the i386 campaign image's libc.so.6); `SURVEY_BLOCKS` blocks (default 20000) from
    /// `SURVEY_BASE` (default 0xf7c00000) on; with `debug.translation.record_requests` set its requests are a replay stream
    /// (tools/fexc/replay.py --stream, --old32):
    /// `FEXC=... SURVEY_ELF=... cargo test -p natemu --release pic32_survey -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn pic32_survey() {
        use natemu_abi::execution::{LinkPoint, MAX_LINK_POINTS, pack_reloc, run_test_end};
        use natemu_abi::pic::{self, refusal};
        let (Some(fexc), Some(elf)) = (std::env::var_os("FEXC"), std::env::var_os("SURVEY_ELF")) else {
            return;
        };
        let data = std::fs::read(elf).unwrap();
        let u = |at: usize, n: usize| u64::from_le_bytes({
            let mut b = [0; 8];
            b[..n].copy_from_slice(&data[at..at + n]);
            b
        });
        assert_eq!((&data[..4], data[4], u(18, 2)), (&b"\x7fELF"[..], 1, 3), "an i386 ELF");
        // The largest executable PT_LOAD (ELF32 program headers: 32 bytes each).
        let (phoff, phnum) = (u(28, 4) as usize, u(44, 2) as usize);
        let (mut text, mut vaddr) = (&data[..0], 0u64);
        for i in 0..phnum {
            let h = phoff + 32 * i;
            if u(h, 4) == 1 && u(h + 24, 4) & 1 != 0 && u(h + 16, 4) as usize > text.len() {
                let (off, va, sz) = (u(h + 4, 4) as usize, u(h + 8, 4), u(h + 16, 4) as usize);
                (text, vaddr) = (&data[off..off + sz], va);
            }
        }
        let blocks: u64 = std::env::var("SURVEY_BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(20000);
        let base = std::env::var("SURVEY_BASE").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok()).unwrap_or(0xf7c0_0000);
        let mut c = Compiler::with_features(std::path::Path::new(&fexc), u64::MAX, None);
        (c.cpl3, c.bits32) = (true, true);
        let (start, end) = (base + vaddr, base + vaddr + text.len() as u64);
        assert!(end >> 32 == 0, "the text ends at {end:#x}");
        let (mut rip, mut seen, mut refused_blocks, mut templates, mut packed, mut run_tested) = (start, 0u64, 0u64, 0u64, 0u64, 0u64);
        let (mut code_bytes, mut moves, mut eligible) = (0u64, 0u64, [0u64; 8]);
        while seen < blocks && rip + 16 < end {
            let at = (rip - start) as usize;
            let bytes = &text[at..text.len().min(at + 8192)];
            let code = match c.compile(bytes, rip, false, &mut ()) {
                Ok(Code::Block(b)) => b,
                Ok(Code::System(s)) => {
                    rip += u64::from(s.length.max(1));
                    continue;
                }
                Err(e) => {
                    refused_blocks += 1;
                    if refused_blocks <= 5 {
                        eprintln!("{rip:#x}: {e}");
                    }
                    rip += 1;
                    continue;
                }
                _ => {
                    rip += 1;
                    continue;
                }
            };
            seen += 1;
            let h: natemu_abi::code_object::Header = crate::relocation::read(&code.object, 0).unwrap();
            let body = &code.object[h.code_offset as usize..][..h.code_size as usize];
            code_bytes += u64::from(h.code_size);
            let next = rip + u64::from(code.guest_bytes);
            let last = rip.wrapping_add(u64::from(code.guest_bytes).max(1) - 1) >> 12;
            let template = !c.halved
                && !c.guess_read
                && code.end_reason != natemu_abi::code_object::end_reason::UNSUPPORTED_FORM
                && c.read < bytes.len()
                && rip.wrapping_add(c.read.max(1) as u64 - 1) >> 12 <= last;
            let mut relocs = vec![];
            let mut packable = h.relocs_count <= cache::MAX_RELOCS && code.links.len() <= MAX_LINK_POINTS;
            for i in 0..h.relocs_count as usize {
                let r: natemu_abi::code_object::Reloc = crate::relocation::read(&code.object, h.relocs_offset as usize + 16 * i).unwrap();
                moves += u64::from(r.kind == natemu_abi::code_object::RELOC_GUEST_RIP_MOVE);
                match pack_reloc(&r, h.code_size) {
                    Some(p) => relocs.extend(p),
                    None => packable = false,
                }
            }
            relocs.sort();
            if template {
                templates += 1;
            }
            if template && packable {
                packed += 1;
                let word = |o: u64| u32::from_le_bytes(body[o as usize..o as usize + 4].try_into().unwrap());
                let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
                links[..code.links.len()].copy_from_slice(&code.links);
                if run_test_end(word, u64::from(h.code_size)).is_some() {
                    run_tested += 1;
                } else {
                    let k = pic::eligible(body, &relocs, &links, rip, true).err().unwrap_or(0);
                    eligible[k] += 1;
                }
            }
            rip = next.max(rip + 1);
        }
        eprintln!(
            "{seen} blocks ({refused_blocks} refused), {code_bytes} code bytes, {moves} guest-RIP moves; {templates} templates, {packed} with \
             their relocations packed: {} shareable, {run_tested} with the x87 run test, refused {} for a move ({} out of reach, {} one word)",
            eligible[0], eligible[refusal::MOVE], eligible[refusal::REACH], eligible[refusal::ONE_WORD]
        );
    }

    /// The bytes come only from the pages the resident walked: RIP's page to its end (more may follow until the next
    /// page is walked or its walk failed), on through the next page, never past the limit; a failed walk of RIP's page
    /// is the fetch fault stop.
    #[test]
    fn fetched_bytes_follow_the_resident_walk() {
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram =
            unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        assert!(ram.copy_in(0x5ff0, &[0xaa; 16]) && ram.copy_in(0x9000, &[0xbb; 16]));
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: crate::debug::Settings::defaults(),
        };
        let mut s = State::new(
            0,
            Cpu {
                gpr: [0; 16],
                rip: 0x1ff0,
                rflags: 2,
                cr0: 0,
                cr3: 0,
                cr4: 0,
                efer: 0,
                cpl: 3,
                cr2: 0,
                cr8: 0,
                dr: exec::DR_RESET,
                seg: exec::flat_segments(3),
                ldtr: exec::LDTR_RESET,
                tr: exec::TR_RESET,
                gdtr: exec::TABLE_RESET,
                idtr: exec::TABLE_RESET,
                mov_ss: 0,
                xmm: [[0; 2]; 16],
                mxcsr: exec::MXCSR_RESET,
                fcw: exec::FCW_INIT,
                xcr0: 1,
                no_afp: 0,
                accurate_fp: 0,
                stack_traps: 0,
            },
        );
        s.fetch = [0x5000, u64::MAX];
        let f = fetched(area, &s, None).unwrap().unwrap();
        assert_eq!(
            (f.bytes, f.more, f.next_fault),
            (vec![0xaa; 16], true, None)
        );
        let f = fetched(area, &s, Some(0x1ff8)).unwrap().unwrap();
        assert_eq!((f.bytes.len(), f.more), (8, false));
        s.fetch_fault = exec::fetch::encode(Fault::Page {
            address: 0x2000,
            error: 0x15,
        });
        let f = fetched(area, &s, None).unwrap().unwrap();
        assert_eq!(
            (f.more, f.next_fault),
            (
                false,
                Some(Fault::Page {
                    address: 0x2000,
                    error: 0x15
                })
            )
        );
        (s.fetch, s.fetch_fault) = ([0x5000, 0x9000], [exec::fetch::NONE; 3]);
        let f = fetched(area, &s, Some(0x2004)).unwrap().unwrap();
        assert_eq!(
            (&f.bytes[14..], f.more),
            (&[0xaa, 0xaa, 0xbb, 0xbb, 0xbb, 0xbb][..], false)
        );
        // A limit exactly at the next page's first byte: nothing of that page, walked or not, and it is not asked for.
        let f = fetched(area, &s, Some(0x2000)).unwrap().unwrap();
        assert_eq!((f.bytes, f.more, f.cut), (vec![0xaa; 16], false, true));
        s.fetch = [0x5000, u64::MAX];
        let f = fetched(area, &s, Some(0x2000)).unwrap().unwrap();
        assert_eq!((f.bytes.len(), f.more, f.cut), (16, false, true));
        // Past the page: not a cut.
        let f = fetched(area, &s, Some(0x2001)).unwrap().unwrap();
        assert_eq!((f.bytes.len(), f.more, f.cut), (16, true, false));
        (s.fetch, s.fetch_fault) = ([u64::MAX; 2], exec::fetch::encode(Fault::Noncanonical));
        assert!(matches!(
            fetched(area, &s, None),
            Ok(Err(Stop::FetchFault(Fault::Noncanonical)))
        ));
        // The word copy (perf chunk 7) equals the byte copy at every alignment and length around a word, and refuses past RAM.
        let pattern: Vec<u8> = (0..64).map(|i| i as u8 ^ 0x5a).collect();
        assert!(ram.copy_in(0x7000, &pattern));
        for (at, n) in (0..9).flat_map(|a| (0..26).map(move |n| (a, n))) {
            let (mut words, mut bytes) = (vec![1], vec![0; n]);
            assert!(
                copy_out(&ram, 0x7000 + at, n as u64, &mut words)
                    && ram.copy_out(0x7000 + at, &mut bytes)
            );
            assert_eq!(words[1..], bytes[..]);
        }
        assert!(!copy_out(&ram, (2 << 20) - 4, 8, &mut vec![]));
        // Exact end-of-RAM edge reads (0-byte, 1..=8-byte suffix at RAM end).
        for n in 0..=8u64 {
            let mut w = Vec::new();
            assert!(copy_out(&ram, (2 << 20) - n, n, &mut w) && w.len() == n as usize);
        }
        // Non-8-byte-multiple GuestRam (13 bytes): exercises aligned u64 (0..8), aligned u32 fallback (8..12),
        // and single-byte end-of-RAM fallback (12..13) across every sub-range.
        let mut backing = [0u64; 3];
        let small = unsafe { GuestRam::new(0, 13, backing.as_mut_ptr() as u64) };
        let small_pat: Vec<u8> = (0..13u8).map(|i| i.wrapping_mul(17) ^ 0x3c).collect();
        assert!(small.copy_in(0, &small_pat));
        for at in 0..=13u64 {
            for len in 0..=(13 - at) {
                let mut got = Vec::new();
                assert!(copy_out(&small, at, len, &mut got));
                assert_eq!(&got[..], &small_pat[at as usize..(at + len) as usize]);
            }
        }
        assert!(!copy_out(&small, 12, 2, &mut vec![]));
        assert!(!copy_out(&small, 13, 1, &mut vec![]));
    }

    #[test]
    fn copy_out_never_tears_aligned_words_under_concurrent_writes() {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

        let memory = Memory::with_size(2 << 20).unwrap();
        let ram = unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64) };
        // Exercise an unaligned-to-8 prefix (`gpa = 0x7004`, 4 mod 8 — exact alignment of cross-modifying `xchgl`)
        // followed immediately by an 8-byte aligned word (`gpa = 0x7008`).
        let a32: u32 = 0x0102_0304;
        let b32: u32 = 0xfefd_fcfb;
        let a64: u64 = 0x1122_3344_5566_7788;
        let b64: u64 = 0xeedd_ccbb_aa99_8877;
        assert!(ram.copy_in(0x7004, &a32.to_ne_bytes()));
        assert!(ram.copy_in(0x7008, &a64.to_ne_bytes()));

        let p32 = ram.range(0x7004, 4).unwrap() as usize;
        let p64 = ram.range(0x7008, 8).unwrap() as usize;
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                // SAFETY: `p32` and `p64` point into live, naturally aligned guest RAM for the scope's duration.
                let w32 = unsafe { &*(p32 as *const AtomicU32) };
                let w64 = unsafe { &*(p64 as *const AtomicU64) };
                let mut flip = false;
                while !stop.load(Relaxed) {
                    flip = !flip;
                    w32.store(if flip { b32 } else { a32 }, Relaxed);
                    w64.store(if flip { b64 } else { a64 }, Relaxed);
                }
            });
            let mut buf = Vec::with_capacity(16);
            for _ in 0..200_000 {
                // 12 bytes starting at 4 mod 8: 4-byte unaligned-to-8 prefix + 8-byte aligned word.
                buf.clear();
                assert!(copy_out(&ram, 0x7004, 12, &mut buf));
                let got32 = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
                let got64 = u64::from_ne_bytes(buf[4..12].try_into().unwrap());
                assert!(got32 == a32 || got32 == b32, "torn u32 at 4 mod 8: {got32:#010x}");
                assert!(got64 == a64 || got64 == b64, "torn u64 at 0 mod 8: {got64:#018x}");
                // Sub-word 3-byte read inside the 4 mod 8 word (`0x7005..0x7008`).
                buf.clear();
                assert!(copy_out(&ram, 0x7005, 3, &mut buf));
                assert!(
                    buf[..] == a32.to_ne_bytes()[1..4] || buf[..] == b32.to_ne_bytes()[1..4],
                    "torn sub-word at 5 mod 8: {:02x?}",
                    buf
                );
            }
            stop.store(true, Relaxed);
            writer.join().unwrap();
        });
    }

    #[test]
    fn host_writes_to_guest_ram_flush_every_vcpu() {
        let memory = Memory::with_size(exec::BACKING_BYTES).unwrap();
        guest_ram_written(&memory);
        assert!(
            (0..cache::MAX_VCPUS)
                .all(|v| record_word(&memory, v, None).load(SeqCst) & cache::FLUSH != 0)
        );
    }

    #[test]
    fn fexc_report_is_read_from_json() {
        let end = |json: &str| serde_json::from_str::<super::FexcReport>(json).map(|r| r.guest.end);
        let plain = end(r#"{"guest":{"detail":{"reason":"no"},"end":{"rip":"0x10","reason":"system_instruction","detail":"hlt"}}}"#).unwrap();
        assert_eq!(plain.reason, "system_instruction");
        assert!(
            plain.cut_gated.is_none() && plain.cut_ud.is_none() && plain.system_cut(0x10).is_none()
        );
        assert!(end("{}").is_err() && end(r#"{"guest":{"end":{}}}"#).is_err());
        let cut = end(r#"{"guest":{"end":{"rip":"0x10","reason":"system_instruction","detail":"x","cut_opcode_map":1,"cut_opcode":34}}}"#).unwrap();
        assert_eq!(
            (cut.system_cut(0x10), cut.system_cut(0x11)),
            (Some((1, 0x22)), None)
        );
        // As before: a present key counts even when null; an odd opcode only drops the cut.
        let odd = end(r#"{"guest":{"end":{"rip":"0x10","reason":"r","cut_ud":null,"cut_gated":null,"cut_opcode_map":1,"cut_opcode":300}}}"#).unwrap();
        assert!(
            odd.cut_ud.is_some()
                && odd
                    .cut_gated
                    .as_ref()
                    .is_some_and(|v| v.as_str() != Some("mmx"))
        );
        assert_eq!(odd.system_cut(0x10), None);
    }

    #[test]
    fn checked_slot_valid_names_only_the_contexts_slot() {
        let mut slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
        slot_contexts[1] = 3;
        slot_contexts[2] = 7;
        let svc = cache::HEAD_BYTES as u64 + 12;
        let slot1 = (cache::DISPATCH + cache::DISPATCH_SLOT_BYTES) as u64;
        let slot2 = (cache::DISPATCH + 2 * cache::DISPATCH_SLOT_BYTES) as u64;
        assert!(cache::checked_slot_valid(svc, slot1, &slot_contexts, 3));
        assert!(!cache::checked_slot_valid(svc, slot1, &slot_contexts, 7));
        assert!(!cache::checked_slot_valid(svc, slot2, &slot_contexts, 3));
        assert!(!cache::checked_slot_valid(svc, slot1 + 4, &slot_contexts, 3));
        assert!(!cache::checked_slot_valid(
            svc,
            cache::BLOCK as u64 + slot1,
            &slot_contexts,
            3
        ));

    }

    #[test]
    fn s3_leaves_share_non_poisoning_and_table_collision_chain() {
        use super::runtime_cache_s1::{
            Mapped, find_executable, leaves, share_target_global_eligible,
        };
        use natemu_abi::shared::Table;
        use std::sync::atomic::AtomicU64;

        // 1. Production `leaves`: masks WALK_GLOBAL by CR4_PGE and ORs WALK_LARGE.
        let wg = cache::WALK_GLOBAL;
        let wl = cache::WALK_LARGE;
        assert_eq!(leaves(0, [wg, wg]), 0);
        assert_eq!(leaves(exec::CR4_PGE, [wg, wg]), wg);
        assert_eq!(leaves(exec::CR4_PGE, [wg, 0]), 0);
        assert_eq!(leaves(0, [wg | wl, 0]), wl);
        assert_eq!(leaves(exec::CR4_PGE, [wg, wg | wl]), wg | wl);

        // 2. Production `share_target_global_eligible`: refuses global target without poisoning Block::flags.
        let b = test_block(0x1000, 0x2000, u64::MAX, 3, cache::RELOCATABLE, [1, 0], cache::BLOCK_READY);
        assert!(!share_target_global_eligible(true));
        assert!(share_target_global_eligible(false));
        assert_eq!(b.flags & cache::UNSHAREABLE, 0);

        // 3. shared::Table collision chain survives killed/stale-PAGE_GENS neighbor.
        let slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        let table = Table { slots: &slots, epoch: 1, window: 64 };
        let gpa_a = 0x2000u64;
        let rip_a = 0x1000u64;
        let h_a = natemu_abi::fkeys::hash_at(gpa_a, rip_a, 3);
        let mut gpa_b = 0x3000u64;
        let rip_b = 0x2000u64;
        while (natemu_abi::fkeys::hash_at(gpa_b, rip_b, 3) & 63) != (h_a & 63) {
            gpa_b += 0x1000;
        }
        let h_b = natemu_abi::fkeys::hash_at(gpa_b, rip_b, 3);
        let gens: Vec<AtomicU32> = (0..256).map(|_| AtomicU32::new(1)).collect();
        let blocks = [
            test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0),
            test_block(rip_a, gpa_a, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY),
            test_block(rip_b, gpa_b, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY),
        ];
        assert!(matches!(
            table.publish(h_a, 1, |_| natemu_abi::shared::Probe::Other),
            natemu_abi::shared::Published::Here
        ));
        assert!(matches!(
            table.publish(h_b, 2, |_| natemu_abi::shared::Probe::Other),
            natemu_abi::shared::Published::Here
        ));
        gens[(gpa_a >> 12) as usize].store(2, core::sync::atomic::Ordering::SeqCst);
        let found = find_executable(
            &table,
            |id| &blocks[id as usize],
            rip_b,
            gpa_b,
            3,
            &gens,
            &|| 0,
            &mut |_| Mapped::Yes(0),
        );
        assert_eq!(found, Ok((Some((2, 0)), false)), "live neighbor must remain findable past stale PAGE_GENS entry");
        let post_mut = find_executable(
            &table,
            |id| &blocks[id as usize],
            rip_b,
            gpa_b,
            3,
            &gens,
            &|| 0,
            &mut |_| {
                gens[(gpa_b >> 12) as usize].store(2, core::sync::atomic::Ordering::SeqCst);
                Mapped::Yes(0)
            },
        );
        assert_eq!(post_mut, Ok((None, false)), "post-walk PAGE_GENS mutation inside mapped must reject neighbor");
    }

    #[test]
    fn host_flush_uses_the_store_barrier() {
        let path = std::env::temp_dir().join(format!("natemu-test-resident-{}.elf", std::process::id()));
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let mut elf = vec![0u8; 120];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&183u16.to_le_bytes());
        elf[24..32].copy_from_slice(&PRIVATE.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());
        elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        elf[80..88].copy_from_slice(&PRIVATE.to_le_bytes());
        elf[88..96].copy_from_slice(&PRIVATE.to_le_bytes());
        elf[96..104].copy_from_slice(&120u64.to_le_bytes());
        elf[104..112].copy_from_slice(&120u64.to_le_bytes());
        std::fs::write(&path, &elf).unwrap();
        let _cleanup = Remove(path.clone());
        let resident = path.to_str().unwrap();
        let ram = cache::BLOCK;
        // `host_flush` advances `Header::request` and `Header::released` without setting `Record[v].FLUSH`, while keeping
        // `Header::away = [1; MAX_VCPUS]`.
        let with_store = prepare_at_alias_with_answer_mb(
            resident,
            cache::CODE_BYTES,
            2,
            ram,
            exec::GUEST_STATE_SLOT.start,
            false,
            &[],
            shadow::POOL_MAX_PAGES,
            Some(16),
            None,
            Arc::default(),
        )
        .unwrap();
        let store_layout = with_store.store;
        let hdr_off = with_store.store_header_offset();
        let hdr0: cache::store::Header = with_store.memory.read_record(hdr_off);
        assert_eq!(hdr0.epoch, 1);
        assert_eq!(hdr0.code_limit, store_layout.code_bytes());
        assert_eq!(hdr0.record_limit, store_layout.records_bytes());
        assert_eq!(hdr0.l2_slots, store_layout.l2_bytes() / 8);
        assert_eq!(hdr0.l2_limit, hdr0.l2_slots / 2);
        assert_eq!(hdr0.l2_window, hdr0.l2_slots);
        assert_eq!(hdr0.region_chunk_cap, cache::store::CHUNKS_PER_REGION);
        let (req0, rel0, ack0, away0) = with_store.store_barrier_snapshot();
        assert_eq!((req0, rel0), (0, 0));
        assert_eq!(ack0, [0; cache::MAX_VCPUS]);
        assert_eq!(away0, [1; cache::MAX_VCPUS]);
        with_store.host_flush();
        let (req1, rel1, _, _) = with_store.store_barrier_snapshot();
        assert_eq!((req1, rel1), (1, 1));
        let hdr1: cache::store::Header = with_store.memory.read_record(hdr_off);
        assert_eq!(hdr1.epoch, 2);
        for v in 0..2 {
            assert_eq!(record_word(&with_store.memory, v, None).load(SeqCst) & cache::FLUSH, 0);
        }
        // S4a `u64::MAX -> 1` epoch wrap clears L2, ChunkTable epochs/counts, and GEN_ROLLED page generations.
        memory_u64(&with_store.memory, hdr_off + std::mem::offset_of!(cache::store::Header, epoch))
            .store(u64::MAX, SeqCst);
        memory_u64(&with_store.memory, hdr_off + std::mem::offset_of!(cache::store::Header, gen_wrapped))
            .store(1, SeqCst);
        memory_u64(&with_store.memory, hdr_off + store_layout.l2_offset() as usize)
            .store(0xdead_beef, SeqCst);
        let gen0_off = hdr_off + store_layout.generations_offset() as usize;
        with_store.memory.write_record(gen0_off, cache::store::GEN_ROLLED);
        let ct0_off = with_store.store_offset
            + store_layout.records_at() as usize
            + store_layout.chunks_offset() as usize;
        with_store.memory.write_record(
            ct0_off + std::mem::offset_of!(cache::store::ChunkTable, epoch),
            u64::MAX,
        );
        with_store.memory.write_record(
            ct0_off + std::mem::offset_of!(cache::store::ChunkTable, count),
            7u32,
        );
        with_store.host_flush();
        let hdr2: cache::store::Header = with_store.memory.read_record(hdr_off);
        assert_eq!((hdr2.epoch, hdr2.gen_wrapped, hdr2.code_fill, hdr2.record_fill, hdr2.l2_live), (1, 0, 0, 0, 0));
        assert_eq!(with_store.memory.read_record::<u64>(hdr_off + store_layout.l2_offset() as usize), 0);
        assert_eq!(with_store.memory.read_record::<u32>(gen0_off), 0);
        let ct0_after: cache::store::ChunkTable = with_store.memory.read_record(ct0_off);
        assert_eq!((ct0_after.epoch, ct0_after.count), (0, 0));

        // `host_flush` clears `PromotionStore::{bytes, claims, samples}` while keeping `claim_seq` monotonic.
        let promo_off = hdr_off + cache::store::PROMOTION_OFFSET as usize;
        with_store
            .memory
            .write_record(promo_off + std::mem::offset_of!(cache::store::PromotionStore, bytes), 4096u64);
        with_store
            .memory
            .write_record(promo_off + std::mem::offset_of!(cache::store::PromotionStore, claim_seq), 77u64);
        let claims_off = promo_off + std::mem::offset_of!(cache::store::PromotionStore, claims);
        for i in [0usize, 1, cache::store::PROMO_CLAIMS - 1] {
            with_store.memory.write_record(claims_off + i * 8, 0x1000u64 + i as u64);
        }
        let samples_off = promo_off + std::mem::offset_of!(cache::store::PromotionStore, samples);
        for i in [0usize, 5, cache::store::PROMO_SAMPLES - 1] {
            with_store.memory.write_record(
                samples_off + i * size_of::<cache::store::PromotionSample>(),
                cache::store::PromotionSample { epoch: 1, packed: 0xdead_beef_0000_0001 },
            );
        }
        let hot_locks_off =
            promo_off + std::mem::offset_of!(cache::store::PromotionStore, hot_page_set_locks);
        for i in [0usize, cache::store::HOT_PAGE_SET_LOCK_WORDS - 1] {
            with_store.memory.write_record(hot_locks_off + i * 8, u64::MAX);
        }
        let hot_off = promo_off + std::mem::offset_of!(cache::store::PromotionStore, hot_pages);
        for i in [0usize, 7, cache::store::HOT_PAGES - 1] {
            with_store.memory.write_record(
                hot_off + i * size_of::<cache::store::HotPageEntry>(),
                cache::store::HotPageEntry {
                    seq: 4,
                    epoch: 1,
                    frame: 0x10_0000,
                    meta: cache::store::hot_page_pack(3, cache::store::HOT_PAGE_STATE_PROMOTED, 5, 2),
                },
            );
        }
        with_store.host_flush();
        let bytes_after: u64 = with_store
            .memory
            .read_record(promo_off + std::mem::offset_of!(cache::store::PromotionStore, bytes));
        let claim_seq_after: u64 = with_store
            .memory
            .read_record(promo_off + std::mem::offset_of!(cache::store::PromotionStore, claim_seq));
        assert_eq!(bytes_after, 0);
        assert_eq!(claim_seq_after, 77, "claim_seq must stay monotonic across host_flush");
        for i in 0..cache::store::PROMO_CLAIMS {
            let c: u64 = with_store.memory.read_record(claims_off + i * 8);
            assert_eq!(c, 0);
        }
        for i in 0..cache::store::PROMO_SAMPLES {
            let s: cache::store::PromotionSample = with_store
                .memory
                .read_record(samples_off + i * size_of::<cache::store::PromotionSample>());
            assert_eq!((s.epoch, s.packed), (0, 0));
        }
        for i in 0..cache::store::HOT_PAGE_SET_LOCK_WORDS {
            let lock_w: u64 = with_store.memory.read_record(hot_locks_off + i * 8);
            assert_eq!(lock_w, 0);
        }
        for i in 0..cache::store::HOT_PAGES {
            let h: cache::store::HotPageEntry = with_store
                .memory
                .read_record(hot_off + i * size_of::<cache::store::HotPageEntry>());
            assert_eq!((h.seq, h.epoch, h.frame, h.meta), (0, 0, 0, 0));
        }
    }

    #[test]
    fn s4a_r7_chunk_publish_cap_l1_arena_and_sys_rec_chunks() {
        use super::runtime_cache_s1::{
            PublishOutcome, fits_empty_store_code_in, fits_empty_store_system_in,
            l1_arena_drain_page, l1_arena_push, publish_record_capped, state_acquire,
        };
        use natemu_abi::shared::Table;
        use std::cell::UnsafeCell;
        use std::sync::atomic::Ordering::{Acquire, Release};

        // 1) Cap validation (`fits_empty_store_*`) & `parse_store_bound_u64` out-of-range rejections.
        let full_rec = cache::store::RECORD_CHUNK_BYTES;
        assert!(fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec, 1, 1, 0, 64, 0, 128));
        assert!(!fits_empty_store_code_in(0, cache::store::CHUNK_BYTES, full_rec, 1, 1, 0, 64, 0, 128));
        assert!(!fits_empty_store_code_in(1, cache::store::CHUNK_BYTES - 1, full_rec, 1, 1, 0, 64, 0, 128));
        assert!(!fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec - 1, 1, 1, 0, 64, 0, 128));
        assert!(!fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec, 0, 1, 0, 64, 0, 128));
        assert!(!fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec, 1, 0, 0, 64, 0, 128));
        assert!(fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec, 1, 1, 1, cache::store::CHUNK_BYTES - 64, 0, 128));
        assert!(!fits_empty_store_code_in(1, cache::store::CHUNK_BYTES, full_rec, 1, 1, 1, cache::store::CHUNK_BYTES - 60, 0, 128));
        assert!(fits_empty_store_system_in(full_rec, 1, 1));
        assert!(!fits_empty_store_system_in(full_rec - 1, 1, 1));
        assert_eq!(store_bound("code_limit", None, 16, 1, 32), Ok(16));
        assert_eq!(store_bound("code_limit", Some(32), 16, 1, 32), Ok(32));
        assert!(store_bound("code_limit", Some(0), 16, 1, 32).unwrap_err().contains("debug.store.code_limit"));
        assert!(store_bound("code_limit", Some(33), 16, 1, 32).is_err());

        // 2) R7 publish order: `ChunkTable` (`count` + `records`) committed BEFORE `BLOCK_READY` and BEFORE L2 CAS (`probe`).
        let ct = UnsafeCell::new(cache::store::ChunkTable {
            epoch: 1,
            count: 0,
            owner: 0,
            records: [0; cache::store::CHUNK_MAX_RECORDS],
        });
        let blocks = [
            UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], 0)),
            UnsafeCell::new(test_block(0x1000, 0x2000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_UNREADY)),
        ];
        let backing = [0u64; 64];
        let slots = unsafe { std::slice::from_raw_parts(backing.as_ptr() as *const AtomicU64, 64) };
        let table = Table { slots, epoch: 1, window: 64 };
        let gens = [AtomicU32::new(1), AtomicU32::new(1), AtomicU32::new(1)];
        let l2_live = AtomicU64::new(0);
        let saw_ready_before_l2 = std::cell::Cell::new(false);
        let outcome = publish_record_capped(
            &table,
            |id| unsafe { &*blocks[id as usize].get() },
            |id| blocks[id as usize].get(),
            &gens,
            &|| 0,
            1,
            1,
            1,
            Some((&l2_live, 8)),
            |_| true,
            || true,
            || 1,
            || unsafe {
                let p = ct.get();
                (*p).records[0] = 1;
                AtomicU32::from_ptr(&raw mut (*p).count).store(1, Release);
            },
            |id| unsafe {
                let p = ct.get();
                assert_eq!(AtomicU32::from_ptr(&raw mut (*p).count).load(Acquire), 1);
                assert_eq!((*p).records[0], id);
                assert_eq!(state_acquire(&*blocks[id as usize].get()), cache::BLOCK_READY);
                saw_ready_before_l2.set(true);
            },
            |_| {},
        );
        assert_eq!(outcome, PublishOutcome::Ready(1));
        assert!(saw_ready_before_l2.get());
        assert_eq!(unsafe { (*ct.get()).count }, 1);
        assert_eq!(l2_live.load(SeqCst), 1);

        // 3) `L1_ARENA` slot 65,535 (`L1_ENTRIES - 1`), drain, and overflow reset preserving `SEGMENT_SLOTS`.
        let mut head = 0u32;
        let mut arena = vec![cache::L1FrameItem::default(); 8];
        let mut used = 0u64;
        let max_slot = cache::L1_ENTRIES - 1;
        assert_eq!(max_slot, 65_535);
        l1_arena_push(&mut head, &mut arena, &mut used, cache::L1_TABLES - 1, max_slot, 77);
        assert_eq!(used, 1);
        let mut drained = Vec::new();
        l1_arena_drain_page(&mut head, &arena, |t, slot, id| drained.push((t, slot, id)));
        assert_eq!(drained, vec![(cache::L1_TABLES - 1, 65_535, 77)]);
        assert_eq!(head, 0);
        // Guard against SEGMENT_SLOTS eviction: `segment_slot` never collides with valid user entries.
        assert!(cache::segment_slot(cache::SEGMENT_TABLE, cache::SEGMENT_SLOTS[0]));

        // 5) `check_links` in the store: no link is made yet (U3), so every literal exit keeps `SVC_LINK` as admitted.
        let store_1 = cache::store::Layout::new(1, 2 << 20);
        let ram_1 = 2 << 20;
        let store_off_1 = exec::BACKING_BYTES;
        let mem_1 = Memory::with_size(store_off_1 + store_1.backing_bytes() as usize + ram_1).unwrap();
        let gram_1 = unsafe { GuestRam::new(0, ram_1 as u64, mem_1.0 as u64 + store_off_1 as u64 + store_1.backing_bytes() as u64) };
        let area_1 = Area {
            memory: &mem_1,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: gram_1,
            store: store_1,
            store_offset: store_off_1,
            debug: crate::debug::Settings::defaults(),
        };
        let mut hdr_1: cache::store::Header = unsafe { std::mem::zeroed() };
        (hdr_1.regions, hdr_1.guest_pages, hdr_1.epoch, hdr_1.code_limit, hdr_1.record_limit) =
            (1, store_1.guest_pages, 1, store_1.code_bytes(), store_1.records_bytes());
        mem_1.write_record(store_off_1 + store_1.lookup_at() as usize, hdr_1);
        let mut ctl_1: cache::Control = unsafe { std::mem::zeroed() };
        ctl_1.store_regions = 1;
        ctl_1.slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
        ctl_1.slot_contexts[1] = 3;
        area_1.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl_1);
        for i in 0..exec::probe::THUNKS as u32 {
            let at = exec::probe::offset(i);
            for (k, &w) in exec::probe::words(i).iter().enumerate() {
                area_1.write_record(cache::code_at(at + 4 * k as u64), w);
            }
        }
        let rec_off_1 = cache::FIRST_RECORD_OFFSET;
        let id_1 = (rec_off_1 >> 4) as u32;
        let code_1 = cache::REGION_HEAD as u32;
        let mut sb = test_block(0x1000, 0x1000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY);
        (sb.code, sb.code_size, sb.owner) = (code_1, 32, 0);
        sb.links[0] = exec::LinkPoint { offset: 8, target: 0x2000, word: 0xd280_0000 };
        mem_1.write_record(store_off_1 + store_1.records_at() as usize + rec_off_1 as usize, sb);
        let ct_1 = store_off_1 + store_1.records_at() as usize + store_1.chunks_offset() as usize;
        mem_1.write_record(ct_1 + std::mem::offset_of!(cache::store::ChunkTable, epoch), 1u64);
        mem_1.write_record(ct_1 + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        mem_1.write_record(ct_1 + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
        mem_1.write_record(ct_1 + std::mem::offset_of!(cache::store::ChunkTable, records), id_1);
        mem_1.write_record(store_off_1 + 8, 0xd280_0000u32);
        let slot1_off = (cache::DISPATCH + cache::DISPATCH_SLOT_BYTES) as u64;
        let svc_1 = u64::from(code_1) + 12;
        let b_to = |to: u64| 0x1400_0000u32 | ((((to.wrapping_sub(svc_1) as i64) >> 2) as u32) & 0x03ff_ffff);
        let b_slot1 = b_to(slot1_off);
        let b_self = b_to(sb.entry_at(0));
        mem_1.write_record(store_off_1 + 12, natemu_abi::pic::SVC_LINK);
        assert_eq!(check_links(area_1), Ok((1, 0)));
        // U3: an exit linked in its `svc` word passes: into a dispatcher slot of the block's own region (checked), or
        // to a block's entry (direct; here its own).
        mem_1.write_record(store_off_1 + 12, b_to(cache::store::head_at(svc_1, slot1_off)));
        assert_eq!(check_links(area_1), Ok((1, 1)));
        mem_1.write_record(store_off_1 + 12, b_self);
        assert_eq!(check_links(area_1), Ok((1, 1)));
        // Not a slot of its own region, not a slot's first word, not an entry, not a branch: each fails.
        assert_eq!(b_slot1, b_to(cache::store::head_at(svc_1, slot1_off)));
        mem_1.write_record(store_off_1 + 12, b_to(slot1_off + cache::REGION_BYTES));
        assert!(check_links(area_1).is_err(), "another region's head");
        mem_1.write_record(store_off_1 + 12, b_to(cache::store::head_at(svc_1, slot1_off + 4)));
        assert!(check_links(area_1).is_err());
        mem_1.write_record(store_off_1 + 12, b_to(sb.entry_at(0) + 4));
        assert!(check_links(area_1).is_err());
        mem_1.write_record(store_off_1 + 12, 0xd280_0000u32);
        assert!(check_links(area_1).is_err());
        // The first word of a RIP move is never a link (the mutation the patch function refuses).
        mem_1.write_record(store_off_1 + 12, natemu_abi::pic::SVC_LINK);
        mem_1.write_record(store_off_1 + 8, b_self);
        assert!(check_links(area_1).is_err());
    }

    /// U6: `check_links` accepts a guard stub whose miss word (`b GUARD_MISS`) became `b` a dispatcher slot (a dead
    /// stub whose successor was out of reach, made checked: the resident's `check_stub`) only when the stub's block is
    /// dead by generation and the slot is its own context's in the store header; absolute and position-independent.
    #[test]
    fn u6_check_links_checked_dead_stub() {
        for pic in [false, true] {
            let store = cache::store::Layout::new(1, 2 << 20);
            let ram = 2 << 20;
            let store_off = exec::BACKING_BYTES;
            let mem = Memory::with_size(store_off + store.backing_bytes() as usize + ram).unwrap();
            let gram = unsafe { GuestRam::new(0, ram as u64, mem.0 as u64 + store_off as u64 + store.backing_bytes() as u64) };
            let area = Area { memory: &mem, vcpu: 0, vcpus: 1, epoch: 0, base: 0, ram: gram, store, store_offset: store_off, debug: crate::debug::Settings::defaults() };
            let hdr_off = store_off + store.lookup_at() as usize;
            let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
            (hdr.regions, hdr.guest_pages, hdr.epoch, hdr.code_limit, hdr.record_limit) =
                (1, store.guest_pages, 1, store.code_bytes(), store.records_bytes());
            hdr.slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
            hdr.slot_contexts[1] = 3;
            hdr.slot_contexts[2] = 4;
            mem.write_record(hdr_off, hdr);
            let mut ctl: cache::Control = unsafe { std::mem::zeroed() };
            ctl.store_regions = 1;
            ctl.slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
            area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl);
            for i in 0..exec::probe::THUNKS as u32 {
                let at = exec::probe::offset(i);
                for (k, &w) in exec::probe::words(i).iter().enumerate() {
                    area.write_record(cache::code_at(at + 4 * k as u64), w);
                }
            }
            // A guarded block of context 3 on page 1 (generation 1), its stub at the region's first code word.
            let flags = cache::GUARDED | if pic { cache::PIC } else { 0 };
            let mut t = test_block(0x1000, 0x1000, u64::MAX, 3, flags, [1, 0], cache::BLOCK_READY);
            (t.code, t.code_size, t.owner) = (cache::REGION_HEAD as u32 + t.guard_lead(), 32, 0);
            let rec_off = cache::FIRST_RECORD_OFFSET;
            mem.write_record(store_off + store.records_at() as usize + rec_off as usize, t);
            let ct = store_off + store.records_at() as usize + store.chunks_offset() as usize;
            mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, epoch), 1u64);
            mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
            mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
            mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, records), (rec_off >> 4) as u32);
            let stub = cache::REGION_HEAD;
            for (k, w) in t.guard_stub(0).into_iter().enumerate() {
                mem.write_record(store_off + 4 * k, w);
            }
            let gen1 = hdr_off + store.generations_offset() as usize + 4;
            mem.write_record(gen1, 1u32);
            let miss = if pic { 13 } else { 14 };
            let b = |k: usize, slot: usize| {
                let from = stub + 4 * k as u64;
                let to = cache::store::head_at(from, (cache::DISPATCH + slot * cache::DISPATCH_SLOT_BYTES) as u64);
                0x1400_0000u32 | ((to.wrapping_sub(from) >> 2) as u32 & 0x03ff_ffff)
            };
            let want = t.guard_stub(0)[miss];
            assert_eq!(check_links(area), Ok((0, 0)), "pic {pic}: the stub as made");
            // Live (page 1 still at generation 1): the miss word must be `b GUARD_MISS`.
            mem.write_record(store_off + 4 * miss, b(miss, 1));
            assert!(check_links(area).is_err(), "pic {pic}: a live stub made checked");
            // Dead by generation: its own context's slot passes; another context's, an unbound slot, the dispatcher's own
            // slot 0 or another word of the stub fail.
            mem.write_record(gen1, 2u32);
            assert_eq!(check_links(area), Ok((0, 0)), "pic {pic}: a dead stub to its context's slot");
            mem.write_record(store_off + 4 * miss, b(miss, 2));
            assert!(check_links(area).is_err(), "pic {pic}: another context's slot");
            mem.write_record(store_off + 4 * miss, b(miss, 5));
            assert!(check_links(area).is_err(), "pic {pic}: an unbound slot");
            mem.write_record(store_off + 4 * miss, b(miss, 0));
            assert!(check_links(area).is_err(), "pic {pic}: the dispatcher's slot 0");
            mem.write_record(store_off + 4 * miss, want);
            mem.write_record(store_off + 4 * (miss - 1), b(miss - 1, 1));
            assert!(check_links(area).is_err(), "pic {pic}: another word of the stub");
            mem.write_record(store_off + 4 * (miss - 1), t.guard_stub(0)[miss - 1]);
            // The slot's context rebound to another: fails again.
            mem.write_record(store_off + 4 * miss, b(miss, 1));
            assert_eq!(check_links(area), Ok((0, 0)));
            memory_u64(&mem, hdr_off + std::mem::offset_of!(cache::store::Header, slot_contexts) + 8).store(4, SeqCst);
            assert!(check_links(area).is_err(), "pic {pic}: the slot rebound");
        }
    }

    #[test]
    fn s4a_r4_post_store_recheck_bumps_before_clear() {
        use super::runtime_cache_s1::recheck_after_store;
        use std::sync::atomic::AtomicU64;
        // The resident's `rechecked` (vCPU 0 writing; peers 1-2): vCPU 1 marked; vCPU 2 marks between the two steps.
        let mask = AtomicU64::new(0b010);
        let order = std::cell::RefCell::new(Vec::new());
        let removed = recheck_after_store(
            &mask,
            !1,
            || order.borrow_mut().push("bump"),
            || {
                order.borrow_mut().push("between");
                mask.fetch_or(0b100, SeqCst);
            },
        );
        assert_eq!(*order.borrow(), ["bump", "between"]);
        assert_eq!(removed, 0b110, "a mark between bump and clear is removed and so posted");
        assert_eq!(mask.load(SeqCst), 0);
        // Nothing marked (own bit only): no bump, nothing removed.
        let mask = AtomicU64::new(0b001);
        let bumped = std::cell::Cell::new(false);
        assert_eq!(recheck_after_store(&mask, !1, || bumped.set(true), || {}), 0);
        assert!(!bumped.get());
        assert_eq!(mask.load(SeqCst), 1);
    }

    #[test]
    fn s4a_reject_rolled_predicate() {
        use super::runtime_cache_s1::{ExecuteStep, Mapped, MappedPage, execute_match, publish_probe, template_match};
        use natemu_abi::shared::Probe;
        use std::sync::atomic::AtomicU32;

        let gens = [const { AtomicU32::new(cache::store::GEN_ROLLED) }; 4];
        let mut b = test_block(0x1000, 0x1000, u64::MAX, 3, 0, [cache::store::GEN_ROLLED, 0], cache::BLOCK_READY);
        b.flags = cache::RELOCATABLE;
        let mut t = b;
        t.flags = cache::TRANSLATION | cache::PIC | cache::RELOCATABLE;

        // Every probe rejects `GEN_ROLLED` even when `gen_wrapped == 0`.
        assert_eq!(publish_probe(&b, &b, &gens, 0), Probe::Dead);
        assert!(matches!(
            execute_match(|_| &b, 1, 0x1000, 0x1000, 3, &gens, &|| 0, &mut |_| Mapped::Yes(0)),
            ExecuteStep::Dead
        ));
        let (mut best, mut wrong_p1) = (None, false);
        assert_eq!(
            template_match(
                |_| &t, 1, 0x1000, 0x1000, 3, cache::PIC_ALL, &gens, &|| 0, |_| MappedPage::No, &mut best, &mut wrong_p1, true,
            ),
            Probe::Dead
        );
    }

    #[test]
    fn promotion_detached_preflight_and_commit_invariants() {
        use super::runtime_cache_s1::{
            DetachedPreflightInput, DetachedRefuse, PublishOutcome, commit_unready_record, preflight_detached_in,
            state_acquire,
        };
        use std::cell::Cell;
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

        let mut base_seg = cache::SegFill::default();
        base_seg.reset(cache::REGION_HEAD as u64);
        let base = DetachedPreflightInput {
            code_chunk_owned: true,
            chunk_records_count: 1,
            seg: base_seg,
            store_code_used: cache::REGION_HEAD as u64,
            store_code_end: cache::REGION_HEAD as u64 + cache::store::CHUNK_BYTES,
            store_rec_used: cache::FIRST_RECORD_OFFSET,
            store_rec_end: cache::store::RECORD_CHUNK_BYTES,
            owner_slot_at: cache::REGION_HEAD as u64 + 4,
            code_size: 32,
            rec_bytes: std::mem::size_of::<cache::Block>() as u64,
            is_pic: false,
            check_block_at: false,
            oracle_ids_used: 0,
            promo_bytes_used: 0,
            promo_budget_bytes: 1 << 20,
        };
        let input_copy = base;
        let abs = preflight_detached_in(base).unwrap();
        assert_eq!(base, input_copy, "preflight must not mutate caller snapshot");
        assert_eq!(abs.code, abs.start, "abs detached body uses zero lead");
        assert_eq!(abs.code_end, abs.code + 32);
        assert_eq!(abs.next_seg.hot_used, base.seg.hot_used, "want=0 never opens hot segment");
        let pic = preflight_detached_in(DetachedPreflightInput { is_pic: true, ..base }).unwrap();
        assert_eq!(pic.code, pic.start + u64::from(cache::PIC_LEAD), "pic detached body uses PIC_LEAD");

        // Distinct refusal classes.
        assert_eq!(
            preflight_detached_in(DetachedPreflightInput { code_chunk_owned: false, ..base }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_in(DetachedPreflightInput {
                chunk_records_count: cache::store::CHUNK_MAX_RECORDS as u32,
                ..base
            }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_in(DetachedPreflightInput {
                check_block_at: true,
                oracle_ids_used: cache::ORACLE_MAX as u32,
                ..base
            }),
            Err(DetachedRefuse::OracleExhausted)
        );
        assert_eq!(
            preflight_detached_in(DetachedPreflightInput { promo_budget_bytes: 16, ..base }),
            Err(DetachedRefuse::BudgetExhausted)
        );
        assert_eq!(
            preflight_detached_in(DetachedPreflightInput {
                owner_slot_at: base.store_code_used + (1u64 << 28),
                ..base
            }),
            Err(DetachedRefuse::BranchOutOfReach)
        );

        // Checked commit stops after on_ready without publishing into L2.
        let gens = [const { AtomicU32::new(1) }; 4];
        let mut blk = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_UNREADY);
        let events = Cell::new(0u32);
        let blk_ptr: *mut cache::Block = &raw mut blk;
        assert_eq!(
            commit_unready_record(
                |_| unsafe { &*blk_ptr },
                |_| blk_ptr,
                &gens,
                &|| 0,
                1,
                1,
                1,
                |_| true,
                || true,
                || 1,
                || events.set(events.get() | 1),
                |id| {
                    assert_eq!(id, 1);
                    assert_eq!(state_acquire(unsafe { &*blk_ptr }), cache::BLOCK_READY);
                    events.set(events.get() | 2);
                },
                |_| panic!("unexpected retire"),
            ),
            Ok(())
        );
        assert_eq!(events.get(), 3);
        let mut stalled = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_UNREADY);
        let st_ptr: *mut cache::Block = &raw mut stalled;
        let retired = Cell::new(false);
        assert_eq!(
            commit_unready_record(
                |_| unsafe { &*st_ptr },
                |_| st_ptr,
                &gens,
                &|| 0,
                1,
                1,
                1,
                |_| false,
                || true,
                || 1,
                || panic!("on_commit must not run on stale mark"),
                |_| panic!("on_ready must not run on stale mark"),
                |_| retired.set(true),
            ),
            Err(PublishOutcome::Stale)
        );
        assert!(retired.get());
        let mut flushed_blk = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_UNREADY);
        let fl_ptr: *mut cache::Block = &raw mut flushed_blk;
        assert_eq!(
            commit_unready_record(
                |_| unsafe { &*fl_ptr },
                |_| fl_ptr,
                &gens,
                &|| 0,
                1,
                1,
                1,
                |_| true,
                || true,
                || 2,
                || panic!("on_commit must not run on flushed epoch"),
                |_| panic!("on_ready must not run on flushed epoch"),
                |_| panic!("flushed must not touch block record"),
            ),
            Err(PublishOutcome::Flushed)
        );
        assert_eq!(gens[0].load(SeqCst), 1);
    }

    #[test]
    fn promotion_chunk_reach_and_precompile_preflight() {
        use super::runtime_cache_s1::{
            DetachedPossibleInput, DetachedRefuse, chunk_can_reach_slot, preflight_detached_possible,
        };
        let chunk_start = cache::REGION_HEAD as u64;
        let chunk_end = chunk_start + cache::store::CHUNK_BYTES;

        // Same chunk and ±127 MiB reach succeed for both absolute and PIC.
        for is_pic in [false, true] {
            assert!(chunk_can_reach_slot(chunk_start + 4, chunk_start, chunk_end, is_pic));
            assert!(chunk_can_reach_slot(chunk_start + (127 << 20) + 4, chunk_start, chunk_end, is_pic));
            assert!(chunk_can_reach_slot(
                chunk_start + (128 << 20) + 4,
                chunk_start + (1 << 20),
                chunk_start + (1 << 20) + cache::store::CHUNK_BYTES,
                is_pic
            ));
            // Forward exact reach: min_entry - owner_slot_at == +(1<<27) - 4 fits, +(1<<27) misses.
            let min_entry = chunk_start + (128 << 20) + u64::from(if is_pic { cache::PIC_LEAD } else { 0 }) + u64::from(exec::ENTRY_OFFSET);
            assert!(chunk_can_reach_slot(
                min_entry - ((1 << 27) - 4),
                chunk_start + (128 << 20),
                chunk_end + (128 << 20),
                is_pic
            ));
            assert!(!chunk_can_reach_slot(
                min_entry - (1 << 27),
                chunk_start + (128 << 20),
                chunk_end + (128 << 20),
                is_pic
            ));
            // Backward exact reach: min_entry - owner_slot_at == -(1<<27) fits, -(1<<27) - 4 misses.
            let min_entry_0 = chunk_start + u64::from(if is_pic { cache::PIC_LEAD } else { 0 }) + u64::from(exec::ENTRY_OFFSET);
            assert!(chunk_can_reach_slot(min_entry_0 + (1 << 27), chunk_start, chunk_end, is_pic));
            assert!(!chunk_can_reach_slot(min_entry_0 + (1 << 27) + 4, chunk_start, chunk_end, is_pic));
            // Far chunks (>128 MiB apart) reject.
            assert!(!chunk_can_reach_slot(chunk_start + (129 << 20) + 4, chunk_start, chunk_end, is_pic));
        }

        // Minimum space boundary distinguishes abs (ENTRY_OFFSET + 4 = 8) from PIC (PIC_LEAD + 8 = 24).
        assert!(chunk_can_reach_slot(chunk_start + 4, chunk_start, chunk_start + 8, false));
        assert!(!chunk_can_reach_slot(chunk_start + 4, chunk_start, chunk_start + 8, true));
        assert!(chunk_can_reach_slot(chunk_start + 4, chunk_start, chunk_start + 24, true));
        assert!(!chunk_can_reach_slot(chunk_start + 4, chunk_start + 1, chunk_start + 16, false));

        let base = DetachedPossibleInput {
            code_chunk_owned: true,
            chunk_records_count: 1,
            store_code_used: chunk_start,
            store_code_end: chunk_end,
            store_rec_used: cache::FIRST_RECORD_OFFSET,
            store_rec_end: cache::store::RECORD_CHUNK_BYTES,
            owner_slot_at: chunk_start + 4,
            is_pic: false,
            check_block_at: false,
            oracle_ids_used: 0,
            promo_bytes_used: 0,
            promo_budget_bytes: 1 << 20,
        };
        assert_eq!(preflight_detached_possible(base), Ok(()));
        assert_eq!(preflight_detached_possible(DetachedPossibleInput { is_pic: true, ..base }), Ok(()));

        // Exact refusal classification.
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                owner_slot_at: chunk_start + (1 << 28),
                ..base
            }),
            Err(DetachedRefuse::BranchOutOfReach)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput { code_chunk_owned: false, ..base }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                chunk_records_count: cache::store::CHUNK_MAX_RECORDS as u32,
                ..base
            }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput { store_rec_end: 0, ..base }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                store_code_end: chunk_start + 8,
                is_pic: true,
                ..base
            }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                store_rec_used: cache::store::RECORD_CHUNK_BYTES,
                ..base
            }),
            Err(DetachedRefuse::PlacementExcluded)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                check_block_at: true,
                oracle_ids_used: cache::ORACLE_MAX as u32,
                ..base
            }),
            Err(DetachedRefuse::OracleExhausted)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput {
                promo_bytes_used: 1 << 20,
                ..base
            }),
            Err(DetachedRefuse::BudgetExhausted)
        );
        assert_eq!(
            preflight_detached_possible(DetachedPossibleInput { promo_budget_bytes: 16, ..base }),
            Err(DetachedRefuse::BudgetExhausted)
        );
    }

    fn rewritten_pic_header() -> u32 {
        let mut buf = [0u8; 4];
        let mut links = [exec::LinkPoint { offset: 0, target: 0, word: 0 }; exec::MAX_LINK_POINTS];
        natemu_abi::pic::rewrite(&mut buf, &[], &mut links, 0, false).expect("header rewrite");
        u32::from_le_bytes(buf)
    }

    #[test]
    fn promotion_check_links_region_evidence_and_k1_audit() {
        let store = cache::store::Layout::new(2, 2 << 20);
        let ram = 2 << 20;
        let store_off = exec::BACKING_BYTES;
        let mem = Memory::with_size(store_off + store.backing_bytes() as usize + ram).unwrap();
        let gram = unsafe { GuestRam::new(0, ram as u64, mem.0 as u64 + store_off as u64 + store.backing_bytes() as u64) };
        let area = Area {
            memory: &mem,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: gram,
            store,
            store_offset: store_off,
            debug: crate::debug::Settings::defaults(),
        };
        let hdr_off = store_off + store.lookup_at() as usize;
        let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
        (hdr.regions, hdr.guest_pages, hdr.epoch, hdr.code_limit, hdr.record_limit) =
            (2, store.guest_pages, 1, store.code_bytes(), store.records_bytes());
        mem.write_record(hdr_off, hdr);
        let mut ctl: cache::Control = unsafe { std::mem::zeroed() };
        ctl.store_regions = 2;
        ctl.slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
        ctl.slot_contexts[1] = 3;
        area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl);
        for i in 0..exec::probe::THUNKS as u32 {
            let at = exec::probe::offset(i);
            for (k, &w) in exec::probe::words(i).iter().enumerate() {
                area.write_record(cache::code_at(at + 4 * k as u64), w);
            }
        }
        let b_word = |from: u64, to: u64| -> u32 {
            0x1400_0000u32 | ((((to.wrapping_sub(from) as i64) >> 2) as u32) & 0x03ff_ffff)
        };
        let code_backing = |row_off: u64| store_off + cache::store::backing(row_off) as usize;

        // Place 6 records in chunk 0 (region 0):
        // 0: public SLOTTED abs `a` (rip=0x1000)
        // 1: DETACHED abs `d` (rip=0x1000, outgoing link -> `u`)
        // 2: public SLOTTED | PIC | TRANSLATION `p` (rip=0x1200)
        // 3: DETACHED | PIC `dp` (rip=0x3200, alias sharing identity with `p`)
        // 4: public unslotted `u` (rip=0x4000, link point at offset 8)
        // 5: public unslotted x87 run-test block `ux` (rip=0x5000)
        let rec_base = store_off + store.records_at() as usize;
        let c0 = cache::REGION_HEAD as u64;
        let rec_stride = std::mem::size_of::<cache::Block>().next_multiple_of(16) as u64;
        let mut ids = [0u32; 6];
        for i in 0..6 {
            ids[i] = ((cache::FIRST_RECORD_OFFSET + i as u64 * rec_stride) >> 4) as u32;
        }
        let ct = rec_base + store.chunks_offset() as usize;
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, epoch), 1u64);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, count), 6u32);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, records), ids);

        let write_blk = |idx: usize, blk: cache::Block| {
            mem.write_record(rec_base + (u64::from(ids[idx]) << 4) as usize, blk);
        };
        let mut a = test_block(0x1000, 0x1000, u64::MAX, 3, cache::TIER0 | cache::SLOTTED, [1, 0], cache::BLOCK_READY);
        (a.code, a.code_size, a.owner) = (c0 as u32, 32, 0);
        let mut d = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_READY);
        (d.code, d.code_size, d.owner) = ((c0 + 0x40) as u32, 32, 0);
        let mut p = test_block(0x1200, 0x2000, u64::MAX, 3, cache::TIER0 | cache::SLOTTED | cache::PIC | cache::TRANSLATION, [1, 0], cache::BLOCK_READY);
        (p.code, p.code_size, p.owner) = ((c0 + 0xa0) as u32, 32, 0);
        let mut dp = test_block(0x3200, 0x2000, u64::MAX, 3, cache::DETACHED | cache::PIC, [1, 0], cache::BLOCK_READY);
        (dp.code, dp.code_size, dp.owner) = ((c0 + 0xe0) as u32, 48, 0);
        let mut u = test_block(0x4000, 0x4000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY);
        (u.code, u.code_size, u.owner) = ((c0 + 0x140) as u32, 32, 0);
        u.links[0] = exec::LinkPoint { offset: 8, target: 0x1000, word: 0xd280_0000 };
        let mut ux = test_block(0x5000, 0x5000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY);
        (ux.code, ux.code_size, ux.owner) = ((c0 + 0x180) as u32, 64, 0);

        d.links[0] = exec::LinkPoint { offset: 8, target: 0x4000, word: 0xd280_0000 };
        // Populate NOP slots, SVC words, PIC prologues, and x87 run test words.
        mem.write_record(code_backing(u64::from(a.code) + 4), exec::NOP);
        mem.write_record(code_backing(u64::from(p.code) - 4), natemu_abi::pic::AND_PAGE);
        mem.write_record(code_backing(u64::from(p.code)), rewritten_pic_header());
        mem.write_record(code_backing(u64::from(p.code) + 4), exec::NOP);
        mem.write_record(code_backing(u64::from(dp.code) - 4), natemu_abi::pic::AND_PAGE);
        mem.write_record(code_backing(u64::from(dp.code)), rewritten_pic_header());
        mem.write_record(code_backing(u64::from(d.code) + 8), 0xd280_0000u32);
        mem.write_record(code_backing(u64::from(d.code) + 12), b_word(u64::from(d.code) + 12, u.entry_at(0)));
        mem.write_record(code_backing(u64::from(u.code) + 8), 0xd280_0000u32);
        mem.write_record(code_backing(u64::from(u.code) + 12), natemu_abi::pic::SVC_LINK);
        // Valid x87 run test in `ux`: `ldrb w0, [x28, #X87_RUN]; cbnz w0, +12` (e=20), `RUN_END_TRAP` (20..44), `b entry+8` (44).
        let ldrb_x87 = 0x3940_0380u32 | (exec::frame::X87_RUN << 10);
        mem.write_record(code_backing(u64::from(ux.code) + 4), ldrb_x87);
        mem.write_record(code_backing(u64::from(ux.code) + 8), 0x3500_0060u32);
        for (k, &w) in exec::RUN_END_TRAP.iter().enumerate() {
            mem.write_record(code_backing(u64::from(ux.code) + 20 + 4 * k as u64), w);
        }
        mem.write_record(code_backing(u64::from(ux.code) + 44), exec::run_return_word_at(44));

        for (idx, blk) in [a, d, p, dp, u, ux].into_iter().enumerate() {
            write_blk(idx, blk);
        }
        assert_eq!(check_links(area), Ok((2, 1)), "NOP slots and valid detached outgoing link pass");

        // Patch both slotted entries to exact detached targets: passes audit!
        let a_slot = u64::from(a.code) + 4;
        let p_slot = u64::from(p.code) + 4;
        mem.write_record(code_backing(a_slot), b_word(a_slot, d.entry_at(0)));
        mem.write_record(code_backing(p_slot), b_word(p_slot, dp.entry_at(0)));
        assert_eq!(check_links(area), Ok((2, 1)), "valid SLOTTED -> DETACHED abs and PIC pass");

        // Occupancy & region_evidence accounting: detached excluded from code_size/public maps, counted separately!
        let stats = k1_stats(area);
        assert_eq!(stats.code_size[0], 4, "only public code blocks count in code_size");
        assert_eq!(stats.detached_blocks, 2);
        assert_eq!(stats.detached_code_bytes, 32 + 48);
        let ev = region_evidence(area).unwrap();
        assert_eq!(ev.local_edges.len(), 1, "detached outgoing local link still recorded");
        assert_eq!(
            (ev.local_edges[0].source_rip, ev.local_edges[0].target_rip),
            (0x1000, 0x4000)
        );
        // Even linking to ux.entry + 8 works, while unslotted-no-runtest (u2) and slotted (a) entry + 8 fail!
        let u_svc = u64::from(u.code) + 12;
        mem.write_record(code_backing(u_svc), b_word(u_svc, ux.entry_at(0) + 8));
        assert_eq!(check_links(area), Ok((2, 2)), "verified x87 run-test skip admits entry + 8");
        mem.write_record(code_backing(u_svc), b_word(u_svc, u.entry_at(0) + 8));
        assert!(check_links(area).is_err(), "untested block entry + 8 must NOT be admitted");
        mem.write_record(code_backing(u_svc), b_word(u_svc, a.entry_at(0) + 8));
        assert!(check_links(area).is_err(), "SLOTTED entry + 8 must NEVER be admitted");
        // Ordinary link to detached target must fail!
        mem.write_record(code_backing(u_svc), b_word(u_svc, d.entry_at(0)));
        assert!(check_links(area).is_err(), "ordinary link must not target DETACHED record");
        mem.write_record(code_backing(u_svc), natemu_abi::pic::SVC_LINK);

        // Invalid slot targets must all fail:
        mem.write_record(code_backing(a_slot), b_word(a_slot, d.entry_at(0) + 4));
        assert!(check_links(area).is_err(), "branch into middle of detached rejected");
        mem.write_record(code_backing(a_slot), b_word(a_slot, u.entry_at(0)));
        assert!(check_links(area).is_err(), "slot branch to public record rejected");
        let mut d_bad = d;
        d_bad.rip = 0x9000;
        write_blk(1, d_bad);
        mem.write_record(code_backing(a_slot), b_word(a_slot, d.entry_at(0)));
        assert!(check_links(area).is_err(), "abs rip mismatch rejected");
        d_bad = d;
        d_bad.page_generations = [2, 0];
        write_blk(1, d_bad);
        assert!(check_links(area).is_err(), "generation mismatch rejected");
        write_blk(1, d);
        mem.write_record(code_backing(p_slot), b_word(p_slot, d.entry_at(0)));
        assert!(check_links(area).is_err(), "PIC slotted target without PIC flag rejected");

        // Reject malformed DETACHED/SLOTTED records in `check_links`.
        mem.write_record(code_backing(p_slot), exec::NOP);
        mem.write_record(code_backing(a_slot), exec::NOP);
        assert_eq!(check_links(area), Ok((2, 1)));
        let compat32 = ((exec::CodeMode::Compat32 as u64) << 2) | 3;
        for bad_d in [
            cache::Block { flags: d.flags | cache::STEP, ..d },
            cache::Block { flags: d.flags | cache::TAIL_FLAG, ..d },
            cache::Block { flags: d.flags | cache::STI_FIRST, ..d },
            cache::Block { flags: d.flags | cache::INTERPRETED, ..d },
            cache::Block { spec: 1, ..d },
            cache::Block { code_size: exec::ENTRY_OFFSET, ..d },
            cache::Block { guest_bytes: 0, ..d },
            cache::Block { source_gpa: [0x1000, 0x2000], ..d },
            cache::Block { context: compat32, ..d },
        ] {
            write_blk(1, bad_d);
            assert!(check_links(area).is_err(), "bad DETACHED flags/invariants should fail");
        }
        write_blk(1, d);
        for bad_a in [
            cache::Block { flags: a.flags & !cache::TIER0, ..a },
            cache::Block { flags: a.flags | cache::STI_FIRST, ..a },
            cache::Block { flags: a.flags | cache::STEP, ..a },
            cache::Block { flags: a.flags | cache::TAIL_FLAG, ..a },
            cache::Block { flags: a.flags | cache::INTERPRETED, ..a },
            cache::Block { spec: 1, ..a },
            cache::Block { guest_bytes: 0, ..a },
            cache::Block { source_gpa: [0x1000, 0x2000], ..a },
            cache::Block { context: compat32, ..a },
        ] {
            write_blk(0, bad_a);
            assert!(check_links(area).is_err(), "bad SLOTTED flags/invariants should fail");
        }
    }

    #[test]
    fn promotion_check_links_form_local_detached_bypass() {
        let store = cache::store::Layout::new(2, 2 << 20);
        let ram = 2 << 20;
        let store_off = exec::BACKING_BYTES;
        let mem = Memory::with_size(store_off + store.backing_bytes() as usize + ram).unwrap();
        let gram = unsafe { GuestRam::new(0, ram as u64, mem.0 as u64 + store_off as u64 + store.backing_bytes() as u64) };
        let area = Area {
            memory: &mem,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: gram,
            store,
            store_offset: store_off,
            debug: crate::debug::Settings::defaults(),
        };
        let hdr_off = store_off + store.lookup_at() as usize;
        let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
        (hdr.regions, hdr.guest_pages, hdr.epoch, hdr.code_limit, hdr.record_limit) =
            (2, store.guest_pages, 1, store.code_bytes(), store.records_bytes());
        mem.write_record(hdr_off, hdr);
        let mut ctl: cache::Control = unsafe { std::mem::zeroed() };
        ctl.store_regions = 2;
        ctl.slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
        ctl.slot_contexts[1] = 3;
        area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl);
        for i in 0..exec::probe::THUNKS as u32 {
            let at = exec::probe::offset(i);
            for (k, &w) in exec::probe::words(i).iter().enumerate() {
                area.write_record(cache::code_at(at + 4 * k as u64), w);
            }
        }
        let b_word = |from: u64, to: u64| -> u32 {
            0x1400_0000u32 | ((((to.wrapping_sub(from) as i64) >> 2) as u32) & 0x03ff_ffff)
        };
        let code_backing = |row_off: u64| store_off + cache::store::backing(row_off) as usize;

        // Records in chunk 0:
        // 0: SLOTTED abs `a` (rip=0x1000, gpa=0x1000)
        // 1: DETACHED abs `d` (rip=0x1000, gpa=0x1000, self-loop link point at 8 -> 0x1000)
        // 2: SLOTTED | PIC | TRANSLATION `p` (rip=0x1200, gpa=0x2000)
        // 3: DETACHED | PIC `dp` (rip=0x3200, gpa=0x2000)
        // 4: same-page abs `s_abs` (rip=0x1080, gpa=0x1000, link -> 0x1000)
        // 5: same-page PIC | TRANSLATION `s_pic` (rip=0x7280, gpa=0x2000, link -> 0x7200)
        // 6: cross-page abs `s_cross` (rip=0x4000, gpa=0x4000, link -> 0x1000)
        // 7: 2-page abs `s_two` (rip=0x0ff0, gpa=[0x9000, 0x1000], link -> 0x1000)
        // 8: GUARDED abs `g` (rip=0x1000, gpa=0x1000, dead gen [0, 0] for forward test)
        let rec_base = store_off + store.records_at() as usize;
        let c0 = cache::REGION_HEAD as u64;
        let rec_stride = std::mem::size_of::<cache::Block>().next_multiple_of(16) as u64;
        let mut ids = [0u32; 9];
        for i in 0..9 {
            ids[i] = ((cache::FIRST_RECORD_OFFSET + i as u64 * rec_stride) >> 4) as u32;
        }
        let ct = rec_base + store.chunks_offset() as usize;
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, epoch), 1u64);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, count), 9u32);
        mem.write_record(ct + std::mem::offset_of!(cache::store::ChunkTable, records), ids);

        let write_blk = |idx: usize, blk: cache::Block| {
            mem.write_record(rec_base + (u64::from(ids[idx]) << 4) as usize, blk);
        };
        let mut a = test_block(0x1000, 0x1000, u64::MAX, 3, cache::TIER0 | cache::SLOTTED, [1, 0], cache::BLOCK_READY);
        (a.code, a.code_size, a.owner) = (c0 as u32, 32, 0);
        let mut d = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_READY);
        (d.code, d.code_size, d.owner) = ((c0 + 0x40) as u32, 32, 0);
        d.links[0] = exec::LinkPoint { offset: 8, target: 0x1000, word: 0xd280_0000 };
        let mut p = test_block(0x1200, 0x2000, u64::MAX, 3, cache::TIER0 | cache::SLOTTED | cache::PIC | cache::TRANSLATION, [1, 0], cache::BLOCK_READY);
        (p.code, p.code_size, p.owner) = ((c0 + 0xa0) as u32, 32, 0);
        let mut dp = test_block(0x3200, 0x2000, u64::MAX, 3, cache::DETACHED | cache::PIC, [1, 0], cache::BLOCK_READY);
        (dp.code, dp.code_size, dp.owner) = ((c0 + 0xe0) as u32, 48, 0);
        dp.links[0] = exec::LinkPoint { offset: 8, target: 0x3200, word: natemu_abi::pic::load_base(0) };
        let mut s_abs = test_block(0x1080, 0x1000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY);
        (s_abs.code, s_abs.code_size, s_abs.owner) = ((c0 + 0x140) as u32, 32, 0);
        s_abs.links[0] = exec::LinkPoint { offset: 8, target: 0x1000, word: 0xd280_0000 };
        let mut s_pic = test_block(0x7280, 0x2000, u64::MAX, 3, cache::PIC | cache::TRANSLATION, [1, 0], cache::BLOCK_READY);
        (s_pic.code, s_pic.code_size, s_pic.owner) = ((c0 + 0x1a0) as u32, 32, 0);
        s_pic.links[0] = exec::LinkPoint { offset: 8, target: 0x7200, word: natemu_abi::pic::load_base(0) };
        let mut s_cross = test_block(0x4000, 0x4000, u64::MAX, 3, 0, [1, 0], cache::BLOCK_READY);
        (s_cross.code, s_cross.code_size, s_cross.owner) = ((c0 + 0x200) as u32, 32, 0);
        s_cross.links[0] = exec::LinkPoint { offset: 8, target: 0x1000, word: 0xd280_0000 };
        let mut s_two = test_block(0x0ff0, 0x9000, 0x1000, 3, 0, [1, 1], cache::BLOCK_READY);
        (s_two.code, s_two.code_size, s_two.owner) = ((c0 + 0x240) as u32, 32, 0);
        s_two.guest_bytes = 32;
        s_two.links[0] = exec::LinkPoint { offset: 8, target: 0x1000, word: 0xd280_0000 };
        let mut g = test_block(0x1000, 0x1000, u64::MAX, 3, cache::GUARDED, [0, 0], cache::BLOCK_READY);
        (g.code, g.code_size, g.owner) = ((c0 + 0x300) as u32, 32, 0);

        let a_slot = u64::from(a.code) + 4;
        let p_slot = u64::from(p.code) + 4;
        let d_svc = u64::from(d.code) + 12;
        let dp_svc = u64::from(dp.code) + 12;
        let s_abs_svc = u64::from(s_abs.code) + 12;
        let s_pic_svc = u64::from(s_pic.code) + 12;
        let s_cross_svc = u64::from(s_cross.code) + 12;
        let s_two_svc = u64::from(s_two.code) + 12;
        let g_stub = u64::from(g.code) - u64::from(g.guard_lead());

        // Populate admitted code/slots/stubs.
        mem.write_record(code_backing(a_slot), b_word(a_slot, d.entry_at(0)));
        mem.write_record(code_backing(u64::from(p.code) - 4), natemu_abi::pic::AND_PAGE);
        mem.write_record(code_backing(u64::from(p.code)), rewritten_pic_header());
        mem.write_record(code_backing(p_slot), b_word(p_slot, dp.entry_at(0)));
        mem.write_record(code_backing(u64::from(dp.code) - 4), natemu_abi::pic::AND_PAGE);
        mem.write_record(code_backing(u64::from(dp.code)), rewritten_pic_header());
        mem.write_record(code_backing(u64::from(s_pic.code) - 4), natemu_abi::pic::AND_PAGE);
        mem.write_record(code_backing(u64::from(s_pic.code)), rewritten_pic_header());

        for (base, first) in [
            (u64::from(d.code), 0xd280_0000u32),
            (u64::from(dp.code), natemu_abi::pic::load_base(0)),
            (u64::from(s_abs.code), 0xd280_0000u32),
            (u64::from(s_pic.code), natemu_abi::pic::load_base(0)),
            (u64::from(s_cross.code), 0xd280_0000u32),
            (u64::from(s_two.code), 0xd280_0000u32),
        ] {
            mem.write_record(code_backing(base + 8), first);
            mem.write_record(code_backing(base + 12), natemu_abi::pic::SVC_LINK);
        }
        let g_words = g.guard_stub(ctl.guest_state_va);
        for (k, &w) in g_words.iter().enumerate() {
            mem.write_record(code_backing(g_stub + 4 * k as u64), w);
        }
        for (idx, blk) in [a, d, p, dp, s_abs, s_pic, s_cross, s_two, g].into_iter().enumerate() {
            write_blk(idx, blk);
        }

        // Valid same-page Form::Local links (abs, abs self-loop, 2-page abs page-2, PIC, PIC self-loop) pass!
        mem.write_record(code_backing(d_svc), b_word(d_svc, d.entry_at(0)));
        mem.write_record(code_backing(s_abs_svc), b_word(s_abs_svc, d.entry_at(0)));
        mem.write_record(code_backing(s_two_svc), b_word(s_two_svc, d.entry_at(0)));
        mem.write_record(code_backing(dp_svc), b_word(dp_svc, dp.entry_at(0)));
        mem.write_record(code_backing(s_pic_svc), b_word(s_pic_svc, dp.entry_at(0)));
        assert_eq!(check_links(area), Ok((6, 5)), "active DETACHED abs + PIC Form::Local links pass");

        // Unredirected DETACHED target must be rejected (both abs and PIC).
        mem.write_record(code_backing(a_slot), exec::NOP);
        assert!(check_links(area).is_err(), "link to unredirected abs DETACHED rejected");
        mem.write_record(code_backing(a_slot), b_word(a_slot, d.entry_at(0)));
        mem.write_record(code_backing(p_slot), exec::NOP);
        assert!(check_links(area).is_err(), "link to unredirected PIC DETACHED rejected");
        mem.write_record(code_backing(p_slot), b_word(p_slot, dp.entry_at(0)));
        assert_eq!(check_links(area), Ok((6, 5)));

        // Middle of DETACHED record (+4) rejected.
        mem.write_record(code_backing(s_abs_svc), b_word(s_abs_svc, d.entry_at(0) + 4));
        assert!(check_links(area).is_err(), "branch into middle of DETACHED rejected");
        mem.write_record(code_backing(s_abs_svc), b_word(s_abs_svc, d.entry_at(0)));

        // Cross-page abs link to active DETACHED rejected.
        mem.write_record(code_backing(s_cross_svc), b_word(s_cross_svc, d.entry_at(0)));
        assert!(check_links(area).is_err(), "cross-page abs link to DETACHED rejected");
        mem.write_record(code_backing(s_cross_svc), natemu_abi::pic::SVC_LINK);

        // Cross-page PIC link (even with matching page offset & frame!) rejected.
        let mut s_pic_cross = s_pic;
        s_pic_cross.links[0].target = 0x8200;
        write_blk(5, s_pic_cross);
        assert!(check_links(area).is_err(), "cross-page PIC link to DETACHED rejected");
        write_blk(5, s_pic);

        // Cross-context link to active DETACHED rejected.
        write_blk(4, cache::Block { context: 4, ..s_abs });
        assert!(check_links(area).is_err(), "cross-context link to DETACHED rejected");
        write_blk(4, s_abs);

        // entry + 8 on SLOTTED rejected.
        mem.write_record(code_backing(s_abs_svc), b_word(s_abs_svc, a.entry_at(0) + 8));
        assert!(check_links(area).is_err(), "entry + 8 on SLOTTED rejected");
        mem.write_record(code_backing(s_abs_svc), b_word(s_abs_svc, d.entry_at(0)));

        // Guard forward to DETACHED record rejected.
        mem.write_record(code_backing(g_stub), b_word(g_stub, d.entry_at(0)));
        assert!(check_links(area).is_err(), "guard forward to DETACHED entry rejected");
        mem.write_record(code_backing(g_stub), b_word(g_stub, u64::from(d.code)));
        assert!(check_links(area).is_err(), "guard forward to DETACHED code base rejected");
        mem.write_record(code_backing(g_stub), g_words[0]);
        assert_eq!(check_links(area), Ok((6, 5)));
    }

    #[test]
    fn promotion_k1_and_json_report_all_fields() {
        let mut ctl: cache::Control = unsafe { core::mem::zeroed() };
        let v0 = serde_json::to_value(K1::new(&ctl)).unwrap();
        assert!(v0.get("promotion").is_none(), "empty promotion stats omitted from K1");

        ctl.promotion_stats = cache::PromotionStats {
            nominated: 10,
            distinct_owners: 4,
            forced_nominations: 1,
            attempts: 9,
            installed: 5,
            placed_detached: 6,
            detached_samples: 42,
            stale_refused: 1,
            unmapped_refused: 2,
            split_gen_refused: 3,
            unsupported_state_refused: 4,
            claim_collisions: 5,
            host_declined: 6,
            pic_ineligible: 7,
            pic_unproved: 8,
            placement_excluded: 9,
            branch_out_of_reach: 10,
            budget_refused: 11,
            oracle_refused: 12,
            revalidation_failed: 13,
            races: 14,
            compile_ticks: 24_000,
            committed_bytes: 4096,
            abandoned_bytes: 512,
            deferred_queued: 2,
            deferred_expired: 1,
            store_flushes: 3,
            warm_pages: 4,
            turnover_attempts: 5,
            turnover_committed: 3,
            turnover_aborted: 2,
            fallback_stops: 1,
        };
        let v1 = serde_json::to_value(K1::new(&ctl)).unwrap();
        let p = v1.get("promotion").expect("non-empty promotion stats included in K1");
        let parsed: serde_json::Value = serde_json::from_str(&promotion_json(&ctl.promotion_stats)).unwrap();
        assert_eq!(p, &parsed);
        for key in [
            "nominated",
            "distinct_owners",
            "forced_nominations",
            "attempts",
            "installed",
            "placed_detached",
            "detached_samples",
            "stale_refused",
            "unmapped_refused",
            "split_gen_refused",
            "unsupported_state_refused",
            "claim_collisions",
            "host_declined",
            "pic_ineligible",
            "pic_unproved",
            "placement_excluded",
            "branch_out_of_reach",
            "budget_refused",
            "oracle_refused",
            "revalidation_failed",
            "races",
            "compile_us",
            "compile_ticks",
            "committed_bytes",
            "abandoned_bytes",
            "deferred_queued",
            "deferred_expired",
            "store_flushes",
            "warm_pages",
            "turnover_attempts",
            "turnover_committed",
            "turnover_aborted",
            "fallback_stops",
        ] {
            assert!(p.get(key).is_some(), "missing promotion telemetry field {key}");
        }
        assert_eq!(p["detached_samples"], 42);
        assert_eq!(p["compile_us"], ticks_ns(24_000) / 1000);
        assert_eq!(p["store_flushes"], 3);
        assert_eq!(p["warm_pages"], 4);
        assert_eq!(p["turnover_attempts"], 5);
        assert_eq!(p["turnover_committed"], 3);
        assert_eq!(p["turnover_aborted"], 2);
        assert_eq!(p["fallback_stops"], 1);
    }

    #[test]
    fn promote_translation_validates_protocol_context_and_breakpoints() {
        let store = cache::store::Layout::new(1, 2 << 20);
        let ram = 2 << 20;
        let store_off = exec::BACKING_BYTES;
        let mem = Memory::with_size(store_off + store.backing_bytes() as usize + ram).unwrap();
        let gram = unsafe { GuestRam::new(0, ram as u64, mem.0 as u64 + store_off as u64 + store.backing_bytes() as u64) };
        let area = Area {
            memory: &mem,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram: gram,
            store,
            store_offset: store_off,
            debug: crate::debug::Settings::defaults(),
        };
        let mut compiler = Compiler::with_features(Path::new("fexc"), u64::MAX, None);
        let mut state: State = unsafe { core::mem::zeroed() };
        state.cpu.cr0 = exec::CR0_PG | exec::CR0_PE;
        state.cpu.efer = exec::EFER_LMA | exec::EFER_LME;
        state.cpu.seg[exec::SREG_CS].attributes = exec::ATTR_L | exec::ATTR_P;
        let ctx = state.cpu.code_context();

        let base_req = exec::PromoteRequest {
            rip: 0x40_1000,
            context: ctx,
            source_gpa: 0x5000,
            page_gen: 1,
            bytes_len: 4096,
            is_pic: 0,
            _pad: 0,
            bytes: [0x90; 4096],
        };
        // Malformed protocol payloads return Err.
        for bad in [
            exec::PromoteRequest { bytes_len: 0, ..base_req },
            exec::PromoteRequest { rip: 0x40_1800, bytes_len: 2049, ..base_req },
            exec::PromoteRequest { source_gpa: u64::MAX, ..base_req },
            exec::PromoteRequest { source_gpa: 0x5004, ..base_req },
            exec::PromoteRequest { context: ((exec::CodeMode::Compat32 as u64) << 2) | 3, ..base_req },
        ] {
            area.write_record(exec::STAGING_OFFSET, bad);
            assert!(promote_translation(area, &mut compiler, &state, &mut ()).is_err());
        }
        // Context mismatch declines cleanly (both generic mismatch and CPL3 -> CPL0 shift) without parking or erroring.
        area.write_record(exec::STAGING_OFFSET, exec::PromoteRequest { context: ctx ^ (1 << 8), ..base_req });
        assert_eq!(promote_translation(area, &mut compiler, &state, &mut ()).unwrap(), exec::REPLY_PROMOTE_DECLINED);
        state.cpu.cpl = 3;
        let cpl3_ctx = state.cpu.code_context();
        state.cpu.cpl = 0;
        area.write_record(exec::STAGING_OFFSET, exec::PromoteRequest { context: cpl3_ctx, ..base_req });
        assert_eq!(promote_translation(area, &mut compiler, &state, &mut ()).unwrap(), exec::REPLY_PROMOTE_DECLINED);

        // Armed breakpoint at req.rip declines cleanly before hitting fexc.
        state.cpu.dr[0] = base_req.rip;
        state.cpu.dr[5] = 1;
        area.write_record(exec::STAGING_OFFSET, base_req);
        assert_eq!(promote_translation(area, &mut compiler, &state, &mut ()).unwrap(), exec::REPLY_PROMOTE_DECLINED);

        // Stale Control::fetched LEAF_DIRTY from an earlier translation must NOT poison REQUEST_PROMOTE.
        state.cpu.dr[5] = 0;
        state.cpu.cpl = 3;
        let cpl3_ctx = state.cpu.code_context();
        area.write_record(
            cache::LOOKUP_OFFSET + cache::CONTROL + std::mem::offset_of!(cache::Control, fetched),
            u64::from(cache::LEAF_DIRTY),
        );
        compiler.runtime_code = true;
        area.write_record(exec::STAGING_OFFSET, exec::PromoteRequest { context: cpl3_ctx, ..base_req });
        let _ = promote_translation(area, &mut compiler, &state, &mut ());
        assert!(!compiler.runtime_code, "REQUEST_PROMOTE must not inherit stale Control::fetched");
    }

    #[test]
    fn promotion_classify_entry_pic_aliases_and_post_nop_after_slot_patch() {
        let b1 = test_block(
            0x5555_0010_0120,
            0x9000,
            u64::MAX,
            3,
            cache::TIER0 | cache::SLOTTED | cache::PIC | cache::GUARDED,
            [1, 0],
            cache::BLOCK_READY,
        );
        let mut b2 = b1;
        b2.rip = 0x7777_0020_0120;
        let dp = test_block(
            0x5555_0010_0120,
            0x9000,
            u64::MAX,
            3,
            cache::DETACHED | cache::PIC,
            [1, 0],
            cache::BLOCK_READY,
        );

        let full = cache::CODE_VA + 0x2000 - 4;
        let code = cache::CODE_VA + 0x2000;
        let entry = cache::CODE_VA + 0x2000 + u64::from(exec::ENTRY_OFFSET);
        let stub = full - u64::from(cache::GUARD_LEAD);

        for (alias, alias_rip) in [(&b1, b1.rip), (&b2, b2.rip)] {
            let run_rip = (alias.rip & !0xfff) | (alias.rip & 0xfff);
            // Guard stub (before full entry): x0 = alias_rip
            let g = runtime_cache_s1::classify_entry_in(alias, stub, alias_rip, full, code, entry, run_rip, true)
                .expect("guard stub classified");
            assert_eq!((g.rip, g.pic_word, g.in_guard), (alias_rip, None, true));

            // Full PIC entry (`entry - 8`, `AND_PAGE`): pic_word = Some(0)
            let w0 = runtime_cache_s1::classify_entry_in(alias, full, alias_rip, full, code, entry, run_rip, false)
                .expect("full PIC entry");
            assert_eq!((w0.rip, w0.pic_word, w0.in_guard), (alias_rip, Some(0), false));
            assert_eq!((w0.entry_start, w0.entry_end), (full, entry + 4));

            // `entry - 4` (page-base store prologue word): pic_word = Some(1)
            let w1 = runtime_cache_s1::classify_entry_in(alias, code, alias_rip & !0xfff, full, code, entry, run_rip, false)
                .expect("prologue word 1");
            assert_eq!((w1.rip, w1.pic_word, w1.in_guard), (alias_rip, Some(1), false));

            // Slot (`entry`, whether NOP or already patched to B) AND post-NOP (`entry + 4`):
            // both yield pic_word = Some(2) (`ENTRY_STOPS + 2`) and `running_rip`.
            for pc in [entry, entry + 4] {
                let w2 = runtime_cache_s1::classify_entry_in(alias, pc, 0xdead_beef, full, code, entry, run_rip, false)
                    .expect("slot and post-NOP entry+4 stay classified on SLOTTED PIC owner");
                assert_eq!((w2.rip, w2.pic_word, w2.in_guard), (run_rip, Some(2), false));
                assert_eq!((w2.entry_start, w2.entry_end), (full, entry + 4));
            }
            assert!(runtime_cache_s1::classify_entry_in(alias, entry + 8, 0, full, code, entry, run_rip, false).is_none());
        }

        // Detached PIC entry: `full` (`AND_PAGE`), `code` (page-base store), and `entry` are valid entries
        // (for Lever A L1/indirect bypass), whereas `entry + 4` is NOT entry (`SLOTTED` only)!
        let d_code = cache::CODE_VA + 0x3000;
        let d_full = d_code - 4;
        let d_entry = d_code + u64::from(exec::ENTRY_OFFSET);
        let d_alias = 0x7777_0020_0120;
        let d_w0 = runtime_cache_s1::classify_entry_in(&dp, d_full, d_alias, d_full, d_code, d_entry, d_alias, false)
            .expect("detached PIC full entry");
        assert_eq!((d_w0.rip, d_w0.pic_word, d_w0.entry_start, d_w0.entry_end), (d_alias, Some(0), d_full, d_entry));
        let d_w1 = runtime_cache_s1::classify_entry_in(&dp, d_code, d_alias & !0xfff, d_full, d_code, d_entry, d_alias, false)
            .expect("detached PIC code base-store entry");
        assert_eq!((d_w1.rip, d_w1.pic_word, d_w1.entry_start, d_w1.entry_end), (d_alias, Some(1), d_full, d_entry));
        let d_hit = runtime_cache_s1::classify_entry_in(&dp, d_entry, 0, d_full, d_code, d_entry, d_alias, false)
            .expect("detached PIC body entry");
        assert_eq!((d_hit.rip, d_hit.pic_word, d_hit.entry_start, d_hit.entry_end), (d_alias, Some(2), d_full, d_entry));
        assert!(runtime_cache_s1::classify_entry_in(&dp, d_entry + 4, 0, d_full, d_code, d_entry, d_alias, false).is_none());
    }

    #[test]
    fn promotion_sampling_exclusions_step_tail_guard_and_pic_prologue() {
        use runtime_cache_s1::{NominationGate, nomination_gate_in};

        let mut owner = test_block(
            0x5555_0010_0120,
            0x9000,
            u64::MAX,
            3,
            cache::TIER0 | cache::SLOTTED | cache::PIC | cache::GUARDED,
            [1, 0],
            cache::BLOCK_READY,
        );
        owner.code = 0x2000;
        owner.code_size = 64;
        owner.guest_bytes = 8;
        let entry = cache::CODE_VA + 0x2000 + u64::from(exec::ENTRY_OFFSET);
        let full = cache::CODE_VA + 0x2000 - 4;
        let stub = full - u64::from(cache::GUARD_LEAD);

        // Excluded: promotion off/slot (< PROMOTION_IDENTICAL), dispatch PC, probe PC, no block.
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_SLOT, false, false, Some(&owner), Some(7), entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, true, false, Some(&owner), Some(7), entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, true, Some(&owner), Some(7), entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, None, None, entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );

        // Excluded: STEP and TAIL_FLAG private blocks.
        let step_blk = cache::Block { flags: owner.flags | cache::STEP, ..owner };
        let tail_blk = cache::Block { flags: owner.flags | cache::TAIL_FLAG, ..owner };
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&step_blk), Some(7), entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&tail_blk), Some(7), entry, entry, owner.rip, true, exec::NOP),
            NominationGate::Excluded
        );

        // Excluded: guard stub (`elr < entry`) and PIC prologues (`entry - 8`, `entry - 4`, stale PAGE_BASE).
        for pre_pc in [stub, stub + 4, full, full + 4] {
            assert_eq!(
                nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&owner), Some(7), pre_pc, entry, 0xdead_0120, true, exec::NOP),
                NominationGate::Excluded
            );
        }

        // Detached block hits count DetachedHit, never nominate.
        let det_blk = cache::Block { flags: cache::DETACHED | cache::PIC, ..owner };
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&det_blk), Some(7), entry, entry, owner.rip, true, 0xd503_201f),
            NominationGate::DetachedHit
        );

        // Already patched owner slot (`slot_word != NOP`) is excluded.
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&owner), Some(7), entry, entry, owner.rip, true, 0x1400_0001),
            NominationGate::Excluded
        );

        // Eligible at `entry` or `entry + 4` with `running_rip` sharing low 12 bits!
        assert_eq!(
            nomination_gate_in(cache::store::PROMOTION_FEXC, false, false, Some(&owner), Some(7), entry + 4, entry, 0x7777_0020_0120, true, exec::NOP),
            NominationGate::Eligible { owner_id: 7, rip: 0x7777_0020_0120, context: 3, is_pic: true }
        );
    }

    #[test]
    fn promotion_preflight_refusal_preserves_cursors_and_post_commit_retains_bytes() {
        use cache::store::{PROMO_CLAIMS, PROMO_SAMPLES};
        use runtime_cache_s1::{DetachedPreflightInput, DetachedRefuse, preflight_detached_in};

        let mut seg = cache::SegFill::default();
        seg.reset(0x10_1000);
        let base = DetachedPreflightInput {
            code_chunk_owned: true,
            chunk_records_count: 1,
            seg,
            store_code_used: 0x10_1000,
            store_code_end: 0x10_2000,
            store_rec_used: 0x2000,
            store_rec_end: 0x4000,
            owner_slot_at: 0x10_0400,
            code_size: 128,
            rec_bytes: 128,
            is_pic: false,
            check_block_at: true,
            oracle_ids_used: 4,
            promo_bytes_used: 0,
            promo_budget_bytes: 512,
        };
        let snap = base;
        let ok = preflight_detached_in(base).expect("valid preflight succeeds");
        assert_eq!(base, snap, "preflight takes snapshot by value without mutating caller input");
        assert_eq!(ok.code_end, base.store_code_used + 128);
        assert_eq!(ok.rec_end, base.store_rec_used + 128);
        assert_eq!(ok.promo_bytes, 256);
        assert_eq!(ok.next_seg.stats[3], base.seg.stats[3] + 128);

        for (bad, want) in [
            (DetachedPreflightInput { code_chunk_owned: false, ..base }, DetachedRefuse::PlacementExcluded),
            (
                DetachedPreflightInput { store_code_used: 0x10_1fc0, ..base },
                DetachedRefuse::PlacementExcluded,
            ),
            (
                DetachedPreflightInput { oracle_ids_used: cache::ORACLE_MAX as u32, check_block_at: true, ..base },
                DetachedRefuse::OracleExhausted,
            ),
            (DetachedPreflightInput { promo_budget_bytes: 64, ..base }, DetachedRefuse::BudgetExhausted),
            (
                DetachedPreflightInput { owner_slot_at: base.store_code_used + (1 << 28), ..base },
                DetachedRefuse::BranchOutOfReach,
            ),
        ] {
            assert_eq!(preflight_detached_in(bad), Err(want));
        }

        // Reserve budget + commit refusal after commit (Abandon via armed != 0):
        // byte charge remains in PromoStore::bytes (`abandoned_bytes` accounted) until `reclaim_promo_store_in`.
        let claims: Vec<AtomicU64> = (0..PROMO_CLAIMS).map(|_| AtomicU64::new(0)).collect();
        let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES).map(|_| [AtomicU64::new(0), AtomicU64::new(0)]).collect();
        let seq = AtomicU64::new(0);
        let bytes_counter = AtomicU64::new(0);
        let direct_links = AtomicU64::new(0);
        let budget = 256u64;

        let tok = runtime_cache_s1::claim_promotion_in(&claims, &seq, 5).unwrap();
        assert!(runtime_cache_s1::try_reserve_promotion_budget_in(&bytes_counter, budget, 192));
        let mut owner = test_block(0x1000, 0x1000, u64::MAX, 3, cache::TIER0 | cache::SLOTTED, [1, 0], cache::BLOCK_READY);
        (owner.code, owner.code_size, owner.guest_bytes) = (0x2000, 64, 8);
        let mut cand = test_block(0x1000, 0x1000, u64::MAX, 3, cache::DETACHED, [1, 0], cache::BLOCK_READY);
        (cand.code, cand.code_size, cand.guest_bytes, cand.stamp) = (0x2100, 64, 8, 1);
        let branch = runtime_cache_s1::branch_in_reach(0x2000 + 4, 0x2100 + 4).unwrap();
        let mut stats = cache::PromotionStats::default();
        let res = runtime_cache_s1::try_commit_promotion_in(
            5,
            &owner,
            &cand,
            true,
            true,
            true,
            true,
            0,
            1,
            1,
            tok,
            branch,
            192,
            exec::NOP,
            &claims,
            &direct_links,
            || 1, // armed != 0 forces Abandon after commit!
            || false,
            &mut stats,
            |_| 0,
            |_| false,
            |_, _, _| unreachable!(),
            |_, _, _| {},
        );
        assert_eq!(res, runtime_cache_s1::PromoCommit::Abandon);
        assert_eq!(direct_links.load(SeqCst), 1);
        assert_eq!(stats.abandoned_bytes, 192);
        assert_eq!(bytes_counter.load(SeqCst), 192, "abandoned bytes remain charged until flush/reclaim");
        assert!(!runtime_cache_s1::try_reserve_promotion_budget_in(&bytes_counter, budget, 128), "retained charge blocks new reserve beyond budget");

        let hot_set_locks: Vec<AtomicU64> = (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
            .map(|_| AtomicU64::new(u64::MAX))
            .collect();
        let hot_pages: Vec<[AtomicU64; 4]> = (0..cache::store::HOT_PAGES)
            .map(|_| [AtomicU64::new(2), AtomicU64::new(1), AtomicU64::new(0x1000), AtomicU64::new(1)])
            .collect();
        runtime_cache_s1::reclaim_promo_store_in(&bytes_counter, &claims, &samples, &hot_set_locks, &hot_pages);
        assert_eq!(bytes_counter.load(SeqCst), 0);
        assert!(hot_set_locks.iter().all(|w| w.load(SeqCst) == 0));
        assert!(hot_pages.iter().all(|h| h.iter().all(|w| w.load(SeqCst) == 0)));
        assert!(runtime_cache_s1::try_reserve_promotion_budget_in(&bytes_counter, budget, 128));
    }

    #[test]
    fn promotion_peek_next_code_chunk_region_skip_and_limits() {
        use cache::store::{CHUNK_BYTES, CHUNKS_PER_REGION, REGION_CODE, code_start, row_offset};
        use runtime_cache_s1::peek_next_code_chunk;

        let regions = 2u64;
        let code_limit = regions * REGION_CODE;

        // First chunk in region 0 starts at REGION_HEAD.
        let p0 = peek_next_code_chunk(0, code_limit, CHUNKS_PER_REGION, REGION_CODE, regions, 0)
            .expect("chunk 0 available");
        assert_eq!(p0, (0, 0, code_start(0), code_start(0) + CHUNK_BYTES));

        // Region chunk cap skips into region 1 without mutating caller state.
        let p_skip = peek_next_code_chunk(
            CHUNK_BYTES * 2,
            code_limit,
            2,
            REGION_CODE,
            regions,
            0,
        )
        .expect("skips to region 1");
        assert_eq!(
            p_skip,
            (
                REGION_CODE,
                CHUNKS_PER_REGION as usize,
                code_start(1),
                code_start(1) + CHUNK_BYTES,
            )
        );

        // byte_cap clamps row_end and triggers region skip when cur_in_r >= byte_cap.
        let cap = cache::MIN_REGION_CAP;
        let p_cap = peek_next_code_chunk(0, code_limit, CHUNKS_PER_REGION, cap, regions, 0)
            .expect("clamped chunk 0");
        assert_eq!(p_cap.3, code_start(0) + cap.min(CHUNK_BYTES));
        let p_cap_skip = peek_next_code_chunk(cap, code_limit, CHUNKS_PER_REGION, cap, regions, 0)
            .expect("skips past byte_cap to region 1");
        assert_eq!(p_cap_skip.0, REGION_CODE);

        // test_reserved shifts start +64 on the first chunk of the last region.
        let p_res = peek_next_code_chunk(
            REGION_CODE,
            code_limit,
            CHUNKS_PER_REGION,
            REGION_CODE,
            regions,
            1,
        )
        .expect("last region first chunk reserved");
        assert_eq!(p_res.2, row_offset(REGION_CODE) + 64);

        // Exhausted code_limit returns None.
        assert_eq!(
            peek_next_code_chunk(code_limit, code_limit, CHUNKS_PER_REGION, REGION_CODE, regions, 0),
            None
        );
        assert_eq!(
            peek_next_code_chunk(
                code_limit - CHUNK_BYTES + 1,
                code_limit,
                CHUNKS_PER_REGION,
                REGION_CODE,
                regions,
                0
            ),
            None
        );
    }

    #[test]
    fn promotion_chunk_can_reach_slot_requires_min_entry_reach() {
        use super::runtime_cache_s1::{
            DetachedPossibleInput, DetachedRefuse, branch_in_reach, chunk_can_reach_slot,
            preflight_detached_possible,
        };

        let chunk_start = 0x0020_0000u64;
        let chunk_end = 0x0024_0000u64;
        let owner_slot_at = 0x0822_0004u64;

        // `max_entry` (0x0023_fff4) is within -128 MiB of `owner_slot_at`, whereas `min_entry`
        // at chunk start (0x0020_0004 abs / 0x0020_0014 PIC) is out of reach.
        assert!(branch_in_reach(owner_slot_at, 0x0023_fff4).is_some());
        for (is_pic, min_entry, just_short_used, exact_reach_used) in [
            (false, 0x0020_0004u64, 0x0021_fff0u64, 0x0022_0000u64),
            (true, 0x0020_0014u64, 0x0021_ffe0u64, 0x0021_fff0u64),
        ] {
            assert!(branch_in_reach(owner_slot_at, min_entry).is_none());
            assert!(!chunk_can_reach_slot(owner_slot_at, chunk_start, chunk_end, is_pic));
            assert!(!chunk_can_reach_slot(owner_slot_at, just_short_used, chunk_end, is_pic));
            assert!(chunk_can_reach_slot(owner_slot_at, exact_reach_used, chunk_end, is_pic));

            let input = DetachedPossibleInput {
                code_chunk_owned: true,
                chunk_records_count: 1,
                store_code_used: chunk_start,
                store_code_end: chunk_end,
                store_rec_used: cache::FIRST_RECORD_OFFSET,
                store_rec_end: cache::store::RECORD_CHUNK_BYTES,
                owner_slot_at,
                is_pic,
                check_block_at: false,
                oracle_ids_used: 0,
                promo_bytes_used: 0,
                promo_budget_bytes: 1 << 20,
            };
            assert_eq!(preflight_detached_possible(input), Err(DetachedRefuse::BranchOutOfReach));
            assert_eq!(
                preflight_detached_possible(DetachedPossibleInput {
                    store_code_used: exact_reach_used,
                    ..input
                }),
                Ok(())
            );
        }
    }

    #[test]
    fn promotion_preflight_detached_preserves_hot_used_monotonicity() {
        use super::runtime_cache_s1::{DetachedPreflightInput, preflight_detached_in};

        let chunk_start = cache::REGION_HEAD as u64;
        let chunk_end = chunk_start + cache::store::CHUNK_BYTES;
        let mut seg = cache::SegFill::default();
        seg.reset(chunk_start);
        let mut code_used = chunk_start;

        // Open a split segment (`S0`) in `store_code_chunk` so `seg.hot_used` advances into the hot zone.
        let (s0_code, s0_hot) = seg
            .reserve(&mut code_used, chunk_end, cache::store::REGION_CODE, 256, 64)
            .expect("split segment opens");
        assert_ne!(s0_hot, u64::MAX);
        seg.hot_used = s0_hot + 64;
        code_used = s0_code + 256;

        // Subsequent detached fallback placements (`want = 0`) must keep `next_seg.hot_used >= seg.hot_used`
        // so `Block::hot` stays monotonically non-decreasing in `ChunkTable::records` for `block_at_lookup`.
        let layout1 = preflight_detached_in(DetachedPreflightInput {
            code_chunk_owned: true,
            chunk_records_count: 1,
            seg,
            store_code_used: code_used,
            store_code_end: chunk_end,
            store_rec_used: cache::FIRST_RECORD_OFFSET,
            store_rec_end: cache::store::RECORD_CHUNK_BYTES,
            owner_slot_at: s0_code + 4,
            code_size: 48,
            rec_bytes: std::mem::size_of::<cache::Block>() as u64,
            is_pic: false,
            check_block_at: false,
            oracle_ids_used: 0,
            promo_bytes_used: 0,
            promo_budget_bytes: 1 << 20,
        })
        .expect("abs detached fallback preflight");
        assert!(layout1.next_seg.hot_used >= seg.hot_used);
        assert_eq!(layout1.next_seg.hot_used, seg.hot_used);

        let layout2 = preflight_detached_in(DetachedPreflightInput {
            code_chunk_owned: true,
            chunk_records_count: 2,
            seg: layout1.next_seg,
            store_code_used: layout1.code_end,
            store_code_end: chunk_end,
            store_rec_used: layout1.rec_end,
            store_rec_end: cache::store::RECORD_CHUNK_BYTES,
            owner_slot_at: s0_code + 4,
            code_size: 48,
            rec_bytes: std::mem::size_of::<cache::Block>() as u64,
            is_pic: true,
            check_block_at: false,
            oracle_ids_used: 0,
            promo_bytes_used: layout1.promo_bytes,
            promo_budget_bytes: 1 << 20,
        })
        .expect("pic detached fallback preflight");
        assert!(layout2.next_seg.hot_used >= layout1.next_seg.hot_used);

        let hot_table = [
            s0_hot as u32,
            layout1.next_seg.hot_used as u32,
            layout2.next_seg.hot_used as u32,
        ];
        assert!(hot_table.windows(2).all(|w| w[0] <= w[1]));
        let (mut lo, mut hi) = (0usize, hot_table.len());
        let query = (s0_hot + 4) as u32;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if hot_table[mid] <= query {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        assert_eq!(lo.checked_sub(1), Some(0), "binary search finds split S0 hot copy");
    }

    #[test]
    fn retire_page_for_promotion_cas_guards_and_r4_ordering() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
        use super::runtime_cache_s1::retire_page_for_promotion_in;

        let gens = [
            AtomicU32::new(7),
            AtomicU32::new(0xffff),
            AtomicU32::new(0x0001_ffff),
            AtomicU32::new(cache::store::GEN_ROLLED - 1),
            AtomicU32::new(cache::store::GEN_ROLLED),
        ];
        let code_pages = AtomicU64::new(0b1011);

        // 1) CAS success: bumps 7 -> 8, leaves CODE_PAGES intact, and loads CODE_PAGES strictly AFTER bump.
        let mut gen_seen_during_mask_load = 0u32;
        let mask = retire_page_for_promotion_in(&gens, 0x0000, 7, || {
            gen_seen_during_mask_load = gens[0].load(SeqCst);
            code_pages.load(SeqCst)
        });
        assert_eq!(mask, Some(0b1011));
        assert_eq!(gen_seen_during_mask_load, 8, "R4 ordering: PAGE_GENS bump must precede CODE_PAGES load");
        assert_eq!(gens[0].load(SeqCst), 8);
        assert_eq!(code_pages.load(SeqCst), 0b1011, "CODE_PAGES must remain intact");

        // 2) Concurrent external write moved 8 -> 9: CAS expecting 8 fails without double-bumping.
        gens[0].store(9, SeqCst);
        let res = retire_page_for_promotion_in(&gens, 0x0000, 8, || {
            panic!("must not load CODE_PAGES when CAS fails")
        });
        assert_eq!(res, None);
        assert_eq!(gens[0].load(SeqCst), 9, "failed CAS must never bump PAGE_GENS");

        // 3) 16-bit wrap guard: `(old_gen + 1) & 0xffff == 0` aborts without bumping.
        assert_eq!(retire_page_for_promotion_in(&gens, 0x1000, 0xffff, || 1), None);
        assert_eq!(gens[1].load(SeqCst), 0xffff);
        assert_eq!(retire_page_for_promotion_in(&gens, 0x2000, 0x0001_ffff, || 1), None);
        assert_eq!(gens[2].load(SeqCst), 0x0001_ffff);

        // 4) `GEN_ROLLED - 1` and `GEN_ROLLED` guards abort without bumping.
        assert_eq!(
            retire_page_for_promotion_in(&gens, 0x3000, cache::store::GEN_ROLLED - 1, || 1),
            None
        );
        assert_eq!(gens[3].load(SeqCst), cache::store::GEN_ROLLED - 1);
        assert_eq!(
            retire_page_for_promotion_in(&gens, 0x4000, cache::store::GEN_ROLLED, || 1),
            None
        );
        assert_eq!(gens[4].load(SeqCst), cache::store::GEN_ROLLED);
    }

    #[test]
    fn hot_page_state_machine_lifetime_rollback_and_expiry() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
        use super::runtime_cache_s1::{
            hot_page_prefers_fexc_in, record_hot_page_sample_in, retire_page_for_promotion_in,
            service_hot_page_entry_in, service_hot_page_queue_in,
        };

        let entries: Vec<[AtomicU64; 4]> = (0..cache::store::HOT_PAGES)
            .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
            .collect();
        let set_locks: Vec<AtomicU64> = (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
            .map(|_| AtomicU64::new(0))
            .collect();
        let gens: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(5)).collect();
        let cur_gen = |f: u64| gens.get((f >> 12) as usize).map(|g| g.load(SeqCst));
        let epoch = AtomicU64::new(1);
        let get_epoch = || epoch.load(SeqCst);

        let frame_a = 0x2000u64; // page 2, gen = 5
        let mut q0 = cache::HotPageQueue::default();
        let mut q1 = cache::HotPageQueue::default();
        let mut stats0 = cache::PromotionStats::default();
        let mut stats1 = cache::PromotionStats::default();

        let mb_off = cache::store::MULTIBLOCK_OFF;
        // Sample 1: Cold (no prefer_fexc, no stop, no queue).
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q0, &mut stats0, &get_epoch, &cur_gen
        ));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 5, 1));
        assert_eq!((stats0.warm_pages, q0.count, q0.fallback.valid), (0, 0, 0));

        // Sample 2: Warm (immediate prefer_fexc, no stop, no turnover queued).
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q0, &mut stats0, &get_epoch, &cur_gen
        ));
        assert!(hot_page_prefers_fexc_in(&entries, frame_a, 5, 1));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 4, 1), "Warm must not match G - 1");
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 6, 1), "Warm must not match G + 1");
        assert_eq!((stats0.warm_pages, q0.count, q0.fallback.valid), (1, 0, 0));

        // Sample 3 on vCPU 0 (K_hot = 3): TurnoverPending queued on vCPU 0, no fallback stop yet.
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q0, &mut stats0, &get_epoch, &cur_gen
        ));
        assert!(hot_page_prefers_fexc_in(&entries, frame_a, 5, 1));
        assert_eq!((q0.count, q0.fallback.valid, stats0.fallback_stops), (1, 0, 0));

        // Simulate vCPU 0 halted while vCPU 1 runs tight Tier-0 loop on frame_a:
        // Sample 4 on vCPU 1: still < K_hot + F (5), enqueues on vCPU 1, no fallback stop.
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q1, &mut stats1, &get_epoch, &cur_gen
        ));
        assert_eq!((q1.count, q1.fallback.valid, stats1.fallback_stops), (1, 0, 0));

        // Sample 5 on vCPU 1 (K_hot + F = 5): arms vCPU 1's fallback slot and requests Ring::Promote!
        assert!(record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q1, &mut stats1, &get_epoch, &cur_gen
        ));
        assert_eq!((q1.fallback.valid, q1.fallback.frame, q1.fallback.expected_gen), (1, frame_a, 5));
        assert_eq!(stats1.fallback_stops, 1);

        // Repeat sample 6 on vCPU 1 while fallback still armed: still returns true, does not double-count fallback_stops.
        assert!(record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 5, true, 1, 2, 3, 20, 2, &mut q1, &mut stats1, &get_epoch, &cur_gen
        ));
        assert_eq!(stats1.fallback_stops, 1);

        // Service on vCPU 1: verify publish-before-bump reader visibility inside `retire` callback!
        let mut saw_claimed_at_g = false;
        let mut saw_claimed_at_g1 = false;
        let mut saw_claimed_at_g2 = true;
        let retired = service_hot_page_queue_in(
            &entries,
            mb_off,
            &mut q1,
            1,
            &mut stats1,
            &get_epoch,
            &cur_gen,
            |f, g| {
                // Before PAGE_GENS bumps: slot is already `Claimed` at expected_gen = g + 1!
                saw_claimed_at_g = hot_page_prefers_fexc_in(&entries, f, g, 1);
                saw_claimed_at_g1 = hot_page_prefers_fexc_in(&entries, f, g + 1, 1);
                saw_claimed_at_g2 = hot_page_prefers_fexc_in(&entries, f, g + 2, 1);
                retire_page_for_promotion_in(&gens, f, g, || 0).is_some()
            },
        );
        assert!(retired);
        assert!(saw_claimed_at_g, "Claimed(G+1) must be visible to reader at G during publish-to-bump window");
        assert!(saw_claimed_at_g1, "Claimed(G+1) must be visible to reader at G+1");
        assert!(!saw_claimed_at_g2, "Claimed(G+1) must expire at G+2");
        assert_eq!(gens[2].load(SeqCst), 6);
        assert_eq!((stats1.turnover_attempts, stats1.turnover_committed, stats1.turnover_aborted), (1, 1, 0));

        // Promoted(6): active at 5 (brief window) and 6, expired at 7 (genuine external write).
        assert!(hot_page_prefers_fexc_in(&entries, frame_a, 5, 1));
        assert!(hot_page_prefers_fexc_in(&entries, frame_a, 6, 1));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 7, 1));

        // vCPU 0's stale queued entry (expected_gen=5 != cur_gen=6) is discarded without retiring again.
        assert!(!service_hot_page_queue_in(
            &entries,
            mb_off,
            &mut q0,
            1,
            &mut stats0,
            &get_epoch,
            &cur_gen,
            |_, _| panic!("stale queue entry must be discarded before retire"),
        ));
        assert_eq!(stats0.turnover_attempts, 0);

        // External write moves frame_a from 6 -> 7: new TIER0 sample at 7 resets slot cleanly to Cold(7, samples=1).
        gens[2].store(7, SeqCst);
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 7, 1));
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_a, 7, true, 1, 2, 3, 20, 2, &mut q0, &mut stats0, &get_epoch, &cur_gen
        ));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 7, 1), "sample 1 at new gen 7 must stay Cold");

        // Rollback test on frame_b (page 3, gen = 5): external write wins PAGE_GENS -> retire returns false -> rolls back to Cold!
        let frame_b = 0x3000u64;
        for _ in 0..3 {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, frame_b, 5, true, 1, 2, 3, 20, 2, &mut q0, &mut stats0, &get_epoch, &cur_gen
            );
        }
        assert!(hot_page_prefers_fexc_in(&entries, frame_b, 5, 1));
        // Simulate external write bumping PAGE_GENS[3] to 6 right as service_hot_page_entry runs.
        gens[3].store(6, SeqCst);
        let ok = service_hot_page_entry_in(
            &entries,
            mb_off,
            1,
            frame_b,
            5,
            &mut stats0,
            &get_epoch,
            |f, g| retire_page_for_promotion_in(&gens, f, g, || 0).is_some(),
        );
        assert!(!ok);
        assert_eq!((stats0.turnover_attempts, stats0.turnover_committed, stats0.turnover_aborted), (1, 0, 1));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_b, 5, 1), "rollback to Cold must clear prefer_fexc at G");
        assert!(!hot_page_prefers_fexc_in(&entries, frame_b, 6, 1), "rollback to Cold must never leak prefer_fexc to G+1");

        // Warm-only mode (`hot_threshold = 0`) on frame_c (page 4, gen = 5): becomes Warm at 2, never queues turnover or fallback stop.
        let frame_c = 0x4000u64;
        let mut q_warm = cache::HotPageQueue::default();
        let mut st_warm = cache::PromotionStats::default();
        for _ in 0..10 {
            assert!(!record_hot_page_sample_in(
                &entries, &set_locks, frame_c, 5, true, 1, 2, 0, 20, 2, &mut q_warm, &mut st_warm, &get_epoch, &cur_gen
            ));
        }
        assert!(hot_page_prefers_fexc_in(&entries, frame_c, 5, 1));
        assert_eq!((st_warm.warm_pages, q_warm.count, q_warm.fallback.valid, st_warm.fallback_stops), (1, 0, 0, 0));

        // Store epoch increment expires all entries automatically without writing to the table.
        epoch.store(2, SeqCst);
        assert!(!hot_page_prefers_fexc_in(&entries, frame_c, 5, 2));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_a, 6, 2));
    }

    #[test]
    fn hot_page_multi_vcpu_single_winner_cas() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicU32, AtomicU64, Ordering::SeqCst},
        };
        use super::runtime_cache_s1::{record_hot_page_sample_in, service_hot_page_entry_in};

        let entries: Arc<Vec<[AtomicU64; 4]>> = Arc::new(
            (0..cache::store::HOT_PAGES)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
        );
        let set_locks: Vec<AtomicU64> = (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
            .map(|_| AtomicU64::new(0))
            .collect();
        let frame = 0x5000u64;
        let mut q = cache::HotPageQueue::default();
        let mut st = cache::PromotionStats::default();
        for _ in 0..3 {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, frame, 10, true, 1, 2, 3, 20, 2, &mut q, &mut st, &|| 1, &|_| Some(10),
            );
        }

        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let retire_calls = Arc::new(AtomicU32::new(0));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let entries = Arc::clone(&entries);
            let barrier = Arc::clone(&barrier);
            let retire_calls = Arc::clone(&retire_calls);
            handles.push(std::thread::spawn(move || {
                let mut local_stats = cache::PromotionStats::default();
                barrier.wait();
                let won = service_hot_page_entry_in(
                    &entries,
                    cache::store::MULTIBLOCK_OFF,
                    1,
                    frame,
                    10,
                    &mut local_stats,
                    &|| 1,
                    |_, _| {
                        retire_calls.fetch_add(1, SeqCst);
                        true
                    },
                );
                (won, local_stats)
            }));
        }
        let mut winners = 0u64;
        let mut total_attempts = 0u64;
        let mut total_committed = 0u64;
        for h in handles {
            let (won, s) = h.join().unwrap();
            winners += u64::from(won);
            total_attempts += s.turnover_attempts;
            total_committed += s.turnover_committed;
        }
        assert_eq!(winners, 1, "exactly one vCPU may win turnover for (epoch, F, G)");
        assert_eq!(retire_calls.load(SeqCst), 1);
        assert_eq!((total_attempts, total_committed), (1, 1));
    }

    #[test]
    fn hot_page_template_match_filters_tier0_without_masking_fexc() {
        use std::cell::UnsafeCell;
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
        use super::runtime_cache_s1::{MappedPage, find_template};

        let context = 3u64;
        let gpa0 = 0x20_0000u64;
        let rip_tier0 = 0x0000_0000_1000_0100u64;
        let rip_fexc = 0x0000_0000_2000_0100u64;
        let rip_query = 0x0000_0000_3000_0100u64;
        let gens: Vec<AtomicU32> = (0..=(gpa0 >> 12) + 2).map(|_| AtomicU32::new(1)).collect();

        let blocks: Vec<UnsafeCell<cache::Block>> = vec![
            UnsafeCell::new(test_block(0, u64::MAX, u64::MAX, 0, 0, [0, 0], cache::BLOCK_UNREADY)),
            // id 1: TIER0 | RELOCATABLE (placed first in bucket!)
            UnsafeCell::new(test_block(
                rip_tier0,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE | cache::TIER0,
                [1, 0],
                cache::BLOCK_READY,
            )),
            // id 2: fexc RELOCATABLE (placed behind TIER0 in same bucket!)
            UnsafeCell::new(test_block(
                rip_fexc,
                gpa0,
                u64::MAX,
                context,
                cache::RELOCATABLE,
                [1, 0],
                cache::BLOCK_READY,
            )),
            // id 3: TIER0 | TRANSLATION | PIC
            UnsafeCell::new(test_block(
                rip_tier0,
                gpa0,
                u64::MAX,
                context,
                cache::TRANSLATION | cache::PIC | cache::TIER0,
                [1, 0],
                cache::BLOCK_READY,
            )),
            // id 4: fexc TRANSLATION | PIC
            UnsafeCell::new(test_block(
                rip_fexc,
                gpa0,
                u64::MAX,
                context,
                cache::TRANSLATION | cache::PIC,
                [1, 0],
                cache::BLOCK_READY,
            )),
        ];
        let block_by_id = |id: u32| unsafe { &*blocks[id as usize].get() };

        let slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        let table = natemu_abi::shared::Table { slots: &slots, epoch: 1, window: 64 };
        let h = natemu_abi::fkeys::hash(gpa0, rip_query, context);
        let tag = natemu_abi::shared::tag_of(h);
        // Put TIER0 abs (1) AHEAD of fexc abs (2) in the same bucket.
        let i0 = (h as usize) & 63;
        let i1 = (i0 + 1) & 63;
        slots[i0].store(natemu_abi::shared::slot(1, 1, tag), SeqCst);
        slots[i1].store(natemu_abi::shared::slot(2, 1, tag), SeqCst);

        // With allow_tier0 = true: first abs template (TIER0 id 1) wins.
        assert_eq!(
            find_template(&table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, None, true),
            (Some(1), false)
        );
        // With allow_tier0 = false: TIER0 id 1 is skipped and does NOT mask fexc best_abs id 2!
        assert_eq!(
            find_template(&table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, None, false),
            (Some(2), false)
        );

        // Add TIER0 | TRANSLATION (id 3) ahead of fexc abs (id 2): allow_tier0 = false skips id 3 and still finds id 2.
        let i2 = (i0 + 2) & 63;
        slots[i2].store(natemu_abi::shared::slot(3, 1, tag), SeqCst);
        assert_eq!(
            find_template(&table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, None, true),
            (Some(3), false)
        );
        assert_eq!(
            find_template(&table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, None, false),
            (Some(2), false)
        );

        // Add fexc TRANSLATION (id 4): allow_tier0 = false matches fexc TRANSLATION id 4.
        let i3 = (i0 + 3) & 63;
        slots[i3].store(natemu_abi::shared::slot(4, 1, tag), SeqCst);
        assert_eq!(
            find_template(&table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, None, false),
            (Some(4), false)
        );

        // Hint check on empty table: TIER0 hint skipped when allow_tier0 = false, fexc hint honored.
        let empty_slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        let empty_table = natemu_abi::shared::Table { slots: &empty_slots, epoch: 1, window: 64 };
        assert_eq!(
            find_template(&empty_table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, Some(1), false),
            (None, false)
        );
        assert_eq!(
            find_template(&empty_table, block_by_id, rip_query, gpa0, context, cache::PIC_USER, &gens, &|| 0, |_| MappedPage::No, Some(2), false),
            (Some(2), false)
        );
    }

    #[test]
    fn hot_page_sampling_gate_and_legacy_decoupling() {
        use super::runtime_cache_s1::{NominationGate, hot_page_sample_gate_in, nomination_gate_in};

        let make_blk = |flags: u32, hot_size: u32, gpa0: u64, gen0: u32| -> cache::Block {
            let mut b = test_block(0x40_1000, gpa0, u64::MAX, 3, flags, [gen0, 0], cache::BLOCK_READY);
            b.hot_size = hot_size;
            b.code_size = 64;
            b.guest_bytes = 12;
            b
        };

        let plain_tier0 = make_blk(cache::TIER0 | cache::RELOCATABLE, 0, 0x11_0000, 4);
        let copied_split_tier0 = make_blk(cache::TIER0 | cache::RELOCATABLE, 32, 0x12_0000, 5);
        let pic_tier0 = make_blk(cache::TRANSLATION | cache::PIC | cache::TIER0, 0, 0x13_0000, 6);
        let fexc_blk = make_blk(cache::RELOCATABLE, 0, 0x14_0000, 7);

        let mb_off = cache::store::MULTIBLOCK_OFF;
        // Accepts plain TIER0, copied/split TIER0 (hot_size != 0), and TRANSLATION | PIC | TIER0.
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&plain_tier0), true),
            Some((0x11_0000, 4, true))
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&copied_split_tier0), true),
            Some((0x12_0000, 5, true))
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&pic_tier0), true),
            Some((0x13_0000, 6, true))
        );

        // Rejects fexc (non-TIER0) when multiblock == off, dispatch/probe PCs, stale gens, non-hot-page mode, and STEP/TAIL/SYSTEM/INTERPRETED.
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&fexc_blk), true),
            None
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_FEXC, mb_off, false, false, Some(&plain_tier0), true),
            None
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, true, false, Some(&plain_tier0), true),
            None
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, true, Some(&plain_tier0), true),
            None
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&plain_tier0), false),
            None
        );
        for bad_flag in [cache::STEP, cache::TAIL_FLAG, cache::SYSTEM, cache::INTERPRETED, cache::DEAD] {
            let b = make_blk(cache::TIER0 | bad_flag, 0, 0x15_0000, 1);
            assert_eq!(
                hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&b), true),
                None,
                "bad flag {bad_flag:#x} must be rejected"
            );
        }

        // Legacy `nomination_gate_in` explicitly rejects `PROMOTION_HOT_PAGE` even on a SLOTTED block.
        let slotted = make_blk(cache::TIER0 | cache::SLOTTED, 0, 0x16_0000, 1);
        let entry = u64::from(slotted.code) + u64::from(exec::ENTRY_OFFSET);
        assert_eq!(
            nomination_gate_in(
                cache::store::PROMOTION_HOT_PAGE,
                false,
                false,
                Some(&slotted),
                Some(7),
                entry,
                entry,
                slotted.rip,
                true,
                exec::NOP
            ),
            NominationGate::Excluded
        );
    }

    #[test]
    fn hot_page_concurrent_insert_never_duplicates_frame() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicU32, AtomicU64, Ordering::SeqCst},
        };
        use super::runtime_cache_s1::{record_hot_page_sample_in, service_hot_page_entry_in};

        // Find 9 distinct frames mapping to the exact same disjoint 8-way set.
        let target_set = cache::store::hot_page_set(0x10_0000);
        let base = target_set * cache::store::HOT_PAGE_WAYS;
        let mut same_set_frames = Vec::new();
        for pfn in 1u64..100_000 {
            let f = pfn << 12;
            if cache::store::hot_page_set(f) == target_set {
                same_set_frames.push(f);
                if same_set_frames.len() == 9 {
                    break;
                }
            }
        }
        assert_eq!(same_set_frames.len(), 9);
        let target_frame = same_set_frames[8];

        let entries: Arc<Vec<[AtomicU64; 4]>> = Arc::new(
            (0..cache::store::HOT_PAGES)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
        );
        let set_locks: Arc<Vec<AtomicU64>> = Arc::new(
            (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
        );

        let threads = 8usize;
        for round in 0u64..40 {
            let epoch = round + 1;
            // Alternate between:
            // - even rounds: empty 8-way set (all ways are pref1 victims)
            // - odd rounds: 7 ways pre-filled with Warm frames + way 0 transitioning via pref2 / rollback-to-Cold
            if round % 2 == 1 {
                let mut q = cache::HotPageQueue::default();
                let mut st = cache::PromotionStats::default();
                for &f in &same_set_frames[0..8] {
                    for _ in 0..2 {
                        let _ = record_hot_page_sample_in(
                            &entries, &set_locks, f, 5, true, epoch, 2, 3, 20, 2, &mut q, &mut st, &|| epoch, &|_| Some(5),
                        );
                    }
                }
            }

            let way0_gen = Arc::new(AtomicU32::new(5));
            let barrier = Arc::new(Barrier::new(threads));
            let mut handles = Vec::with_capacity(threads);
            for t in 0..threads {
                let entries = Arc::clone(&entries);
                let set_locks = Arc::clone(&set_locks);
                let way0_gen = Arc::clone(&way0_gen);
                let barrier = Arc::clone(&barrier);
                let way0_frame = same_set_frames[0];
                handles.push(std::thread::spawn(move || {
                    let mut q = cache::HotPageQueue::default();
                    let mut st = cache::PromotionStats::default();
                    barrier.wait();
                    if round % 2 == 1 && t == 0 {
                        // Concurrently make way 0 evictable (either pref2 external-write or rolled-back Cold).
                        if round % 4 == 1 {
                            way0_gen.store(6, SeqCst);
                        } else {
                            let _ = service_hot_page_entry_in(
                                &entries,
                                cache::store::MULTIBLOCK_OFF,
                                epoch,
                                way0_frame,
                                5,
                                &mut st,
                                &|| epoch,
                                |_, _| false,
                            );
                        }
                    } else {
                        for _ in 0..4 {
                            let _ = record_hot_page_sample_in(
                                &entries,
                                &set_locks,
                                target_frame,
                                5,
                                true,
                                epoch,
                                2,
                                3,
                                20,
                                2,
                                &mut q,
                                &mut st,
                                &|| epoch,
                                &|f| {
                                    if f == way0_frame {
                                        Some(way0_gen.load(SeqCst))
                                    } else {
                                        Some(5)
                                    }
                                },
                            );
                        }
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }

            // Invariant: at most 1 slot in the 8-way set ever holds `(epoch, target_frame)`.
            let mut matches = 0usize;
            for step in 0..cache::store::HOT_PAGE_WAYS {
                let s = &entries[base + step];
                if s[1].load(SeqCst) == epoch && s[2].load(SeqCst) == target_frame {
                    matches += 1;
                }
            }
            assert!(
                matches <= 1,
                "round {round}: duplicate (epoch={epoch}, frame={target_frame:#x}) slots found: {matches}"
            );
            if round % 2 == 0 {
                assert_eq!(matches, 1, "round {round}: expected target_frame to be inserted into empty set");
            }
            assert!(
                set_locks.iter().all(|w| w.load(SeqCst) == 0),
                "round {round}: leaked set lock bit"
            );
        }
    }

    #[test]
    fn hot_page_seqlock_publish_order_never_exposes_locked_or_misses_warm() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Acquire, SeqCst}},
        };
        use super::runtime_cache_s1::{hot_page_prefers_fexc_in, record_hot_page_sample_in};

        // Find 9 distinct frames in the same disjoint 8-way set:
        // - frames[0..6] stay permanently Warm in ways 2..8
        // - frames[6] is permanently Warm (K_warm = 1) in way 0
        // - frames[7] and frames[8] churn way 1 repeatedly so readers probe an actively churning set!
        let target_set = cache::store::hot_page_set(0x20_0000);
        let base = target_set * cache::store::HOT_PAGE_WAYS;
        let mut same_set = Vec::new();
        for pfn in 1u64..100_000 {
            let f = pfn << 12;
            if cache::store::hot_page_set(f) == target_set {
                same_set.push(f);
                if same_set.len() == 9 {
                    break;
                }
            }
        }
        assert_eq!(same_set.len(), 9);
        let warm_pinned = same_set[6];
        let churn_a = same_set[7];
        let churn_b = same_set[8];

        let entries: Arc<Vec<[AtomicU64; 4]>> = Arc::new(
            (0..cache::store::HOT_PAGES)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
        );
        let set_locks: Arc<Vec<AtomicU64>> = Arc::new(
            (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
        );
        let epoch = 1u64;
        let mut q = cache::HotPageQueue::default();
        let mut st = cache::PromotionStats::default();
        // Pre-fill ways 0..6 with Warm frames (K_warm = 1), leaving way 7 as the churning victim slot.
        for &f in &same_set[0..6] {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, f, 5, true, epoch, 1, 0, 20, 2, &mut q, &mut st, &|| epoch, &|_| Some(5),
            );
        }
        // Install `warm_pinned` at way 6 with `K_warm = 1`.
        let _ = record_hot_page_sample_in(
            &entries, &set_locks, warm_pinned, 5, true, epoch, 1, 0, 20, 2, &mut q, &mut st, &|| epoch, &|_| Some(5),
        );
        assert!(hot_page_prefers_fexc_in(&entries, warm_pinned, 5, epoch));

        let done = Arc::new(AtomicBool::new(false));
        let gen_a = Arc::new(AtomicU32::new(5));
        let gen_b = Arc::new(AtomicU32::new(5));
        let barrier = Arc::new(Barrier::new(3));

        // Writer thread: repeatedly installs `churn_a` (K_warm = 1), expires it, installs `churn_b` (K_warm = 1), expires it
        // in way 7 (same 8-way set!), constantly exercising `HOT_PAGE_LOCKED -> odd -> write -> meta -> even`.
        let w_entries = Arc::clone(&entries);
        let w_locks = Arc::clone(&set_locks);
        let w_done = Arc::clone(&done);
        let w_gen_a = Arc::clone(&gen_a);
        let w_gen_b = Arc::clone(&gen_b);
        let w_bar = Arc::clone(&barrier);
        let writer = std::thread::spawn(move || {
            let mut q = cache::HotPageQueue::default();
            let mut st = cache::PromotionStats::default();
            w_bar.wait();
            for iter in 0u32..10_000 {
                let (frame, g_atom, other_atom) = if iter % 2 == 0 {
                    (churn_a, &w_gen_a, &w_gen_b)
                } else {
                    (churn_b, &w_gen_b, &w_gen_a)
                };
                // Expire the incumbent in way 7 so `frame` evicts and overwrites way 7.
                let other_next = other_atom.fetch_add(1, SeqCst) + 1;
                let g = g_atom.load(SeqCst);
                let _ = record_hot_page_sample_in(
                    &w_entries,
                    &w_locks,
                    frame,
                    g,
                    true,
                    epoch,
                    1,
                    0,
                    20,
                    2,
                    &mut q,
                    &mut st,
                    &|| epoch,
                    &|f| {
                        if f == churn_a {
                            Some(w_gen_a.load(SeqCst))
                        } else if f == churn_b {
                            Some(w_gen_b.load(SeqCst))
                        } else {
                            Some(5)
                        }
                    },
                );
                let _ = other_next;
                // Immediately after K_warm = 1 install returns, reader must see Warm!
                assert!(
                    hot_page_prefers_fexc_in(&w_entries, frame, g, epoch),
                    "K_warm = 1 frame must be visible immediately after install (iter {iter})"
                );
            }
            w_done.store(true, SeqCst);
        });

        // Reader 1: continuously probes pinned `K_warm = 1` frame during 10,000 concurrent churns in the same 8-way set.
        let r1_entries = Arc::clone(&entries);
        let r1_done = Arc::clone(&done);
        let r1_bar = Arc::clone(&barrier);
        let reader1 = std::thread::spawn(move || {
            r1_bar.wait();
            while !r1_done.load(Acquire) {
                assert!(
                    hot_page_prefers_fexc_in(&r1_entries, warm_pinned, 5, epoch),
                    "K_warm = 1 pinned frame spuriously missed Warm under concurrent set churn"
                );
            }
        });

        // Reader 2: continuously probes both churning frames while writer installs/evicts way 7; verifies
        // `hot_page_prefers_fexc_in` never panics/hangs and observes Warm hits across retries.
        let r2_entries = Arc::clone(&entries);
        let r2_done = Arc::clone(&done);
        let r2_bar = Arc::clone(&barrier);
        let reader2 = std::thread::spawn(move || {
            let mut hits = 0u64;
            r2_bar.wait();
            while !r2_done.load(Acquire) {
                if hot_page_prefers_fexc_in(&r2_entries, churn_a, 5, epoch)
                    || hot_page_prefers_fexc_in(&r2_entries, churn_b, 5, epoch)
                {
                    hits += 1;
                }
            }
            hits
        });

        writer.join().unwrap();
        reader1.join().unwrap();
        let _ = reader2.join().unwrap();
        assert!(set_locks.iter().all(|w| w.load(SeqCst) == 0));

        // Deterministic unlock-order test (zero pre-odd false positives):
        // Each round writes into a single slot via `record_hot_page_sample_in` (K_warm = 1) and does NOT begin
        // the next eviction until the reader observes the new `even` seq and verifies `slot[3] != HOT_PAGE_LOCKED`.
        let entries2: Arc<Vec<[AtomicU64; 4]>> = Arc::new(
            (0..cache::store::HOT_PAGES)
                .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
                .collect(),
        );
        let locks2: Arc<Vec<AtomicU64>> = Arc::new(
            (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
        );
        let rounds = 2_000u64;
        let round_gate = Arc::new(AtomicU64::new(0));
        let r_entries2 = Arc::clone(&entries2);
        let r_gate = Arc::clone(&round_gate);
        let verifier = std::thread::spawn(move || {
            let slot = &r_entries2[base];
            for r in 1..=rounds {
                let want_even = r * 2;
                while slot[0].load(Acquire) < want_even {
                    std::hint::spin_loop();
                }
                let s1 = slot[0].load(Acquire);
                let meta = slot[3].load(Acquire);
                assert_eq!(s1, want_even);
                assert_ne!(
                    meta,
                    cache::store::HOT_PAGE_LOCKED,
                    "round {r}: observed HOT_PAGE_LOCKED after even seq {want_even} was published"
                );
                assert_eq!(
                    cache::store::hot_page_state(meta),
                    cache::store::HOT_PAGE_STATE_WARM,
                    "round {r}: K_warm = 1 must be Warm as soon as even seq {want_even} is published"
                );
                assert!(
                    hot_page_prefers_fexc_in(&r_entries2, churn_a, 5, r),
                    "round {r}: hot_page_prefers_fexc_in missed K_warm = 1 immediately after publish"
                );
                r_gate.store(r, SeqCst);
            }
        });
        let mut q2 = cache::HotPageQueue::default();
        let mut st2 = cache::PromotionStats::default();
        for r in 1..=rounds {
            let _ = record_hot_page_sample_in(
                &entries2, &locks2, churn_a, 5, true, r, 1, 0, 20, 2, &mut q2, &mut st2, &|| r, &|_| Some(5),
            );
            while round_gate.load(Acquire) < r {
                std::hint::spin_loop();
            }
        }
        verifier.join().unwrap();
        assert!(locks2.iter().all(|w| w.load(SeqCst) == 0));
    }

    #[test]
    fn stage2_hot_page_region_qualification_and_b1_invariants() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
        use super::runtime_cache_s1::{
            hot_page_prefers_fexc_in, hot_page_prefers_region_in, hot_page_sample_gate_in,
            record_hot_page_sample_in, retire_page_for_promotion_in, service_hot_page_entry_in,
            service_hot_page_queue_in,
        };

        let mb_vc = cache::store::MULTIBLOCK_ON;
        let mb_off = cache::store::MULTIBLOCK_OFF;

        // 1) Sampling gate under MULTIBLOCK_ON: accepts 64-bit fexc (not REGION/DETACHED/bits32), rejects REGION.
        let make_blk = |flags: u32, ctx: u64, gpa0: u64, gen0: u32| -> cache::Block {
            let mut b = test_block(0x40_1000, gpa0, u64::MAX, ctx, flags, [gen0, 0], cache::BLOCK_READY);
            b.code_size = 64;
            b.guest_bytes = 16;
            b
        };
        let fexc64 = make_blk(cache::RELOCATABLE, 3, 0x10_0000, 5);
        let fexc_pic = make_blk(cache::TRANSLATION | cache::PIC, 3, 0x11_0000, 5);
        let region_blk = make_blk(cache::REGION, 3, 0x12_0000, 5);
        let mut cpu32 = test_cpu(0x40_1000);
        cpu32.seg[exec::SREG_CS].attributes =
            cpu32.seg[exec::SREG_CS].attributes & !exec::ATTR_L | exec::ATTR_D;
        let fexc32 = make_blk(cache::RELOCATABLE, cpu32.code_context(), 0x13_0000, 5);

        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_vc, false, false, Some(&fexc64), true),
            Some((0x10_0000, 5, false))
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_vc, false, false, Some(&fexc_pic), true),
            Some((0x11_0000, 5, false))
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_vc, false, false, Some(&region_blk), true),
            None,
            "REGION blocks must never re-sample"
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_vc, false, false, Some(&fexc32), true),
            None,
            "32-bit compat fexc blocks must not sample for Variant C regions"
        );
        assert_eq!(
            hot_page_sample_gate_in(cache::store::PROMOTION_HOT_PAGE, mb_off, false, false, Some(&fexc64), true),
            None,
            "multiblock=off must keep Stage 1 TIER0-only sampling"
        );

        let entries: Vec<[AtomicU64; 4]> = (0..cache::store::HOT_PAGES)
            .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
            .collect();
        let set_locks: Vec<AtomicU64> = (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
            .map(|_| AtomicU64::new(0))
            .collect();
        let gens: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(5)).collect();
        let cur_gen = |f: u64| gens.get((f >> 12) as usize).map(|g| g.load(SeqCst));
        let epoch = AtomicU64::new(1);
        let get_epoch = || epoch.load(SeqCst);

        // 2) Pure-fexc page (e.g. SSE/AVX loop where Tier-0 declines): Cold -> TurnoverPending (K_region=4)
        //    -> bounded fallback stop (K_region+F=6) -> Claimed -> HOT_PAGE_STATE_REGION (never Warm!).
        let frame_fp = 0x2000u64;
        let mut q = cache::HotPageQueue::default();
        let mut st = cache::PromotionStats::default();
        for s in 1..=3 {
            assert!(!record_hot_page_sample_in(
                &entries, &set_locks, frame_fp, 5, false, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen
            ));
            assert!(!hot_page_prefers_fexc_in(&entries, frame_fp, 5, 1), "pure-fexc sample {s} < K_region must stay Cold (not Warm)");
            assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_fp, 5, 1));
            assert_eq!((st.warm_pages, q.count, q.fallback.valid), (0, 0, 0));
        }
        // Sample 4 == K_region: enters TurnoverPending, enqueues, no fallback stop yet.
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_fp, 5, false, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen
        ));
        assert!(hot_page_prefers_fexc_in(&entries, frame_fp, 5, 1));
        assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_fp, 5, 1));
        assert_eq!((st.warm_pages, q.count, q.fallback.valid, st.fallback_stops), (0, 1, 0, 0));
        // Sample 5: still < 6.
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_fp, 5, false, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen
        ));
        assert_eq!((q.fallback.valid, st.fallback_stops), (0, 0));
        // Sample 6 == K_region + F: arms bounded fallback stop!
        assert!(record_hot_page_sample_in(
            &entries, &set_locks, frame_fp, 5, false, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen
        ));
        assert_eq!((q.fallback.valid, st.fallback_stops), (1, 1));
        // Service commits Claimed -> REGION; verify publish-to-bump window for BOTH prefers_region and prefers_fexc!
        let mut claimed_region_g = false;
        let mut claimed_region_g1 = false;
        let mut claimed_region_off = true;
        let mut claimed_fexc_g = false;
        assert!(service_hot_page_queue_in(
            &entries,
            mb_vc,
            &mut q,
            1,
            &mut st,
            &get_epoch,
            &cur_gen,
            |f, g| {
                claimed_region_g = hot_page_prefers_region_in(&entries, mb_vc, f, g, 1);
                claimed_region_g1 = hot_page_prefers_region_in(&entries, mb_vc, f, g + 1, 1);
                claimed_region_off = hot_page_prefers_region_in(&entries, mb_off, f, g + 1, 1);
                claimed_fexc_g = hot_page_prefers_fexc_in(&entries, f, g, 1);
                retire_page_for_promotion_in(&gens, f, g, || 0).is_some()
            },
        ));
        assert!(claimed_region_g && claimed_region_g1 && !claimed_region_off && claimed_fexc_g);
        assert_eq!(gens[2].load(SeqCst), 6);
        assert!(hot_page_prefers_region_in(&entries, mb_vc, frame_fp, 5, 1));
        assert!(hot_page_prefers_region_in(&entries, mb_vc, frame_fp, 6, 1));
        assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_fp, 7, 1));
        assert!(!hot_page_prefers_region_in(&entries, mb_off, frame_fp, 6, 1));
        assert!(hot_page_prefers_fexc_in(&entries, frame_fp, 5, 1));
        assert!(hot_page_prefers_fexc_in(&entries, frame_fp, 6, 1));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_fp, 7, 1));

        // Once in REGION, neither TIER0 nor fexc samples ever re-trigger turnover or fallback stops.
        for is_t0 in [false, true] {
            for _ in 0..10 {
                assert!(!record_hot_page_sample_in(
                    &entries, &set_locks, frame_fp, 6, is_t0, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen
                ));
            }
        }
        assert_eq!((q.count, q.fallback.valid, st.turnover_committed), (0, 0, 1));

        // 3) Mixed page: TIER0 advances Cold -> Warm (K_warm=2), then fexc advances Warm -> TurnoverPending (K_region=4) -> REGION.
        let frame_mix = 0x3000u64;
        let mut qm = cache::HotPageQueue::default();
        let mut stm = cache::PromotionStats::default();
        for _ in 0..2 {
            assert!(!record_hot_page_sample_in(
                &entries, &set_locks, frame_mix, 5, true, 1, 2, 5, 4, 2, &mut qm, &mut stm, &get_epoch, &cur_gen
            ));
        }
        assert!(hot_page_prefers_fexc_in(&entries, frame_mix, 5, 1));
        assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_mix, 5, 1));
        assert_eq!((stm.warm_pages, qm.count), (1, 0));
        // Sample 3 (fexc): stays Warm.
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_mix, 5, false, 1, 2, 5, 4, 2, &mut qm, &mut stm, &get_epoch, &cur_gen
        ));
        assert_eq!(qm.count, 0);
        // Sample 4 (fexc == K_region): Warm -> TurnoverPending!
        assert!(!record_hot_page_sample_in(
            &entries, &set_locks, frame_mix, 5, false, 1, 2, 5, 4, 2, &mut qm, &mut stm, &get_epoch, &cur_gen
        ));
        assert_eq!(qm.count, 1);
        assert!(service_hot_page_queue_in(
            &entries, mb_vc, &mut qm, 1, &mut stm, &get_epoch, &cur_gen,
            |f, g| retire_page_for_promotion_in(&gens, f, g, || 0).is_some()
        ));
        assert!(hot_page_prefers_region_in(&entries, mb_vc, frame_mix, 6, 1));

        // 4) Pure TIER0 page under VARIANT_C: Cold -> Warm -> TurnoverPending -> REGION directly (zero double-turnover!).
        let frame_t0 = 0x4000u64;
        let mut qt = cache::HotPageQueue::default();
        let mut stt = cache::PromotionStats::default();
        for _ in 0..3 {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, frame_t0, 5, true, 1, 2, 3, 20, 2, &mut qt, &mut stt, &get_epoch, &cur_gen
            );
        }
        assert!(service_hot_page_queue_in(
            &entries, mb_vc, &mut qt, 1, &mut stt, &get_epoch, &cur_gen,
            |f, g| retire_page_for_promotion_in(&gens, f, g, || 0).is_some()
        ));
        assert_eq!(stt.turnover_committed, 1);
        assert!(hot_page_prefers_region_in(&entries, mb_vc, frame_t0, 6, 1));

        // 5) Failed retire rolls back Claimed -> Cold so prefers_region never leaks.
        let frame_rb = 0x5000u64;
        let mut qrb = cache::HotPageQueue::default();
        let mut strb = cache::PromotionStats::default();
        for _ in 0..4 {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, frame_rb, 5, false, 1, 2, 3, 4, 2, &mut qrb, &mut strb, &get_epoch, &cur_gen
            );
        }
        assert!(!service_hot_page_entry_in(&entries, mb_vc, 1, frame_rb, 5, &mut strb, &get_epoch, |_, _| false));
        assert_eq!(strb.turnover_aborted, 1);
        assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_rb, 5, 1));
        assert!(!hot_page_prefers_region_in(&entries, mb_vc, frame_rb, 6, 1));
        assert!(!hot_page_prefers_fexc_in(&entries, frame_rb, 5, 1));
    }

    #[test]
    fn stage2_inclusive_block_span_and_top_canonical_page() {
        use super::runtime_cache_s1::{
            block_span, debug_refuses_in, limited_span, lin_keys_span, span_of,
        };

        // 1) Normal REGION with backward header H < A: rip=0x40_1040, span_lo=0x10, guest_bytes=0x50 -> [0x40_1010, 0x40_105f].
        let mut reg = test_block(0x40_1040, 0x5000, u64::MAX, 3, cache::REGION, [1, 0], cache::BLOCK_READY);
        reg.span_lo = 0x10;
        reg.guest_bytes = 0x50;
        reg.region_stops = 1;
        assert_eq!(block_span(&reg), (0x40_1010, 0x40_105f));

        // debug_refuses_in: H (0x40_1010 < rip) refuses even when at_start == false!
        assert!(debug_refuses_in(0x40_1040, &reg, false, true, [0x40_1010].into_iter(), u64::MAX, &[]));
        // Entry rip (0x40_1040) is skipped when at_start == false, refused when at_start == true.
        assert!(!debug_refuses_in(0x40_1040, &reg, false, true, [0x40_1040].into_iter(), u64::MAX, &[]));
        assert!(debug_refuses_in(0x40_1040, &reg, true, true, [0x40_1040].into_iter(), u64::MAX, &[]));
        // Last byte 0x40_105f refuses; byte after (0x40_1060) and byte before (0x40_100f) do not.
        assert!(debug_refuses_in(0x40_1040, &reg, false, true, [0x40_105f].into_iter(), u64::MAX, &[]));
        assert!(!debug_refuses_in(0x40_1040, &reg, false, true, [0x40_1060].into_iter(), u64::MAX, &[]));
        assert!(!debug_refuses_in(0x40_1040, &reg, false, true, [0x40_100f].into_iter(), u64::MAX, &[]));
        // limited_span catches a stop/fence at H < A.
        let (f, l) = block_span(&reg);
        assert!(limited_span([[0x40_1010, 0x40_1011]].into_iter(), f, l));
        assert!(!limited_span([[0x40_100f, 0x40_1010]].into_iter(), f, l));
        assert!(!limited_span([[0x40_1060, 0x40_1061]].into_iter(), f, l));

        // 2) Top canonical page REGION covering through 0xffff_ffff_ffff_ffff inclusive (never wraps!).
        let top_rip = 0xffff_ffff_ffff_f040u64;
        let mut top_reg = test_block(top_rip, 0x6000, u64::MAX, 0, cache::REGION, [1, 0], cache::BLOCK_READY);
        top_reg.span_lo = 0x10;
        top_reg.guest_bytes = 0xff0; // [0xffff_ffff_ffff_f010, 0xffff_ffff_ffff_ffff]
        top_reg.region_stops = 1;
        let (tf, tl) = block_span(&top_reg);
        assert_eq!((tf, tl), (0xffff_ffff_ffff_f010, u64::MAX));
        assert_eq!(lin_keys_span(tf, tl, false), [Some(top_rip >> 12), None]);
        assert_eq!(lin_keys_span(tf, tl, true), [Some(cache::LIN_REGION | (top_rip >> 21)), None]);
        assert!(limited_span([[0xffff_ffff_ffff_f020, 0xffff_ffff_ffff_f021]].into_iter(), tf, tl));
        assert!(limited_span([[0xffff_ffff_ffff_fffe, u64::MAX]].into_iter(), tf, tl));
        assert!(debug_refuses_in(top_rip, &top_reg, false, true, [u64::MAX].into_iter(), u64::MAX, &[]));
        assert!(debug_refuses_in(top_rip, &top_reg, false, true, [0xffff_ffff_ffff_f010].into_iter(), u64::MAX, &[]));
        assert!(!debug_refuses_in(top_rip, &top_reg, false, true, [0xffff_ffff_ffff_f00f].into_iter(), u64::MAX, &[]));

        // 3) Single-block on top canonical page ending at u64::MAX also never wraps.
        let (sf, sl) = span_of(0xffff_ffff_ffff_fff0, 16, 0, false);
        assert_eq!((sf, sl), (0xffff_ffff_ffff_fff0, u64::MAX));
        assert!(limited_span([[0xffff_ffff_ffff_fff4, 0xffff_ffff_ffff_fff5]].into_iter(), sf, sl));
        assert_eq!(lin_keys_span(sf, sl, false), [Some(0xffff_ffff_ffff_f), None]);
    }

    #[test]
    fn guard_forward_checks_dead_pic_stub_on_mismatch_and_never_patches_live() {
        use super::runtime_cache_s1::{ForwardPlan, branch_in_reach, check_stub_in, plan_guard_forward_in};

        let make_guarded = |rip: u64, code: u32, flags: u32| -> cache::Block {
            let mut b = test_block(rip, 0x2a_0000, u64::MAX, 3, flags, [1, 0], cache::BLOCK_READY);
            b.code = code;
            b.code_size = 64;
            b.guest_bytes = 16;
            b
        };

        // Region 0 code offsets (`REGION_HEAD = 0x20_0000`, `guard_lead()` = 80 for PIC, 64 for ABS).
        let dead_pic_code = (cache::REGION_HEAD as u32) + 0x1000;
        let dead_pic = make_guarded(
            0x1_0000_1000,
            dead_pic_code,
            cache::GUARDED | cache::TRANSLATION | cache::PIC | cache::TIER0,
        );
        let dead_pic_stub = u64::from(dead_pic_code) - u64::from(dead_pic.guard_lead());

        let dead_abs_code = (cache::REGION_HEAD as u32) + 0x2000;
        let dead_abs = make_guarded(0x1_0000_1000, dead_abs_code, cache::GUARDED | cache::TIER0);
        let dead_abs_stub = u64::from(dead_abs_code) - u64::from(dead_abs.guard_lead());

        let live_abs = make_guarded(0x1_0000_1000, (cache::REGION_HEAD as u32) + 0x3000, cache::GUARDED);
        let live_pic = make_guarded(
            0x1_0000_2000,
            (cache::REGION_HEAD as u32) + 0x4000,
            cache::GUARDED | cache::TRANSLATION | cache::PIC,
        );
        let live_unguarded = make_guarded(0x1_0000_1000, (cache::REGION_HEAD as u32) + 0x5000, 0);

        // 1) Dead PIC stub + live non-PIC (ABS) block -> CheckNotSuccessor (Part A fallback).
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_abs, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        // 2) Dead non-PIC stub + live PIC block -> CheckNotSuccessor.
        assert_eq!(
            plan_guard_forward_in(&dead_abs, dead_abs_stub, &live_pic, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        // 3) Dead PIC stub + live unguarded block -> CheckNotSuccessor.
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_unguarded, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        // 4) Dead PIC stub + live PIC block (in reach) -> Direct(b live_pic_stub).
        let live_pic_stub = u64::from(live_pic.code) - u64::from(live_pic.guard_lead());
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_pic, false, false, false),
            ForwardPlan::Direct(branch_in_reach(dead_pic_stub, live_pic_stub).unwrap())
        );
        // 5) Dead PIC stub + live PIC block under guard_far_test -> CheckFar.
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_pic, false, false, true),
            ForwardPlan::CheckFar
        );
        // 6) LIVE (not dead by generation) PIC stub + live non-PIC -> Skip (never patch live stub!).
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_abs, true, false, false),
            ForwardPlan::Skip
        );
        // 7) Same block (`dead == live`) -> Skip (never patch).
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &dead_pic, false, false, false),
            ForwardPlan::Skip
        );
        // 7b) Mismatched `source_gpa[0]` or `source_gpa[1]` -> CheckNotSuccessor (never direct-forward across GPAs!).
        let mut live_pic_other_gpa0 = live_pic;
        live_pic_other_gpa0.source_gpa[0] = 0x2b_0000;
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_pic_other_gpa0, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        let mut live_pic_other_gpa1 = live_pic;
        live_pic_other_gpa1.source_gpa[1] = 0x2b_0000;
        assert_eq!(
            plan_guard_forward_in(&dead_pic, dead_pic_stub, &live_pic_other_gpa1, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        let mut live_abs_other_gpa0 = live_abs;
        live_abs_other_gpa0.source_gpa[0] = 0x2b_0000;
        assert_eq!(
            plan_guard_forward_in(&dead_abs, dead_abs_stub, &live_abs_other_gpa0, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );
        let mut live_abs_other_gpa1 = live_abs;
        live_abs_other_gpa1.source_gpa[1] = 0x2b_0000;
        assert_eq!(
            plan_guard_forward_in(&dead_abs, dead_abs_stub, &live_abs_other_gpa1, false, false, false),
            ForwardPlan::CheckNotSuccessor
        );

        // 8) Verify `check_stub_in` patches `b GUARD_MISS` at `stub + 52` (PIC) and `stub + 56` (ABS) to `b slot_at(k)`,
        //    and is idempotent on repeat calls.
        let k = 2usize;
        let slot_off = (cache::DISPATCH + k * cache::DISPATCH_SLOT_BYTES) as u64;
        for (blk, stub, miss_off) in [(&dead_pic, dead_pic_stub, 52u64), (&dead_abs, dead_abs_stub, 56u64)] {
            let at = stub + miss_off;
            let miss_word =
                branch_in_reach(at, cache::store::head_at(at, cache::GUARD_MISS as u64)).unwrap();
            let slot_word = branch_in_reach(at, cache::store::head_at(at, slot_off)).unwrap();
            let stored = std::sync::atomic::AtomicU32::new(miss_word);
            let patched = check_stub_in(
                blk,
                stub,
                k,
                |addr| if addr == at { stored.load(std::sync::atomic::Ordering::SeqCst) } else { 0 },
                |addr, expected, new_word| {
                    addr == at
                        && stored
                            .compare_exchange(
                                expected,
                                new_word,
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                            )
                            .is_ok()
                },
            );
            assert!(patched, "check_stub_in must patch b GUARD_MISS at offset +{miss_off}");
            assert_eq!(
                stored.load(std::sync::atomic::Ordering::SeqCst),
                slot_word,
                "patched word must branch to dispatcher slot {k}"
            );
            // Second call sees `slot_word != miss_word` and is a no-op (does not double-count `guard_checked`).
            let patched_again = check_stub_in(
                blk,
                stub,
                k,
                |addr| if addr == at { stored.load(std::sync::atomic::Ordering::SeqCst) } else { 0 },
                |_, _, _| panic!("must not patch already-checked stub"),
            );
            assert!(!patched_again);
        }
    }

    #[test]
    fn region_answers_positive_negative_gating_and_full_page_isolation() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let mut c = Compiler::with_features(Path::new(&fexc), u64::MAX, None);
        // Loop page with backward entry (`span_lo = 0x10 < entry_off = 0x40`).
        let mut loop_page = vec![0x90u8; 4096];
        let body: &[u8] = &[0x48, 0x83, 0xc0, 0x01, 0x48, 0x83, 0xe9, 0x01, 0x75, 0xf6, 0xc3];
        loop_page[0x10..0x10 + body.len()].copy_from_slice(body);
        // 0x40: jmp -0x32 -> 0x10
        loop_page[0x40..0x42].copy_from_slice(&[0xeb, 0xce]);

        let rip1 = 0x7f12_3456_7040u64;
        let rip2 = 0x7f12_9876_5040u64;
        c.cpl3 = true;
        c.bulk = true;
        c.push_run = true;

        // 1. First compile at rip1: miss -> fexc compiles once, populates RegionAnswers::Admitted.
        let b1 = c.compile_region(&loop_page, rip1, &[], &mut ()).unwrap().expect("admitted region");
        assert_eq!((c.region_compiles, c.region_cache_hits, c.region_declined, c.region_neg_hits), (1, 0, 0, 0));

        // 2. Second request at same VA rip1: cache hit (0 extra fexc compiles).
        let b1_hit = c.compile_region(&loop_page, rip1, &[], &mut ()).unwrap().expect("same-VA hit");
        assert_eq!((c.region_compiles, c.region_cache_hits), (1, 1));
        assert_eq!(b1_hit.object, b1.object);

        // 3. Third request at relocated ASLR VA rip2: relocated cache hit (0 extra fexc compiles)
        //    and byte-identical to a fresh compile at rip2!
        let b2_hit = c.compile_region(&loop_page, rip2, &[], &mut ()).unwrap().expect("relocated hit");
        assert_eq!((c.region_compiles, c.region_cache_hits), (1, 2));
        let mut c_fresh = Compiler::with_features(Path::new(&fexc), u64::MAX, None);
        c_fresh.cpl3 = true;
        c_fresh.bulk = true;
        c_fresh.push_run = true;
        let b2_fresh = c_fresh.compile_region(&loop_page, rip2, &[], &mut ()).unwrap().expect("fresh rip2");
        assert_eq!(b2_hit.object, b2_fresh.object, "relocated RegionAnswers hit must be byte-identical");

        // 4. Full-page isolation: changing 1 byte outside [span_lo..span_hi) must miss cache.
        let mut mod_page = loop_page.clone();
        mod_page[0xf00] ^= 0xff;
        let _ = c.compile_region(&mod_page, rip1, &[], &mut ()).unwrap().expect("modified page");
        assert_eq!((c.region_compiles, c.region_cache_hits), (2, 2));

        // 5. inline_string mismatch must miss cache.
        c.inline_string = false;
        let _ = c.compile_region(&loop_page, rip1, &[], &mut ()).unwrap().expect("inline_string=false");
        assert_eq!((c.region_compiles, c.region_cache_hits), (3, 2));
        c.inline_string = true;

        // 6. Declined straight-line page hits standalone RegionAnswers negative cache across ASLR VAs.
        let mut plain_page = vec![0x90u8; 4096];
        plain_page[0..4].copy_from_slice(&[0x48, 0x83, 0xc0, 0x01]);
        plain_page[4] = 0xc3;
        let d1 = c.compile_region(&plain_page, 0x7f12_3456_8000, &[], &mut ()).unwrap();
        assert!(d1.is_none());
        assert_eq!((c.region_declined, c.region_neg_hits), (1, 0));
        let d2 = c.compile_region(&plain_page, 0x7f12_9876_9000, &[], &mut ()).unwrap();
        assert!(d2.is_none());
        assert_eq!((c.region_declined, c.region_neg_hits), (1, 1));
        // Full-page byte change on declined page misses negative cache.
        plain_page[0xe00] ^= 0x55;
        let d3 = c.compile_region(&plain_page, 0x7f12_9876_9000, &[], &mut ()).unwrap();
        assert!(d3.is_none());
        assert_eq!((c.region_declined, c.region_neg_hits), (2, 1));
    }

    #[test]
    fn hot_page_region_mode_shared_at_and_pic_tier0_to_region_forward() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
        use natemu_abi::shared::Probe;
        use super::runtime_cache_s1::{
            HotPageRegionMode, hot_page_region_mode_in, plan_guard_forward_in, record_hot_page_sample_in,
            retire_page_for_promotion_in, service_hot_page_queue_in, shared_at_ok, template_match,
            ForwardPlan, MappedPage,
        };
        let mb = cache::store::MULTIBLOCK_ON;
        let entries: Vec<[AtomicU64; 4]> = (0..cache::store::HOT_PAGES)
            .map(|_| [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
            .collect();
        let set_locks: Vec<AtomicU64> = (0..cache::store::HOT_PAGE_SET_LOCK_WORDS)
            .map(|_| AtomicU64::new(0))
            .collect();
        let gens: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(5)).collect();
        let cur_gen = |f: u64| gens.get((f >> 12) as usize).map(|g| g.load(SeqCst));
        let epoch = AtomicU64::new(1);
        let get_epoch = || epoch.load(SeqCst);
        let frame = 0x3000u64;
        let mut q = cache::HotPageQueue::default();
        let mut st = cache::PromotionStats::default();
        for _ in 0..4 {
            let _ = record_hot_page_sample_in(
                &entries, &set_locks, frame, 5, false, 1, 2, 3, 4, 2, &mut q, &mut st, &get_epoch, &cur_gen,
            );
        }
        assert_eq!(hot_page_region_mode_in(&entries, mb, frame, 5, 1), HotPageRegionMode::None);
        let mut during_claimed_old = HotPageRegionMode::None;
        let mut during_claimed_new = HotPageRegionMode::None;
        assert!(service_hot_page_queue_in(
            &entries,
            mb,
            &mut q,
            1,
            &mut st,
            &get_epoch,
            &cur_gen,
            |f, g| {
                during_claimed_old = hot_page_region_mode_in(&entries, mb, f, g, 1);
                during_claimed_new = hot_page_region_mode_in(&entries, mb, f, g + 1, 1);
                retire_page_for_promotion_in(&gens, f, g, || 0).is_some()
            },
        ));
        assert_eq!(during_claimed_old, HotPageRegionMode::Claimed);
        assert_eq!(during_claimed_new, HotPageRegionMode::Claimed);
        // After commit to HOT_PAGE_STATE_REGION (expected_gen == 6):
        // observing old gen 5 (publish-before-bump race) -> Claimed; observing gen 6 -> Active; gen 7 -> None.
        assert_eq!(hot_page_region_mode_in(&entries, mb, frame, 5, 1), HotPageRegionMode::Claimed);
        assert_eq!(hot_page_region_mode_in(&entries, mb, frame, 6, 1), HotPageRegionMode::Active);
        assert_eq!(hot_page_region_mode_in(&entries, mb, frame, 7, 1), HotPageRegionMode::None);

        // `template_match` finds `TRANSLATION | PIC | REGION` (when `allow_tier0 = false`), and `shared_at_ok`
        // accepts backward-entry regions (`span_lo < rip & 0xfff`) even near page end (`rip & 0xfff + guest_bytes > 4096`).
        let mut reg = test_block(
            0x7f12_3456_7f80,
            frame,
            u64::MAX,
            3,
            cache::TRANSLATION | cache::PIC | cache::REGION | cache::GUARDED,
            [6, 0],
            cache::BLOCK_READY,
        );
        reg.span_lo = 0x200;
        reg.guest_bytes = 0xe00; // span [0x200..0x1000); 0xf80 + 0xe00 > 4096!
        assert!(shared_at_ok(&reg, 0x7f12_9876_5f80, 0));
        let mut best_abs = None;
        let mut wrong_p1 = false;
        let probe = template_match(
            |_| &reg,
            1,
            0x7f12_9876_5f80,
            frame,
            3,
            cache::PIC_USER,
            &gens,
            &|| 0,
            |_| MappedPage::No,
            &mut best_abs,
            &mut wrong_p1,
            false,
        );
        assert!(matches!(probe, Probe::Match));

        // Dead `GUARDED | PIC | TIER0` stub directly forwards to live `GUARDED | PIC | REGION` stub!
        let mut old_t0 = test_block(
            0x7f12_3456_7f80,
            frame,
            u64::MAX,
            3,
            cache::TRANSLATION | cache::PIC | cache::TIER0 | cache::GUARDED,
            [5, 0],
            cache::BLOCK_READY,
        );
        old_t0.code = 0x2000;
        reg.code = 0x4000;
        let old_stub = u64::from(old_t0.code) - u64::from(old_t0.guard_lead());
        let plan = plan_guard_forward_in(&old_t0, old_stub, &reg, false, false, false);
        assert!(matches!(plan, ForwardPlan::Direct(_)), "expected direct PIC TIER0 -> PIC REGION forward, got {plan:?}");
    }

    #[test]
    fn watchdog_guest_expired_tracks_halts_and_tickless_wakeups() {
        // 1. Real spin hang (never halts, no IRQs delivered): fires on the very first expired window.
        let (mut seen_halts, mut seen_irqs, mut was_halted) = (10, 100, false);
        assert!(watchdog_guest_expired(false, 10, 100, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        // Retry 100 ms later while still spinning: keeps firing.
        assert!(watchdog_guest_expired(false, 10, 100, &mut seen_halts, &mut seen_irqs, &mut was_halted));

        // 2. Idle Linux vCPU waking for a timer tick at the exact sample instant: `halts` advanced -> must NOT fire.
        let (mut seen_halts, mut seen_irqs, mut was_halted) = (10, 100, false);
        assert!(!watchdog_guest_expired(false, 250, 100, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        assert_eq!((seen_halts, seen_irqs, was_halted), (250, 100, false));
        // If it then genuinely hangs for a full window with no further halts or IRQs: fires.
        assert!(watchdog_guest_expired(false, 250, 100, &mut seen_halts, &mut seen_irqs, &mut was_halted));

        // 3. Tickless idle sleep (`halted_now = true`) followed by wakeup 1 ms before the next sample:
        // grants one full awake window rather than false-triggering immediately on wakeup.
        let (mut seen_halts, mut seen_irqs, mut was_halted) = (5, 50, false);
        assert!(!watchdog_guest_expired(true, 6, 50, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        assert_eq!((seen_halts, seen_irqs, was_halted), (6, 50, true));
        // Woke up just before this sample (`halted_now = false`, `halts_now` still 6): cleared `was_halted`, no fire.
        assert!(!watchdog_guest_expired(false, 6, 50, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        assert_eq!((seen_halts, seen_irqs, was_halted), (6, 50, false));
        // If it returns to HLT within the window: still healthy.
        assert!(!watchdog_guest_expired(false, 7, 50, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        // If instead it stays awake and hangs for the full window after waking: fires.
        assert!(watchdog_guest_expired(false, 7, 50, &mut seen_halts, &mut seen_irqs, &mut was_halted));

        // 4. Warm compute-bound Linux vCPU (>60 s in EL0/EL1 without HVC or HLT): `interrupts` advances -> must NOT fire.
        let (mut seen_halts, mut seen_irqs, mut was_halted) = (5, 50, false);
        assert!(!watchdog_guest_expired(false, 5, 15050, &mut seen_halts, &mut seen_irqs, &mut was_halted));
        assert_eq!((seen_halts, seen_irqs, was_halted), (5, 15050, false));
        // If it then locks up with IF=0 (no more IRQs): fires on the next window.
        assert!(watchdog_guest_expired(false, 5, 15050, &mut seen_halts, &mut seen_irqs, &mut was_halted));
    }
}
