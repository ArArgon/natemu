//! `natemu`, the boot entry: boots a Linux bzImage on the library's [`natemu::linux::Boot`] with the persistent compile
//! cache on by default ([`natemu::compile_cache::Config::new`]).
//!
//!   natemu [--config FILE] [--set KEY=VALUE]... [--help-debug] [--fexc FILE] [--kernel FILE | --uefi FILE[,VARS] | --firmware FILE]
//!       [--runtime FILE] [--initrd FILE] [--cmdline TEXT] [--ram SIZE] [--vcpus N] [--serial FILE] [--serial-stdin]
//!       [--speculation-barriers] [--fp fast|accurate] [--compile-cache DIR|off] [--compile-cache-mb N] [--rng] [--disk FILE]
//!       [--net] [--net-forward [tcp|udp:]HOST_PORT:GUEST_PORT] [--net-host-loopback] [--virtio-transport SPEC]
//!
//! Named arguments (clap; `natemu --help`); the configuration file is described in docs/guide/configuration.md.
//!
//! **Layers.** A launch is built lowest first from: the built-in defaults, the `--config FILE`, the flags, then
//! `--set KEY=VALUE` (so `--set` wins; [`flags::load_with_default_fexc`], the format is `natemu_launch::config`). `--kernel` is required unless
//! the file gives `[boot.kernel] image` (or `--uefi`/`--firmware` is used); `--fexc` defaults to a compiler beside this
//! binary (`../lib/fexc` or sibling `fexc`) unless `[engine] fexc` or `--fexc` is given. M2 Part 2: `--firmware FILE` (or `[boot.firmware] image`) boots a firmware image
//! instead of a kernel, at the top of the 4 GiB space, read-only, the boot processor at its reset vector in the power-on state
//! (`[boot.firmware] start = "flat32"`: in flat 32-bit protected mode), the others waiting for a start-up IPI; no initrd,
//! command line or virtio device then. `--disk`, `--net` and `--rng` are refused when the file lists devices of that
//! kind; edit a listed device with `--set disk.ID.path=...`. Paths in the file are relative to the file's folder; paths in
//! flags and `--set` are relative to the working directory.
//!
//! **UEFI.** `--uefi FILE` (or `[boot.uefi] image`) boots through UEFI firmware, an OVMF image the user names: one file
//! holding the variables and the code (OVMF.fd), or `--uefi CODE,VARS` (`[boot.uefi] code` and `vars`) for the two parts
//! (OVMF_CODE.fd and OVMF_VARS.fd), which natemu puts together as the one file has them (the variables below the code,
//! [`uefi_image`]). It is the firmware boot above from the reset state, with PCI as the transport's default and a guest
//! reset starting the machine again. The firmware keeps its variables in the guest's memory; `[boot.uefi] nvram` (or
//! `--set boot.uefi.nvram=FILE`) names the VM's variables file ([`nvram`]): created from the image's variables on first
//! use, locked for the process, given to the firmware as its variables at every start, and saved from guest memory
//! whenever a run of the machine ends, however it ends (a hard kill loses that run's changes). Without it what the guest
//! stores is lost when the machine restarts or natemu exits (docs/guide/configuration.md, "Booting through UEFI").
//!
//! **Guest reset.** `machine.on_reset`: `restart` starts the machine again in this process ([`boot`]'s loop: the
//! configuration and the input files as first read, the disks as the guest left them, COM1's file and the debug
//! console's appended to), `exit` ends the run with status 2. The default is `restart` in a UEFI boot and `exit` in a
//! kernel boot and a `--firmware` boot. A snapshot disk, a profile or a timing log makes a reset end the run.
//!
//! **Transport.** Virtio devices attach over PCI when a `--config` file is given or the boot is a UEFI boot, and over MMIO
//! otherwise (the old command lines); `--virtio-transport` and `machine.transport` override either.
//!
//! **Disks.** `--disk FILE` is the first writable disk (id `disk0`); the image format (raw or qcow2) is detected from its
//! first bytes, not from the name. Disks beyond the first, read-only disks, ids and qcow2 backing files (`backing`) come
//! from the file or `--set disk.ID.backing=FILE`.
//!
//! **Serial.** `--serial FILE` writes COM1 to that file, so `--serial stdout` is a file named `stdout`; the keyword form is
//! `[serial] output = "stdout"` (or `--set serial.output=stdout`), which means standard output. Without either, COM1 goes
//! to standard output. The stop of the vCPU that ended the run is written to standard error, after each vCPU's report
//! (`natemu::execution`'s diagnostics: guest RIP, mode, CPL, instruction bytes, registers, code identity; none at a power-off,
//! a reset, a guest panic or a cancel).
//! SIGINFO (Ctrl-T) prints every vCPU's report while the run goes on (`debug.run.inspect`, on by default); `debug.run.watchdog`
//! (seconds, default 60) bounds a vCPU's stay in guest code without a host exit (the run ends with its report); a vCPU that
//! long in the host outside a compile (a blocked serial write, say) is reported once and the run goes on.
//!
//! **Debug settings.** Switches for tests and measurements are keys only (`[debug.GROUP] KEY` in the file, `--set
//! debug.GROUP.KEY=VALUE`); `natemu --help-debug` lists them (`natemu_launch::debug`). natemu reads no environment
//! variable for a setting: one it no longer reads, still set, makes it refuse to start, naming the key that replaced it
//! (`natemu_launch::removed`).
//!
//! `--runtime` defaults to `../lib/natemu-runtime`, sibling `natemu-runtime`, or the resident built beside this binary
//! (`<target>/aarch64-unknown-none/<profile>/natemu-runtime` for `<target>/<profile>/natemu`) when that file exists. `--ram` takes bytes, 0x hex, or a K/M/G suffix (binary units:
//! 2G = 2048M = 0x80000000). Exits 0 when the guest powered off, 2 at any other stop (a guest panic included, and a guest reset that does not start the machine again; SIGINT or
//! SIGTERM cancels the run: `Cancelled`; a second one exits 130 at once), 1 on a host error (a failed serial write and a
//! refused command line included; `--help` and `--help-debug` exit 0). `debug.run.perf_log` turns on the library's timing log
//! (`natemu::perf`). `--serial-stdin` (off by default) feeds standard input to COM1 (`natemu::linux::serial_stdin`): a
//! terminal in raw mode, Ctrl-C to the guest, Ctrl-A x cancels the run. `debug.profile.name` (a measurement; a resident
//! built with its `profile` feature) samples every vCPU into `NAME.samples` and `NAME.objects` (`natemu::sampler`);
//! SIGUSR1 turns sampling off and on.
//! `--speculation-barriers` turns on the resident's page-walk barriers (refused without FEAT_SB; with FEAT_CSV3 they
//! advertise RDCL_NO: `natemu::linux::Boot::speculation_barriers`). Not given, they are on where the host has FEAT_SB and
//! FEAT_CSV3 and off elsewhere (`natemu::linux::Boot::speculation_barriers_by_default`; owner, December 2);
//! `--set engine.speculation_barriers=false` turns them off.
//!
//! **Platform devices.** `machine.pvpanic` (default on; `--set machine.pvpanic=false` turns it off) adds the pvpanic device
//! (`natemu::pvpanic`, `natemu::linux::Boot::pvpanic`): a guest kernel's panic ends the run with `Power(4)` (the
//! driver's `panic`), exit status 2. `machine.smbios` (default on; `--set machine.smbios=false` turns it off) adds SMBIOS 3.0
//! tables (`natemu::boot::smbios`, `natemu::linux::Boot::smbios`): the guest's DMI scan finds their entry point at F0000H;
//! a firmware boot ignores it. `machine.ps2` (default on; `--set machine.ps2=false` turns it off) adds the 8042 keyboard
//! controller with a PS/2 keyboard and mouse (`natemu::ps2`, `natemu::linux::Boot::ps2`); without it port 64H only
//! takes the reset command FEH. Either way `reboot=k` ends the run with `Power(2)`.
mod flags;
mod nvram;
use clap::{CommandFactory, FromArgMatches};
use natemu::execution::Stop;
use natemu::virtio::{PortForward, SlirpOptions};
use natemu_launch::config;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Largest image or initrd read (the boot protocol's 32-bit sizes).
const MAX_INPUT: usize = 1 << 32;

/// Boot a Linux bzImage (x86-64) under natemu.
#[derive(clap::Parser)]
#[command(
    name = "natemu",
    after_help = "Settings are layered, lowest first: defaults, --config FILE, the flags, --set. --kernel and --fexc may \
    instead come from the file. Virtio devices use PCI with a --config file and MMIO without one (--virtio-transport \
    overrides). natemu reads no environment variables for settings: it refuses to start when one it no longer reads is \
    set, naming the key that replaced it. Debug settings: natemu --help-debug. See docs/guide/configuration.md.\n\n\
    A guest reset starts the machine again in a UEFI boot and ends the run otherwise (machine.on_reset). \
    Exit status: 0 the guest powered off, 2 any other stop (a reset that ends the run, a guest panic, a typed stop, \
    a watchdog, SIGINT/SIGTERM), 1 a host error."
)]
pub struct Cli {
    /// Guest RAM: bytes, 0x hex, or a K/M/G suffix [default: 2G]
    #[arg(long, value_name = "SIZE", value_parser = natemu_launch::config::size, help_heading = "Machine")]
    ram: Option<u64>,
    /// Processors [default: 1]
    #[arg(long, value_name = "N", help_heading = "Machine")]
    vcpus: Option<usize>,
    /// The Linux bzImage (required unless the --config file has `[boot.kernel] image`, or the boot is through UEFI or a firmware image)
    #[arg(long, value_name = "FILE", help_heading = "Boot")]
    kernel: Option<PathBuf>,
    /// Boot through UEFI firmware instead of starting a kernel: an OVMF image in one file (OVMF.fd), or its two parts as
    /// `CODE,VARS` (OVMF_CODE.fd,OVMF_VARS.fd); the firmware then boots from the disks (`[boot.uefi]` in the file;
    /// docs/guide/configuration.md)
    #[arg(long, value_name = "FILE[,VARS]", value_parser = uefi_files, conflicts_with_all = ["kernel", "initrd", "cmdline", "firmware"], help_heading = "Boot")]
    uefi: Option<(PathBuf, Option<PathBuf>)>,
    /// Boot a firmware image instead of a kernel: it lies at the top of the 4 GiB space, read-only, and the boot processor
    /// starts at its reset vector (`[boot.firmware]` in the file; docs/guide/configuration.md)
    #[arg(long, value_name = "FILE", conflicts_with_all = ["kernel", "initrd", "cmdline"], help_heading = "Boot")]
    firmware: Option<PathBuf>,
    /// An initrd (initramfs) to load
    #[arg(long, value_name = "FILE", help_heading = "Boot")]
    initrd: Option<PathBuf>,
    /// The kernel command line
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true, help_heading = "Boot")]
    cmdline: Option<String>,
    /// The first disk, writable (id disk0; the image format is detected from its content: raw or qcow2 (an overlay also needs --set disk.disk0.backing=BASE); exclusive use; a guest power-off flushes it to the device). More disks, read-only disks and ids need a --config file
    #[arg(long, value_name = "FILE", help_heading = "Disks and devices")]
    disk: Option<PathBuf>,
    /// Expose the virtio entropy device
    #[arg(long, help_heading = "Disks and devices")]
    rng: bool,
    /// How virtio devices attach: `mmio` or `pci` for all, or (experimental) per device, e.g. `disk=pci,net=mmio,rng=mmio`
    /// (keys disk, net, rng, console; unnamed devices take mmio, or pci with --uefi) [default: pci with a --config file or --uefi, mmio otherwise]
    #[arg(long, value_name = "SPEC", value_parser = natemu_launch::config::transport_arg, default_value = "mmio", hide_default_value = true, help_heading = "Disks and devices")]
    virtio_transport: natemu_launch::config::TransportArg,
    /// Expose a virtio network device on user-mode NAT (libslirp; IPv4, DHCP, DNS)
    #[arg(long, help_heading = "Network")]
    net: bool,
    /// Forward host 127.0.0.1:HOST_PORT to guest 10.0.2.15:GUEST_PORT (repeatable; default TCP)
    /// UDP requires --net-host-loopback; host port 53 and repeated UDP guest ports are unsupported
    #[arg(long, requires = "net", value_name = "[tcp|udp:]HOST_PORT:GUEST_PORT", value_parser = natemu_launch::config::port_forward, help_heading = "Network")]
    net_forward: Vec<PortForward>,
    /// Allow guest 10.0.2.2:PORT to reach host 127.0.0.1:PORT (broad localhost access; default off)
    #[arg(long, requires = "net", help_heading = "Network")]
    net_host_loopback: bool,
    /// Write COM1's output to FILE [default: standard output]; the name `stdout` here is a file (the file key `output = "stdout"` means standard output)
    #[arg(long, value_name = "FILE", help_heading = "Display and console")]
    serial: Option<PathBuf>,
    /// Feed standard input to COM1; Ctrl-A x cancels the run
    #[arg(long, value_parser = clap::builder::BoolishValueParser::new(), help_heading = "Display and console")]
    serial_stdin: bool,
    /// The fexc compiler [default: ../lib/fexc or fexc beside this binary, or `[engine] fexc`]
    #[arg(long, value_name = "FILE", help_heading = "Engine")]
    fexc: Option<PathBuf>,
    /// The resident runtime ELF [default: ../lib/natemu-runtime, sibling, or target build]
    #[arg(long, value_name = "FILE", help_heading = "Engine")]
    runtime: Option<PathBuf>,
    /// Floating-point mode: fast (the default) or accurate (changes the generated code only on a host without FEAT_AFP)
    #[arg(long, value_name = "fast|accurate", default_value = "fast", action = clap::ArgAction::Set, value_parser = natemu::execution::parse_fp, help_heading = "Engine")]
    fp: bool,
    /// The resident's page-walk speculation barriers (needs FEAT_SB; default: on where the host has FEAT_SB and FEAT_CSV3)
    #[arg(long, value_parser = clap::builder::BoolishValueParser::new(), help_heading = "Engine")]
    speculation_barriers: bool,
    /// The persistent compile cache's directory, or off [default: ~/Library/Caches/natemu/fexc]
    #[arg(long, value_name = "DIR|off", help_heading = "Engine")]
    compile_cache: Option<PathBuf>,
    /// The compile cache's cap in MiB [default: the guest's RAM, at most a tenth of its volume's free space, at least 1 GiB]
    #[arg(long, value_name = "N", help_heading = "Engine")]
    compile_cache_mb: Option<u64>,
    /// A configuration file (TOML; see docs/guide/configuration.md); its settings are overridden by the flags and `--set`
    #[arg(long, value_name = "FILE", help_heading = "Control")]
    config: Option<PathBuf>,
    /// Override one setting, e.g. `machine.ram=4G`, `disk.root.readonly=true` or `debug.pcid.slots=2` (repeatable; wins over everything else; a key set twice is an error; a device is addressed by its id and cannot be created)
    #[arg(long = "set", value_name = "KEY=VALUE", allow_hyphen_values = true, help_heading = "Control")]
    set: Vec<String>,
    /// List the debug settings (keys for tests and measurements) and exit
    #[arg(long, help_heading = "Control")]
    help_debug: bool,
    /// Which flags clap took from the command line (filled by [`parse_cli`])
    #[arg(skip)]
    given: BTreeSet<String>,
}

