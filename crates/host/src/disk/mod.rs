//! Disk backends: the seam between the virtio-blk device (`virtio::block`) and the image formats. The device's
//! workers call a [`DiskBackend`] from several threads at once; [`open`] detects the image's format and returns an
//! [`Image`]: the backend plus what the device offers for it.
use crate::Result;
use std::path::Path;

mod qcow;
mod raw;

/// The workers' calls on an image. Every method may run on the four workers (and a lone read or write on the owner
/// thread) at once: a backend does its own locking.
pub(crate) trait DiskBackend: Send + Sync {
    /// One positioned read: a short count is returned as is.
    fn read(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize>;
    /// One positioned write: a short count is returned as is.
    fn write(&self, buf: &[u8], offset: u64) -> std::io::Result<usize>;
    /// `full`: to stable storage (F_FULLFSYNC, the power-off drain's); otherwise to the host OS (fsync, a guest FLUSH).
    fn sync(&self, full: bool) -> std::io::Result<()>;
    /// A hint: Ok when nothing was freed; freed ranges may then read as zeros.
    fn discard(&self, _offset: u64, _len: u64) -> std::io::Result<()> {
        Ok(())
    }
    /// Afterwards the range reads as zeros; the backend may deallocate it.
    fn write_zeroes(&self, offset: u64, len: u64) -> std::io::Result<()>;
    /// [`Self::write_zeroes`] where the backend's data writes go through `write` (a test wrapper that observes them).
    fn write_zeroes_with(
        &self,
        offset: u64,
        len: u64,
        _write: &dyn Fn(&[u8], u64) -> std::io::Result<usize>,
    ) -> std::io::Result<()> {
        self.write_zeroes(offset, len)
    }
}
impl DiskBackend for Box<dyn DiskBackend> {
    fn read(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        (**self).read(buf, offset)
    }
    fn write(&self, buf: &[u8], offset: u64) -> std::io::Result<usize> {
        (**self).write(buf, offset)
    }
    fn sync(&self, full: bool) -> std::io::Result<()> {
        (**self).sync(full)
    }
    fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
        (**self).discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64) -> std::io::Result<()> {
        (**self).write_zeroes(offset, len)
    }
    fn write_zeroes_with(
        &self,
        offset: u64,
        len: u64,
        write: &dyn Fn(&[u8], u64) -> std::io::Result<usize>,
    ) -> std::io::Result<()> {
        (**self).write_zeroes_with(offset, len, write)
    }
}

/// An opened image and what the device offers for it.
pub(crate) struct Image {
    pub backend: Box<dyn DiskBackend>,
    /// Bytes: a nonzero multiple of 512 for disks, or any byte length for CD-ROMs (0: an empty drive), fixed for the launch.
    pub capacity: u64,
    /// Offer the read-only bit and no flush, discard or write-zeroes.
    pub read_only: bool,
    pub discard: bool,
    pub write_zeroes: bool,
    /// GET_ID's answer.
    pub id: [u8; 20],
}

/// Reads `buf.len()` bytes starting at `offset`, looping over short `DiskBackend::read` returns.
pub(crate) fn read_exact_at(
    backend: &dyn DiskBackend,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    while !buf.is_empty() {
        match backend.read(buf, offset)? {
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "native disk read made zero progress",
                ));
            }
            n if n <= buf.len() => {
                buf = &mut buf[n..];
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| std::io::Error::other("disk offset overflow"))?;
            }
            _ => {
                return Err(std::io::Error::other(
                    "native disk read returned invalid progress",
                ));
            }
        }
    }
    Ok(())
}

/// Writes `buf.len()` bytes starting at `offset`, looping over short `DiskBackend::write` returns.
pub(crate) fn write_exact_at(
    backend: &dyn DiskBackend,
    mut buf: &[u8],
    mut offset: u64,
) -> std::io::Result<()> {
    while !buf.is_empty() {
        match backend.write(buf, offset)? {
            0 => return Err(std::io::Error::other("native disk write made zero progress")),
            n if n <= buf.len() => {
                buf = &buf[n..];
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| std::io::Error::other("disk offset overflow"))?;
            }
            _ => {
                return Err(std::io::Error::other(
                    "native disk write returned invalid progress",
                ));
            }
        }
    }
    Ok(())
}

/// qcow2's magic: "QFI" and 0xfb.
pub(crate) const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";

