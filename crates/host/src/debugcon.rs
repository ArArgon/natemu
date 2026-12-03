//! The debug console (OVMF plan P1): QEMU's `isa-debugcon` at port 402H, where OVMF's DEBUG builds write their log
//! (`OvmfPkg/Library/PlatformDebugLibIoPort`: a read answering E9H says the port is there, then one byte per OUT).
//! A debugging aid, off by default (`debug.io.debugcon` in [`crate::linux::Boot::debug`], `debug.debugcon = "PATH"`), in any boot kind: every
//! byte is a port exit and one unbuffered write to the file, so the log is whole when a run stops anywhere; never on in
//! a benchmark.
use crate::devices::{Device, Devices};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The device's one port.
pub const PORT: u16 = 0x402;
/// What a read answers (QEMU's `debugcon` read-back value, which OVMF's probe compares with).
pub const PROBE: u8 = 0xe9;

struct DebugCon<W> {
    sink: W,
}
impl<W: Write + Send> Device for DebugCon<W> {
    fn read(&mut self, _vcpu: usize, _offset: u64, _size: u64) -> Option<u64> {
        Some(PROBE.into())
    }
    fn write(&mut self, _vcpu: usize, _offset: u64, _size: u64, value: u64) -> bool {
        // A failed write (a full disk) loses log bytes, never the guest's run.
        let _ = self.sink.write_all(&[value as u8]);
        true
    }
}

/// Puts the device on `devices` at [`PORT`], writing to `sink`.
fn install_on(devices: &mut Devices, sink: impl Write + Send + 'static) -> crate::Result<()> {
    devices.register_ports(PORT.into(), 1, Arc::new(Mutex::new(DebugCon { sink })))
}

/// Puts the device on `devices` at [`PORT`], its bytes going to the file `path`: created, or emptied; with `append`
/// (a machine started again, [`crate::linux::Boot::restarted`]) kept and added to.
pub(crate) fn install(devices: &mut Devices, path: &Path, append: bool) -> crate::Result<()> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(!append)
        .append(append)
        .open(path)
        .map_err(|e| format!("debug.debugcon: {}: {e}", path.display()))?;
    install_on(devices, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OVMF's probe: 402H reads E9H; one port only (401H and 403H unassigned).
    #[test]
    fn the_probe_reads_e9() {
        let mut devices = Devices::new(1 << 30);
        install_on(&mut devices, Vec::new()).unwrap();
        assert_eq!(devices.port(0, PORT, 1, None), Ok(0xe9));
        assert_eq!(devices.port(0, PORT - 1, 1, None), Ok(0xff));
        assert_eq!(devices.port(0, PORT + 1, 1, None), Ok(0xff));
    }

    /// Bytes written to 402H reach the file in order, each as it is written (nothing buffered); the file starts empty.
    #[test]
    fn bytes_reach_the_file_in_order() {
        let dir = std::env::temp_dir().join(format!("natemu-debugcon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("debug.log");
        std::fs::write(&path, "old").unwrap();
        let mut devices = Devices::new(1 << 30);
        install(&mut devices, &path, false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        for (i, b) in b"SecCoreStartupWithStack\r\n".iter().enumerate() {
            assert_eq!(devices.port(0, PORT, 1, Some((*b).into())), Ok(0));
            assert_eq!(std::fs::read(&path).unwrap().len(), i + 1);
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"SecCoreStartupWithStack\r\n");
        // A machine started again (`append`) keeps the first start's bytes and adds its own.
        let mut again = Devices::new(1 << 30);
        install(&mut again, &path, true).unwrap();
        assert_eq!(again.port(0, PORT, 1, Some(b'S'.into())), Ok(0));
        assert_eq!(std::fs::read(&path).unwrap(), b"SecCoreStartupWithStack\r\nS");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file that cannot be made is a launch error naming the key and the path.
    #[test]
    fn an_unwritable_path_is_refused() {
        let mut devices = Devices::new(1 << 30);
        let e = install(&mut devices, Path::new("/nonexistent-dir/debug.log"), false).unwrap_err();
        assert!(e.starts_with("debug.debugcon: /nonexistent-dir/debug.log: "), "{e}");
    }
}
