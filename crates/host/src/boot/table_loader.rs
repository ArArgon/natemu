//! QEMU's ACPI table-loader script for firmware boots (OVMF plan P6): natemu's tables ([`super::acpi::build_firmware`],
//! built at base 0) as the fw_cfg files `etc/acpi/tables` and `etc/acpi/rsdp`, and the script `etc/table-loader` that
//! tells the firmware how to place, link and checksum them. The command layout is QEMU's `hw/acpi/bios-linker-loader.c`,
//! read as a specification (no code adapted); OVMF's consumer, `OvmfPkg/Library/AcpiPlatformLib/QemuFwCfgAcpi.c`, is the
//! ground truth for what is served.
//!
//! **Commands.** Each is 128 bytes, little-endian: a 32-bit type, then the command, zero-padded. ALLOCATE (1): the
//! file's 56-byte NUL-padded name, a 32-bit alignment, an 8-bit zone (1 high memory, 2 the F segment). ADD_POINTER (2):
//! the pointer's file, the pointee's file, a 32-bit offset of the pointer field in its file and its 8-bit size (1, 2, 4
//! or 8); the field holds an offset into the pointee's file, to which the firmware adds that file's address.
//! ADD_CHECKSUM (3): the file, the 32-bit offset of the checksum byte, the start and length of the range; the firmware
//! stores the byte that makes the range sum to zero, so the byte itself is 0 in the served file.
//!
//! **Script.** ALLOCATE `etc/acpi/tables` (64-byte aligned, high zone) and `etc/acpi/rsdp` (16-byte aligned, F segment);
//! one ADD_POINTER per pointer field found by walking the built tables (the RSDP's RSDT and XSDT addresses, the RSDT's
//! and XSDT's entries, the FADT's FIRMWARE_CTRL, DSDT, X_FIRMWARE_CTRL and X_DSDT, each when not zero); one ADD_CHECKSUM
//! per table except the FACS (which has none), then the RSDP's (bytes 0-19 into byte 8, then with revision 2 its whole
//! length into byte 32). A blob the walk does not reach (the AP mailbox page, or a table behind a pointer the walk does
//! not know) is refused: the loader must not silently drop a table.
//!
//! **What OVMF does with it.** It allocates each file (in whole ACPI NVS pages, below 4 GiB when any 1-4 byte pointer
//! points into it: all of `etc/acpi/tables` here, through the FADT's 32-bit fields), runs the commands in order, then
//! looks at every ADD_POINTER target once: a FACS by its signature and length, any other table by a length inside the
//! file and a zero checksum; RSDT and XSDT are skipped (its own ACPI table protocol builds them and the RSDP), every other
//! table is installed. So the installed set is exactly the tables reachable from the RSDP: FACP, FACS, DSDT and APIC
//! today. The RSDP's bytes matter only for the checks above.
//!
//! **API.** [`files`]`(&Tables) -> Files` (the three files' bytes); [`crate::fw_cfg::FwCfg::add_acpi`] adds them.
use super::acpi::Tables;
use std::collections::BTreeMap;

pub const TABLES: &str = "etc/acpi/tables";
pub const RSDP: &str = "etc/acpi/rsdp";
pub const LOADER: &str = "etc/table-loader";

pub const ALLOCATE: u32 = 1;
pub const ADD_POINTER: u32 = 2;
pub const ADD_CHECKSUM: u32 = 3;
pub const ZONE_HIGH: u8 = 1;
pub const ZONE_FSEG: u8 = 2;
/// A command's size.
pub const ENTRY: usize = 128;
/// A file name field, NUL included.
pub const NAME: usize = 56;

/// The fw_cfg files of the ACPI tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    /// `etc/acpi/tables`: every table but the RSDP, at its built offsets, pointers as offsets into this file.
    pub tables: Vec<u8>,
    /// `etc/acpi/rsdp`: the RSDP, its XSDT address an offset into `tables`.
    pub rsdp: Vec<u8>,
    /// `etc/table-loader`: the script.
    pub loader: Vec<u8>,
}

fn name(file: &str) -> [u8; NAME] {
    let mut n = [0; NAME];
    n[..file.len()].copy_from_slice(file.as_bytes());
    n
}

