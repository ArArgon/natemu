//! Shared objects: host memory natemu writes and another process (the viewer) maps read-only, never mapped into the
//! guest. One POSIX shared-memory object each, unlinked before [`Shared::new`] returns, so only descriptors name it and
//! nothing of it outlives the processes that hold them. The control API hands a client a read-only descriptor
//! (`SCM_RIGHTS`, as `framebuffer` does): a `PROT_WRITE` `MAP_SHARED` mapping of it fails, so no client writes the object.
//!
//! **Layout.** Every object starts with the same 32 bytes, little-endian, then its kind's own header fields, then its
//! data at `header_len`:
//!
//! | Offset | Field | Meaning |
//! |---|---|---|
//! | 0 | `magic` u64 | [`MAGIC`], `NTMSHM01` |
//! | 8 | `kind` u32 | what the object holds ([`KIND_AUDIO`], [`KIND_PRESENT`]) |
//! | 12 | `version` u32 | the kind's layout version |
//! | 16 | `header_len` u64 | where the kind's data starts: a whole number of 16 KiB pages, the kind's choice |
//! | 24 | `seq` u64 | the sequence word; its meaning is the kind's (audio: frames ever written, stored with release after the data; present: a seqlock, odd while the header is being written) |
//!
//! The header is written before the descriptor is handed out and never changes but for `seq` and the kind's own fields;
//! a reader checks `magic`, `kind` and `version` once and stops using an object whose values it does not know. The
//! kind's fields are 8-byte words from offset [`COMMON_LEN`]; [`Shared::word`] gives each as an atomic.
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// `NTMSHM01`, the first word of every shared object.
pub const MAGIC: u64 = u64::from_le_bytes(*b"NTMSHM01");
/// The HDA output ring (`hda`): its version-1 header fields are listed in `hda::ring`.
pub const KIND_AUDIO: u32 = 1;
/// The virtio-gpu present object (docs/superpowers/specs/2026-12-18-virtio-gpu-2d-design.md section 4.5).
pub const KIND_PRESENT: u32 = 2;
/// The common header's length: the kind's fields start here.
pub const COMMON_LEN: u64 = 32;
/// macOS's page size on Apple silicon: header lengths and object sizes are whole pages.
pub const PAGE: u64 = 16 * 1024;
const OFF_MAGIC: u64 = 0;
const OFF_KIND: u64 = 8;
const OFF_HEADER_LEN: u64 = 16;
const OFF_SEQ: u64 = 24;

/// A shared object of `len` bytes mapped read-write in this process, with a read-only descriptor for clients.
pub struct Shared {
    base: *mut u8,
    len: u64,
    header_len: u64,
    /// A read-only descriptor of the object ([`Shared::fd`]).
    fd: OwnedFd,
}
// SAFETY: the mapping is the object's own, unmapped only on drop; header words are accessed as atomics and data bytes
// through raw copies whose ranges are checked.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

fn os_error(what: &str) -> String {
    format!("shared object: {what}: {}", std::io::Error::last_os_error())
}

