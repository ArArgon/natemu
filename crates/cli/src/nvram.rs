//! A UEFI boot's variables file (`[boot.uefi] nvram`, docs/configuration.md "Booting through UEFI"): the firmware's
//! variables kept for one VM from one start of the machine to the next.
//!
//! OVMF without a flash device (natemu's machine has none) keeps its variables in RAM: EmuVariableFvbRuntimeDxe copies
//! the image's variable region (`PcdOvmfFlashNvStorageVariableBase`, the image's first firmware volume) into a block
//! PlatformPei reserved (`PcdEmuVariableNvStoreReserved`) at every cold boot, and every `SetVariable` afterwards, the
//! operating system's at runtime included, lands in that block (edk2-stable202608 `OvmfPkg/EmuVariableFvbRuntimeDxe/Fvb.c`
//! 780-830). So natemu gives the firmware the file's contents as that region ([`Nvram::patch`]) and, whenever a run of
//! the machine ends, finds the block in guest RAM ([`find_store`]) and writes it back to the file ([`Nvram::save`]).
//! Nothing is written while the machine runs: a natemu killed outright loses that run's changes.
//!
//! The block is told by its header, as the firmware's own check does (`ValidateFvHeader`): a firmware volume at a page
//! boundary with the NV-data volume's GUID, a valid header checksum, the length of this firmware's region, and the
//! variable store's header after it (formatted, healthy). Exactly one such block must be in RAM; none or several and
//! the file is left as it was. The file is the VM's alone while natemu runs: an exclusive lock, refused at once when
//! another natemu holds it.
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{FV_GUID, FV_LENGTH, FV_SIGNATURE, NV_DATA_FV};

/// `EFI_FIRMWARE_VOLUME_HEADER` (PI 1.8 volume 3, 3.2.1): `HeaderLength`, `Checksum`, `Revision`.
const FV_HEADER_LENGTH: std::ops::Range<usize> = 48..50;
const FV_REVISION: usize = 55;
/// The header up to and including its first block-map entry and the terminating zero entry.
const FV_HEADER_MIN: usize = 72;
/// `VARIABLE_STORE_HEADER` (edk2 `MdeModulePkg/Include/Guid/VariableFormat.h`): signature GUID, `Size`, `Format`, `State`.
const STORE_HEADER: usize = 28;
const STORE_FORMATTED: u8 = 0x5a;
const STORE_HEALTHY: u8 = 0xfe;
/// `gEfiAuthenticatedVariableGuid` (AAF32C78-947B-439A-A180-2E144EC37792) and `gEfiVariableGuid`
/// (DDCF3616-3275-4164-98B6-FE85707FFE7D) as stored: the two variable-store formats.
const AUTH_STORE: [u8; 16] = [0x78, 0x2c, 0xf3, 0xaa, 0x7b, 0x94, 0x9a, 0x43, 0xa1, 0x80, 0x2e, 0x14, 0x4e, 0xc3, 0x77, 0x92];
const PLAIN_STORE: [u8; 16] = [0x16, 0x36, 0xcf, 0xdd, 0x75, 0x32, 0x64, 0x41, 0x98, 0xb6, 0xfe, 0x85, 0x70, 0x7f, 0xfe, 0x7d];
const PAGE: u64 = 4096;

/// The length of an image's variable region: its first firmware volume's (the image is a checked UEFI image,
/// `uefi_image`, which starts with the NV-data volume).
pub fn region_len(image: &[u8]) -> usize {
    u64::from_le_bytes(image[FV_LENGTH].try_into().unwrap()) as usize
}