/// An image format `head` (the first sector) and `tail` (the last) show; `None` is raw.
enum Format {
    Qcow2,
    /// Recognised but not read: the guest would see its container, not a disk.
    Refused(&'static str),
}
fn detect(head: &[u8], tail: &[u8]) -> Option<Format> {
    let name = if head.starts_with(&QCOW2_MAGIC) {
        return Some(Format::Qcow2);
    } else if head.starts_with(b"KDMV") || head.starts_with(b"# Disk DescriptorFile") {
        "VMDK"
    } else if head.starts_with(b"vhdxfile") {
        "VHDX"
    } else if head.get(64..68) == Some(&[0x7f, 0x10, 0xda, 0xbe]) {
        "VDI"
    } else if tail.starts_with(b"conectix") || head.starts_with(b"conectix") {
        "VHD"
    } else if tail.starts_with(b"koly") {
        "DMG"
    } else {
        return None;
    };
    Some(Format::Refused(name))
}

/// Open the image at `path` (`read_only`: shared lock, nothing offered that writes) by its detected format. `backing`
/// names a backing file; only qcow2 has one, and a qcow2 image that names one opens only when it is this file. With
/// `backing`, a writable `path` that does not exist is first created as a new qcow2 overlay over it; a read-only one
/// never is.
pub(crate) fn open(path: &Path, read_only: bool, backing: Option<&Path>) -> Result<Image> {
    open_disk("ID", path, read_only, backing)
}

/// A throw-away overlay over `base` (opened read-only): created in the temporary folder and deleted once open, so only
/// this launch's open file holds the guest's writes and the host frees it at exit, a crash included.
pub(crate) fn open_snapshot(id: &str, base: &Path) -> Result<Image> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let top = std::env::temp_dir().join(format!(
        "natemu-snapshot-{}-{id}-{nanos}.qcow2",
        std::process::id()
    ));
    qcow::create(&top, base)?;
    let image = open_disk(id, &top, false, Some(base));
    let _ = std::fs::remove_file(&top);
    image
}

fn open_detected(
    id: &str,
    path: &Path,
    read_only: bool,
    backing: Option<&Path>,
    cdrom: bool,
) -> Result<Image> {
    let (file, head, tail) = if cdrom {
        raw::inspect_cdrom(path)?
    } else {
        raw::inspect(path, read_only)?
    };
    match detect(&head, &tail) {
        None if backing.is_some() => Err(format!(
            "disk {}: a backing file needs a qcow2 image",
            path.display()
        )),
        None if cdrom => raw::cdrom_image(file, path),
        None => raw::image(file, path, read_only),
        Some(Format::Qcow2) => qcow::image(file, path, read_only, backing, id),
        Some(Format::Refused(name)) => Err(format!(
            "disk {}: this looks like a {name} image; natemu reads raw and qcow2 (qemu-img convert -O qcow2 ...)",
            path.display()
        )),
    }
}

/// [`open`] for the disk with id `id`, which its messages name (the `--set disk.ID.backing` hint).
pub(crate) fn open_disk(
    id: &str,
    path: &Path,
    read_only: bool,
    backing: Option<&Path>,
) -> Result<Image> {
    if let Some(base) = backing
        && std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        if read_only {
            return Err(format!(
                "disk {}: does not exist; a read-only overlay is never created (drop readonly to create it over {})",
                path.display(),
                base.display()
            ));
        }
        qcow::create(path, base)?;
    }
    open_detected(id, path, read_only, backing, false)
}

/// Opens read-only CD-ROM media at `path`, allowing nonzero raw lengths that are smaller than 512 bytes or not
/// sector-aligned while still detecting refused containers and qcow2 images. A file that is gone leaves the drive empty.
pub(crate) fn open_cdrom(id: &str, path: &Path) -> Result<Image> {
    if std::fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        eprintln!("natemu: disk {id}: no file {}: its CD drive is empty", path.display());
        return raw::empty_drive();
    }
    open_detected(id, path, true, None, true)
}

