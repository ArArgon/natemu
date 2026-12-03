//! A UEFI boot's variables file (`[boot.uefi] nvram`, docs/guide/configuration.md "Booting through UEFI"): the firmware's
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
//! The block ([`Layout`]) must be the firmware's whole, settled store, or the file is left as it was: at a page
//! boundary, wholly in RAM, beginning with the image's own volume and store headers (the firmware never rewrites them),
//! its variables walking cleanly to erased (FFH) bytes up to the store's end, and the fault-tolerant-write working
//! header where EmuVariableFvbRuntimeDxe puts it, right after the store (`Fvb.c` 835-839). A store being copied in from
//! the image (fresh RAM is zeros), the spare's copy of the store's header during a reclaim (no working header after it)
//! and a header below the end of RAM are not one. Exactly one such block must be in RAM. The file is the VM's alone while
//! natemu runs: an exclusive lock, refused at once when another natemu holds it.
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, Write};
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
/// A variable's header (`VariableFormat.h`): `StartId` 55AAH, then for the authenticated format 60 bytes with `NameSize`
/// at 36 and `DataSize` at 40, for the plain one 32 bytes with them at 8 and 12.
const VARIABLE_START: u16 = 0x55aa;
/// `gEdkiiWorkingBlockSignatureGuid` (9E58292B-7C68-497D-A0CE-6500FD9F1B95) as stored: the FTW working block's header
/// (`EFI_FAULT_TOLERANT_WORKING_BLOCK_HEADER`), whose byte 20 has `WorkingBlockValid` (bit 0, 0 = valid) and
/// `WorkingBlockInvalid` (bit 1, 1 = not invalid).
const WORKING_BLOCK: [u8; 16] = [0x2b, 0x29, 0x58, 0x9e, 0x68, 0x7c, 0x7d, 0x49, 0xa0, 0xce, 0x65, 0x00, 0xfd, 0x9f, 0x1b, 0x95];
const PAGE: u64 = 4096;

/// The length of an image's variable region: its first firmware volume's (the image is a checked UEFI image,
/// `uefi_image`, which starts with the NV-data volume).
pub fn region_len(image: &[u8]) -> usize {
    u64::from_le_bytes(image[FV_LENGTH].try_into().unwrap()) as usize
}

fn u32_at(b: &[u8], o: usize) -> usize {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize
}

/// The geometry of this firmware's variable region, from the image's own (its template): the region's length, its
/// volume and store headers (`head`, which the firmware never rewrites), the store's end and its format.
pub struct Layout {
    len: usize,
    head: Vec<u8>,
    /// Where the store's variables end (volume header plus the store's `Size`): `PcdFlashNvStorageVariableSize`, where
    /// EmuVariableFvbRuntimeDxe puts the FTW working block in RAM.
    store_end: usize,
    /// A variable's header length and where its `NameSize` is (`DataSize` follows it).
    var_header: usize,
    name_size: usize,
}