/// `--uefi`: `FILE` (the whole firmware) or `CODE,VARS` (its two parts); a path with a comma goes in a `--config` file.
fn uefi_files(text: &str) -> Result<(PathBuf, Option<PathBuf>), String> {
    let bad = || format!("{text:?}: FILE, or CODE,VARS");
    match text.split(',').collect::<Vec<_>>().as_slice() {
        [file] if !file.is_empty() => Ok((file.into(), None)),
        [code, vars] if !code.is_empty() && !vars.is_empty() => Ok((code.into(), Some(vars.into()))),
        _ => Err(bad()),
    }
}

/// Where a firmware volume's header has its file-system GUID and its signature (PI 1.8 volume 3, 3.2.1:
/// `EFI_FIRMWARE_VOLUME_HEADER`, after the 16-byte zero vector).
const FV_GUID: std::ops::Range<usize> = 16..32;
const FV_SIGNATURE: std::ops::Range<usize> = 40..44;
/// `EFI_SYSTEM_NV_DATA_FV_GUID` (FFF12B8D-7696-4C8B-A985-2747075B4F50) as stored: the volume that holds the variables.
const NV_DATA_FV: [u8; 16] = [0x8d, 0x2b, 0xf1, 0xff, 0x96, 0x76, 0x8b, 0x4c, 0xa9, 0x85, 0x27, 0x47, 0x07, 0x5b, 0x4f, 0x50];