/// The script as it is built.
#[derive(Default)]
struct Script(Vec<u8>);
impl Script {
    fn command(&mut self, kind: u32, body: &[&[u8]]) {
        let start = self.0.len();
        self.0.extend(kind.to_le_bytes());
        for part in body {
            self.0.extend_from_slice(part);
        }
        self.0.resize(start + ENTRY, 0);
    }
    fn allocate(&mut self, file: &str, align: u32, zone: u8) {
        self.command(ALLOCATE, &[&name(file), &align.to_le_bytes(), &[zone]]);
    }
    fn add_pointer(&mut self, file: &str, pointee: &str, offset: u32, size: u8) {
        self.command(
            ADD_POINTER,
            &[&name(file), &name(pointee), &offset.to_le_bytes(), &[size]],
        );
    }
    fn add_checksum(&mut self, file: &str, at: u32, start: u32, len: u32) {
        self.command(
            ADD_CHECKSUM,
            &[
                &name(file),
                &at.to_le_bytes(),
                &start.to_le_bytes(),
                &len.to_le_bytes(),
            ],
        );
    }
}

fn read(b: &[u8], at: usize, size: usize) -> u64 {
    let mut v = [0u8; 8];
    v[..size].copy_from_slice(&b[at..at + size]);
    u64::from_le_bytes(v)
}
fn write(b: &mut [u8], at: usize, size: usize, value: u64) {
    b[at..at + size].copy_from_slice(&value.to_le_bytes()[..size]);
}

/// The fw_cfg files of `t` (module comment). Refused: tables with the AP mailbox, a pointer that does not lead to the
/// start of a table, a table the walk does not reach, or tables over 4 GiB.
pub fn files(t: &Tables) -> crate::Result<Files> {
    if t.mailbox != 0 {
        return Err(
            "table loader: the tables have the AP wakeup mailbox (firmware boots have none)".into(),
        );
    }
    let rsdp = t
        .blobs
        .iter()
        .find(|(a, _)| *a == t.rsdp)
        .map(|(_, b)| b.clone())
        .ok_or("table loader: no RSDP blob")?;
    // Every other blob at its offset from the lowest one.
    let others: BTreeMap<u64, &[u8]> = t
        .blobs
        .iter()
        .filter(|(a, _)| *a != t.rsdp)
        .map(|(a, b)| (*a, &b[..]))
        .collect();
    let start = *others.keys().next().ok_or("table loader: no tables")?;
    let end = others
        .iter()
        .map(|(a, b)| a + b.len() as u64)
        .max()
        .unwrap();
    let mut tables = vec![0u8; usize::try_from(end - start).unwrap()];
    if u32::try_from(tables.len()).is_err() {
        return Err("table loader: tables over 4 GiB".into());
    }
    for (a, b) in &others {
        let at = (a - start) as usize;
        tables[at..at + b.len()].copy_from_slice(b);
    }
    let table_at = |gpa: u64| -> crate::Result<usize> {
        others
            .contains_key(&gpa)
            .then(|| (gpa - start) as usize)
            .ok_or_else(|| format!("table loader: pointer {gpa:#x} is not the start of a table"))
    };

    let mut script = Script::default();
    script.allocate(TABLES, 64, ZONE_HIGH);
    script.allocate(RSDP, 16, ZONE_FSEG);
    let mut rsdp = rsdp;
    // Tables to visit (offsets in `tables`), and those reached.
    let mut queue = Vec::new();
    let mut reached = std::collections::BTreeSet::new();
    // Rewrites the pointer field at `at` (`size` bytes) of `file` to an offset into `tables`, adds its ADD_POINTER and
    // queues its target; a zero field is no pointer.
    let link = |file: &mut [u8],
                file_name: &str,
                at: usize,
                size: usize,
                script: &mut Script,
                queue: &mut Vec<usize>|
     -> crate::Result<()> {
        let gpa = read(file, at, size);
        if gpa == 0 {
            return Ok(());
        }
        let target = table_at(gpa)?;
        write(file, at, size, target as u64);
        script.add_pointer(file_name, TABLES, at as u32, size as u8);
        queue.push(target);
        Ok(())
    };
    let rsdp_revision = rsdp[15];
    link(&mut rsdp, RSDP, 16, 4, &mut script, &mut queue)?;
    if rsdp_revision >= 2 {
        link(&mut rsdp, RSDP, 24, 8, &mut script, &mut queue)?;
    }
    let mut checksums = Vec::new();
    while let Some(at) = queue.pop() {
        if !reached.insert(at) {
            continue;
        }
        let signature: [u8; 4] = tables[at..at + 4].try_into().unwrap();
        let len = read(&tables, at + 4, 4) as usize;
        if len < 36 && &signature != b"FACS" || at + len > tables.len() {
            return Err(format!(
                "table loader: {} at {at:#x}: length {len:#x}",
                String::from_utf8_lossy(&signature)
            ));
        }
        let mut fields = Vec::new();
        match &signature {
            b"FACS" => {}
            b"RSDT" => fields.extend((36..len).step_by(4).map(|o| (o, 4))),
            b"XSDT" => fields.extend((36..len).step_by(8).map(|o| (o, 8))),
            b"FACP" => {
                fields.extend([(36, 4), (40, 4)]);
                fields.extend(
                    [(132, 8), (140, 8)]
                        .into_iter()
                        .filter(|&(o, s)| o + s <= len),
                );
            }
            _ => {}
        }
        for (o, size) in fields {
            link(&mut tables, TABLES, at + o, size, &mut script, &mut queue)?;
        }
        if &signature != b"FACS" {
            tables[at + 9] = 0;
            checksums.push((at, len));
        }
    }
    for (a, b) in &others {
        if !reached.contains(&((a - start) as usize)) {
            return Err(format!(
                "table loader: {} at {a:#x} is not reached from the RSDP",
                String::from_utf8_lossy(&b[..4.min(b.len())])
            ));
        }
    }
    checksums.sort_unstable();
    for (at, len) in checksums {
        script.add_checksum(TABLES, at as u32 + 9, at as u32, len as u32);
    }
    rsdp[8] = 0;
    script.add_checksum(RSDP, 8, 0, 20);
    if rsdp_revision >= 2 {
        rsdp[32] = 0;
        script.add_checksum(RSDP, 32, 0, read(&rsdp, 20, 4) as u32);
    }
    Ok(Files {
        tables,
        rsdp,
        loader: script.0,
    })
}