impl Layout {
    /// The layout of the image's variable region `region` (its first volume, `region_len` bytes): a volume header with
    /// the NV-data GUID, `_FVH`, revision 2, its own length, a header length holding the block map and a zero checksum (PI's
    /// rule: the 16-bit words sum to 0), then a formatted, healthy store of one of the two formats within it.
    pub fn of(region: &[u8]) -> Option<Layout> {
        let len = region.len();
        if len < FV_HEADER_MIN || region[FV_GUID] != NV_DATA_FV || &region[FV_SIGNATURE] != b"_FVH" || region[FV_REVISION] != 2 {
            return None;
        }
        if u64::from_le_bytes(region[FV_LENGTH].try_into().unwrap()) != len as u64 {
            return None;
        }
        let header = u16::from_le_bytes(region[FV_HEADER_LENGTH].try_into().unwrap()) as usize;
        if header < FV_HEADER_MIN || header % 4 != 0 || header + STORE_HEADER > len {
            return None;
        }
        if region[..header].chunks(2).fold(0u16, |s, w| s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))) != 0 {
            return None;
        }
        let store = &region[header..header + STORE_HEADER];
        let (var_header, name_size) = match &store[..16] {
            s if s == AUTH_STORE => (60, 36),
            s if s == PLAIN_STORE => (32, 8),
            _ => return None,
        };
        let size = u32_at(store, 16);
        if size < STORE_HEADER || header + size > len || store[20] != STORE_FORMATTED || store[21] != STORE_HEALTHY {
            return None;
        }
        let layout = Layout { len, head: region[..header + STORE_HEADER].to_vec(), store_end: header + size, var_header, name_size };
        layout.valid(region).then_some(layout)
    }

    /// Whether `bytes` is a variable region of this firmware that the firmware can start from: this length, the image's
    /// headers (so the store's `Size` is exactly the image's), and its variables walking from the store's start to erased
    /// bytes, FFH up to the store's end (a store only partly copied into fresh RAM has zeros there).
    pub fn valid(&self, bytes: &[u8]) -> bool {
        if bytes.len() != self.len || bytes[..self.head.len()] != self.head[..] {
            return false;
        }
        let mut at = self.head.len().next_multiple_of(4);
        while at + self.var_header <= self.store_end
            && u16::from_le_bytes([bytes[at], bytes[at + 1]]) == VARIABLE_START
        {
            let (name, data) = (u32_at(bytes, at + self.name_size), u32_at(bytes, at + self.name_size + 4));
            // The name and the data follow the header unpadded (x64's ALIGNMENT is 1), the next header at a multiple of 4
            // (`GetNextVariablePtr`, HEADER_ALIGN).
            let Some(next) = (at + self.var_header).checked_add(name).and_then(|n| n.checked_add(data)).map(|n| n.next_multiple_of(4))
            else {
                return false;
            };
            if next > self.store_end {
                return false;
            }
            at = next;
        }
        bytes[at.min(self.store_end)..self.store_end].iter().all(|&b| b == 0xff)
    }

    /// [`Layout::valid`], and in RAM, settled: the FTW working block's header (valid, not invalidated) right after the
    /// store, where the firmware's FTW driver writes it at every start (EmuVariableFvbRuntimeDxe's layout). A copy of the
    /// store in the FTW spare (half the region on) has erased bytes there.
    fn in_ram(&self, bytes: &[u8]) -> bool {
        self.valid(bytes)
            && bytes.get(self.store_end..self.store_end + 21).is_some_and(|w| w[..16] == WORKING_BLOCK && w[20] & 3 == 2)
    }
}

/// What [`find_store`] found in guest RAM.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// One variable region, at this guest-physical address, and its bytes.
    One(u64, Vec<u8>),
    /// None.
    None,
    /// More than one, at these addresses: which is the firmware's is not known.
    Many(Vec<u64>),
}

/// The firmware's variable region in guest RAM (`ranges`: where RAM may be, start and size; `read` copies guest bytes
/// at an address, false unless they are all RAM): at each page boundary whose first bytes are the image's, the whole
/// region is read (none that runs past RAM's end or into a hole counts) and must pass [`Layout::in_ram`]; one that
/// does is skipped as a whole.
pub fn find_store(ranges: &[(u64, u64)], read: impl Fn(u64, &mut [u8]) -> bool, layout: &Layout) -> Found {
    let (mut found, mut bytes) = (Vec::new(), None);
    let mut head = [0u8; 64];
    let mut region = vec![0u8; layout.len];
    for &(base, size) in ranges {
        let end = base.saturating_add(size);
        let mut gpa = base.next_multiple_of(PAGE);
        while gpa.saturating_add(layout.len as u64) <= end {
            // The image's first 64 bytes first: one 64-byte read per page.
            if read(gpa, &mut head) && head[..] == layout.head[..64] && read(gpa, &mut region) && layout.in_ram(&region) {
                found.push(gpa);
                bytes = Some(region.clone());
                gpa = (gpa + layout.len as u64).next_multiple_of(PAGE);
                continue;
            }
            gpa += PAGE;
        }
    }
    match found.len() {
        0 => Found::None,
        1 => Found::One(found[0], bytes.unwrap()),
        _ => Found::Many(found),
    }
}

