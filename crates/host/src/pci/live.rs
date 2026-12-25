//! Live device memory (docs/superpowers/plans/2026-12-24-live-device-memory-plan.md): a window, one 64-bit memory BAR that is
//! mostly holes, into which a device thread maps pieces of Mac memory while vCPUs run, and from which it takes them away. The
//! guest reads and writes a mapping natively; a hole answers through the function's `bar_access`.
//!
//! Each mapping gets its own 16 KiB-aligned place in the VM's live pool (`vm::MappingPlan::live`), so its offset in the
//! window needs only the guest's 4 KiB alignment, and its neighbours stay invisible.
use crate::execution::{Backing, LiveTable, Stops, io::{Drops, Pause, Revoked}};
use crate::vm::Machine;
use natemu_abi::execution::{LIVE_BYTES, cache::{LiveRegion, MAX_LIVE}};
use std::sync::{Mutex, atomic::{AtomicU64, Ordering::SeqCst}};
use std::time::Duration;

/// A Mac page: what `hv_vm_map` takes.
const PAGE: u64 = 16384;

/// Mac memory to place in a window: a shared-memory object of its own, zeroed.
pub struct LiveMemory {
    base: *mut u8,
    len: u64,
}
// SAFETY: the mapping is the object's own, unmapped only on drop; every access through it is a volatile word access.
unsafe impl Send for LiveMemory {}
unsafe impl Sync for LiveMemory {}
impl LiveMemory {
    pub fn new(len: u64) -> crate::Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let len = len.next_multiple_of(PAGE);
        let error = |what: &str| format!("live memory: {what}: {}", std::io::Error::last_os_error());
        let name = format!("/natemu.{}.l{}", std::process::id(), COUNT.fetch_add(1, SeqCst));
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: a fresh object of our own: opened, unlinked, sized, mapped, its descriptor closed.
        unsafe {
            let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint);
            if fd < 0 {
                return Err(error("shm_open"));
            }
            libc::shm_unlink(name.as_ptr());
            let base = if libc::ftruncate(fd, len as libc::off_t) != 0 {
                Err(error("ftruncate"))
            } else {
                match libc::mmap(std::ptr::null_mut(), len as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) {
                    libc::MAP_FAILED => Err(error("mmap")),
                    p => Ok(p.cast()),
                }
            };
            libc::close(fd);
            Ok(LiveMemory { base: base?, len })
        }
    }
    /// Word `i` (8 bytes).
    pub fn word(&self, i: u64) -> &AtomicU64 {
        assert!(i < self.len / 8);
        // SAFETY: inside the mapping, aligned; shared with the guest, so atomic.
        unsafe { AtomicU64::from_ptr(self.base.cast::<u64>().add(i as usize)) }
    }
}
impl Drop for LiveMemory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len as usize) };
    }
}

/// What a device thread changes a window with: the running VM.
#[derive(Clone, Copy)]
pub struct Vm<'a> {
    pub backing: &'a Backing,
    pub machine: &'a Machine,
    pub stops: &'a Stops,
}

struct Mapping {
    region: LiveRegion,
    memory: LiveMemory,
}
/// A live window. Its device thread alone maps and unmaps; the PCI bus alone moves it ([`Window::decode`]). No vCPU exit
/// takes `mappings`.
pub struct Window {
    table: LiveTable,
    len: u64,
    mappings: Mutex<[Option<Mapping>; MAX_LIVE]>,
}
impl Window {
    /// A window of `len` bytes, all holes, publishing into `table`.
    pub fn new(table: LiveTable, len: u64) -> Self {
        assert!(len.is_power_of_two() && len <= LIVE_BYTES);
        Window { table, len, mappings: Default::default() }
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    /// The bus's: the window decodes at `base` from now on (`None`: nowhere). True when that changed; the caller then moves
    /// the region table's `seq`, in the same exit, so no shadow of the old base survives it.
    pub(super) fn decode(&self, base: Option<u64>) -> bool {
        let base = base.unwrap_or(0);
        self.table.base.swap(base, SeqCst) != base
    }
    /// Places `memory` at `offset`, `len` bytes of it (4 KiB multiples). No vCPU stops: the range was a hole, and a hole of
    /// a live window has no shadow.
    pub fn map(&self, vm: Vm, offset: u64, len: u64, memory: LiveMemory) -> crate::Result<()> {
        let end = offset.checked_add(len).filter(|&e| e <= self.len && len != 0 && (offset | len) % 4096 == 0 && len <= memory.len);
        let end = end.ok_or_else(|| format!("live window: a bad range {offset:#x}+{len:#x}"))?;
        let mut mappings = self.mappings.lock().unwrap();
        let used = || mappings.iter().flatten();
        if used().any(|m| m.region.offset < end && offset < m.region.offset + m.region.len) {
            return Err(format!("live window: {offset:#x}+{len:#x} overlaps a mapping"));
        }
        let slot = mappings.iter().position(Option::is_none).ok_or("live window: the table is full")?;
        // First fit: 0, or the end of some mapping.
        let pool = std::iter::once(0)
            .chain(used().map(|m| m.region.pool + m.memory.len))
            .filter(|&p| p + memory.len <= LIVE_BYTES)
            .filter(|&p| used().all(|m| p + memory.len <= m.region.pool || m.region.pool + m.memory.len <= p))
            .min()
            .ok_or("live window: the pool is full")?;
        // SAFETY: `memory` lives in `mappings` until its unmap, or past the VM's end (the window outlives the run).
        unsafe { vm.machine.map_live(pool, memory.base, memory.len)? };
        let region = LiveRegion { offset, len, pool };
        self.table.set(slot, region);
        mappings[slot] = Some(Mapping { region, memory });
        Ok(())
    }
    /// The memory mapped at exactly `offset`, for the device to read and write.
    pub fn with<T>(&self, offset: u64, f: impl FnOnce(&LiveMemory) -> T) -> crate::Result<T> {
        let mappings = self.mappings.lock().unwrap();
        let m = mappings.iter().flatten().find(|m| m.region.offset == offset);
        Ok(f(&m.ok_or_else(|| format!("live window: nothing at {offset:#x}"))?.memory))
    }
    /// Takes the mapping at `offset` away: when this returns, no vCPU reaches it and its memory is gone.
    pub(crate) fn unmap(&self, vm: Vm, offset: u64, timeout: Duration, drops: Drops) -> Result<Pause, Revoked> {
        let mut mappings = self.mappings.lock().unwrap();
        let at = |m: &Option<Mapping>| m.as_ref().is_some_and(|m| m.region.offset == offset);
        let slot = mappings.iter().position(at).ok_or_else(|| Revoked::NotParked(format!("nothing at {offset:#x}")))?;
        let m = mappings[slot].as_ref().unwrap();
        let (pool, len) = (m.region.pool, m.memory.len);
        let pause = vm.backing.revoke(vm.machine, vm.stops, timeout, drops, || {
            self.table.set(slot, LiveRegion::default());
            vm.machine.unmap_live(pool, len)
        })?;
        mappings[slot] = None;
        Ok(pause)
    }
}
