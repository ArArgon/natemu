//! Live device memory (docs/design/memory.md): a window, one 64-bit memory BAR that is
//! mostly holes, into which a device thread maps pieces of Mac memory while vCPUs run, and from which it takes them away. The
//! guest reads and writes a mapping natively; a hole answers through the function's `bar_access`.
//!
//! Each mapping gets its own 16 KiB-aligned place in the VM's live pool (`vm::MappingPlan::live`), so its offset in the
//! window needs only the guest's 4 KiB alignment, and its neighbours stay invisible.
use crate::execution::{Backing, LiveTable, Stops, io::{Drops, Pause, Revoked}};
use crate::vm::Machine;
use natemu_abi::execution::{MAX_LIVE_BYTES, cache::{LiveRegion, MAX_LIVE}};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Mutex, atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}}};
use std::time::Duration;

/// A Mac page: what `hv_vm_map` takes.
const PAGE: u64 = 16384;

fn os_error(what: &str) -> String {
    format!("live memory: {what}: {}", std::io::Error::last_os_error())
}
/// Mac memory to place in a window: a shared-memory object, of any process or of our own.
pub struct LiveMemory {
    base: *mut u8,
    len: u64,
}
// SAFETY: the mapping is this value's own, unmapped only on drop; every access through it is an atomic word access.
unsafe impl Send for LiveMemory {}
unsafe impl Sync for LiveMemory {}
impl LiveMemory {
    /// `len` bytes of our own, zeroed.
    pub fn new(len: u64) -> crate::Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let name = format!("/natemu.{}.l{}", std::process::id(), COUNT.fetch_add(1, SeqCst));
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: a fresh object under a name of our own, unlinked at once; its descriptor is owned from here on.
        let fd = unsafe {
            let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint);
            if fd < 0 {
                return Err(os_error("shm_open"));
            }
            libc::shm_unlink(name.as_ptr());
            OwnedFd::from_raw_fd(fd)
        };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len.next_multiple_of(PAGE) as libc::off_t) } != 0 {
            return Err(os_error("ftruncate"));
        }
        Self::from_fd(fd, len)
    }
    /// The first `len` bytes of the shared-memory object `fd` names, which must hold them all: an access past its end
    /// would end the VM. Not a file, which its owner could cut short later (macOS sizes a shared-memory object once).
    pub fn from_fd(fd: OwnedFd, len: u64) -> crate::Result<Self> {
        // SAFETY: a zeroed `stat` is one; the descriptor is ours, and the mapping a fresh one.
        unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            if libc::fstat(fd.as_raw_fd(), &mut stat) != 0 {
                return Err(os_error("fstat"));
            }
            if stat.st_mode & libc::S_IFMT != 0 {
                return Err(format!("live memory: the descriptor (mode {:#o}) is not shared memory", stat.st_mode));
            }
            let host = len.checked_next_multiple_of(PAGE).filter(|_| len != 0 && stat.st_size as u64 >= len);
            let host = host.ok_or_else(|| format!("live memory: {len:#x} bytes of an object of {:#x}", stat.st_size))?;
            let prot = libc::PROT_READ | libc::PROT_WRITE;
            match libc::mmap(std::ptr::null_mut(), host as usize, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0) {
                libc::MAP_FAILED => Err(os_error("mmap")),
                p => Ok(LiveMemory { base: p.cast(), len: host }),
            }
        }
    }
    /// Word `i` (8 bytes).
    pub fn word(&self, i: u64) -> &AtomicU64 {
        assert!(i < self.len / 8);
        // SAFETY: inside the mapping, aligned; shared with the guest, so atomic.
        unsafe { AtomicU64::from_ptr(self.base.cast::<u64>().add(i as usize)) }
    }
    /// Copies the bytes from `at` on into `out`; both `at` and `out`'s length are whole 4-byte pixels.
    pub fn read(&self, at: u64, out: &mut [u8]) {
        assert!(at % 4 == 0 && out.len() % 4 == 0);
        let high = |i: u64| ((self.word(i).load(Relaxed) >> 32) as u32).to_le_bytes();
        let (first, rest) = out.split_at_mut(if at % 8 == 0 { 0 } else { out.len().min(4) });
        if !first.is_empty() {
            first.copy_from_slice(&high(at / 8));
        }
        let mut i = at.div_ceil(8);
        let mut words = rest.chunks_exact_mut(8);
        for w in &mut words {
            w.copy_from_slice(&self.word(i).load(Relaxed).to_le_bytes());
            i += 1;
        }
        let last = words.into_remainder();
        if !last.is_empty() {
            last.copy_from_slice(&(self.word(i).load(Relaxed) as u32).to_le_bytes());
        }
    }
}
impl Drop for LiveMemory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len as usize) };
    }
}