/// The header length of `bytes`' firmware volume when its header is the variable region's for a region of `len` bytes:
/// the NV-data GUID, the signature, revision 2, this length, an even header length that holds the block map, a zero
/// checksum over the header (PI's rule: the 16-bit words sum to 0). `None` otherwise.
fn fv_header(bytes: &[u8], len: usize) -> Option<usize> {
    if bytes.len() < FV_HEADER_MIN || bytes[FV_GUID] != NV_DATA_FV || &bytes[FV_SIGNATURE] != b"_FVH" || bytes[FV_REVISION] != 2 {
        return None;
    }
    if u64::from_le_bytes(bytes[FV_LENGTH].try_into().unwrap()) != len as u64 {
        return None;
    }
    let header = u16::from_le_bytes(bytes[FV_HEADER_LENGTH].try_into().unwrap()) as usize;
    if header < FV_HEADER_MIN || header % 2 != 0 || header + STORE_HEADER > len || header > bytes.len() {
        return None;
    }
    let sum = bytes[..header].chunks(2).fold(0u16, |s, w| s.wrapping_add(u16::from_le_bytes([w[0], w[1]])));
    (sum == 0).then_some(header)
}

/// Whether `bytes` (at least the header and the store header) begin a variable region of `len` bytes: [`fv_header`],
/// then the variable store's header after it, one of the two formats, its size within the region, formatted and healthy.
fn valid_store(bytes: &[u8], len: usize) -> bool {
    let Some(header) = fv_header(bytes, len) else { return false };
    let Some(store) = bytes.get(header..header + STORE_HEADER) else { return false };
    let size = u32::from_le_bytes(store[16..20].try_into().unwrap()) as usize;
    (store[..16] == AUTH_STORE || store[..16] == PLAIN_STORE)
        && size >= STORE_HEADER
        && header + size <= len
        && store[20] == STORE_FORMATTED
        && store[21] == STORE_HEALTHY
}

/// What [`find_store`] found in guest RAM.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// One variable region, at this guest-physical address.
    One(u64),
    /// None.
    None,
    /// More than one, at these addresses: which is the firmware's is not known.
    Many(Vec<u64>),
}

/// The firmware's variable region of `len` bytes in guest RAM (`ranges`: each RAM region's start and size; `read` copies
/// guest bytes at an address, false when they are not all RAM): every page boundary is looked at, a region found is
/// skipped as a whole (its fault-tolerant-write spare holds a copy of its header after a reclaim).
pub fn find_store(ranges: &[(u64, u64)], read: impl Fn(u64, &mut [u8]) -> bool, len: usize) -> Found {
    let mut found = Vec::new();
    let mut head = [0u8; 64];
    for &(base, size) in ranges {
        let end = base + size;
        let mut gpa = base.next_multiple_of(PAGE);
        while gpa + len as u64 <= end {
            // The GUID and signature first: one 64-byte read per page.
            if read(gpa, &mut head) && head[FV_GUID] == NV_DATA_FV && &head[FV_SIGNATURE] == b"_FVH" {
                let mut header = vec![0u8; FV_HEADER_MIN.max(u16::from_le_bytes(head[FV_HEADER_LENGTH].try_into().unwrap()) as usize) + STORE_HEADER];
                if read(gpa, &mut header) && valid_store(&header, len) {
                    found.push(gpa);
                    gpa = (gpa + len as u64).next_multiple_of(PAGE);
                    continue;
                }
            }
            gpa += PAGE;
        }
    }
    match found.len() {
        0 => Found::None,
        1 => Found::One(found[0]),
        _ => Found::Many(found),
    }
}

/// The VM's variables file, locked for this natemu, and its contents as the firmware gets them.
pub struct Nvram {
    path: PathBuf,
    /// The file open and locked (exclusive). Replaced by the new file at each [`Nvram::save`], locked before it is
    /// renamed into place, so the name always has a locked file behind it.
    file: File,
    contents: Vec<u8>,
}