/// The VM's variables file, locked for this natemu, and its contents as the firmware gets them.
pub struct Nvram {
    /// The file's own path, symbolic links resolved once at the start ([`resolve`]): every save replaces that file.
    path: PathBuf,
    /// The file open and locked (exclusive). Replaced by the new file at each [`Nvram::save`], locked before it is
    /// renamed into place, so the name always has a locked file behind it.
    file: File,
    contents: Vec<u8>,
    layout: Layout,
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

/// Writes `bytes` to a new file at `temp` with `permissions` (the file's it replaces; `None`: the default), synced, and
/// locks it.
fn write_locked(temp: &Path, bytes: &[u8], permissions: Option<std::fs::Permissions>) -> std::io::Result<File> {
    let _ = std::fs::remove_file(temp); // left by an earlier process of this id that was killed: no live process has it
    let mut file = File::options().read(true).write(true).create_new(true).open(temp)?;
    let written = permissions
        .map_or(Ok(()), |p| file.set_permissions(p))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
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

/// The file `path` names, symbolic links resolved: a save replaces that file, not a link to it. A link to nothing is
/// refused (natemu would create a file beside the link, not where it points). A file that does not exist yet is
/// named by its folder's resolved path.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    let err = |e: &dyn std::fmt::Display| format!("boot.uefi: nvram {}: {e}", path.display());
    match std::fs::symlink_metadata(path) {
        Ok(_) => match std::fs::canonicalize(path) {
            Ok(real) => Ok(real),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(format!(
                "boot.uefi: nvram {} is a symbolic link to {}, which does not exist: create the file there or name another",
                path.display(),
                std::fs::read_link(path).map(|t| t.display().to_string()).unwrap_or_default()
            )),
            Err(e) => Err(err(&e)),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let name = path.file_name().ok_or_else(|| err(&"not a file name"))?;
            Ok(std::fs::canonicalize(folder).map_err(|e| err(&e))?.join(name))
        }
        Err(e) => Err(err(&e)),
    }
}

impl Nvram {
    /// Opens the variables file at `path` for a firmware whose variable region is `region` (the image's first
    /// [`region_len`] bytes), creating it from `region` on first use, and locks it. Refused: a file another natemu holds,
    /// a file that is not a variable region of this firmware ([`Layout::valid`]: another build's, a damaged one, not
    /// one at all), one of the firmware's own files (`inputs`), which natemu never writes, and an image whose region
    /// natemu cannot read as a variable store.
    pub fn open(path: &Path, region: &[u8], inputs: &[&Path]) -> natemu::Result<Nvram> {
        let layout = Layout::of(region).ok_or_else(|| {
            "boot.uefi: nvram: the firmware's variables (its first volume) are not a variable store natemu can keep in a file"
                .to_string()
        })?;
        let shown = path.display().to_string();
        let path = resolve(path)?;
        let err = |e: &dyn std::fmt::Display| format!("boot.uefi: nvram {shown}: {e}");
        for input in inputs {
            if let (Ok(a), Ok(b)) = (std::fs::metadata(&path), std::fs::metadata(input)) {
                if identity(&a) == identity(&b) {
                    return Err(format!(
                        "boot.uefi: nvram {shown} is the firmware's own file {}, which natemu never writes: name a file for this VM (natemu creates it)",
                        input.display()
                    ));
                }
            }
        }
        for _ in 0..16 {
            let file = match File::options().read(true).write(true).open(&path) {
                Ok(file) => file,
                // First use: the image's region, locked before it appears under the name (a hard link fails when another
                // natemu created the file meanwhile, and the next round opens that one instead).
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let temp = temp_beside(&path, "new");
                    let file = write_locked(&temp, region, None).map_err(|e| err(&e))?;
                    let linked = std::fs::hard_link(&temp, &path);
                    let _ = std::fs::remove_file(&temp);
                    match linked {
                        Ok(()) => sync_folder(&path),
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(err(&e)),
                    }
                    // Read back what was written, as any later open checks it.
                    let mut back = Vec::new();
                    (&file).rewind().map_err(|e| err(&e))?;
                    (&file).take(region.len() as u64 + 1).read_to_end(&mut back).map_err(|e| err(&e))?;
                    if back != region {
                        return Err(err(&"the new file does not read back as written"));
                    }
                    eprintln!("natemu: UEFI variables: created {shown} from the firmware's");
                    return Ok(Nvram { path, file, contents: back, layout });
                }
                Err(e) => return Err(err(&e)),
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(format!(
                        "boot.uefi: nvram {shown} is in use by another natemu (two VMs cannot share a variables file)"
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(err(&e)),
            }
            // The name may have been given another file between the open and the lock (a save renames a new file
            // into place): only the file the name has now counts.
            let same = std::fs::metadata(&path).ok().map(|m| identity(&m)) == file.metadata().ok().map(|m| identity(&m));
            if !same {
                continue;
            }
            let mut contents = Vec::new();
            (&file).take(region.len() as u64 + 1).read_to_end(&mut contents).map_err(|e| err(&e))?;
            if !layout.valid(&contents) {
                return Err(format!(
                    "boot.uefi: nvram {shown} is not this firmware's variables ({} bytes; this firmware's are {} bytes, with \
                     its own volume and store headers and a store that reads to its end): a file made for another OVMF \
                     build, a damaged one, or not a variables file",
                    contents.len(),
                    region.len()
                ));
            }
            return Ok(Nvram { path, file, contents, layout });
        }
        Err(err(&"the file kept changing under natemu while it opened it"))
    }

    /// Puts the file's contents into `image` as its variable region (its first bytes).
    pub fn patch(&self, image: &mut [u8]) {
        image[..self.contents.len()].copy_from_slice(&self.contents);
    }

    /// Makes `store` (a variable region of this firmware, checked) the file's contents: a new file with the old one's
    /// permissions, written and synced beside it, locked, then renamed over it, so the file is the old or the new one
    /// whatever happens. `Ok(false)`: `store` is what the file holds already, nothing written.
    pub fn save(&mut self, store: &[u8]) -> natemu::Result<bool> {
        assert!(self.layout.valid(store), "a checked variable region");
        if store == self.contents.as_slice() {
            return Ok(false);
        }
        let err = |e: &dyn std::fmt::Display| format!("UEFI variables: {}: {e}", self.path.display());
        let temp = temp_beside(&self.path, "save");
        let permissions = self.file.metadata().map_err(|e| err(&e))?.permissions();
        let file = write_locked(&temp, store, Some(permissions)).map_err(|e| err(&e))?;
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
    /// `Ok`: the line natemu prints (saved, unchanged, or not found and the file kept). `Err`: the file could not be
    /// written; it holds what it held, and the run's variables are lost.
    pub fn save_from(&mut self, ranges: &[(u64, u64)], read: impl Fn(u64, &mut [u8]) -> bool) -> natemu::Result<String> {
        let path = self.path.display().to_string();
        Ok(match find_store(ranges, &read, &self.layout) {
            Found::One(_, store) => match self.save(&store)? {
                true => format!("natemu: UEFI variables saved to {path}"),
                false => format!("natemu: UEFI variables unchanged in {path}"),
            },
            Found::None => format!(
                "natemu: UEFI variables: no whole, settled variable store in the guest's memory (the firmware stopped before \
                 it had one, or it keeps its variables elsewhere); {path} unchanged"
            ),
            Found::Many(at) => format!(
                "natemu: UEFI variables: {} variable stores in the guest's memory (at {}), not one; {path} unchanged",
                at.len(),
                at.iter().map(|a| format!("{a:#x}")).collect::<Vec<_>>().join(", ")
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const LEN: usize = 0x84000; // the 4 MiB build's region (VARS_SIZE in OvmfPkgDefines.fdf.inc)
    const LIVE: usize = 0x40000; // its variable store with the volume header (VARS_LIVE_SIZE)
    const SPARE: usize = 0x42000; // where EmuVariableFvbRuntimeDxe's FTW spare starts (half the region)

    /// The image's variable region as a 4 MiB OVMF build lays it out (`OvmfPkg/Include/Fdf/VarStore.fdf.inc`): the
    /// NV-data volume's header with one block-map entry and its checksum, the authenticated store's header (its `Size`
    /// the live area less the volume header), the rest erased (FFH).
    fn image_region() -> Vec<u8> {
        let mut r = vec![0xffu8; LEN];
        r[..16].fill(0);
        r[FV_GUID].copy_from_slice(&NV_DATA_FV);
        r[FV_LENGTH].copy_from_slice(&(LEN as u64).to_le_bytes());
        r[FV_SIGNATURE].copy_from_slice(b"_FVH");
        r[44..48].copy_from_slice(&0x0004feffu32.to_le_bytes());
        r[FV_HEADER_LENGTH].copy_from_slice(&72u16.to_le_bytes());
        r[50..55].fill(0);
        r[FV_REVISION] = 2;
        r[56..60].copy_from_slice(&((LEN / 4096) as u32).to_le_bytes());
        r[60..64].copy_from_slice(&4096u32.to_le_bytes());
        r[64..72].fill(0);
        let sum = r[..72].chunks(2).fold(0u16, |s, w| s.wrapping_add(u16::from_le_bytes([w[0], w[1]])));
        r[50..52].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
        r[72..88].copy_from_slice(&AUTH_STORE);
        r[88..92].copy_from_slice(&((LIVE - 72) as u32).to_le_bytes());
        r[92] = STORE_FORMATTED;
        r[93] = STORE_HEALTHY;
        r[94..100].fill(0);
        r
    }

    /// An authenticated variable record named `name` holding `data`, as edk2 lays it out on x64: the header, the name and the
    /// data unpadded, the next header at a multiple of 4.
    fn variable(name: &str, data: &[u8]) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        let mut v = vec![0u8; 60];
        v[..2].copy_from_slice(&VARIABLE_START.to_le_bytes());
        v[2] = 0x3f;
        v[4..8].copy_from_slice(&7u32.to_le_bytes());
        v[36..40].copy_from_slice(&(name.len() as u32).to_le_bytes());
        v[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend(&name); // unpadded, as on x64 (ALIGNMENT 1)
        v.extend(data);
        v.resize(v.len().next_multiple_of(4), 0xff);
        v
    }

    /// The region as the firmware has it in RAM after a start: `vars` written after the store's header, the FTW working
    /// header right after the store (what makes it settled), the rest as in the image.
    fn ram_region(vars: &[(&str, &[u8])]) -> Vec<u8> {
        let mut r = image_region();
        let mut at = 100;
        for (name, data) in vars {
            let v = variable(name, data);
            r[at..at + v.len()].copy_from_slice(&v);
            at += v.len();
        }
        r[LIVE..LIVE + 16].copy_from_slice(&WORKING_BLOCK);
        r[LIVE + 16..LIVE + 20].copy_from_slice(&0x642caf2cu32.to_le_bytes());
        r[LIVE + 20] = 0xfe;
        r[LIVE + 24..LIVE + 32].copy_from_slice(&0xfe0u64.to_le_bytes());
        r
    }

    /// A file's contents: the variables as saved (the working header comes along, as it does from RAM). The first
    /// variable's name and data (10 and 1 bytes) end off a multiple of 4: the walk must find the second where edk2 puts it.
    fn saved(mark: u8) -> Vec<u8> {
        ram_region(&[("Mark", &[mark]), ("PlatformLang", b"en\0")])
    }

    /// Synthetic guest RAM: regions of bytes at guest-physical starts.
    struct Ram(Vec<(u64, Vec<u8>)>);
    impl Ram {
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

    /// Low RAM to 8 MiB, a hole, 2 MiB above 4 GiB; searched as the CLI does, by broad bounds.
    fn ram() -> Ram {
        Ram(vec![(0, vec![0u8; 8 << 20]), (1 << 32, vec![0u8; 2 << 20])])
    }
    const BOUNDS: [(u64, u64); 2] = [(0, 1 << 32), (1 << 32, 16 << 20)];

    fn find(r: &Ram) -> Found {
        find_store(&BOUNDS, |g, o| r.read(g, o), &Layout::of(&image_region()).unwrap())
    }

    /// The settled store is found by its headers at a page boundary, in any RAM region, its bytes with it; none, and two
    /// are told apart.
    #[test]
    fn the_settled_store_is_found() {
        let mut r = ram();
        assert_eq!(find(&r), Found::None);
        let mut store = saved(1);
        store.copy_within(..LIVE, SPARE); // the spare's copy of the store after a reclaim: part of the region
        r.put(0x37_000, &store);
        assert_eq!(find(&r), Found::One(0x37_000, store.clone()));
        let mut r = ram();
        r.put((1 << 32) + 0x1000, &store);
        assert_eq!(find(&r), Found::One((1 << 32) + 0x1000, store.clone()));
        // Not at a page boundary: not the firmware's block (whole pages).
        let mut r = ram();
        r.put(0x37_010, &store);
        assert_eq!(find(&r), Found::None);
        // Two: refused.
        let mut r = ram();
        r.put(0x10_000, &store);
        r.put(0x200_000, &saved(2));
        assert_eq!(find(&r), Found::Many(vec![0x10_000, 0x200_000]));
    }

    /// Review (Codex, HIGH 1): a store still being copied into fresh RAM from the image (OVMF's forward REP MOVSQ) is not
    /// saved, wherever the copy stopped: in the variables, after them, before the working header was written.
    #[test]
    fn a_store_still_being_copied_is_not_one() {
        let store = ram_region(&[("Boot0000", &[1; 80]), ("Mark", &[2; 300])]);
        for copied in [100, 160, 0x200, 0x30000, LIVE] {
            let mut r = ram();
            r.put(0x100_000, &store[..copied]);
            assert_eq!(find(&r), Found::None, "copied {copied:#x}");
        }
        // The template copied whole, before the FTW driver wrote its working header: not settled yet either.
        let mut r = ram();
        r.put(0x100_000, &image_region());
        assert_eq!(find(&r), Found::None);
    }

    /// Review (Codex, HIGH 2): during a reclaim the primary is erased and rewritten while the spare holds the new store
    /// with a valid header; the spare is not taken for the store (no working header after it), and a primary half
    /// rewritten (erased bytes then zeros of junk) is not either.
    #[test]
    fn the_spare_during_a_reclaim_is_not_the_store() {
        let store = saved(3);
        let mut r = ram();
        r.put(0x100_000, &vec![0xff; LIVE]); // the primary's store erased
        r.put(0x100_000 + LIVE as u64, &store[LIVE..]); // its working block and spare as they were
        r.put(0x100_000 + SPARE as u64, &store[..LIVE]); // the spare: the new store
        r.put(0x100_000 + LEN as u64, &[0x5a; 0x42000]); // unrelated RAM after the region
        assert_eq!(find(&r), Found::None);
        // A damaged store header (outside the volume's checksum): its Size must be the image's.
        let mut bad = store.clone();
        bad[88..92].copy_from_slice(&28u32.to_le_bytes());
        let mut r = ram();
        r.put(0x100_000, &bad);
        assert_eq!(find(&r), Found::None);
        // A variable whose sizes run past the store's end.
        let mut bad = store.clone();
        bad[100 + 40..100 + 44].copy_from_slice(&(LIVE as u32).to_le_bytes());
        let mut r = ram();
        r.put(0x100_000, &bad);
        assert_eq!(find(&r), Found::None);
    }

    /// Review (Codex, item 4): a header whose region runs into a hole or past RAM's end does not count, so it does not
    /// turn the real store into two.
    #[test]
    fn a_candidate_not_wholly_in_ram_does_not_count() {
        let store = saved(4);
        let mut r = ram();
        r.put(0x100_000, &store);
        r.put((8 << 20) - 0x10_000, &store[..0x10_000]); // below the hole at 8 MiB
        r.put((1 << 32) + (2 << 20) - 0x1000, &store[..0x1000]); // below RAM's end
        assert_eq!(find(&r), Found::One(0x100_000, store));
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("natemu-nvram-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    /// First use creates the file from the image's region (one-file image or the pair's variables file: the same bytes,
    /// `uefi_image` joins the pair), checked as read back; the next open reads it; the image the firmware gets has it
    /// as its region.
    #[test]
    fn first_use_creates_the_file_from_the_images_region() {
        let dir = folder("create");
        let path = dir.join("vm.nvram");
        let image = [image_region(), vec![0xcc; 0x1000]].concat();
        assert_eq!(region_len(&image), LEN);
        let nv = Nvram::open(&path, &image[..LEN], &[]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), image[..LEN]);
        drop(nv);
        std::fs::write(&path, saved(9)).unwrap();
        let nv = Nvram::open(&path, &image[..LEN], &[]).unwrap();
        let mut patched = image.clone();
        nv.patch(&mut patched);
        assert_eq!(patched[..LEN], saved(9)[..]);
        assert_eq!(patched[LEN..], image[LEN..]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left");
        drop(nv);
        // An image whose region is no variable store natemu can read: refused before any file is made.
        let mut odd = image_region();
        odd[200] = 0; // zeros after the store's header: not erased, not a variable
        let e = Nvram::open(&dir.join("other.nvram"), &odd, &[]).err().unwrap();
        assert!(e.contains("not a variable store natemu can keep"), "{e}");
        assert!(!dir.join("other.nvram").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file of another build's length, one that is not a variable region, one whose store header's Size differs from
    /// the image's (review item 7) and one of the firmware's own files are refused, and nothing is written to them.
    #[test]
    fn a_wrong_file_is_refused() {
        let dir = folder("wrong");
        let path = dir.join("vm.nvram");
        let mine = image_region();
        std::fs::write(&path, vec![0xffu8; 0x20000]).unwrap();
        let e = Nvram::open(&path, &mine, &[]).err().unwrap();
        assert!(e.contains("is not this firmware's variables (131072 bytes; this firmware's are 540672 bytes"), "{e}");
        std::fs::write(&path, vec![0u8; LEN]).unwrap();
        assert!(Nvram::open(&path, &mine, &[]).err().unwrap().contains("is not this firmware's variables"));
        let mut size = saved(1);
        size[88..92].copy_from_slice(&28u32.to_le_bytes());
        std::fs::write(&path, &size).unwrap();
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
        let mut first = Nvram::open(&path, &image_region(), &[]).unwrap();
        let e = Nvram::open(&path, &image_region(), &[]).err().unwrap();
        assert!(e.contains("is in use by another natemu"), "{e}");
        assert_eq!(first.save(&saved(2)), Ok(true));
        let e = Nvram::open(&path, &image_region(), &[]).err().unwrap();
        assert!(e.contains("is in use by another natemu"), "{e}");
        drop(first);
        let second = Nvram::open(&path, &image_region(), &[]).unwrap();
        assert_eq!(second.contents, saved(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save replaces the file whole (a new file renamed over it, no temporary left) with the old one's permissions
    /// (review item 6), writes nothing when the store is what the file holds, and a store found in RAM is what lands in
    /// the file; with no store or two the file stays.
    #[test]
    fn saving_replaces_the_file_whole() {
        let dir = folder("save");
        let path = dir.join("vm.nvram");
        drop(Nvram::open(&path, &image_region(), &[]).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut nv = Nvram::open(&path, &image_region(), &[]).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(nv.save(&image_region()), Ok(false));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), before);
        assert_eq!(nv.save(&saved(3)), Ok(true));
        let meta = std::fs::metadata(&path).unwrap();
        assert_ne!(meta.ino(), before, "a new file, renamed into place");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), saved(3));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // From guest RAM.
        let mut r = ram();
        r.put(0x100_000, &saved(4));
        let line = nv.save_from(&BOUNDS, |g, o| r.read(g, o)).unwrap();
        assert!(line.contains("UEFI variables saved to"), "{line}");
        assert_eq!(std::fs::read(&path).unwrap(), saved(4));
        let line = nv.save_from(&BOUNDS, |g, o| r.read(g, o)).unwrap();
        assert!(line.contains("unchanged in"), "{line}");
        r.put(0x300_000, &saved(5));
        let line = nv.save_from(&BOUNDS, |g, o| r.read(g, o)).unwrap();
        assert!(line.contains("2 variable stores in the guest's memory (at 0x100000, 0x300000)"), "{line}");
        let empty = ram();
        let line = nv.save_from(&BOUNDS, |g, o| empty.read(g, o)).unwrap();
        assert!(line.contains("no whole, settled variable store"), "{line}");
        assert_eq!(std::fs::read(&path).unwrap(), saved(4));
        // A save that cannot be written is an error, and the file keeps what it had (review item 3): its folder made
        // read-only, so no new file can be made beside it.
        let mut r = ram();
        r.put(0x100_000, &saved(6));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let e = nv.save_from(&BOUNDS, |g, o| r.read(g, o)).unwrap_err();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(e.contains("UEFI variables:") && e.contains("vm.nvram"), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), saved(4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Review (Codex, item 5): a symbolic link to the file is resolved once, so saves replace the file it points to and
    /// the link stays; a link to nothing is refused with its target named, at once.
    #[test]
    fn a_symbolic_link_names_its_target() {
        let dir = folder("link");
        let (real, link) = (dir.join("real.nvram"), dir.join("vm.nvram"));
        drop(Nvram::open(&real, &image_region(), &[]).unwrap());
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut nv = Nvram::open(&link, &image_region(), &[]).unwrap();
        assert_eq!(nv.save(&saved(7)), Ok(true));
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&real).unwrap(), saved(7));
        // The target is held: another natemu naming it directly is refused.
        assert!(Nvram::open(&real, &image_region(), &[]).err().unwrap().contains("in use by another natemu"));
        drop(nv);
        let dangling = dir.join("dangling.nvram");
        std::os::unix::fs::symlink(dir.join("missing.nvram"), &dangling).unwrap();
        let e = Nvram::open(&dangling, &image_region(), &[]).err().unwrap();
        assert!(e.contains("is a symbolic link to") && e.contains("missing.nvram, which does not exist"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