/// Why a mapping was refused; nothing has changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapError {
    /// Not whole 4 KiB pages inside the window and the memory.
    BadRange,
    /// Part of the range is mapped.
    Overlap,
    /// [`MAX_LIVE`] mappings already.
    TableFull,
    /// No gap of the pool is long enough (each mapping takes whole 16 KiB pages of it).
    PoolFull,
    Host(String),
}

/// The mappings of a window and their places in its pool: the bookkeeping, without a VM. `M`: what each mapping holds.
struct Layout<M> {
    window: u64,
    /// In offset order, as the table's entries.
    mappings: Vec<Mapping<M>>,
    /// The pool ranges in use: start to end.
    pool: BTreeMap<u64, u64>,
}
struct Mapping<M> {
    region: LiveRegion,
    memory: M,
}
impl<M> Layout<M> {
    fn new(window: u64) -> Self {
        Layout { window, mappings: Vec::new(), pool: BTreeMap::new() }
    }
    /// The index of the first mapping at or after `offset`.
    fn at(&self, offset: u64) -> usize {
        self.mappings.partition_point(|m| m.region.offset < offset)
    }
    fn find(&self, offset: u64) -> Option<usize> {
        Some(self.at(offset)).filter(|&i| self.mappings.get(i).is_some_and(|m| m.region.offset == offset))
    }
    /// Where `len` bytes at `offset`, backed by `host` bytes, would go: the index and the region. Changes nothing.
    fn place(&self, offset: u64, len: u64, host: u64) -> Result<(usize, LiveRegion), MapError> {
        let end = offset.checked_add(len).filter(|&e| e <= self.window && len != 0 && len <= host);
        let end = end.filter(|_| (offset | len) % 4096 == 0 && host % PAGE == 0).ok_or(MapError::BadRange)?;
        let i = self.at(offset);
        let before = i.checked_sub(1).map_or(0, |i| self.mappings[i].region.offset + self.mappings[i].region.len);
        if before > offset || self.mappings.get(i).is_some_and(|m| m.region.offset < end) {
            return Err(MapError::Overlap);
        }
        if self.mappings.len() == MAX_LIVE {
            return Err(MapError::TableFull);
        }
        // First fit: the first gap before a used range, else after the last.
        let mut pool = 0;
        for (&start, &end) in &self.pool {
            if start - pool >= host {
                break;
            }
            pool = end;
        }
        // (The pool is as long as the window.)
        if self.window - pool < host {
            return Err(MapError::PoolFull);
        }
        Ok((i, LiveRegion { offset, len, pool }))
    }
    fn insert(&mut self, i: usize, region: LiveRegion, host: u64, memory: M) {
        self.pool.insert(region.pool, region.pool + host);
        self.mappings.insert(i, Mapping { region, memory });
    }
    /// The mapping is gone from the VM: its offset and its place in the pool are free again.
    fn remove(&mut self, offset: u64) -> Option<M> {
        let m = self.mappings.remove(self.find(offset)?);
        self.pool.remove(&m.region.pool);
        Some(m.memory)
    }
}

/// What a device thread changes a window with: the running VM.
#[derive(Clone, Copy)]
pub struct Vm<'a> {
    pub backing: &'a Backing,
    pub machine: &'a Machine,
    pub stops: &'a Stops,
}