/// Runs `f`, retrying for up to 2 s while it fails with "held by another process". Tests run in threads of one
/// process, and others spawn children (qemu-img, hdiutil): a spawn duplicates every open descriptor in the child
/// until it execs, and a flock is released only when all copies are closed, so an image a test just dropped can
/// look locked for a moment. Test-isolation only (natemu forks nothing around a reopen); tests that expect the
/// lock refusal must not use it.
#[cfg(test)]
pub(crate) fn retry_lock<T>(mut f: impl FnMut() -> crate::Result<T>) -> crate::Result<T> {
    let start = std::time::Instant::now();
    loop {
        match f() {
            Err(e)
                if e.contains("held by another process")
                    && start.elapsed() < std::time::Duration::from_secs(2) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("natemu-disk-{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }
    fn image(len: usize, at: usize, magic: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[at..at + magic.len()].copy_from_slice(magic);
        bytes
    }
    fn error(bytes: &[u8], name: &str) -> String {
        let path = temp(name, bytes);
        let result = open(&path, false, None);
        std::fs::remove_file(&path).unwrap();
        result.err().expect("refused")
    }
    #[test]
    fn detection_refuses_other_containers() {
        for (bytes, name) in [
            (image(4096, 0, b"KDMV"), "VMDK"),
            (image(4096, 0, b"vhdxfile"), "VHDX"),
            (image(4096, 64, &[0x7f, 0x10, 0xda, 0xbe]), "VDI"),
            (image(4096, 4096 - 512, b"conectix"), "VHD"),
            (image(4096, 4096 - 512, b"koly"), "DMG"),
        ] {
            let e = error(&bytes, name);
            assert!(
                e.contains(&format!("looks like a {name} image")) && e.contains("qemu-img convert"),
                "{e}"
            );
        }
    }
    #[test]
    fn anything_else_is_raw_and_a_backing_file_needs_qcow2() {
        let path = temp("raw", &image(4096, 0, b"ISO9660 or anything"));
        let image = open(&path, false, None).unwrap();
        assert!(!image.read_only && image.discard && image.write_zeroes && image.capacity == 4096);
        drop(image);
        assert!(open(&path, false, Some(&path)).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn open_cdrom_accepts_tiny_and_unaligned_raw_while_open_disk_rejects_them() {
        for (name, bytes) in [
            ("tiny1", vec![0xab; 1]),
            ("tiny100", vec![0xcd; 100]),
            ("unaligned700", vec![0xef; 700]),
            ("unaligned2051", vec![0x5a; 2051]),
        ] {
            let path = temp(name, &bytes);
            assert!(open_disk("d0", &path, true, None).is_err(), "{name}");
            let img = open_cdrom("cd0", &path).unwrap();
            assert_eq!(img.capacity, bytes.len() as u64);
            assert!(img.read_only && !img.discard && !img.write_zeroes);
            let mut got = vec![0u8; bytes.len()];
            read_exact_at(&*img.backend, &mut got, 0).unwrap();
            assert_eq!(got, bytes);
            drop(img);
            std::fs::remove_file(&path).unwrap();
        }
        // Empty files and refused containers are still rejected for CD-ROMs.
        let empty = temp("cd-empty", &[]);
        assert!(open_cdrom("cd0", &empty).is_err());

        // A file that is not there: an empty drive. A disk's is an error.
        let gone = empty.with_file_name("gone.iso");
        let img = open_cdrom("cd0", &gone).unwrap();
        assert_eq!((img.capacity, img.read_only), (0, true));
        assert!(open_disk("d0", &gone, true, None).is_err());
        std::fs::remove_file(&empty).unwrap();

        let vmdk = temp("cd-vmdk", &image(64, 0, b"KDMV"));
        let e = open_cdrom("cd0", &vmdk).err().unwrap();
        assert!(e.contains("VMDK"), "{e}");
        std::fs::remove_file(&vmdk).unwrap();
    }

    #[test]
    fn exact_helpers_loop_across_short_transfers_and_fail_on_zero_progress() {
        use std::sync::Mutex;
        struct ShortBackend {
            data: Mutex<Vec<u8>>,
            max_chunk: usize,
            oversize: bool,
        }
        impl DiskBackend for ShortBackend {
            fn read(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
                if self.oversize {
                    return Ok(buf.len() + 1);
                }
                let data = self.data.lock().unwrap();
                let start = offset as usize;
                if start >= data.len() || self.max_chunk == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(self.max_chunk).min(data.len() - start);
                buf[..n].copy_from_slice(&data[start..start + n]);
                Ok(n)
            }
            fn write(&self, buf: &[u8], offset: u64) -> std::io::Result<usize> {
                if self.oversize {
                    return Ok(buf.len() + 1);
                }
                let mut data = self.data.lock().unwrap();
                let start = offset as usize;
                if start >= data.len() || self.max_chunk == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(self.max_chunk).min(data.len() - start);
                data[start..start + n].copy_from_slice(&buf[..n]);
                Ok(n)
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                Ok(())
            }
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
        }

        let pattern: Vec<u8> = (0..17u8).collect();
        let backend = ShortBackend {
            data: Mutex::new(vec![0; 32]),
            max_chunk: 3,
            oversize: false,
        };
        write_exact_at(&backend, &pattern, 5).unwrap();
        let mut out = vec![0; pattern.len()];
        read_exact_at(&backend, &mut out, 5).unwrap();
        assert_eq!(out, pattern);

        let stalled = ShortBackend {
            data: Mutex::new(vec![0; 16]),
            max_chunk: 0,
            oversize: false,
        };
        assert_eq!(
            read_exact_at(&stalled, &mut out[..4], 0).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            write_exact_at(&stalled, &[1; 4], 0).unwrap_err().kind(),
            std::io::ErrorKind::Other
        );

        let bogus = ShortBackend {
            data: Mutex::new(vec![0; 16]),
            max_chunk: 1,
            oversize: true,
        };
        assert_eq!(
            read_exact_at(&bogus, &mut out[..4], 0).unwrap_err().kind(),
            std::io::ErrorKind::Other
        );
        assert_eq!(
            write_exact_at(&bogus, &[1; 4], 0).unwrap_err().kind(),
            std::io::ErrorKind::Other
        );
    }
}