/// A file's identity (device, inode).
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// `path` with `.natemu-PID.tmp` appended in the same folder (a rename within one file system).
fn temp_beside(path: &Path, what: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".natemu-{}-{what}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// Writes `bytes` to a new file at `temp`, synced, and locks it.
fn write_locked(temp: &Path, bytes: &[u8]) -> std::io::Result<File> {
    let _ = std::fs::remove_file(temp); // left by an earlier process of this id that was killed: no live process has it
    let mut file = File::options().read(true).write(true).create_new(true).open(temp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(e) = written.and_then(|()| file.try_lock().map_err(std::io::Error::from)) {
        let _ = std::fs::remove_file(temp);
        return Err(e);
    }
    Ok(file)
}

/// Syncs the folder of `path`, so a rename or link in it is on disk.
fn sync_folder(path: &Path) {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Ok(dir) = File::open(folder) {
        let _ = dir.sync_all();
    }
}

impl Nvram {
    /// Opens the variables file at `path` for a firmware whose variable region is `region` (the image's first `len`
    /// bytes), creating it from `region` on first use, and locks it. Refused: a file another natemu holds, a file that is
    /// not a variable region of this firmware's length (another build's, or not one at all), and one of the firmware's
    /// own files (`inputs`), which natemu never writes.
    pub fn open(path: &Path, region: &[u8], inputs: &[&Path]) -> natemu::Result<Nvram> {
        let err = |e: &dyn std::fmt::Display| format!("boot.uefi: nvram {}: {e}", path.display());
        for input in inputs {
            if let (Ok(a), Ok(b)) = (std::fs::metadata(path), std::fs::metadata(input)) {
                if identity(&a) == identity(&b) {
                    return Err(format!(
                        "boot.uefi: nvram {} is the firmware's own file {}, which natemu never writes: name a file for this VM (natemu creates it)",
                        path.display(),
                        input.display()
                    ));
                }
            }
        }
        loop {
            let file = match File::options().read(true).write(true).open(path) {
                Ok(file) => file,
                // First use: the image's region, locked before it appears under the name (a hard link fails when another
                // natemu created the file meanwhile, and the loop opens that one instead).
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let temp = temp_beside(path, "new");
                    let file = write_locked(&temp, region).map_err(|e| err(&e))?;
                    let linked = std::fs::hard_link(&temp, path);
                    let _ = std::fs::remove_file(&temp);
                    match linked {
                        Ok(()) => {
                            sync_folder(path);
                            eprintln!("natemu: UEFI variables: created {} from the firmware's", path.display());
                            return Ok(Nvram { path: path.into(), file, contents: region.to_vec() });
                        }
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(err(&e)),
                    }
                }
                Err(e) => return Err(err(&e)),
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(format!(
                        "boot.uefi: nvram {} is in use by another natemu (two VMs cannot share a variables file)",
                        path.display()
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(err(&e)),
            }
            // The name may have been given another file between the open and the lock (a save renames a new file
            // into place): only the file the name has now counts.
            let same = std::fs::metadata(path).ok().map(|m| identity(&m)) == file.metadata().ok().map(|m| identity(&m));
            if !same {
                continue;
            }
            let mut contents = Vec::new();
            (&file).take(region.len() as u64 + 1).read_to_end(&mut contents).map_err(|e| err(&e))?;
            if contents.len() != region.len() || !valid_store(&contents, region.len()) {
                return Err(format!(
                    "boot.uefi: nvram {} is not this firmware's variables ({} bytes; this firmware's are {} bytes with its \
                     variable store's header): a file made for another OVMF build, or not a variables file",
                    path.display(),
                    std::fs::metadata(path).map(|m| m.len()).unwrap_or(contents.len() as u64),
                    region.len()
                ));
            }
            return Ok(Nvram { path: path.into(), file, contents });
        }
    }

    /// Puts the file's contents into `image` as its variable region (its first bytes).
    pub fn patch(&self, image: &mut [u8]) {
        image[..self.contents.len()].copy_from_slice(&self.contents);
    }

    /// The region's length.
    pub fn len(&self) -> usize {
        self.contents.len()
    }

    /// Makes `store` (a variable region of this length, checked) the file's contents: a new file written and synced
    /// beside it, locked, then renamed over it, so the file is the old or the new one whatever happens. `Ok(false)`:
    /// `store` is what the file holds already, nothing written.
    pub fn save(&mut self, store: &[u8]) -> natemu::Result<bool> {
        assert!(store.len() == self.contents.len() && valid_store(store, store.len()), "a checked variable region");
        if store == self.contents.as_slice() {
            return Ok(false);
        }
        let err = |e: &dyn std::fmt::Display| format!("UEFI variables: {}: {e}", self.path.display());
        let temp = temp_beside(&self.path, "save");
        let file = write_locked(&temp, store).map_err(|e| err(&e))?;
        if let Err(e) = std::fs::rename(&temp, &self.path) {
            let _ = std::fs::remove_file(&temp);
            return Err(err(&e));
        }
        sync_folder(&self.path);
        self.file = file; // the old file's lock goes with it
        self.contents = store.to_vec();
        Ok(true)
    }

    /// After a run: finds the firmware's variable region in guest RAM (`ranges`, `read`: [`find_store`]) and saves it.
    /// Returns the line natemu prints.
    pub fn save_from(&mut self, ranges: &[(u64, u64)], read: impl Fn(u64, &mut [u8]) -> bool) -> String {
        let path = self.path.display().to_string();
        match find_store(ranges, &read, self.len()) {
            Found::One(gpa) => {
                let mut store = vec![0u8; self.len()];
                if !read(gpa, &mut store) || !valid_store(&store, store.len()) {
                    return format!("natemu: UEFI variables: the variable store at {gpa:#x} could not be read; {path} unchanged");
                }
                match self.save(&store) {
                    Ok(true) => format!("natemu: UEFI variables saved to {path}"),
                    Ok(false) => format!("natemu: UEFI variables unchanged in {path}"),
                    Err(e) => format!("natemu: {e}; {path} unchanged"),
                }
            }
            Found::None => format!(
                "natemu: UEFI variables: no variable store in the guest's memory (the firmware stopped before it made one, or it keeps its variables elsewhere); {path} unchanged"
            ),
            Found::Many(at) => format!(
                "natemu: UEFI variables: {} variable stores in the guest's memory (at {}), not one; {path} unchanged",
                at.len(),
                at.iter().map(|a| format!("{a:#x}")).collect::<Vec<_>>().join(", ")
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A variable region of `len` bytes as an OVMF build lays it out (`OvmfPkg/Include/Fdf/VarStore.fdf.inc`): the
    /// NV-data volume's header with one block-map entry and its checksum, the authenticated store's header, the rest
    /// erased (FFH), with `mark` at its last byte so two regions differ.
    pub fn region(len: usize, mark: u8) -> Vec<u8> {
        let mut r = vec![0xffu8; len];
        r[..16].fill(0);
        r[FV_GUID].copy_from_slice(&NV_DATA_FV);
        r[FV_LENGTH].copy_from_slice(&(len as u64).to_le_bytes());
        r[FV_SIGNATURE].copy_from_slice(b"_FVH");
        r[44..48].copy_from_slice(&0x0004feffu32.to_le_bytes());
        r[FV_HEADER_LENGTH].copy_from_slice(&72u16.to_le_bytes());
        r[50..52].fill(0);
        r[52..55].fill(0);
        r[FV_REVISION] = 2;
        r[56..60].copy_from_slice(&((len / 4096) as u32).to_le_bytes());
        r[60..64].copy_from_slice(&4096u32.to_le_bytes());
        r[64..72].fill(0);
        let sum = r[..72].chunks(2).fold(0u16, |s, w| s.wrapping_add(u16::from_le_bytes([w[0], w[1]])));
        r[50..52].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
        r[72..88].copy_from_slice(&AUTH_STORE);
        r[88..92].copy_from_slice(&((len / 2 - 72) as u32).to_le_bytes());
        r[92] = STORE_FORMATTED;
        r[93] = STORE_HEALTHY;
        r[94..100].fill(0);
        r[len - 1] = mark;
        r
    }

    /// Synthetic guest RAM: regions of bytes at guest-physical starts.
    struct Ram(Vec<(u64, Vec<u8>)>);
    impl Ram {
        fn ranges(&self) -> Vec<(u64, u64)> {
            self.0.iter().map(|(b, v)| (*b, v.len() as u64)).collect()
        }
        fn read(&self, gpa: u64, out: &mut [u8]) -> bool {
            self.0.iter().any(|(base, bytes)| {
                let Some(off) = gpa.checked_sub(*base) else { return false };
                let Some(src) = bytes.get(off as usize..off as usize + out.len()) else { return false };
                out.copy_from_slice(src);
                true
            })
        }
        fn put(&mut self, gpa: u64, bytes: &[u8]) {
            let (base, ram) = self.0.iter_mut().find(|(b, v)| *b <= gpa && gpa - *b < v.len() as u64).unwrap();
            let off = (gpa - *base) as usize;
            ram[off..off + bytes.len()].copy_from_slice(bytes);
        }
    }

    const LEN: usize = 0x84000; // the 4 MiB build's (VARS_SIZE in OvmfPkgDefines.fdf.inc)

    fn ram() -> Ram {
        Ram(vec![(0, vec![0u8; 8 << 20]), (1 << 32, vec![0u8; 2 << 20])])
    }

    /// The store is found by its header at a page boundary, in any RAM region; a copy of its header inside it (the
    /// spare's after a reclaim) is part of it; none, a broken one and two are told apart.
    #[test]
    fn the_store_is_found_by_its_header_alone() {
        let find = |r: &Ram| find_store(&r.ranges(), |g, o| r.read(g, o), LEN);
        let mut r = ram();
        assert_eq!(find(&r), Found::None);
        let store = region(LEN, 1);
        r.put(0x37_000, &store);
        r.put(0x37_000 + LEN as u64 / 2, &store[..4096]); // the spare's copy of the header
        assert_eq!(find(&r), Found::One(0x37_000));
        // Not at a page boundary: not the firmware's (its block is whole pages).
        let mut r = ram();
        r.put(0x37_010, &store);
        assert_eq!(find(&r), Found::None);
        // In the region above 4 GiB.
        let mut r = ram();
        r.put((1 << 32) + 0x1000, &store);
        assert_eq!(find(&r), Found::One((1 << 32) + 0x1000));
        // A region of another length, a bad checksum, an unformatted store, a store that runs past RAM's end: none.
        for (at, bad) in [
            (0x10_000u64, region(0x20000, 1)),
            (0x10_000, { let mut s = store.clone(); s[50] ^= 1; s }),
            (0x10_000, { let mut s = store.clone(); s[92] = 0xff; s }),
            (0x10_000, { let mut s = store.clone(); s[72] ^= 1; s }),
        ] {
            let mut r = ram();
            r.put(at, &bad);
            assert_eq!(find(&r), Found::None);
        }
        let mut r = ram();
        r.put((8 << 20) - 0x10_000, &store[..0x10_000]);
        assert_eq!(find(&r), Found::None);
        // Two: refused.
        let mut r = ram();
        r.put(0x10_000, &store);
        r.put(0x200_000, &region(LEN, 2));
        assert_eq!(find(&r), Found::Many(vec![0x10_000, 0x200_000]));
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("natemu-nvram-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// First use creates the file from the image's region (one-file image or the pair's variables file: the same bytes,
    /// `uefi_image` joins the pair); the next open reads it back; the image the firmware gets has it as its region.
    #[test]
    fn first_use_creates_the_file_from_the_images_region() {
        let dir = folder("create");
        let path = dir.join("vm.nvram");
        let image = [region(LEN, 7), vec![0xcc; 0x1000]].concat();
        assert_eq!(region_len(&image), LEN);
        let nv = Nvram::open(&path, &image[..LEN], &[]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), image[..LEN]);
        drop(nv);
        // A file that exists is read, not re-created: the firmware gets its contents, the code after them unchanged.
        std::fs::write(&path, region(LEN, 9)).unwrap();
        let nv = Nvram::open(&path, &image[..LEN], &[]).unwrap();
        let mut patched = image.clone();
        nv.patch(&mut patched);
        assert_eq!(patched[..LEN], region(LEN, 9)[..]);
        assert_eq!(patched[LEN..], image[LEN..]);
        // No temporary file is left.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(nv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file of another build's length, one that is not a variable region and one of the firmware's own files are
    /// refused, and nothing is written to them.
    #[test]
    fn a_wrong_file_is_refused() {
        let dir = folder("wrong");
        let path = dir.join("vm.nvram");
        let mine = region(LEN, 1);
        std::fs::write(&path, region(0x20000, 1)).unwrap();
        let e = Nvram::open(&path, &mine, &[]).err().unwrap();
        assert!(e.contains("is not this firmware's variables (131072 bytes; this firmware's are 540672 bytes"), "{e}");
        std::fs::write(&path, vec![0u8; LEN]).unwrap();
        assert!(Nvram::open(&path, &mine, &[]).err().unwrap().contains("is not this firmware's variables"));
        let vars = dir.join("OVMF_VARS.fd");
        std::fs::write(&vars, &mine).unwrap();
        let e = Nvram::open(&vars, &mine, &[&vars]).err().unwrap();
        assert!(e.contains("is the firmware's own file"), "{e}");
        assert_eq!(std::fs::read(&vars).unwrap(), mine);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two natemus cannot hold one file: the second is refused while the first holds it, also after the first saved
    /// (the name then has the new file, which the first locked before renaming it into place), and takes it after.
    #[test]
    fn a_second_holder_is_refused() {
        let dir = folder("lock");
        let path = dir.join("vm.nvram");
        let mut first = Nvram::open(&path, &region(LEN, 1), &[]).unwrap();
        let e = Nvram::open(&path, &region(LEN, 1), &[]).err().unwrap();
        assert!(e.contains("is in use by another natemu"), "{e}");
        assert_eq!(first.save(&region(LEN, 2)), Ok(true));
        let e = Nvram::open(&path, &region(LEN, 1), &[]).err().unwrap();
        assert!(e.contains("is in use by another natemu"), "{e}");
        drop(first);
        let second = Nvram::open(&path, &region(LEN, 1), &[]).unwrap();
        assert_eq!(second.contents, region(LEN, 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save replaces the file whole (a new file renamed over it, no temporary left), writes nothing when the store is
    /// what the file holds, and a store found in RAM is what lands in the file; with no store or two the file stays.
    #[test]
    fn saving_replaces_the_file_whole() {
        let dir = folder("save");
        let path = dir.join("vm.nvram");
        let mut nv = Nvram::open(&path, &region(LEN, 1), &[]).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(nv.save(&region(LEN, 1)), Ok(false));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), before);
        assert_eq!(nv.save(&region(LEN, 3)), Ok(true));
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), before, "a new file, renamed into place");
        assert_eq!(std::fs::read(&path).unwrap(), region(LEN, 3));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // From guest RAM.
        let mut r = ram();
        r.put(0x100_000, &region(LEN, 4));
        let line = nv.save_from(&r.ranges(), |g, o| r.read(g, o));
        assert!(line.contains("UEFI variables saved to"), "{line}");
        assert_eq!(std::fs::read(&path).unwrap(), region(LEN, 4));
        let line = nv.save_from(&r.ranges(), |g, o| r.read(g, o));
        assert!(line.contains("unchanged in"), "{line}");
        r.put(0x300_000, &region(LEN, 5));
        let line = nv.save_from(&r.ranges(), |g, o| r.read(g, o));
        assert!(line.contains("2 variable stores in the guest's memory (at 0x100000, 0x300000)"), "{line}");
        let empty = ram();
        let line = nv.save_from(&empty.ranges(), |g, o| empty.read(g, o));
        assert!(line.contains("no variable store in the guest's memory"), "{line}");
        assert_eq!(std::fs::read(&path).unwrap(), region(LEN, 4));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