impl Shared {
    /// A zeroed object of `kind` and `version`: a header of `header_len` bytes (a whole number of [`PAGE`]s, at least
    /// one) and `data_len` bytes of data after it, rounded up to a page. The common header is written.
    pub fn new(kind: u32, version: u32, header_len: u64, data_len: u64) -> crate::Result<Self> {
        if header_len == 0 || header_len % PAGE != 0 {
            return Err(format!("shared object: a header of {header_len} bytes is not a whole number of 16 KiB pages"));
        }
        let len = header_len + data_len.div_ceil(PAGE) * PAGE;
        let name = unique_name();
        // SAFETY: a NUL-terminated name; the mode is the variadic argument O_CREAT takes.
        let rw = unsafe {
            libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint)
        };
        if rw < 0 {
            return Err(os_error("shm_open"));
        }
        // SAFETY: `rw` is a descriptor this call just opened.
        let rw = unsafe { OwnedFd::from_raw_fd(rw) };
        // The object's one size change (macOS allows no other), then the read-only descriptor, then the name goes.
        let opened = if unsafe { libc::ftruncate(rw.as_raw_fd(), len as libc::off_t) } != 0 {
            Err(os_error("ftruncate"))
        } else {
            match unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY) } {
                fd if fd < 0 => Err(os_error("shm_open (read-only)")),
                // SAFETY: as `rw`.
                fd => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
            }
        };
        unsafe { libc::shm_unlink(name.as_ptr()) };
        let fd = opened?;
        // SAFETY: a fresh shared mapping of the whole object.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                rw.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(os_error("mmap"));
        }
        let shared = Shared { base: base.cast(), len, header_len, fd };
        shared.word(OFF_MAGIC).store(MAGIC, Relaxed);
        shared.word(OFF_KIND).store(u64::from(kind) | u64::from(version) << 32, Relaxed);
        shared.word(OFF_HEADER_LEN).store(header_len, Relaxed);
        Ok(shared)
    }
    /// The object's size in bytes (header and data).
    pub fn len(&self) -> u64 {
        self.len
    }
    /// Where the data starts.
    pub fn header_len(&self) -> u64 {
        self.header_len
    }
    /// The data's size in bytes.
    pub fn data_len(&self) -> u64 {
        self.len - self.header_len
    }
    /// The read-only descriptor to hand to another process (a duplicate goes with each control answer).
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
    /// The header word at byte `offset` (8-aligned, inside the header).
    pub fn word(&self, offset: u64) -> &AtomicU64 {
        assert!(offset % 8 == 0 && offset + 8 <= self.header_len, "header word at {offset}");
        // SAFETY: inside the mapping and 8-aligned (the mapping is page-aligned); the object lives as long as `self`.
        unsafe { &*self.base.add(offset as usize).cast::<AtomicU64>() }
    }
    /// The sequence word (offset 24); its meaning is the kind's.
    pub fn seq(&self) -> &AtomicU64 {
        self.word(OFF_SEQ)
    }
    /// Copies `bytes` into the data at byte `offset` of the data (the range must lie inside it). Readers in other
    /// processes may read concurrently; the kind's sequence word says when a range is complete. One writer: the
    /// device that owns the object calls this from one thread at a time. The type does not enforce it (`&self` on a
    /// `Sync` type), so two threads writing at once would be a data race: a second writer must be serialised with the
    /// first by its caller.
    pub fn write_data(&self, offset: u64, bytes: &[u8]) {
        assert!(offset + bytes.len() as u64 <= self.data_len(), "data write of {} bytes at {offset}", bytes.len());
        // SAFETY: inside the mapping's data (checked above); the source is a separate buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.base.add((self.header_len + offset) as usize), bytes.len())
        };
    }
    /// A copy of `len` data bytes at `offset` (tests and diagnostics).
    pub fn read_data(&self, offset: u64, len: usize) -> Vec<u8> {
        assert!(offset + len as u64 <= self.data_len());
        // SAFETY: as `write_data`.
        unsafe { std::slice::from_raw_parts(self.base.add((self.header_len + offset) as usize), len) }.to_vec()
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base.cast(), self.len as usize) };
    }
}

/// `/natemu.<pid>.s<n>`: unique in this process (device memory's names have a `d`, the fexc channels' none), within
/// macOS's 31 bytes.
fn unique_name() -> std::ffi::CString {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let name = format!("/natemu.{}.s{}", std::process::id(), COUNT.fetch_add(1, Relaxed));
    assert!(name.len() <= 31);
    std::ffi::CString::new(name).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(fd: BorrowedFd<'_>, len: u64, prot: i32) -> *mut libc::c_void {
        unsafe { libc::mmap(std::ptr::null_mut(), len as usize, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0) }
    }

    /// The common header as a reader sees it through the read-only descriptor; the data written appears there; a
    /// writable mapping of that descriptor is refused; sizes round up to pages.
    #[test]
    fn a_reader_sees_the_header_and_data_and_cannot_write() {
        let s = Shared::new(KIND_AUDIO, 1, PAGE, 1000).unwrap();
        assert_eq!((s.len(), s.header_len(), s.data_len()), (2 * PAGE, PAGE, PAGE));
        s.write_data(10, b"tone");
        s.seq().store(7, Relaxed);
        s.word(COMMON_LEN).store(48000, Relaxed);
        let p = map(s.fd(), s.len(), libc::PROT_READ);
        assert_ne!(p, libc::MAP_FAILED);
        let words = unsafe { std::slice::from_raw_parts(p.cast::<u64>(), 5) };
        assert_eq!(words, [MAGIC, u64::from(KIND_AUDIO) | 1 << 32, PAGE, 7, 48000]);
        let data = unsafe { std::slice::from_raw_parts(p.cast::<u8>().add(PAGE as usize + 10), 4) };
        assert_eq!(data, b"tone");
        unsafe { libc::munmap(p, s.len() as usize) };
        assert_eq!(map(s.fd(), s.len(), libc::PROT_READ | libc::PROT_WRITE), libc::MAP_FAILED);
        assert_eq!(&MAGIC.to_le_bytes(), b"NTMSHM01");
    }

    /// A header that is not whole pages is refused; two objects have distinct names (both open at once).
    #[test]
    fn headers_are_whole_pages_and_objects_are_distinct() {
        assert!(Shared::new(KIND_PRESENT, 1, 100, 0).err().unwrap().contains("16 KiB pages"));
        assert!(Shared::new(KIND_PRESENT, 1, 0, 0).is_err());
        let (a, b) = (Shared::new(KIND_PRESENT, 1, 4 * PAGE, 0).unwrap(), Shared::new(KIND_AUDIO, 1, PAGE, 0).unwrap());
        a.seq().store(1, Relaxed);
        assert_eq!(b.seq().load(Relaxed), 0);
        assert_eq!(a.data_len(), 0);
    }
}