const FV_LENGTH: std::ops::Range<usize> = 32..40;
/// The most a firmware image may be (the library's `MAX_FIRMWARE_BYTES`, which its launch checks again): no file of a
/// firmware boot is read beyond it.
const MAX_FIRMWARE: usize = 16 << 20;

/// Reads one file of a firmware boot, refusing one over [`MAX_FIRMWARE`] by its size, before any of it is read (a disk
/// image named by mistake is gigabytes).
fn read_firmware(path: &Path) -> natemu::Result<Vec<u8>> {
    let size = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    if size > MAX_FIRMWARE as u64 {
        return Err(format!(
            "{} is {size} bytes: a firmware image is at most 16 MiB (is it a disk image?)",
            path.display()
        ));
    }
    natemu::memory::read_input(&path.to_string_lossy(), MAX_FIRMWARE)
}

/// What a firmware file is, by its first firmware volume.
#[derive(Debug, PartialEq)]
enum Volume {
    /// The variables' volume and nothing after it: OVMF_VARS.fd.
    Vars,
    /// The variables' volume with more after it: a whole image, OVMF.fd.
    Whole,
    /// Another volume first: a code file, OVMF_CODE.fd.
    Code,
}
fn volume(path: &Path, bytes: &[u8]) -> natemu::Result<Volume> {
    let not = |why: &str| format!("boot.uefi: {} is not UEFI firmware as OVMF builds it ({why})", path.display());
    if bytes.get(FV_SIGNATURE) != Some(b"_FVH") {
        return Err(not("it does not start with a firmware volume"));
    }
    let length = u64::from_le_bytes(bytes[FV_LENGTH].try_into().unwrap());
    if length > bytes.len() as u64 {
        return Err(not("its first firmware volume is longer than the file"));
    }
    Ok(match (bytes[FV_GUID] == NV_DATA_FV, length == bytes.len() as u64) {
        (true, true) => Volume::Vars,
        (true, false) => Volume::Whole,
        (false, _) => Volume::Code,
    })
}

/// A UEFI boot's image for the top of the 4 GiB space: the one file as it is, or the variables file followed by the
/// code file, which is how an OVMF build lays its one-file image out (the variables at the image's start, so the pair
/// put together is that image). Each file is told by its first firmware volume ([`Volume`]: the variables' volume or
/// another, and whether the file ends with it), so a variables file alone, a code file alone, a swapped pair and a
/// whole image given as one of the pair are refused here and not found by a firmware that fails somewhere inside. No
/// file is read beyond 16 MiB ([`read_firmware`], this function's `read`), and a pair over it is refused before it is
/// put together.
fn uefi_image(files: config::Uefi, read: impl Fn(&Path) -> natemu::Result<Vec<u8>>) -> natemu::Result<Vec<u8>> {
    match files {
        config::Uefi::Image(path) => {
            let image = read(path)?;
            match volume(path, &image)? {
                Volume::Whole => Ok(image),
                Volume::Vars => Err(format!(
                    "boot.uefi: image {} holds only the firmware's variables (OVMF_VARS.fd): give the code too, as code and vars",
                    path.display()
                )),
                Volume::Code => Err(format!(
                    "boot.uefi: image {} holds only the firmware's code (OVMF_CODE.fd): give the variables file too, as code and vars",
                    path.display()
                )),
            }
        }
        config::Uefi::Pair { code, vars } => {
            let (mut image, code_bytes) = (read(vars)?, read(code)?);
            match volume(vars, &image)? {
                Volume::Vars => {}
                Volume::Whole => {
                    return Err(format!(
                        "boot.uefi: vars {} is a whole image, code and variables (which goes in image, alone)",
                        vars.display()
                    ));
                }
                Volume::Code => {
                    return Err(format!(
                        "boot.uefi: vars {} is not a variables file (OVMF_VARS.fd); are code and vars the other way round?",
                        vars.display()
                    ));
                }
            }
            if volume(code, &code_bytes)? != Volume::Code {
                return Err(format!(
                    "boot.uefi: code {} starts with the variables, so it is a variables file or a whole image (which goes in image, alone)",
                    code.display()
                ));
            }
            if image.len() + code_bytes.len() > MAX_FIRMWARE {
                return Err(format!(
                    "boot.uefi: {} and {} are {} bytes together: a firmware image is at most 16 MiB",
                    code.display(),
                    vars.display(),
                    image.len() + code_bytes.len()
                ));
            }
            image.extend_from_slice(&code_bytes);
            Ok(image)
        }
    }
}

/// Standard input as COM1's input in a process that may start its machine again: one thread reads it for the process's
/// life and gives what it read to the run that is attached. Nothing is read before the first run is attached
/// ([`StdinPump::start`] returns its reader), so input that was waiting (a pipe written before natemu started) reaches
/// the first run. At most [`PUMP_CHUNKS`] chunks wait for a run to take them: the thread then stops reading, as a
/// reader that reads standard input itself does. A run's reader ends (as at the input's end) when the next run
/// attaches, so the library's feeding thread of the run before ends too; what was typed between two runs is lost, as
/// keys pressed during a PC's reset are. A launch that cannot start again does not use this: it gives the library
/// standard input itself, as before.
struct StdinPump(std::sync::Arc<std::sync::Mutex<Pump>>);
/// Chunks (of at most 256 bytes) read from standard input and not yet taken by the attached run.
const PUMP_CHUNKS: usize = 16;
type PumpSender = std::sync::mpsc::SyncSender<Vec<u8>>;
enum Pump {
    /// Reading; the attached run's end of the channel.
    Open(PumpSender),
    /// The input ended: every reader ends at once.
    Ended,
}
impl StdinPump {
    /// Starts reading `input` for the first run, whose reader this returns with the pump.
    fn start(mut input: Box<dyn std::io::Read + Send>) -> (Self, Box<dyn std::io::Read + Send>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(PUMP_CHUNKS);
        let state = std::sync::Arc::new(std::sync::Mutex::new(Pump::Open(sender)));
        let shared = state.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                let n = match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                // The attached run's sender, taken out of the lock: the send waits while the run's queue is full.
                let run = match &*shared.lock().unwrap_or_else(|e| e.into_inner()) {
                    Pump::Open(run) => run.clone(),
                    Pump::Ended => break,
                };
                let _ = run.send(buf[..n].to_vec()); // a run that ended takes nothing
            }
            *shared.lock().unwrap_or_else(|e| e.into_inner()) = Pump::Ended;
        });
        (StdinPump(state), Box::new(PumpReader { receiver, rest: Vec::new() }))
    }
    /// The input from now on, for the next run ([`natemu::linux::Prepared::serial_input`]); it replaces the run
    /// before's, whose reader ends once it has taken what was already queued for it.
    fn attach(&self) -> Box<dyn std::io::Read + Send> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(PUMP_CHUNKS);
        if let Pump::Open(run) = &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            *run = sender;
        }
        Box::new(PumpReader { receiver, rest: Vec::new() })
    }
}
struct PumpReader {
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    rest: Vec<u8>,
}
impl std::io::Read for PumpReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.rest.is_empty() {
            match self.receiver.recv() {
                Ok(bytes) => self.rest = bytes,
                Err(_) => return Ok(0), // the next run attached, or the input ended
            }
        }
        let n = buf.len().min(self.rest.len());
        buf[..n].copy_from_slice(&self.rest[..n]);
        self.rest.drain(..n);
        Ok(n)
    }
}

/// Parses the command line, recording which flags came from it.
fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = Cli::command().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    for id in matches.ids() {
        if matches.value_source(id.as_str()) == Some(clap::parser::ValueSource::CommandLine) {
            cli.given.insert(id.as_str().to_string());
        }
    }
    Ok(cli)
}