/// A live window. Its device thread alone maps and unmaps; the PCI bus alone moves it ([`Window::decode`]). No vCPU exit
/// takes `layout`, which the device thread holds while it waits for every vCPU: a device reset, which arrives in a vCPU's
/// exit, is only noted there and done by the thread ([`Window::clear`]).
pub struct Window {
    table: LiveTable,
    layout: Mutex<Layout<LiveMemory>>,
    len: u64,
    stopping: AtomicBool,
}
impl Window {
    /// A window of `len` bytes, all holes, publishing into `table`.
    pub fn new(table: LiveTable, len: u64) -> Self {
        assert!(len.is_power_of_two() && (PAGE..=MAX_LIVE_BYTES).contains(&len));
        Window { table, layout: Mutex::new(Layout::new(len)), len, stopping: AtomicBool::new(false) }
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    /// Where the window decodes, if it does.
    pub fn base(&self) -> Option<u64> {
        Some(self.table.base.load(SeqCst)).filter(|&b| b != 0)
    }
    /// The bus's: the window decodes at `base` from now on (`None`: nowhere). True when that changed; the caller then moves
    /// the region table's `seq`, in the same exit, so no shadow of the old base survives it.
    pub(super) fn decode(&self, base: Option<u64>) -> bool {
        let base = base.unwrap_or(0);
        self.table.base.swap(base, SeqCst) != base
    }
    /// The run is ending: an unmap waiting for the vCPUs gives up. What is still mapped goes with the window, after the VM.
    pub fn stop(&self) {
        self.stopping.store(true, SeqCst);
    }
    pub fn stopped(&self) -> bool {
        self.stopping.load(SeqCst)
    }
    /// Places the first `len` bytes of `memory` at `offset` (4 KiB multiples): the guest sees exactly those. No vCPU stops:
    /// the range was a hole, and a hole of a live window has no shadow.
    pub fn map(&self, vm: Vm, offset: u64, len: u64, memory: LiveMemory) -> Result<(), MapError> {
        let mut layout = self.layout.lock().unwrap();
        let (i, region) = layout.place(offset, len, memory.len)?;
        // SAFETY: `memory` stays in `layout` until its unmap has finished, or past the VM's end (the window outlives it).
        unsafe { vm.machine.map_live(region.pool, memory.base, memory.len) }.map_err(MapError::Host)?;
        let host = memory.len;
        layout.insert(i, region, host, memory);
        self.table.publish(i, layout.mappings[i..].iter().map(|m| m.region));
        Ok(())
    }
    /// The memory mapped at exactly `offset`, for the device to read and write.
    pub fn with<T>(&self, offset: u64, f: impl FnOnce(&LiveMemory) -> T) -> Option<T> {
        let layout = self.layout.lock().unwrap();
        layout.find(offset).map(|i| f(&layout.mappings[i].memory))
    }
    /// Takes the mappings at `offsets` away in one pause: when this returns, no vCPU reaches them and their memory is gone.
    /// [`Revoked::Refused`] or [`Revoked::NotParked`]: every one is still in place, and the caller may try again.
    pub(crate) fn unmap(&self, vm: Vm, offsets: &[u64], timeout: Duration, drops: Drops) -> Result<Pause, Revoked> {
        let mut layout = self.layout.lock().unwrap();
        let mut gone = vec![false; layout.mappings.len()];
        for &offset in offsets {
            let i = layout.find(offset).ok_or_else(|| Revoked::Refused(format!("nothing is mapped at {offset:#x}")))?;
            gone[i] = true;
        }
        let Some(first) = gone.iter().position(|&g| g) else { return Ok(Pause::default()) };
        let split = |keep: bool| layout.mappings.iter().zip(&gone).skip(first).filter(move |(_, g)| **g != keep).map(|(m, _)| m);
        let rest: Vec<_> = split(true).map(|m| m.region).collect();
        let ranges: Vec<_> = split(false).map(|m| (m.region.pool, m.memory.len)).collect();
        let stopping = || self.stopped();
        let mut pause = vm.backing.revoke(vm.machine, vm.stops, timeout, drops, &stopping, || {
            self.table.publish(first, rest.into_iter());
            ranges.iter().try_for_each(|&(pool, len)| vm.machine.unmap_live(pool, len))
        })?;
        for &offset in offsets {
            layout.remove(offset);
        }
        pause.unmapped = offsets.len() as u64;
        Ok(pause)
    }
    /// Takes every mapping away in one pause: a device reset.
    pub(crate) fn clear(&self, vm: Vm, timeout: Duration) -> Result<Pause, Revoked> {
        let offsets: Vec<u64> = self.layout.lock().unwrap().mappings.iter().map(|m| m.region.offset).collect();
        self.unmap(vm, &offsets, timeout, Drops::Needed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: u64 = 1 << 30;
    fn add(l: &mut Layout<()>, offset: u64, len: u64) -> Result<LiveRegion, MapError> {
        let host = len.next_multiple_of(PAGE);
        let (i, region) = l.place(offset, len, host)?;
        l.insert(i, region, host, ());
        Ok(region)
    }

    #[test]
    fn a_bad_range_is_refused() {
        let l = Layout::<()>::new(WINDOW);
        for (offset, len, host) in [
            (0, 0, PAGE),
            (1, 4096, PAGE),
            (0, 4095, PAGE),
            (0, 2 * PAGE, PAGE),
            (WINDOW, 4096, PAGE),
            (WINDOW - 4096, 8192, PAGE),
            (u64::MAX - 4095, 8192, PAGE),
        ] {
            assert_eq!(l.place(offset, len, host), Err(MapError::BadRange), "{offset:#x}+{len:#x}");
        }
        assert!(l.place(WINDOW - 4096, 4096, PAGE).is_ok(), "the last page");
    }

    #[test]
    fn neighbours_share_16_kib_of_the_window_but_not_of_the_pool() {
        let mut l = Layout::new(WINDOW);
        let regions: Vec<_> = [2, 0, 1, 3].map(|k| add(&mut l, k * 4096, 4096).unwrap()).to_vec();
        assert_eq!(regions.iter().map(|r| r.pool).collect::<Vec<_>>(), [0, PAGE, 2 * PAGE, 3 * PAGE]);
        assert!(l.mappings.windows(2).all(|m| m[0].region.offset < m[1].region.offset), "kept in order");
        for (offset, len) in [(0, 4096), (4096, 8192), (3 * 4096, 4096)] {
            assert_eq!(add(&mut l, offset, len), Err(MapError::Overlap));
        }
        assert!(add(&mut l, 4 * 4096, 4096).is_ok());
    }

    #[test]
    fn a_full_table_and_a_full_pool_refuse_and_keep_what_is_there() {
        let mut l = Layout::new(WINDOW);
        for k in 0..MAX_LIVE as u64 {
            add(&mut l, k * 8192, 4096).unwrap();
        }
        assert_eq!(add(&mut l, WINDOW - 4096, 4096), Err(MapError::TableFull));
        assert_eq!(l.mappings.len(), MAX_LIVE);
        assert!(l.remove(8192).is_some() && add(&mut l, WINDOW - 4096, 4096).is_ok());
        // A small window: 4 KiB mappings take 16 KiB of the pool each, so it is full before the window is.
        let mut l = Layout::new(4 * PAGE);
        for k in 0..4 {
            add(&mut l, k * 4096, 4096).unwrap();
        }
        assert_eq!(add(&mut l, 8 * 4096, 4096), Err(MapError::PoolFull));
        assert_eq!(l.mappings.len(), 4);
    }

    /// A guest maps thousands of 4 KiB blobs at once: Mesa's Venus keeps 16 semaphore values in each while submits are pending.
    #[test]
    fn a_window_holds_every_blob_the_3d_device_allows() {
        let mut l = Layout::new(WINDOW);
        for k in 0..crate::display::venus::MAX_BLOBS as u64 {
            assert!(add(&mut l, k * 4096, 4096).is_ok(), "blob {k}");
        }
    }

    /// A place in the pool is given again only once its mapping was removed, which `Window::unmap` does after the pause.
    #[test]
    fn the_pool_is_reused_only_after_a_removal() {
        let mut l = Layout::new(8 * PAGE);
        let [a, b, c] = [0, 1, 2].map(|k| add(&mut l, k * 2 * PAGE, 2 * PAGE).unwrap());
        assert_eq!([a.pool, b.pool, c.pool], [0, 2 * PAGE, 4 * PAGE]);
        assert_eq!(l.place(7 * PAGE, PAGE, PAGE).unwrap().1.pool, 6 * PAGE);
        l.remove(b.offset).unwrap();
        assert_eq!(l.place(7 * PAGE, PAGE, PAGE).unwrap().1.pool, 2 * PAGE, "the gap");
        assert_eq!(l.place(2 * PAGE, 2 * PAGE, 3 * PAGE), Err(MapError::PoolFull), "neither gap holds 3 pages");
        assert!(l.remove(b.offset).is_none());
    }

    #[test]
    fn a_descriptor_must_be_shared_memory_and_long_enough() {
        let object = |len: i64| unsafe {
            let name = std::ffi::CString::new(format!("/natemu.{}.t{len}", std::process::id())).unwrap();
            let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint);
            assert!(fd >= 0 && libc::shm_unlink(name.as_ptr()) == 0 && libc::ftruncate(fd, len) == 0);
            OwnedFd::from_raw_fd(fd)
        };
        let m = LiveMemory::from_fd(object(PAGE as i64), 4096).unwrap();
        assert_eq!(m.len, PAGE);
        m.word(0).store(7, SeqCst);
        assert!(LiveMemory::from_fd(object(PAGE as i64), PAGE + 1).is_err_and(|e| e.contains("of an object of 0x4000")));
        assert!(LiveMemory::from_fd(object(PAGE as i64), 0).is_err());
        assert!(LiveMemory::from_fd(object(PAGE as i64), u64::MAX).is_err());
        let file = OwnedFd::from(std::fs::File::open(std::env::current_exe().unwrap()).unwrap());
        assert!(LiveMemory::from_fd(file, 4096).is_err_and(|e| e.contains("not shared memory")));
    }
}