#[cfg(test)]
mod tests {
    use super::super::acpi::{self, Board, RootBridge};
    use super::*;
    use crate::devices::Devices;
    use crate::fw_cfg::{self, FwCfg};
    use std::collections::{BTreeMap, BTreeSet};

    fn tables(vcpus: usize, pci: bool, board: Board) -> Tables {
        let functions = [(2u8, 10u32), (3, 11)];
        // OVMF's window at 3 GiB of low RAM: C0000000H-FBFFFFFFH.
        let window = crate::pci::platform::Window::firmware(3 << 30, crate::pci::platform::Window::PC_TOP).unwrap();
        let root = RootBridge {
            functions: &functions,
            io_window: false,
            window,
        };
        acpi::build_firmware(vcpus, pci.then_some(root), board)
    }

    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }
    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |s, &x| s.wrapping_add(x))
    }
    fn cstr(b: &[u8]) -> String {
        assert_eq!(b[NAME - 1], 0, "a NUL-terminated name");
        String::from_utf8(b[..b.iter().position(|&c| c == 0).unwrap()].to_vec()).unwrap()
    }

    /// Reads a file as OVMF does: the directory through the ports, then the item.
    fn fw_file(devices: &Devices, file: &str) -> Option<Vec<u8>> {
        let read = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| devices.port(0, fw_cfg::DATA, 1, None).unwrap() as u8)
                .collect()
        };
        devices
            .port(0, fw_cfg::SELECTOR, 2, Some(fw_cfg::FILE_DIR.into()))
            .unwrap();
        let count = u32::from_be_bytes(read(4).try_into().unwrap());
        let mut found = None;
        for _ in 0..count {
            let e = read(64);
            if cstr(&e[8..]) == file {
                found = Some((
                    u16::from_be_bytes([e[4], e[5]]),
                    u32::from_be_bytes(e[..4].try_into().unwrap()) as usize,
                ));
            }
        }
        let (select, size) = found?;
        devices
            .port(0, fw_cfg::SELECTOR, 2, Some(select.into()))
            .unwrap();
        Some(read(size))
    }

    /// One allocated blob of the model: its address and bytes.
    struct Blob {
        base: u64,
        bytes: Vec<u8>,
    }

    /// OVMF's `InstallQemuFwCfgTables`, modelled: the script and files read through the fw_cfg ports, each ALLOCATE
    /// placed at the next address of `bases`, the commands run with OVMF's checks, then the second pass over the
    /// ADD_POINTER targets. Returns the blobs by name and the installed tables (signature, address, bytes) in order.
    #[allow(clippy::type_complexity)]
    fn harvest(
        devices: &Devices,
        bases: &[u64],
    ) -> (BTreeMap<String, Blob>, Vec<([u8; 4], u64, Vec<u8>)>) {
        let script = fw_file(devices, LOADER).expect("etc/table-loader");
        assert_eq!(script.len() % ENTRY, 0);
        let entries: Vec<&[u8]> = script.chunks(ENTRY).collect();
        // Files named by a pointer of fewer than 8 bytes are allocated below 4 GiB.
        let restricted: BTreeSet<String> = entries
            .iter()
            .filter(|e| u32_at(e, 0) == ADD_POINTER && e[4 + 2 * NAME + 4] < 8)
            .map(|e| cstr(&e[4 + NAME..]))
            .collect();
        let mut blobs: BTreeMap<String, Blob> = BTreeMap::new();
        let mut bases = bases.iter();
        for e in &entries {
            let c = &e[4..];
            match u32_at(e, 0) {
                ALLOCATE => {
                    let file = cstr(c);
                    let align = u32_at(c, NAME);
                    assert!(
                        align.is_power_of_two() && align <= 4096,
                        "{file}: alignment {align}"
                    );
                    let bytes = fw_file(devices, &file).expect("an allocated file exists");
                    let base = *bases.next().expect("a base per ALLOCATE");
                    assert_eq!(base % 4096, 0, "whole pages");
                    if restricted.contains(&file) {
                        assert!(base + bytes.len() as u64 <= 1 << 32, "{file} below 4 GiB");
                    }
                    assert!(
                        blobs.insert(file, Blob { base, bytes }).is_none(),
                        "duplicated file"
                    );
                }
                ADD_POINTER => {
                    let (file, pointee) = (cstr(c), cstr(&c[NAME..]));
                    let (offset, size) = (u32_at(c, 2 * NAME) as usize, c[2 * NAME + 4] as usize);
                    assert!([1, 2, 4, 8].contains(&size));
                    let (pointee_base, pointee_len) = {
                        let b = &blobs[&pointee];
                        (b.base, b.bytes.len() as u64)
                    };
                    let b = blobs
                        .get_mut(&file)
                        .expect("the pointer's file is allocated");
                    assert!(b.bytes.len() >= size && b.bytes.len() - size >= offset);
                    let value = read(&b.bytes, offset, size);
                    assert!(
                        value < pointee_len,
                        "{file}+{offset:#x}: pointer value inside {pointee}"
                    );
                    let value = value + pointee_base;
                    assert!(
                        size == 8 || value >> (8 * size) == 0,
                        "relocated pointer fits"
                    );
                    write(&mut b.bytes, offset, size, value);
                }
                ADD_CHECKSUM => {
                    let file = cstr(c);
                    let (at, start, len) = (
                        u32_at(c, NAME) as usize,
                        u32_at(c, NAME + 4) as usize,
                        u32_at(c, NAME + 8) as usize,
                    );
                    let b = blobs.get_mut(&file).unwrap();
                    assert!(
                        b.bytes.len() > at && b.bytes.len() >= len && b.bytes.len() - len >= start
                    );
                    b.bytes[at] = 0u8.wrapping_sub(sum(&b.bytes[start..start + len]));
                }
                other => panic!("unexpected command {other}"),
            }
        }
        // The second pass.
        let mut seen = BTreeSet::new();
        let mut installed = Vec::new();
        for e in &entries {
            if u32_at(e, 0) != ADD_POINTER {
                continue;
            }
            let c = &e[4..];
            let (file, pointee) = (cstr(c), cstr(&c[NAME..]));
            let (offset, size) = (u32_at(c, 2 * NAME) as usize, c[2 * NAME + 4] as usize);
            let value = read(&blobs[&file].bytes, offset, size);
            let b = &blobs[&pointee];
            assert!(value >= b.base && value < b.base + b.bytes.len() as u64);
            if !seen.insert(value) {
                continue;
            }
            let rest = &b.bytes[(value - b.base) as usize..];
            let signature: [u8; 4] = rest[..4].try_into().unwrap();
            let len = |o: usize| u32_at(rest, o) as usize;
            let size =
                if rest.len() >= 64 && &signature == b"FACS" && (64..=rest.len()).contains(&len(4))
                {
                    len(4)
                } else if rest.len() >= 36
                    && (36..=rest.len()).contains(&len(4))
                    && sum(&rest[..len(4)]) == 0
                {
                    if [b"RSDT", b"XSDT"].contains(&&signature) {
                        continue;
                    }
                    len(4)
                } else {
                    0
                };
            if size > 0 {
                installed.push((signature, value, rest[..size].to_vec()));
            }
        }
        (blobs, installed)
    }

    fn served(t: &Tables) -> Devices {
        let mut fw = FwCfg::new(2);
        fw.add_file("etc/e820", fw_cfg::e820(1 << 30, 0)).unwrap();
        fw.add_acpi(t).unwrap();
        let mut devices = Devices::new(1 << 30);
        fw.install(&mut devices).unwrap();
        devices
    }

    /// OVMF's harvest installs exactly FACP, FACS, DSDT and APIC, each checksummed, every pointer inside the
    /// buffers: with and without the bus and the optional devices, at 1-8 vCPUs, at two pairs of bases.
    #[test]
    fn ovmf_installs_every_table() {
        for (vcpus, pci, board) in [
            (1, false, Board::default()),
            (2, true, Board::default()),
            (
                4,
                true,
                Board {
                    pvpanic: true,
                    ps2: true,
                },
            ),
            (
                8,
                false,
                Board {
                    pvpanic: false,
                    ps2: true,
                },
            ),
        ] {
            let t = tables(vcpus, pci, board);
            let devices = served(&t);
            for bases in [[0x7ff0_0000, 0x7fef_f000], [0x1000, 0xbfff_f000]] {
                let (blobs, installed) = harvest(&devices, &bases);
                let names: Vec<&[u8; 4]> = installed.iter().map(|(s, ..)| s).collect();
                let mut sorted = names.clone();
                sorted.sort();
                assert_eq!(
                    sorted,
                    [b"APIC", b"DSDT", b"FACP", b"FACS"],
                    "{vcpus} {pci} {board:?}"
                );
                let at = |sig: &[u8; 4]| installed.iter().find(|(s, ..)| s == sig).unwrap();
                for (sig, _, bytes) in &installed {
                    if sig != b"FACS" {
                        assert_eq!(sum(bytes), 0, "{}", String::from_utf8_lossy(sig));
                    }
                }
                // The FADT's pointers name the installed FACS and DSDT.
                let fadt = &at(b"FACP").2;
                assert_eq!(u64::from(u32_at(fadt, 36)), at(b"FACS").1);
                assert_eq!(u64::from(u32_at(fadt, 40)), at(b"DSDT").1);
                assert_eq!(read(fadt, 140, 8), at(b"DSDT").1);
                // The RSDP, checksummed, names the XSDT, which names the FADT and MADT.
                let rsdp = &blobs[RSDP].bytes;
                assert_eq!((sum(&rsdp[..20]), sum(rsdp)), (0, 0));
                let tb = &blobs[TABLES];
                let xsdt = &tb.bytes[(read(rsdp, 24, 8) - tb.base) as usize..];
                assert_eq!(&xsdt[..4], b"XSDT");
                assert_eq!(sum(&xsdt[..u32_at(xsdt, 4) as usize]), 0);
                assert_eq!(
                    [read(xsdt, 36, 8), read(xsdt, 44, 8)],
                    [at(b"FACP").1, at(b"APIC").1]
                );
            }
        }
    }

    /// Replayed at the address the builder would have used, the files are byte for byte the tables built there: the
    /// script restores every pointer and checksum.
    #[test]
    fn replay_reproduces_the_built_tables() {
        let t = tables(
            4,
            true,
            Board {
                pvpanic: true,
                ps2: true,
            },
        );
        let devices = served(&t);
        let (tables_at, rsdp_at) = (0x7ff0_0000u64, 0x7fef_f000u64);
        let (blobs, _) = harvest(&devices, &[tables_at, rsdp_at]);
        // The builder puts the XSDT, the first table, 64 bytes after the RSDP.
        let shift = tables_at - 64;
        let rebuilt = rebase(&t, shift);
        let rsdp = &rebuilt.iter().find(|(a, _)| *a == shift).unwrap().1;
        assert_eq!(&blobs[RSDP].bytes, rsdp);
        let tb = &blobs[TABLES];
        for (a, b) in rebuilt.iter().filter(|(a, _)| *a != shift) {
            let at = (a - tb.base) as usize;
            assert_eq!(
                &tb.bytes[at..at + b.len()],
                &b[..],
                "{}",
                String::from_utf8_lossy(&b[..4])
            );
        }
    }

    /// `t`'s blobs moved by `shift`: every pointer the builder writes (RSDP's XSDT, XSDT entries, FADT's FACS and DSDT
    /// fields) adjusted and every checksum recomputed, independently of [`files`].
    fn rebase(t: &Tables, shift: u64) -> Vec<(u64, Vec<u8>)> {
        let fix = |b: &mut Vec<u8>, at: usize, size: usize| {
            let v = read(b, at, size);
            if v != 0 {
                write(b, at, size, v + shift);
            }
        };
        t.blobs
            .iter()
            .map(|(a, b)| {
                let mut b = b.clone();
                match &b[..4] {
                    b"RSD " => {
                        fix(&mut b, 24, 8);
                        b[8] = 0;
                        b[8] = 0u8.wrapping_sub(sum(&b[..20]));
                        b[32] = 0;
                        b[32] = 0u8.wrapping_sub(sum(&b));
                    }
                    b"XSDT" => (36..b.len()).step_by(8).for_each(|o| fix(&mut b, o, 8)),
                    b"FACP" => [(36, 4), (40, 4), (132, 8), (140, 8)]
                        .into_iter()
                        .for_each(|(o, s)| fix(&mut b, o, s)),
                    _ => {}
                }
                if &b[..4] != b"FACS" && &b[..4] != b"RSD " {
                    b[9] = 0;
                    b[9] = 0u8.wrapping_sub(sum(&b));
                }
                (a + shift, b)
            })
            .collect()
    }

    /// The script's commands: two ALLOCATEs first (tables 64-byte aligned in the high zone, RSDP 16-byte aligned in the
    /// F segment), every name NUL-terminated, checksum bytes zero in the served files.
    #[test]
    fn script_shape() {
        let t = tables(2, true, Board::default());
        let f = files(&t).unwrap();
        let entries: Vec<&[u8]> = f.loader.chunks(ENTRY).collect();
        assert_eq!(f.loader.len() % ENTRY, 0);
        assert_eq!(u32_at(entries[0], 0), ALLOCATE);
        assert_eq!(
            (
                cstr(&entries[0][4..]),
                u32_at(entries[0], 4 + NAME),
                entries[0][8 + NAME]
            ),
            (TABLES.into(), 64, ZONE_HIGH)
        );
        assert_eq!(
            (
                cstr(&entries[1][4..]),
                u32_at(entries[1], 4 + NAME),
                entries[1][8 + NAME]
            ),
            (RSDP.into(), 16, ZONE_FSEG)
        );
        let count = |kind| entries.iter().filter(|e| u32_at(e, 0) == kind).count();
        // RSDP->XSDT, XSDT->FACP and APIC, FACP's FIRMWARE_CTRL, DSDT and X_DSDT (X_FIRMWARE_CTRL is 0).
        assert_eq!(count(ADD_POINTER), 6);
        // XSDT, FACP, DSDT, APIC, and the RSDP's two.
        assert_eq!(count(ADD_CHECKSUM), 6);
        assert_eq!((f.rsdp[8], f.rsdp[32]), (0, 0));
        assert_eq!(
            read(&f.rsdp, 24, 8),
            0,
            "the XSDT, first in etc/acpi/tables"
        );
        for at in [0usize, 64] {
            let sig = &f.tables[at..at + 4];
            assert!(sig == b"XSDT" || sig == b"FACP");
            assert_eq!(f.tables[at + 9], 0);
        }
    }

    /// Refused: the mailbox page (no table points to it) and a dangling pointer.
    #[test]
    fn refusals() {
        let with_mailbox = acpi::build_tables(2, 0, &[], None, true, Board::default());
        assert!(files(&with_mailbox).unwrap_err().contains("mailbox"));
        let mut t = tables(1, false, Board::default());
        let xsdt = t
            .blobs
            .iter_mut()
            .find(|(_, b)| &b[..4] == b"XSDT")
            .unwrap();
        write(&mut xsdt.1, 44, 8, 0x1234);
        assert!(files(&t).unwrap_err().contains("not the start of a table"));
    }
}