fn network_summary(enabled: bool, options: &SlirpOptions) -> String {
    use std::fmt::Write;
    if !enabled {
        return String::new();
    }
    let mut summary = String::from(
        "natemu-net: libslirp IPv4; DHCP expected 10.0.2.15; gateway 10.0.2.2; DNS 10.0.2.3\n",
    );
    summary.push_str(if options.host_loopback {
        "natemu-net: host loopback enabled: 10.0.2.2:PORT -> host 127.0.0.1:PORT\n"
    } else {
        "natemu-net: host loopback disabled\n"
    });
    for rule in &options.forwards {
        writeln!(&mut summary, "natemu-net: {rule}").unwrap();
    }
    summary
}

/// No success text escapes on a preparation failure, including a refused forward.
fn report_prepared<T>(
    prepared: natemu::Result<T>,
    summary: &str,
    output: &mut impl std::io::Write,
) -> natemu::Result<T> {
    let prepared = prepared?;
    output
        .write_all(summary.as_bytes())
        .map_err(|e| format!("network summary: {e}"))?;
    Ok(prepared)
}

/// Warnings from the PCI layer (`log` calls), a guest can provoke them: 16 lines, then one notice.
struct PciLog(std::sync::atomic::AtomicUsize);
impl log::Log for PciLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        const MAX: usize = 16;
        if !self.enabled(r.metadata()) || !r.target().starts_with("natemu::pci") {
            return;
        }
        match self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            n if n < MAX => eprintln!("natemu: pci: {}", r.args()),
            n if n == MAX => eprintln!("natemu: pci: further messages suppressed"),
            _ => {}
        }
    }
    fn flush(&self) {}
}

/// Executable paths to probe from: `exe` itself and, if it is a symlink, its canonical target.
fn sibling_candidates(exe: &Path) -> Vec<PathBuf> {
    let mut out = vec![exe.to_path_buf()];
    if let Ok(canon) = std::fs::canonicalize(exe)
        && canon != exe
    {
        out.push(canon);
    }
    out
}

/// The fexc compiler installed beside this binary (`../lib/fexc`, then sibling `fexc`).
fn built_fexc_from(exe: &Path) -> Option<PathBuf> {
    for cand in sibling_candidates(exe) {
        let Some(dir) = cand.parent() else {
            continue;
        };
        if let Some(parent) = dir.parent() {
            let lib = parent.join("lib").join("fexc");
            if lib.is_file() {
                return Some(lib);
            }
        }
        let sibling = dir.join("fexc");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

fn built_fexc() -> Option<PathBuf> {
    built_fexc_from(&std::env::current_exe().ok()?)
}

/// The 3D renderer's folder beside this binary (`../lib/renderer`, then sibling `renderer`).
fn built_renderer_from(exe: &Path) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = sibling_candidates(exe).iter().filter_map(|c| c.parent().map(Path::to_path_buf)).collect();
    dirs.iter().flat_map(|d| [d.parent().map(|p| p.join("lib/renderer")), Some(d.join("renderer"))]).flatten().find(|r| r.is_dir())
}

/// The resident beside this binary (`../lib/natemu-runtime`, sibling `natemu-runtime`, or
/// `<target>/aarch64-unknown-none/<profile>/natemu-runtime`).
fn built_runtime_from(exe: &Path) -> Option<PathBuf> {
    for cand in sibling_candidates(exe) {
        let Some(dir) = cand.parent() else {
            continue;
        };
        if let Some(parent) = dir.parent() {
            let lib = parent.join("lib").join("natemu-runtime");
            if lib.is_file() {
                return Some(lib);
            }
        }
        let sibling = dir.join("natemu-runtime");
        if sibling.is_file() {
            return Some(sibling);
        }
        if let (Some(target), Some(profile)) = (dir.parent(), dir.file_name()) {
            let cargo = target.join("aarch64-unknown-none").join(profile).join("natemu-runtime");
            if cargo.is_file() {
                return Some(cargo);
            }
        }
    }
    None
}

fn built_runtime() -> Option<PathBuf> {
    built_runtime_from(&std::env::current_exe().ok()?)
}

/// The input files as read: a kernel (empty in a firmware boot), a firmware image, an initrd.
#[derive(Clone)]
struct Inputs {
    kernel: Vec<u8>,
    firmware: Option<Vec<u8>>,
    initrd: Option<Vec<u8>>,
}

/// What every start of the machine uses: the configuration and the input files as read once, COM1's host ends.
struct Launch {
    cfg: config::Config,
    runtime: PathBuf,
    /// Whether a guest reset starts the machine again ([`config::Config::restarts`]).
    restarts: bool,
    /// The input files. A launch that can start again keeps them and gives each run a copy; one that cannot (every
    /// kernel boot by default) hands them to its one run, which holds no second copy of a large initrd.
    inputs: Option<Inputs>,
    /// `--serial FILE`, created once: every start writes on (`None`: standard output).
    serial: Option<std::fs::File>,
    /// `--serial-stdin` in a launch that can start again.
    stdin: Option<StdinPump>,
    /// `[boot.uefi] nvram`: the VM's variables file, locked for the process; each run's image gets its contents as the
    /// variable region, and each run's end saves the firmware's store back ([`nvram`]).
    nvram: Option<nvram::Nvram>,
}
impl Launch {
    /// The input files for the next run ([`Launch::inputs`]).
    fn inputs(&mut self) -> Inputs {
        let inputs = if self.restarts { self.inputs.clone() } else { self.inputs.take() };
        inputs.expect("a launch that cannot start again runs once")
    }
}

/// Whether the machine is started again after a run that ended with `stop`: a guest reset, in a launch that restarts
/// (`restarts`), unless someone asked for the run to end meanwhile (`asked`: `quit` on the control socket, Ctrl-A x or
/// a signal that lost the race with the reset; the process then ends as a cancelled run does).
fn starts_again(stop: &Stop, restarts: bool, asked: bool) -> Result<bool, Stop> {
    if !matches!(stop, Stop::Power(natemu::pm::RESET)) || !restarts {
        return Ok(false);
    }
    if asked { Err(Stop::Cancelled) } else { Ok(true) }
}

/// Runs the machine to its end: one run, or, where a guest reset starts it again (`machine.on_reset`,
/// [`config::Config::restarts`]), one run after another until a run ends another way.
fn boot(cli: Cli) -> natemu::Result<Stop> {
    let mut cfg = flags::load_with_default_fexc(&cli, built_fexc())?;
    if cfg.renderer.is_none() {
        cfg.renderer = std::env::current_exe().ok().and_then(|exe| built_renderer_from(&exe));
    }
    cfg.net_options().validate()?;
    // Performance phase (perf plan §2): the library's timing log (`natemu::perf`), off unless set.
    if let Some(path) = &cfg.debug.run.perf_log {
        natemu::perf::enable(path)?;
        natemu::perf::mark("main");
    }
    let runtime = cfg
        .runtime
        .clone()
        .or_else(built_runtime)
        .ok_or("--runtime FILE: no resident built beside this binary")?;
    let fexc = cfg.fexc.as_ref().unwrap(); // `config::validate_boot` checked
    for (what, path) in [("--runtime", &runtime), ("--fexc", fexc)] {
        std::fs::metadata(path).map_err(|e| format!("{what} {}: {e}", path.display()))?;
    }
    let read = |path: &Path| natemu::memory::read_input(&path.to_string_lossy(), MAX_INPUT);
    // A kernel, UEFI firmware, or (M2 Part 2) a firmware image: `config::validate_boot` checked there is exactly one.
    let kernel = cfg.kernel.as_deref().map(read).transpose()?.unwrap_or_default();
    let firmware = match cfg.uefi() {
        Some(files) => Some(uefi_image(files, read_firmware)?),
        None => cfg.firmware.as_deref().map(read_firmware).transpose()?,
    };
    let initrd = cfg.initrd.as_deref().map(read).transpose()?;
    // The VM's variables file: created from the image's variable region on first use, locked for this process.
    let nvram = match (&cfg.uefi_nvram, &firmware, cfg.uefi()) {
        (Some(path), Some(image), Some(files)) => {
            let inputs: Vec<&Path> = match files {
                config::Uefi::Image(image) => vec![image],
                config::Uefi::Pair { code, vars } => vec![code, vars],
            };
            Some(nvram::Nvram::open(path, &image[..nvram::region_len(image)], &inputs)?)
        }
        _ => None,
    };
    let serial = match &cfg.serial_output {
        Some(path) => Some(std::fs::File::create(path).map_err(|e| format!("--serial {}: {e}", path.display()))?),
        None => None,
    };
    // Why a reset would not start the machine again although it was to (a snapshot disk, a profile): said at the reset.
    let restarts = cfg.restarts();
    let mut launch = Launch {
        restarts: restarts == Ok(true),
        cfg,
        runtime,
        inputs: Some(Inputs { kernel, firmware, initrd }),
        serial,
        stdin: None,
        nvram,
    };
    let mut starts = 0;
    loop {
        let stop = run(&mut launch, starts)?;
        match starts_again(&stop, launch.restarts, natemu::linux::Canceller::asked()) {
            Ok(true) => {}
            Ok(false) => {
                if let (Stop::Power(natemu::pm::RESET), Err(why)) = (&stop, &restarts) {
                    eprintln!("natemu: the guest reset the machine; it is not started again: {why}");
                }
                return Ok(stop);
            }
            Err(cancelled) => return Ok(cancelled),
        }
        starts += 1;
        eprintln!("natemu: the guest reset the machine: starting it again ({starts})");
    }
}

/// One run of the machine, from its power-on state (`starts`: how often it was started before in this process).
/// Everything of the run is gone when this returns: its memory, its devices (the disks' files closed, a guest's
/// writes in them), its control socket.
fn run(launch: &mut Launch, starts: u32) -> natemu::Result<Stop> {
    let inputs = launch.inputs();
    let cfg = &launch.cfg;
    let mut boot = config::to_boot(cfg, launch.runtime.clone(), inputs.kernel, inputs.initrd)?;
    boot.firmware = inputs.firmware.map(|mut image| {
        if let Some(nvram) = &launch.nvram {
            nvram.patch(&mut image);
        }
        natemu::boot::firmware::Firmware { image, start: cfg.firmware_start }
    });
    boot.restarted = starts > 0;
    let ram_bytes = boot.ram;
    boot.serial = Some(match &launch.serial {
        Some(file) => Box::new(file.try_clone().map_err(|e| format!("--serial: {e}"))?),
        None => Box::new(std::io::stdout()),
    });
    let summary = network_summary(boot.net, &boot.net_options);
    let vcpus = boot.vcpus;
    let prepared = report_prepared(boot.prepare(), &summary, &mut std::io::stderr().lock())?;
    // SIGINT/SIGTERM cancel the run (a second one exits at once).
    prepared.canceller().on_signals();
    // EL0 sampler: SIGUSR1 toggles sampling while the VM runs.
    if cfg.debug.profile.name.is_some() {
        natemu::sampler::on_signal();
    }
    // M2 task D: SIGINFO (Ctrl-T) prints every vCPU's state and the run goes on; `debug.inspect = false` turns it off.
    if cfg.debug.run.inspect {
        natemu::execution::inspect_on_signal();
    }
    if cfg.serial_stdin {
        // Raw mode only once the signals are handled. A launch that cannot start again gives the library standard
        // input itself; one that can has one reader of standard input for every run.
        let input = match (&launch.stdin, launch.restarts) {
            (_, false) => natemu::linux::serial_stdin(),
            (Some(pump), true) => pump.attach(),
            (None, true) => {
                let (pump, first) = StdinPump::start(natemu::linux::serial_stdin());
                launch.stdin = Some(pump);
                first
            }
        };
        prepared.serial_input(input);
    }
    // `[control] socket`: the control API (docs/guide/control-api.md) for the run; without it, no listener.
    let control = match &cfg.control_socket {
        Some(path) => Some(natemu::control::serve(
            path,
            natemu::control::Target {
                ps2: prepared.ps2().cloned(),
                power_button: prepared.power_button(),
                cancel: prepared.canceller(),
                status: natemu::control::StatusSource {
                    vcpus,
                    started: std::time::Instant::now(),
                },
                irqs: prepared.irqs().clone(),
                display: prepared.display(),
                audio: prepared.audio(),
                tablet: prepared.tablet(),
            },
        )?),
        None => None,
    };
    // The stop of the vCPU whose end ended the run (any vCPU may power off), else the BSP's.
    let stop = prepared.run().and_then(|mut outcome| {
        // `debug.mapped_testdev`: the region table at the end and each vCPU's installs and remap shootdowns.
        if let Some(mapped) = prepared.mapped_report() {
            eprintln!("natemu: mapped {mapped}");
        }
        if let Some(e) = prepared.serial_error() {
            return Err(format!("serial output: {e}"));
        }
        let first = if outcome.ended_first < outcome.each.len() {
            outcome.ended_first
        } else {
            0
        };
        Ok(outcome.each.swap_remove(first).unwrap().0)
    });
    // However the run ended (a power-off, a reset before the next start, a guest panic, a cancel, natemu's own stop or
    // error), the firmware's variables go to the VM's file: guest RAM is still there until `prepared` is dropped. A file
    // that cannot be written ends natemu as a host error (status 1): no power-off reported as clean, no restart from
    // the file's older contents.
    let saved = match &mut launch.nvram {
        Some(nvram) => {
            // SAFETY: used only here, while `prepared` (which owns the backing) is alive, and after its run returned.
            let ram = unsafe { prepared.guest() };
            // Where RAM can be: below 4 GiB, and above it as much as the machine has (holes read as not RAM).
            let ranges = [(0, 1 << 32), (1 << 32, ram_bytes)];
            nvram.save_from(&ranges, |gpa, out| ram.copy_out(gpa, out)).map(|line| eprintln!("{line}"))
        }
        None => Ok(()),
    };
    if let Some(server) = control {
        server.stopped(stop_reason(&stop));
    } // dropped: the socket is removed
    saved.map_err(|e| format!("{e}; the guest's variables of this run are not saved (the machine is not started again)"))?;
    stop
}

/// The control API's `stopped` reason for how the run ended.
fn stop_reason(stop: &natemu::Result<Stop>) -> natemu::control::protocol::StopReason {
    use natemu::control::protocol::StopReason;
    match stop {
        Ok(Stop::Power(natemu::pm::POWEROFF)) => StopReason::PowerOff,
        Ok(Stop::Power(natemu::pm::RESET)) => StopReason::Reset,
        Ok(Stop::Power(natemu::pm::PANIC)) => StopReason::Panic,
        Ok(Stop::Cancelled) => StopReason::Cancelled,
        _ => StopReason::Error,
    }
}

fn main() {
    natemu::priority::raise();
    let cli = match parse_cli(std::env::args_os()) {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => e.exit(), // --help: standard output, exit 0
        Err(e) => {
            let _ = e.print();
            std::process::exit(1); // a refused command line is a host error, not a stop (2)
        }
    };
    if cli.help_debug {
        print!("{}", natemu_launch::debug::help_text());
        std::process::exit(0);
    }
    // A variable natemu no longer reads, still set by a shell or a parent: refused before anything else, naming its key.
    if let Err(refused) = natemu_launch::removed::refuse_removed(std::env::vars_os()) {
        for line in refused.lines() {
            eprintln!("natemu: {line}");
        }
        std::process::exit(1);
    }
    static LOG: PciLog = PciLog(std::sync::atomic::AtomicUsize::new(0));
    let _ = log::set_logger(&LOG).map(|()| log::set_max_level(log::LevelFilter::Warn));
    match boot(cli) {
        Ok(stop) => {
            eprintln!("natemu: {stop:?}");
            std::process::exit(if matches!(stop, Stop::Power(natemu::pm::POWEROFF)) {
                0
            } else {
                2
            });
        }
        Err(error) => {
            eprintln!("natemu: {error}");
            std::process::exit(1);
        }
    }
}

// CLI parsing reads the environment, which some tests temporarily change; they hold this lock.
#[cfg(test)]
static CLI_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::CLI_ENV;

    #[test]
    fn udp_policy_is_checked_before_cli_input_files_are_opened() {
        let _env = CLI_ENV.lock().unwrap();
        let base = [
            "natemu",
            "--runtime",
            "missing-runtime",
            "--fexc",
            "missing-fexc",
            "--kernel",
            "missing-kernel",
            "--net",
        ];
        for (extra, expected) in [
            (
                vec!["--net-forward", "udp:15201:5201"],
                "requires --net-host-loopback",
            ),
            (
                vec!["--net-host-loopback", "--net-forward", "udp:53:5201"],
                "UDP forwarding from host port 53 is unsupported",
            ),
            (
                vec![
                    "--net-host-loopback",
                    "--net-forward",
                    "udp:15201:5201",
                    "--net-forward",
                    "udp:15202:5201",
                ],
                "duplicate UDP guest port 5201",
            ),
        ] {
            let cli = super::parse_cli(base.iter().chain(&extra)).unwrap();
            let error = super::boot(cli).err().expect("invalid UDP configuration");
            assert!(error.contains(expected), "{error}");
        }
        for extra in [
            vec!["--net-forward", "15201:5201"],
            vec!["--net-host-loopback", "--net-forward", "udp:15201:5201"],
        ] {
            let cli = super::parse_cli(base.iter().chain(&extra)).unwrap();
            let error = super::boot(cli)
                .err()
                .expect("fixture input does not exist");
            assert!(
                error.contains("--runtime missing-runtime"),
                "accepted policy must reach input checks: {error}"
            );
        }
    }

    /// How the run ended, as the control API's `stopped` reason.
    #[test]
    fn stop_reasons() {
        use natemu::control::protocol::StopReason;
        use natemu::execution::Stop;
        for (stop, reason) in [
            (Ok(Stop::Power(natemu::pm::POWEROFF)), StopReason::PowerOff),
            (Ok(Stop::Power(natemu::pm::RESET)), StopReason::Reset),
            (Ok(Stop::Power(natemu::pm::PANIC)), StopReason::Panic),
            (Ok(Stop::Cancelled), StopReason::Cancelled),
            (Ok(Stop::Watchdog { pc: 0, el0: true, asked: 0 }), StopReason::Error),
            (Ok(Stop::Power(natemu::pm::DEBUG_EXIT)), StopReason::Error),
            (Err("serial output: broken pipe".to_string()), StopReason::Error),
        ] {
            assert_eq!(super::stop_reason(&stop), reason, "{:?}", stop.as_ref().err());
        }
    }

    #[test]
    fn network_summary_describes_policy_and_static_mappings() {
        let mut options = super::SlirpOptions::default();
        assert_eq!(super::network_summary(false, &options), "");
        assert_eq!(
            super::network_summary(true, &options),
            "natemu-net: libslirp IPv4; DHCP expected 10.0.2.15; gateway 10.0.2.2; DNS 10.0.2.3\nnatemu-net: host loopback disabled\n"
        );
        options.host_loopback = true;
        options.forwards = vec![
            super::config::port_forward("2222:22").unwrap(),
            super::config::port_forward("udp:19000:9000").unwrap(),
        ];
        assert_eq!(
            super::network_summary(true, &options),
            "natemu-net: libslirp IPv4; DHCP expected 10.0.2.15; gateway 10.0.2.2; DNS 10.0.2.3\nnatemu-net: host loopback enabled: 10.0.2.2:PORT -> host 127.0.0.1:PORT\nnatemu-net: tcp 127.0.0.1:2222 -> 10.0.2.15:22\nnatemu-net: udp 127.0.0.1:19000 -> 10.0.2.15:9000\n"
        );
        assert_eq!(super::network_summary(false, &options), "");
    }

    #[test]
    fn network_summary_is_written_only_for_successful_preparation() {
        let summary = "natemu-net: host loopback disabled\n";
        let mut output = Vec::new();
        let bind_error =
            "network: could not install tcp 127.0.0.1:2222 -> 10.0.2.15:22".to_string();
        assert_eq!(
            super::report_prepared::<()>(Err(bind_error.clone()), summary, &mut output),
            Err(bind_error)
        );
        assert!(
            output.is_empty(),
            "failed preparation must not announce a configured network"
        );
        assert_eq!(super::report_prepared(Ok(7), summary, &mut output), Ok(7));
        assert_eq!(output, summary.as_bytes());
        output.clear();
        assert_eq!(super::report_prepared(Ok(7), "", &mut output), Ok(7));
        assert!(output.is_empty());
    }

    #[test]
    fn network_options_accept_static_forwards_and_require_networking() {
        let _env = CLI_ENV.lock().unwrap();
        let base = ["natemu", "--fexc", "f", "--kernel", "k"];
        let parse = |extra: &[&str]| super::parse_cli(base.iter().chain(extra));
        let defaults = parse(&[]).unwrap();
        assert!(!defaults.net && !defaults.net_host_loopback && defaults.net_forward.is_empty());
        for rule in ["2222:22", "tcp:1:65535", "udp:65535:1"] {
            let cli = parse(&["--net", "--net-forward", rule]).unwrap();
            assert_eq!(cli.net_forward.len(), 1);
            let forward = cli.net_forward[0];
            assert_eq!(
                forward.protocol,
                if rule.starts_with("udp:") {
                    natemu::virtio::ForwardProtocol::Udp
                } else {
                    natemu::virtio::ForwardProtocol::Tcp
                }
            );
            let (host, guest) = if rule == "2222:22" {
                (2222, 22)
            } else if rule.starts_with("tcp:") {
                (1, 65535)
            } else {
                (65535, 1)
            };
            assert_eq!(
                (forward.host_port.get(), forward.guest_port.get()),
                (host, guest)
            );
        }
        let cli = parse(&[
            "--net",
            "--net-host-loopback",
            "--net-forward",
            "2222:22",
            "--net-forward",
            "udp:2222:22",
        ])
        .unwrap();
        assert!(cli.net_host_loopback);
        assert_eq!(
            cli.net_forward
                .iter()
                .map(|f| f.protocol)
                .collect::<Vec<_>>(),
            vec![natemu::virtio::ForwardProtocol::Tcp, natemu::virtio::ForwardProtocol::Udp]
        );
        for extra in [
            vec!["--net-host-loopback"],
            vec!["--net-forward", "2222:22"],
        ] {
            assert!(parse(&extra).is_err());
        }
        for rule in [
            "",
            "1",
            "1:",
            ":1",
            "tcp:1",
            "tcp:1:2:3",
            "sctp:1:2",
            "TCP:1:2",
            "0:1",
            "1:0",
            "65536:1",
            "1:65536",
            "+1:2",
            "1:-2",
            " 1:2",
            "1:2 ",
            "1:2\n",
            "0x10:2",
            "１:2",
        ] {
            assert!(
                parse(&["--net", "--net-forward", rule]).is_err(),
                "{rule:?}"
            );
        }
    }

    /// The debug flags are gone: each is an unknown argument (its setting is a key, `natemu --help-debug`).
    #[test]
    fn removed_debug_flags_are_refused() {
        let base = ["natemu", "--fexc", "f", "--kernel", "k"];
        for flag in [
            "--page-currency=on",
            "--writable-on-read=on",
            "--fault-around=16",
            "--pool",
            "--check-reuse",
            "--perf-log=p",
            "--profile=p",
            "--profile-us=1",
            "--profile-start=run",
            "--profile-objects",
        ] {
            let e = super::parse_cli(base.iter().copied().chain([flag])).err().unwrap_or_else(|| panic!("{flag}"));
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "{flag}");
        }
    }

    /// `--help`: the user flags under seven headings in order, `--help-debug` among them, no debug setting.
    #[test]
    fn help_groups_user_flags_under_headings() {
        use clap::CommandFactory;
        let help = super::Cli::command().render_long_help().to_string();
        let at = |heading: &str| help.find(&format!("\n{heading}:\n")).unwrap_or_else(|| panic!("{heading}: {help}"));
        let headings =
            ["Machine", "Boot", "Disks and devices", "Network", "Display and console", "Engine", "Control"].map(at);
        assert!(headings.windows(2).all(|w| w[0] < w[1]), "{help}");
        assert!(help.contains("--help-debug") && help.contains("--config") && help.contains("--set"));
        for gone in ["--page-currency", "--pool", "--perf-log", "--profile", "--check-reuse", "NATEMU_"] {
            assert!(!help.contains(gone), "{gone}");
        }
    }
    /// A firmware volume at a file's start: the zero vector, the file-system GUID, the volume's length, the signature.
    fn volume(guid: [u8; 16], fill: u8, pages: usize) -> Vec<u8> {
        let mut v = vec![fill; pages * 4096];
        v[..16].fill(0);
        v[super::FV_GUID].copy_from_slice(&guid);
        v[super::FV_LENGTH].copy_from_slice(&(pages as u64 * 4096).to_le_bytes());
        v[super::FV_SIGNATURE].copy_from_slice(b"_FVH");
        v
    }
    /// `EFI_FIRMWARE_FILE_SYSTEM2_GUID` as stored: a code volume's.
    const FFS2: [u8; 16] = [0x78, 0xe5, 0x8c, 0x8c, 0x3d, 0x8a, 0x1c, 0x4f, 0x99, 0x35, 0x89, 0x61, 0x85, 0xc3, 0x2d, 0xd3];

    /// A UEFI boot's image: the one file as it is; the pair as the variables followed by the code (an OVMF build's
    /// one-file layout). What each file is comes from its first volume and that volume's length: a variables file or
    /// a code file alone as the image, a swapped pair, a whole image as either of the pair and files that are not
    /// firmware volumes are refused.
    #[test]
    fn uefi_image_from_one_file_or_the_pair() {
        use super::config::Uefi;
        use std::path::Path;
        // The code: a first volume shorter than the file (OVMF_CODE.fd's main volume, the SEC volume after it).
        let (vars, mut code) = (volume(super::NV_DATA_FV, 0xaa, 2), volume(FFS2, 0xbb, 2));
        code.extend(volume(FFS2, 0xcc, 1));
        let whole = [vars.clone(), code.clone()].concat();
        let mut long = vars.clone();
        long[super::FV_LENGTH].copy_from_slice(&(3u64 * 4096).to_le_bytes());
        let files = |name: &Path| -> natemu::Result<Vec<u8>> {
            match name.to_str().unwrap() {
                "OVMF.fd" => Ok(whole.clone()),
                "OVMF_CODE.fd" => Ok(code.clone()),
                "OVMF_VARS.fd" => Ok(vars.clone()),
                "kernel" => Ok(b"MZ not a firmware volume, but long enough to hold a header's first bytes".to_vec()),
                "short" => Ok(vec![0; 8]),
                "truncated" => Ok(long.clone()),
                "big" => Ok(volume(FFS2, 0xdd, (super::MAX_FIRMWARE >> 12) - 1)),
                other => Err(format!("{other}: No such file or directory")),
            }
        };
        let image = |name: &'static str| super::uefi_image(Uefi::Image(Path::new(name)), files);
        let pair = |code: &'static str, vars: &'static str| {
            super::uefi_image(Uefi::Pair { code: Path::new(code), vars: Path::new(vars) }, files)
        };
        assert_eq!(image("OVMF.fd"), Ok(whole.clone()));
        // The pair put together is the one-file image: the variables first, the code up to the image's end.
        assert_eq!(pair("OVMF_CODE.fd", "OVMF_VARS.fd"), Ok(whole.clone()));
        // Half a firmware as the image (review: a variables file has no reset vector).
        let e = image("OVMF_VARS.fd").unwrap_err();
        assert!(e.contains("image OVMF_VARS.fd holds only the firmware's variables"), "{e}");
        let e = image("OVMF_CODE.fd").unwrap_err();
        assert!(e.contains("image OVMF_CODE.fd holds only the firmware's code"), "{e}");
        for refused in [image("kernel"), image("short"), pair("kernel", "OVMF_VARS.fd"), pair("OVMF_CODE.fd", "short")] {
            let e = refused.unwrap_err();
            assert!(e.contains("is not UEFI firmware as OVMF builds it (it does not start with a firmware volume)"), "{e}");
        }
        let e = image("truncated").unwrap_err();
        assert!(e.contains("its first firmware volume is longer than the file"), "{e}");
        let e = pair("OVMF_VARS.fd", "OVMF_CODE.fd").unwrap_err();
        assert!(e.contains("vars OVMF_CODE.fd is not a variables file") && e.contains("the other way round"), "{e}");
        // A whole image as either of the pair (review: as vars it starts with the variables' volume too).
        let e = pair("OVMF_CODE.fd", "OVMF.fd").unwrap_err();
        assert!(e.contains("vars OVMF.fd is a whole image"), "{e}");
        let e = pair("OVMF.fd", "OVMF_VARS.fd").unwrap_err();
        assert!(e.contains("code OVMF.fd starts with the variables"), "{e}");
        let e = pair("OVMF_VARS.fd", "OVMF_VARS.fd").unwrap_err();
        assert!(e.contains("code OVMF_VARS.fd starts with the variables"), "{e}");
        // A pair over 16 MiB together is refused before it is put together.
        let e = pair("big", "OVMF_VARS.fd").unwrap_err();
        assert!(e.contains("together: a firmware image is at most 16 MiB"), "{e}");
        assert_eq!(image("missing"), Err("missing: No such file or directory".to_string()));
        assert_eq!(pair("OVMF_CODE.fd", "missing"), Err("missing: No such file or directory".to_string()));
    }

    /// A firmware file over 16 MiB is refused by its size, without being read (a sparse file of 1 GiB here).
    #[test]
    fn a_firmware_file_over_the_limit_is_not_read() {
        let dir = std::env::temp_dir().join(format!("natemu-fw-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (disk, fits) = (dir.join("disk.raw"), dir.join("OVMF.fd"));
        std::fs::File::create(&disk).unwrap().set_len(1 << 30).unwrap();
        let e = super::read_firmware(&disk).unwrap_err();
        assert!(e.contains("is 1073741824 bytes: a firmware image is at most 16 MiB"), "{e}");
        std::fs::File::create(&fits).unwrap().set_len(super::MAX_FIRMWARE as u64).unwrap();
        assert_eq!(super::read_firmware(&fits).map(|b| b.len()), Ok(super::MAX_FIRMWARE));
        std::fs::File::create(&fits).unwrap().set_len(super::MAX_FIRMWARE as u64 + 1).unwrap();
        assert!(super::read_firmware(&fits).is_err());
        assert!(super::read_firmware(&dir.join("missing")).unwrap_err().contains("missing"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// COM1's input across restarts: input that was waiting before the first run attached reaches it (review: it was
    /// read and dropped); each run's reader gets what is typed while it is the attached one, and ends when the next
    /// run attaches or the input ends.
    #[test]
    fn stdin_pump_gives_input_to_the_attached_run() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let (mut keys, input) = UnixStream::pair().unwrap();
        keys.write_all(b"ls\n").unwrap(); // before the pump exists: a preloaded pipe
        let (pump, mut first) = super::StdinPump::start(Box::new(input));
        let mut buf = [0u8; 2];
        // A read smaller than what arrived keeps the rest for the next read.
        first.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ls");
        assert_eq!(first.read(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], b'\n');
        // The next run attaches: the first reader ends, and input goes to the second.
        let mut second = pump.attach();
        assert_eq!(first.read(&mut buf).unwrap(), 0);
        keys.write_all(b"ok").unwrap();
        second.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        // The input's end ends the attached reader and every later one.
        drop(keys);
        assert_eq!(second.read(&mut buf).unwrap(), 0);
        assert_eq!(pump.attach().read(&mut buf).unwrap(), 0);
    }

    /// A preloaded input that ends at once (`echo cmd | natemu`): all of it reaches the first run, then its end.
    #[test]
    fn stdin_pump_keeps_a_preloaded_input_that_already_ended() {
        use std::io::Read;
        let (_pump, mut first) = super::StdinPump::start(Box::new(&b"poweroff\n"[..]));
        let mut all = Vec::new();
        first.read_to_end(&mut all).unwrap();
        assert_eq!(all, b"poweroff\n");
    }

    /// The pump holds a bounded amount for a run that takes nothing: it stops reading the input (review: an unbounded
    /// queue ahead of the UART's), and goes on when the run reads.
    #[test]
    fn stdin_pump_is_bounded() {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        /// An endless input that counts what was read from it.
        struct Endless(std::sync::Arc<AtomicUsize>);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(b'y');
                self.0.fetch_add(buf.len(), SeqCst);
                Ok(buf.len())
            }
        }
        let taken = std::sync::Arc::new(AtomicUsize::new(0));
        let (pump, mut first) = super::StdinPump::start(Box::new(Endless(taken.clone())));
        std::thread::sleep(std::time::Duration::from_millis(100));
        // The queue's chunks, and the one the thread holds while it waits.
        let held = taken.load(SeqCst);
        assert!(held <= (super::PUMP_CHUNKS + 1) * 256, "{held} bytes read ahead");
        let mut buf = [0u8; 256];
        first.read_exact(&mut buf).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(taken.load(SeqCst) > held && taken.load(SeqCst) <= held + 2 * 256);
        // A restart while the thread waits on the full queue: the next run gets input.
        let mut second = pump.attach();
        drop(first);
        second.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [b'y'; 256]);
    }

    /// After a run: only a guest reset in a launch that restarts starts the machine again, and not when the run was
    /// asked to end meanwhile (review: an acknowledged `quit` lost against the reset and a new machine started).
    #[test]
    fn a_reset_starts_the_machine_again_unless_asked_to_stop() {
        use natemu::execution::Stop;
        let (reset, off) = (Stop::Power(natemu::pm::RESET), Stop::Power(natemu::pm::POWEROFF));
        assert!(matches!(super::starts_again(&reset, true, false), Ok(true)));
        assert!(matches!(super::starts_again(&reset, false, false), Ok(false)));
        assert!(matches!(super::starts_again(&reset, false, true), Ok(false))); // on_reset = exit: the reset is the end, status 2
        assert!(matches!(super::starts_again(&reset, true, true), Err(Stop::Cancelled)));
        for stop in [off, Stop::Cancelled, Stop::Power(natemu::pm::PANIC)] {
            assert!(matches!(super::starts_again(&stop, true, false), Ok(false)));
            assert!(matches!(super::starts_again(&stop, true, true), Ok(false)));
        }
    }

    /// A launch that cannot start again hands its input files to its one run and keeps no copy (review: a kernel boot
    /// held its initrd twice); one that can keeps them for every run.
    #[test]
    fn inputs_are_kept_only_for_a_launch_that_restarts() {
        let _env = CLI_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let launch = |args: &[&str]| {
            let cli = super::parse_cli(["natemu", "--fexc", "f"].iter().chain(args)).unwrap();
            let cfg = super::flags::load(&cli).unwrap();
            super::Launch {
                restarts: cfg.restarts() == Ok(true),
                cfg,
                runtime: "rt".into(),
                inputs: Some(super::Inputs { kernel: vec![1; 64], firmware: None, initrd: Some(vec![2; 64]) }),
                serial: None,
                stdin: None,
                nvram: None,
            }
        };
        let mut once = launch(&["--kernel", "k"]);
        let (kernel, initrd) = (once.inputs.as_ref().unwrap().kernel.as_ptr(), once.inputs.as_ref().unwrap().initrd.as_ref().unwrap().as_ptr());
        let taken = once.inputs();
        // The same buffers, moved: nothing was copied and the launch holds nothing.
        assert_eq!((taken.kernel.as_ptr(), taken.initrd.as_ref().unwrap().as_ptr()), (kernel, initrd));
        assert!(once.inputs.is_none() && !once.restarts);
        let mut again = launch(&["--kernel", "k", "--set", "machine.on_reset=restart"]);
        for _ in 0..2 {
            let copy = again.inputs();
            assert_eq!((copy.kernel, copy.initrd), (vec![1; 64], Some(vec![2; 64])));
        }
        assert!(again.inputs.is_some() && again.restarts);
        assert!(launch(&["--uefi", "OVMF.fd"]).restarts);
    }

    /// A transport spec names the kinds it gives: all of them for one word.
    #[test]
    fn transport_arg_names_its_kinds() {
        let named = |s| super::config::transport_arg(s).unwrap().named;
        assert_eq!(named("mmio"), [true; 4]);
        assert_eq!(named("pci"), [true; 4]);
        assert_eq!(named("disk=pci"), [true, false, false, false]);
        assert_eq!(named("console=mmio,net=pci"), [false, true, false, true]);
        assert!(super::config::transport_arg("disk=usb").is_err());
    }

    #[test]
    fn transport_spec() {
        use natemu::linux::{Transport::*, Transports};
        let t = |s| super::config::transports(s);
        assert_eq!(t("mmio"), Ok(Transports::all(Mmio)));
        assert_eq!(t("pci"), Ok(Transports::all(Pci)));
        assert_eq!(
            t("disk=pci,net=mmio"),
            Ok(Transports {
                disk: Pci,
                net: Mmio,
                rng: Mmio,
                console: Mmio
            })
        );
        assert_eq!(
            t("console=pci"),
            Ok(Transports {
                console: Pci,
                ..Transports::all(Mmio)
            })
        );
        for bad in [
            "",
            "tcp",
            "disk=tcp",
            "gpu=pci",
            "disk=pci,disk=mmio",
            "disk=pci,net",
            "disk=pci,",
        ] {
            assert!(t(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn size() {
        for (text, bytes) in [
            ("2G", 2 << 30),
            ("2048M", 2 << 30),
            ("0x80000000", 2 << 30),
            ("4096", 4096),
            ("64k", 64 << 10),
        ] {
            assert_eq!(super::config::size(text), Ok(bytes), "{text}");
        }
        for text in ["", "G", "2T", "0x", "-1", "99999999999G"] {
            assert!(super::config::size(text).is_err(), "{text}");
        }
    }

    #[test]
    fn binary_discovery_checks_lib_sibling_cargo_and_symlinks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "natemu-discover-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);

        // 1. Cargo layout: <target>/release/natemu + <target>/aarch64-unknown-none/release/natemu-runtime
        let cargo_target = root.join("target");
        let cargo_bin_dir = cargo_target.join("release");
        let cargo_rt_dir = cargo_target.join("aarch64-unknown-none").join("release");
        std::fs::create_dir_all(&cargo_bin_dir).unwrap();
        std::fs::create_dir_all(&cargo_rt_dir).unwrap();
        let cargo_exe = cargo_bin_dir.join("natemu");
        let cargo_rt = cargo_rt_dir.join("natemu-runtime");
        std::fs::write(&cargo_exe, b"").unwrap();
        std::fs::write(&cargo_rt, b"").unwrap();
        assert_eq!(super::built_runtime_from(&cargo_exe), Some(cargo_rt.clone()));
        assert_eq!(super::built_fexc_from(&cargo_exe), None);

        // 2. Flat layout: sibling beats Cargo fallback.
        let sib_rt = cargo_bin_dir.join("natemu-runtime");
        let sib_fexc = cargo_bin_dir.join("fexc");
        std::fs::write(&sib_rt, b"").unwrap();
        std::fs::write(&sib_fexc, b"").unwrap();
        assert_eq!(super::built_runtime_from(&cargo_exe), Some(sib_rt));
        assert_eq!(super::built_fexc_from(&cargo_exe), Some(sib_fexc));

        // 3. Workspace layout: ../lib beats sibling and works through a symlink.
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("bin")).unwrap();
        std::fs::create_dir_all(ws.join("lib")).unwrap();
        let ws_exe = ws.join("bin").join("natemu");
        let ws_rt = ws.join("lib").join("natemu-runtime");
        let ws_fexc = ws.join("lib").join("fexc");
        std::fs::write(&ws_exe, b"").unwrap();
        std::fs::write(&ws_rt, b"").unwrap();
        std::fs::write(&ws_fexc, b"").unwrap();
        std::fs::write(ws.join("bin").join("natemu-runtime"), b"").unwrap();
        std::fs::write(ws.join("bin").join("fexc"), b"").unwrap();
        assert_eq!(super::built_renderer_from(&ws_exe), None);
        std::fs::create_dir(ws.join("lib/renderer")).unwrap();
        assert_eq!(super::built_renderer_from(&ws_exe), Some(ws.join("lib/renderer")));
        assert_eq!(super::built_runtime_from(&ws_exe), Some(ws_rt.clone()));
        assert_eq!(super::built_fexc_from(&ws_exe), Some(ws_fexc.clone()));

        let link_dir = root.join("links");
        std::fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("natemu");
        std::os::unix::fs::symlink(&ws_exe, &link).unwrap();
        assert_eq!(
            super::built_runtime_from(&link),
            Some(std::fs::canonicalize(&ws_rt).unwrap())
        );
        assert_eq!(
            super::built_fexc_from(&link),
            Some(std::fs::canonicalize(&ws_fexc).unwrap())
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
