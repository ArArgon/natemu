//! The launch configuration: one typed struct, filled in layers (docs/m1-config-and-qcow2-design.md §1-2).
//!
//! Lowest first: built-in defaults, the configuration file ([`load_file`]), the caller's own flags (`natemu`'s; none for
//! `natemu-host`), then `--set key=value` ([`set`]). Each layer is a series of typed assignments, never a text tree.
//! Paths of file values are resolved against the file's folder; flag and `--set` values are kept as given (so they mean
//! the working directory). The debug settings are [`natemu::debug::Settings`] (`[debug.<group>]` tables, `--set
//! debug.<group>.<key>`, [`crate::debug`]). [`validate_settings`] checks what every launch needs, [`validate_boot`] what
//! a boot needs, and [`to_boot`] turns the result into the library's [`Boot`].
use natemu::display::renderer::{Backend, Direct3d, Route};
use natemu::linux::{Boot, ConsoleBackend, DiskBus, DiskMedia, Transport, Transports};
use natemu::virtio::{ForwardProtocol, PortForward, SlirpOptions};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

type Res<T> = Result<T, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct Disk {
    pub id: String,
    pub path: PathBuf,
    pub readonly: Option<bool>,
    pub backing: Option<PathBuf>,
    pub snapshot: bool,
    pub bus: Option<DiskBus>,
    pub media: DiskMedia,
}

impl Disk {
    /// Effective controller bus: explicit `bus`, otherwise SATA for CD-ROMs and virtio for disks.
    pub fn effective_bus(&self) -> DiskBus {
        self.bus.unwrap_or(match self.media {
            DiskMedia::Cdrom => DiskBus::Sata,
            DiskMedia::Disk => DiskBus::Virtio,
        })
    }
    /// Effective read-only mode: explicit `readonly`, otherwise true for CD-ROMs and false for disks.
    pub fn effective_readonly(&self) -> bool {
        self.readonly.unwrap_or(self.media == DiskMedia::Cdrom)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Nic {
    pub id: String,
    pub forward: Vec<PortForward>,
    pub host_loopback: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Rng {
    pub id: String,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Console {
    pub id: String,
    pub backend: ConsoleBackend,
}

/// The final configuration. Fields are final values (defaults filled in); `None` is "not given".
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// The configuration file as named on the command line, for messages.
    pub file: Option<String>,
    pub ram: Option<u64>,
    pub vcpus: Option<usize>,
    pub transports: Transports,
    /// Which kinds' transport the launch named (disk, nic, rng, console), by the file, a flag or `--set`: a UEFI boot
    /// without a file puts the others on PCI.
    pub transports_named: [bool; 4],
    /// The pvpanic device (`machine.pvpanic`, default on): a guest panic ends the run.
    pub pvpanic: bool,
    /// SMBIOS tables (`machine.smbios`, default on): the entry point at F0000H; a firmware boot ignores it.
    pub smbios: bool,
    /// The 8042 with a PS/2 keyboard and mouse (`machine.ps2`, default on); off, port 64H only resets.
    pub ps2: bool,
    /// The virtio tablet, an absolute pointer (`machine.tablet`, default off).
    pub tablet: bool,
    /// Host CPU/frequency/cache/SMBIOS pass-through (`machine.host_info`, default on); off keeps the static profile.
    pub host_info: bool,
    /// Hyper-V enlightenments (`machine.hyperv`, default on); off hides CPUID `0x40000000..=0x40000005` and Hyper-V MSRs.
    pub hyperv: bool,
    /// The hardware clock runs on the Mac's local time (`machine.rtc = "localtime"`), as Windows reads it, not on UTC (`"utc"`, the default).
    pub rtc_local: bool,
    /// The ACPI multiprocessor wakeup mailbox (`machine.mailbox`, default on): the other processors wait on it; off,
    /// they wait for INIT and a start-up IPI, as on a PC.
    pub mailbox: bool,
    /// Each vCPU's shadow-table pool in pages (`machine.shadow_pool_pages`); `None`: the whole reservation.
    pub shadow_pool_pages: Option<usize>,
    /// The code all vCPUs share, in MiB (`machine.shared_code_mib`); `None`: by the guest's RAM and the host's memory.
    pub shared_code_mib: Option<usize>,
    pub serial_output: Option<PathBuf>, // None = standard output
    pub serial_stdin: bool,
    pub fexc: Option<PathBuf>,
    pub runtime: Option<PathBuf>,
    /// The 3D renderer's folder, for `display.acceleration`.
    pub renderer: Option<PathBuf>,
    pub fp: bool,
    pub compile_cache: Option<PathBuf>, // a folder or the word `off`; None = the user cache folder
    pub compile_cache_mb: Option<u64>,
    /// None: the host's default (`natemu::linux::Boot::speculation_barriers_by_default`); Some: set explicitly.
    pub speculation_barriers: Option<bool>,
    pub kernel: Option<PathBuf>,
    /// The file has a `[boot.kernel]` table (its `image` may still come from a flag).
    pub kernel_table: bool,
    /// M2 Part 2, the firmware boot mode: the image (`[boot.firmware] image`) and the boot processor's start
    /// (`[boot.firmware] start`, default the reset state); the file has a `[boot.firmware]` table.
    pub firmware: Option<PathBuf>,
    pub firmware_start: natemu::boot::firmware::Start,
    pub firmware_table: bool,
    /// A UEFI boot (`[boot.uefi]`): the firmware as one file (`image`: variables and code together, OVMF.fd), or as its
    /// two parts (`code` and `vars`: OVMF_CODE.fd and OVMF_VARS.fd); the file has a `[boot.uefi]` table.
    /// [`Config::uefi`] is the checked choice.
    pub uefi_image: Option<PathBuf>,
    pub uefi_code: Option<PathBuf>,
    pub uefi_vars: Option<PathBuf>,
    /// `[boot.uefi] nvram`: the VM's variables file, which natemu creates from the image's variables on first use and
    /// writes whenever the machine stops; `None`: the variables live in guest memory only.
    pub uefi_nvram: Option<PathBuf>,
    /// `[boot.uefi] legacy_video`: the firmware provides the old video BIOS call ([`natemu::linux::Boot::legacy_video`]).
    pub uefi_legacy_video: bool,
    pub uefi_table: bool,
    /// What a guest reset does (`machine.on_reset`); `None`: by the boot method ([`Config::restarts`]).
    pub on_reset: Option<OnReset>,
    pub initrd: Option<PathBuf>,
    pub cmdline: String,
    pub disks: Vec<Disk>,
    pub nics: Vec<Nic>,
    pub rngs: Vec<Rng>,
    pub consoles: Vec<Console>,
    /// The debug settings (`[debug.<group>]`, `--set debug.<group>.<key>`; `natemu --help-debug`).
    pub debug: natemu::debug::Settings,
    /// The control API's socket (`[control] socket`, docs/guide/control-api.md); None = no control socket.
    pub control_socket: Option<PathBuf>,
    /// The display (`[display] device = "bochs"` or `"virtio-gpu"`, default `"none"`) on the PCI bus.
    pub display_on: bool,
    /// `[display] device`, `vram_mib`, `width`, `height`, `max_width`, `max_height` (bochs, 32, 1024, 768, 3840, 2160);
    /// checked by `natemu::display::Spec::check`. [`Config::display_spec`] is what the launch uses.
    pub display: natemu::display::Spec,
    /// The audio controller (`[audio] device = "hda"`, default `"none"`): an Intel HDA controller on the PCI bus.
    pub audio_on: bool,
    /// The keys the file or `--set` assigned (`machine.ram`, `debug.pcid.slots`; a listed device as `disk.ID`): a caller
    /// whose own default differs from the format's keeps its default for a key not given ([`Config::gave`]).
    pub given: BTreeSet<String>,
}

/// `machine.on_reset`: what natemu does when the guest resets the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnReset {
    /// The machine starts again, as a PC does: the same process, the same configuration, the disks as the guest left them.
    Restart,
    /// The run ends with exit status 2 (as QEMU's `-no-reboot`).
    Exit,
}
impl OnReset {
    fn parse(text: &str) -> Res<Self> {
        match text {
            "restart" => Ok(OnReset::Restart),
            "exit" => Ok(OnReset::Exit),
            _ => Err(format!("bad value {text:?}: restart or exit")),
        }
    }
}

/// A UEFI boot's firmware files, as given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Uefi<'a> {
    /// One file holding the variables and the code (OVMF.fd).
    Image(&'a Path),
    /// The code and the variables as two files (OVMF_CODE.fd, OVMF_VARS.fd).
    Pair { code: &'a Path, vars: &'a Path },
}

impl Config {
    /// The UEFI boot's firmware files, once [`validate_boot`] passed; `None`: not a UEFI boot.
    pub fn uefi(&self) -> Option<Uefi<'_>> {
        match (&self.uefi_image, &self.uefi_code, &self.uefi_vars) {
            (Some(image), None, None) => Some(Uefi::Image(image)),
            (None, Some(code), Some(vars)) => Some(Uefi::Pair { code, vars }),
            _ => None,
        }
    }
    /// A UEFI boot is asked for (a `[boot.uefi]` table, `--uefi` or a `boot.uefi.*` key), complete or not.
    pub fn uefi_asked(&self) -> bool {
        self.uefi_table
            || self.uefi_image.is_some()
            || self.uefi_code.is_some()
            || self.uefi_vars.is_some()
            || self.uefi_nvram.is_some()
    }
    /// Whether a guest reset starts the machine again: `machine.on_reset`, by default yes in a UEFI boot (a firmware's
    /// boot manager, an installer's last step and a guest's `reboot` count on it) and no otherwise (a kernel boot and
    /// the development firmware boot end the run, as before). Not with a snapshot disk, whose changes live only as long
    /// as the run that made them, nor with a profile or a timing log, whose files one run writes.
    pub fn restarts(&self) -> Result<bool, String> {
        let asked = self.on_reset.unwrap_or(if self.uefi().is_some() { OnReset::Restart } else { OnReset::Exit });
        if asked == OnReset::Exit {
            return Ok(false);
        }
        if let Some(d) = self.disks.iter().find(|d| d.snapshot) {
            return Err(format!("disk {:?} is a snapshot disk, whose changes a restart would throw away", d.id));
        }
        if self.debug.profile.name.is_some() || self.debug.run.perf_log.is_some() {
            return Err("a profile (debug.profile.name) and a timing log (debug.run.perf_log) cover one run".into());
        }
        Ok(true)
    }
    /// The defaults; the transport default is PCI with a configuration file and MMIO without one (the old command lines).
    pub fn new(file: Option<&Path>) -> Self {
        Config {
            file: file.map(|f| f.display().to_string()),
            ram: None,
            vcpus: None,
            transports: Transports::all(if file.is_some() { Transport::Pci } else { Transport::Mmio }),
            transports_named: [false; 4],
            pvpanic: true,
            smbios: true,
            ps2: true,
            tablet: false,
            host_info: true,
            hyperv: true,
            rtc_local: false,
            mailbox: true,
            shadow_pool_pages: None,
            shared_code_mib: None,
            serial_output: None,
            serial_stdin: false,
            fexc: None,
            runtime: None,
            renderer: None,
            fp: false,
            compile_cache: None,
            compile_cache_mb: None,
            speculation_barriers: None,
            kernel: None,
            kernel_table: false,
            firmware: None,
            firmware_start: natemu::boot::firmware::Start::Reset,
            firmware_table: false,
            uefi_image: None,
            uefi_code: None,
            uefi_vars: None,
            uefi_nvram: None,
            uefi_legacy_video: false,
            uefi_table: false,
            on_reset: None,
            initrd: None,
            cmdline: String::new(),
            disks: vec![],
            nics: vec![],
            rngs: vec![],
            consoles: vec![],
            debug: natemu::debug::Settings::default(),
            control_socket: None,
            display_on: false,
            display: natemu::display::Spec::default(),
            audio_on: false,
            given: BTreeSet::new(),
        }
    }
    /// The prefix of this configuration's error messages: the file's name as given, or `config` when there is none.
    fn who(&self) -> &str {
        self.file.as_deref().unwrap_or("config")
    }
    pub fn net_options(&self) -> SlirpOptions {
        let nic = self.nics.first();
        SlirpOptions {
            forwards: nic.map(|n| n.forward.clone()).unwrap_or_default(),
            host_loopback: nic.is_some_and(|n| n.host_loopback),
        }
    }
    /// Whether the file or `--set` gave `key` or a key under it (`machine.transport` for `machine.transport.disk`).
    /// The display the launch builds: [`Config::display`], with virtio-gpu's own default fallback framebuffer
    /// (`natemu::display::VIRTIO_VRAM_MIB`) when `display.vram_mib` was not given.
    pub fn display_spec(&self) -> natemu::display::Spec {
        let mut spec = self.display;
        if spec.device == natemu::display::Device::VirtioGpu && !self.gave("display.vram_mib") {
            spec.vram_mib = natemu::display::VIRTIO_VRAM_MIB;
        }
        spec
    }
    pub fn gave(&self, key: &str) -> bool {
        self.given.iter().any(|g| g == key || g.strip_prefix(key).is_some_and(|rest| rest.starts_with('.')))
    }
}

// ---- value parsers (natemu's flags' and `--set`'s) ----------------------------------------------------------------

/// A boolean word: 1/0, yes/no, on/off or true/false (any case).
pub fn boolish(text: &str) -> Res<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "t" | "on" | "true" => Ok(true),
        "0" | "no" | "n" | "f" | "off" | "false" => Ok(false),
        _ => Err(format!("bad boolean {text:?}: 1/0, yes/no, on/off or true/false")),
    }
}

/// Bytes, 0x hex, or decimal with a K/M/G (binary) suffix.
pub fn size(text: &str) -> Res<u64> {
    let bad = || format!("bad size {text}: bytes, 0x hex, or a K/M/G suffix");
    let (digits, shift) = match text.as_bytes().last() {
        Some(b'K' | b'k') => (&text[..text.len() - 1], 10),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 20),
        Some(b'G' | b'g') => (&text[..text.len() - 1], 30),
        _ => (text, 0),
    };
    let n = match digits.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16),
        None => digits.parse(),
    }
    .map_err(|_| bad())?;
    n.checked_mul(1 << shift).ok_or_else(bad)
}

/// `[tcp|udp:]HOST_PORT:GUEST_PORT`, decimal ports 1-65535.
pub fn port_forward(text: &str) -> Res<PortForward> {
    let bad = || format!("bad forward {text:?}: [tcp|udp:]HOST_PORT:GUEST_PORT, decimal ports 1–65535");
    let fields: Vec<_> = text.split(':').collect();
    let (protocol, host, guest) = match fields.as_slice() {
        [host, guest] => (ForwardProtocol::Tcp, *host, *guest),
        ["tcp", host, guest] => (ForwardProtocol::Tcp, *host, *guest),
        ["udp", host, guest] => (ForwardProtocol::Udp, *host, *guest),
        _ => return Err(bad()),
    };
    let port = |digits: &str| {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        digits.parse().map_err(|_| bad())
    };
    Ok(PortForward { protocol, host_port: port(host)?, guest_port: port(guest)? })
}

/// A transport spec and which kinds it names (disk, nic, rng, console): all of them for `mmio` or `pci`, the keys given
/// for `key=value,...`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportArg {
    pub transports: Transports,
    pub named: [bool; 4],
}
pub fn transport_arg(text: &str) -> Res<TransportArg> {
    let transports = transports(text)?;
    let named = ["disk=", "net=", "rng=", "console="]
        .map(|key| !text.contains('=') || text.split(',').any(|part| part.starts_with(key)));
    Ok(TransportArg { transports, named })
}

/// `mmio`, `pci`, or `key=value,...` with keys disk, net, rng, console and values mmio or pci (unnamed keys: mmio).
pub fn transports(text: &str) -> Res<Transports> {
    if !text.contains('=') {
        return transport_word(text).map(Transports::all);
    }
    let mut t = Transports::default();
    let mut seen = Vec::new();
    for part in text.split(',') {
        let (key, v) = part.split_once('=').ok_or_else(|| format!("bad transport {part:?}: expected key=value"))?;
        let slot = match key {
            "disk" => &mut t.disk,
            "net" => &mut t.net,
            "rng" => &mut t.rng,
            "console" => &mut t.console,
            _ => return Err(format!("unknown device {key:?}: disk, net, rng or console")),
        };
        if seen.contains(&key) {
            return Err(format!("device {key:?} named twice"));
        }
        seen.push(key);
        *slot = transport_word(v)?;
    }
    Ok(t)
}

fn transport_word(v: &str) -> Res<Transport> {
    match v {
        "mmio" => Ok(Transport::Mmio),
        "pci" => Ok(Transport::Pci),
        _ => Err(format!("bad transport {v:?}: mmio or pci")),
    }
}

/// `[display] device`: `"bochs"` or `"virtio-gpu"` (the display on, that device) or `"none"`.
fn display_device(v: &str) -> Res<Option<natemu::display::Device>> {
    match v {
        "bochs" => Ok(Some(natemu::display::Device::Bochs)),
        "virtio-gpu" => Ok(Some(natemu::display::Device::VirtioGpu)),
        "none" => Ok(None),
        _ => Err(format!("unknown display device {v:?}: bochs, virtio-gpu or none")),
    }
}
/// Sets the display's device from `[display] device`.
fn set_display_device(cfg: &mut Config, device: Option<natemu::display::Device>) {
    cfg.display_on = device.is_some();
    if let Some(d) = device {
        cfg.display.device = d;
    }
}

/// `[audio] device`: `"hda"` (the audio controller on) or `"none"`.
fn audio_device(v: &str) -> Res<bool> {
    match v {
        "hda" => Ok(true),
        "none" => Ok(false),
        _ => Err(format!("unknown audio device {v:?}: hda or none")),
    }
}

fn disk_bus(v: &str) -> Res<DiskBus> {
    match v {
        "virtio" => Ok(DiskBus::Virtio),
        "sata" => Ok(DiskBus::Sata),
        _ => Err(format!("unknown bus {v:?}; expected virtio or sata")),
    }
}

fn disk_media(v: &str) -> Res<DiskMedia> {
    match v {
        "disk" => Ok(DiskMedia::Disk),
        "cdrom" => Ok(DiskMedia::Cdrom),
        _ => Err(format!("unknown media {v:?}; expected disk or cdrom")),
    }
}
fn rtc_local(v: &str) -> Res<bool> {
    match v {
        "utc" => Ok(false),
        "localtime" => Ok(true),
        _ => Err(format!("unknown time base {v:?}; expected utc or localtime")),
    }
}

// ---- the file ------------------------------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    machine: Option<FMachine>,
    serial: Option<FSerial>,
    engine: Option<FEngine>,
    boot: Option<FBoot>,
    #[serde(default)]
    disk: Vec<FDisk>,
    #[serde(default)]
    nic: Vec<FNic>,
    #[serde(default)]
    rng: Vec<FRng>,
    #[serde(default)]
    console: Vec<FConsole>,
    control: Option<FControl>,
    display: Option<FDisplay>,
    audio: Option<FAudio>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FAudio {
    device: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FMachine {
    ram: Option<toml::Value>,
    vcpus: Option<usize>,
    transport: Option<FTransport>,
    pvpanic: Option<bool>,
    smbios: Option<bool>,
    ps2: Option<bool>,
    tablet: Option<bool>,
    host_info: Option<bool>,
    hyperv: Option<bool>,
    rtc: Option<String>,
    mailbox: Option<bool>,
    on_reset: Option<String>,
    shadow_pool_pages: Option<toml::Value>,
    shared_code_mib: Option<toml::Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FTransport {
    disk: Option<String>,
    nic: Option<String>,
    rng: Option<String>,
    console: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FSerial {
    output: Option<String>,
    stdin: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FEngine {
    fexc: Option<PathBuf>,
    runtime: Option<PathBuf>,
    renderer: Option<PathBuf>,
    fp: Option<String>,
    compile_cache: Option<String>,
    compile_cache_mb: Option<u64>,
    speculation_barriers: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FBoot {
    kernel: Option<FKernel>,
    firmware: Option<FFirmware>,
    uefi: Option<FUefi>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FUefi {
    image: Option<PathBuf>, // one of image, or code and vars, after merging with --uefi (see `validate_boot`)
    code: Option<PathBuf>,
    vars: Option<PathBuf>,
    nvram: Option<PathBuf>,
    legacy_video: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FFirmware {
    image: Option<PathBuf>, // required after merging with --firmware (see `validate_boot`)
    start: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FKernel {
    image: Option<PathBuf>, // required after merging with --kernel (see `validate_boot`)
    initrd: Option<PathBuf>,
    cmdline: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FDisk {
    id: String,
    path: PathBuf,
    readonly: Option<bool>,
    backing: Option<PathBuf>,
    snapshot: Option<bool>,
    bus: Option<String>,
    media: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FNic {
    id: String,
    forward: Option<Vec<String>>,
    host_loopback: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FRng {
    id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FConsole {
    id: String,
    output: Option<PathBuf>,
    socket: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FControl {
    socket: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FDisplay {
    device: Option<String>,
    vram_mib: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    max_width: Option<u32>,
    max_height: Option<u32>,
    acceleration: Option<FAcceleration>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FAcceleration {
    venus: Option<FRoute>,
    neptune: Option<FRoute>,
    /// The keys before there were two tables: refused with the lines that take their place.
    enabled: Option<bool>,
    backend: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FRoute {
    enabled: Option<bool>,
    backend: Option<String>,
}
impl FRoute {
    fn apply<B>(self, to: &mut Route<B>, parse: fn(&str) -> Res<B>) -> Res<()> {
        to.enabled = self.enabled.unwrap_or(to.enabled);
        if let Some(v) = self.backend {
            to.backend = parse(&v)?;
        }
        Ok(())
    }
}

/// A file value's path: relative ones are taken from the file's folder.
fn rel(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
}

/// Deserializes one table of the file; an error names the file and the key path (`prefix` before it).
fn deserialize<T: serde::de::DeserializeOwned>(name: &str, prefix: &str, table: toml::Table) -> Res<T> {
    serde_path_to_error::deserialize(toml::Value::Table(table)).map_err(|e| {
        let path = e.path().to_string();
        let msg = e.inner().message().to_string();
        let msg = msg.lines().next().unwrap_or("").to_string();
        match (prefix, path.as_str()) {
            ("", ".") => format!("{name}: {msg}"),
            ("", path) => format!("{name}: {path}: {msg}"),
            (prefix, ".") => format!("{name}: {prefix}: {msg}"),
            (prefix, path) => format!("{name}: {prefix}.{path}: {msg}"),
        }
    })
}

/// The keys a table assigns, as dotted paths; a listed device (`[[disk]]`) as `disk.ID`.
fn leaves(prefix: &str, table: &toml::Table, out: &mut BTreeSet<String>) {
    for (k, v) in table {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::Table(t) => leaves(&path, t, out), // an empty table gives no key
            toml::Value::Array(items) if !items.is_empty() && items.iter().all(toml::Value::is_table) => {
                for item in items {
                    match item.get("id").and_then(toml::Value::as_str) {
                        Some(id) => out.insert(format!("{path}.{id}")),
                        None => out.insert(path.clone()),
                    };
                }
            }
            _ => {
                out.insert(path);
            }
        }
    }
}

/// The parsed file: its tables, its debug settings (an old flat `[debug]` key refused, naming its new key), and the
/// keys it assigned.
type Parsed = (FileConfig, Option<natemu::debug::Settings>, BTreeSet<String>);
fn parse_file(file: &Path, text: &str) -> Res<Parsed> {
    let name = file.display().to_string();
    let mut table: toml::Table = text.parse().map_err(|e: toml::de::Error| format!("{name}: {}", e.message()))?;
    let mut given = BTreeSet::new();
    leaves("", &table, &mut given);
    let debug = match table.remove("debug") {
        None => None,
        Some(toml::Value::Table(debug)) => {
            for (k, v) in &debug {
                if !v.is_table()
                    && let Some(why) = crate::debug::moved(&format!("debug.{k}"))
                {
                    return Err(format!("{name}: {why}"));
                }
            }
            Some(deserialize(&name, "debug", debug)?)
        }
        Some(_) => return Err(format!("{name}: debug: expected [debug.GROUP] tables")),
    };
    Ok((deserialize(&name, "", table)?, debug, given))
}

/// The configuration a file describes, over the defaults ([`Config::new`] with the file).
pub fn load_file(path: &Path) -> Res<Config> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut cfg = Config::new(Some(path));
    let (parsed, debug, given) = parse_file(path, &text)?;
    let base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    apply_file(&mut cfg, parsed, base)?;
    if let Some(mut d) = debug {
        for p in [&mut d.run.perf_log, &mut d.io.debugcon, &mut d.io.audio_wav, &mut d.profile.name, &mut d.translation.record_requests] {
            if let Some(path) = p.as_mut() {
                *path = rel(base, path);
            }
        }
        cfg.debug = d;
    }
    cfg.given = given;
    Ok(cfg)
}

fn apply_file(cfg: &mut Config, f: FileConfig, base: &Path) -> Res<()> {
    let who = cfg.who().to_string();
    if let Some(m) = f.machine {
        if let Some(r) = m.ram {
            // `"4G"` (any size spelling as a string) or a plain integer of bytes.
            let bad = || format!("{who}: machine.ram: expected a size string like \"4G\" or a non-negative integer of bytes");
            cfg.ram = Some(match r {
                toml::Value::Integer(n) => u64::try_from(n).map_err(|_| bad())?,
                toml::Value::String(t) => size(&t).map_err(|e| format!("{who}: machine.ram: {e}"))?,
                _ => return Err(bad()),
            });
        }
        cfg.vcpus = m.vcpus.or(cfg.vcpus);
        cfg.pvpanic = m.pvpanic.unwrap_or(cfg.pvpanic);
        cfg.smbios = m.smbios.unwrap_or(cfg.smbios);
        cfg.ps2 = m.ps2.unwrap_or(cfg.ps2);
        cfg.tablet = m.tablet.unwrap_or(cfg.tablet);
        cfg.host_info = m.host_info.unwrap_or(cfg.host_info);
        cfg.hyperv = m.hyperv.unwrap_or(cfg.hyperv);
        if let Some(v) = m.rtc {
            cfg.rtc_local = rtc_local(&v).map_err(|e| format!("{who}: machine.rtc: {e}"))?;
        }
        cfg.mailbox = m.mailbox.unwrap_or(cfg.mailbox);
        if let Some(v) = m.on_reset {
            cfg.on_reset = Some(OnReset::parse(&v).map_err(|e| format!("{who}: machine.on_reset: {e}"))?);
        }
        if let Some(v) = m.shadow_pool_pages {
            let text = match v {
                toml::Value::Integer(n) => n.to_string(),
                _ => return Err(format!("{who}: machine.shadow_pool_pages: expected an integer count of pages")),
            };
            cfg.shadow_pool_pages = Some(
                natemu::execution::parse_shadow_pool_pages(&text)
                    .map_err(|e| format!("{who}: machine.shadow_pool_pages: {e}"))?,
            );
        }
        if let Some(v) = m.shared_code_mib {
            let text = match v {
                toml::Value::Integer(n) => n.to_string(),
                _ => return Err(format!("{who}: machine.shared_code_mib: expected an integer count of MiB")),
            };
            cfg.shared_code_mib = Some(
                natemu::execution::parse_shared_code_mib(&text)
                    .map_err(|e| format!("{who}: machine.shared_code_mib: {e}"))?,
            );
        }
        if let Some(t) = m.transport {
            let one = |v: Option<String>, key: &str, slot: &mut Transport, named: &mut bool| -> Res<()> {
                if let Some(v) = v {
                    *slot = transport_word(&v).map_err(|e| format!("{who}: machine.transport.{key}: {e}"))?;
                    *named = true;
                }
                Ok(())
            };
            let [disk, nic, rng, console] = &mut cfg.transports_named;
            one(t.disk, "disk", &mut cfg.transports.disk, disk)?;
            one(t.nic, "nic", &mut cfg.transports.net, nic)?;
            one(t.rng, "rng", &mut cfg.transports.rng, rng)?;
            one(t.console, "console", &mut cfg.transports.console, console)?;
        }
    }
    if let Some(s) = f.serial {
        if let Some(o) = s.output {
            cfg.serial_output = (o != "stdout").then(|| rel(base, Path::new(&o)));
        }
        cfg.serial_stdin = s.stdin.unwrap_or(cfg.serial_stdin);
    }
    if let Some(e) = f.engine {
        cfg.fexc = e.fexc.map(|p| rel(base, &p)).or(cfg.fexc.take());
        cfg.runtime = e.runtime.map(|p| rel(base, &p)).or(cfg.runtime.take());
        cfg.renderer = e.renderer.map(|p| rel(base, &p)).or(cfg.renderer.take());
        if let Some(v) = e.fp {
            cfg.fp = natemu::execution::parse_fp(&v).map_err(|e| format!("{who}: engine.fp: {e}"))?;
        }
        cfg.compile_cache = e
            .compile_cache
            .map(|p| if p == "off" { PathBuf::from(p) } else { rel(base, Path::new(&p)) }) // `off` is a word, not a path
            .or(cfg.compile_cache.take());
        cfg.compile_cache_mb = e.compile_cache_mb.or(cfg.compile_cache_mb);
        cfg.speculation_barriers = e.speculation_barriers.or(cfg.speculation_barriers);
    }
    if let Some(b) = f.boot {
        let methods = usize::from(b.kernel.is_some()) + usize::from(b.firmware.is_some()) + usize::from(b.uefi.is_some());
        if methods != 1 {
            return Err(format!(
                "{who}: [boot] needs exactly one boot method, [boot.kernel], [boot.firmware] or [boot.uefi]; found {}",
                if methods == 0 { "none" } else { "more" }
            ));
        }
        if let Some(u) = b.uefi {
            cfg.uefi_table = true;
            cfg.uefi_image = u.image.map(|p| rel(base, &p));
            cfg.uefi_code = u.code.map(|p| rel(base, &p));
            cfg.uefi_vars = u.vars.map(|p| rel(base, &p));
            cfg.uefi_nvram = u.nvram.map(|p| rel(base, &p));
            cfg.uefi_legacy_video = u.legacy_video.unwrap_or_default();
        }
        if let Some(k) = b.kernel {
            cfg.kernel_table = true;
            cfg.kernel = k.image.map(|p| rel(base, &p)).or(cfg.kernel.take());
            cfg.initrd = k.initrd.map(|p| rel(base, &p));
            cfg.cmdline = k.cmdline.unwrap_or_default();
        }
        if let Some(fw) = b.firmware {
            cfg.firmware_table = true;
            cfg.firmware = fw.image.map(|p| rel(base, &p)).or(cfg.firmware.take());
            if let Some(s) = fw.start {
                cfg.firmware_start =
                    natemu::boot::firmware::Start::parse(&s).map_err(|e| format!("{who}: boot.firmware.start: {e}"))?;
            }
        }
    }
    for (i, d) in f.disk.into_iter().enumerate() {
        let bus = d
            .bus
            .as_deref()
            .map(disk_bus)
            .transpose()
            .map_err(|e| format!("{who}: disk[{i}].bus: {e}"))?;
        let media = d
            .media
            .as_deref()
            .map(disk_media)
            .transpose()
            .map_err(|e| format!("{who}: disk[{i}].media: {e}"))?
            .unwrap_or_default();
        cfg.disks.push(Disk {
            id: d.id,
            path: rel(base, &d.path),
            readonly: d.readonly,
            backing: d.backing.map(|p| rel(base, &p)),
            snapshot: d.snapshot.unwrap_or(false),
            bus,
            media,
        });
    }
    for (i, n) in f.nic.into_iter().enumerate() {
        let forward = n
            .forward
            .unwrap_or_default()
            .iter()
            .map(|t| port_forward(t))
            .collect::<Res<Vec<_>>>()
            .map_err(|e| format!("{who}: nic[{i}].forward: {e}"))?;
        cfg.nics.push(Nic { id: n.id, forward, host_loopback: n.host_loopback.unwrap_or(false) });
    }
    cfg.rngs.extend(f.rng.into_iter().map(|r| Rng { id: r.id }));
    for (i, c) in f.console.into_iter().enumerate() {
        let backend = match (c.output, c.socket) {
            (Some(o), None) => ConsoleBackend::Output(rel(base, &o)),
            (None, Some(s)) => ConsoleBackend::Socket(rel(base, &s)),
            (o, _) => {
                return Err(format!(
                    "{who}: console[{i}]: needs exactly one of output, socket; found {}",
                    if o.is_none() { "none" } else { "both" }
                ));
            }
        };
        cfg.consoles.push(Console { id: c.id, backend });
    }
    if let Some(socket) = f.control.and_then(|c| c.socket) {
        if socket.as_os_str().is_empty() {
            return Err(format!("{who}: control.socket: an empty path"));
        }
        cfg.control_socket = Some(rel(base, &socket));
    }
    if let Some(d) = f.display {
        if let Some(v) = d.device {
            let device = display_device(&v).map_err(|e| format!("{who}: display.device: {e}"))?;
            set_display_device(cfg, device);
        }
        cfg.display.vram_mib = d.vram_mib.unwrap_or(cfg.display.vram_mib);
        cfg.display.width = d.width.unwrap_or(cfg.display.width);
        cfg.display.height = d.height.unwrap_or(cfg.display.height);
        cfg.display.max_width = d.max_width.unwrap_or(cfg.display.max_width);
        cfg.display.max_height = d.max_height.unwrap_or(cfg.display.max_height);
        if let Some(a) = d.acceleration {
            let enabled = a.enabled.map(|v| format!("\nenabled = {v}"));
            let old: String = enabled.into_iter().chain(a.backend.map(|v| format!("\nbackend = {v:?}"))).collect();
            if !old.is_empty() {
                return Err(format!(
                    "{who}: display.acceleration.enabled and display.acceleration.backend are now keys of [display.acceleration.venus]. \
                     Remove them and write:\n\n[display.acceleration.venus]{old}\n"
                ));
            }
            if let Some(v) = a.venus {
                v.apply(&mut cfg.display.acceleration.venus, Backend::parse).map_err(|e| format!("{who}: display.acceleration.venus.backend: {e}"))?;
            }
            if let Some(n) = a.neptune {
                n.apply(&mut cfg.display.acceleration.neptune, Direct3d::parse).map_err(|e| format!("{who}: display.acceleration.neptune.backend: {e}"))?;
            }
        }
    }
    if let Some(v) = f.audio.and_then(|a| a.device) {
        cfg.audio_on = audio_device(&v).map_err(|e| format!("{who}: audio.device: {e}"))?;
    }
    Ok(())
}

// ---- --set -------------------------------------------------------------------------------------------------------------

/// Every setting name `--set` accepts besides the debug keys ([`crate::debug::KEYS`]) and the per-device `disk.ID.*` and
/// `nic.ID.*` (`set_key` has a handler for each; a test walks this table).
pub const KEYS: [&str; 49] = [
    "machine.ram",
    "machine.vcpus",
    "machine.transport",
    "machine.transport.disk",
    "machine.transport.nic",
    "machine.transport.rng",
    "machine.transport.console",
    "machine.pvpanic",
    "machine.smbios",
    "machine.ps2",
    "machine.tablet",
    "machine.host_info",
    "machine.hyperv",
    "machine.rtc",
    "machine.mailbox",
    "machine.on_reset",
    "machine.shadow_pool_pages",
    "machine.shared_code_mib",
    "serial.output",
    "serial.stdin",
    "engine.fexc",
    "engine.runtime",
    "engine.renderer",
    "engine.fp",
    "engine.compile_cache",
    "engine.compile_cache_mb",
    "engine.speculation_barriers",
    "boot.kernel.image",
    "boot.kernel.initrd",
    "boot.kernel.cmdline",
    "boot.firmware.image",
    "boot.firmware.start",
    "boot.uefi.image",
    "boot.uefi.code",
    "boot.uefi.vars",
    "boot.uefi.nvram",
    "boot.uefi.legacy_video",
    "control.socket",
    "display.device",
    "display.vram_mib",
    "display.width",
    "display.height",
    "display.max_width",
    "display.max_height",
    "display.acceleration.venus.enabled",
    "display.acceleration.venus.backend",
    "display.acceleration.neptune.enabled",
    "display.acceleration.neptune.backend",
    "audio.device",
];
const DEVICE_KEYS: &str = "disk.ID.{path,readonly,backing,snapshot,bus,media}, nic.ID.{forward,host_loopback}";

/// One `--set key=value`: the key's parser; string keys stay strings. `seen` holds the keys already set on this command
/// line (by a flag or another `--set`): setting one twice is an error.
pub fn set(cfg: &mut Config, arg: &str, seen: &mut BTreeSet<String>) -> Res<()> {
    let (key, text) = arg.split_once('=').ok_or_else(|| format!("--set {arg}: expected key=value"))?;
    let err = |e: String| format!("--set {key}: {e}");
    let parts: Vec<&str> = key.split('.').collect();
    let path = || PathBuf::from(text);
    if let ["disk" | "nic", id, field] = parts.as_slice() {
        if !seen.insert(key.to_string()) {
            return Err(err("set twice on the command line".into()));
        }
        let kind = parts[0];
        let missing = || err(format!("no {kind} with id {id:?} (an override cannot create a device)"));
        if kind == "disk" {
            let d = cfg.disks.iter_mut().find(|d| d.id == *id).ok_or_else(missing)?;
            match *field {
                "path" => d.path = path(),
                "readonly" => d.readonly = Some(boolish(text).map_err(err)?),
                "backing" => d.backing = Some(path()),
                "snapshot" => d.snapshot = boolish(text).map_err(err)?,
                "bus" => d.bus = Some(disk_bus(text).map_err(err)?),
                "media" => d.media = disk_media(text).map_err(err)?,
                _ => return Err(err("unknown key; expected one of path, readonly, backing, snapshot, bus, media".into())),
            }
        } else {
            let n = cfg.nics.iter_mut().find(|n| n.id == *id).ok_or_else(missing)?;
            match *field {
                "forward" => {
                    n.forward = text
                        .split(',')
                        .filter(|t| !t.is_empty())
                        .map(port_forward)
                        .collect::<Res<_>>()
                        .map_err(err)?
                }
                "host_loopback" => n.host_loopback = boolish(text).map_err(err)?,
                _ => return Err(err("unknown key; expected one of forward, host_loopback".into())),
            }
        }
        cfg.given.insert(format!("{kind}.{id}"));
        return Ok(());
    }
    if let Some(why) = crate::debug::moved(key) {
        return Err(err(why));
    }
    if let "display.acceleration.enabled" | "display.acceleration.backend" = key {
        let new = key.replace("acceleration", "acceleration.venus");
        return Err(err(format!("is now {new}: write --set {new}={text}")));
    }
    let debug = key.starts_with("debug.");
    if !debug && !KEYS.contains(&key) {
        return Err(err(format!(
            "unknown key; expected one of {}, {DEVICE_KEYS}, or a debug key (natemu --help-debug)",
            KEYS.join(", ")
        )));
    }
    // Setting a key twice is an error, whether by flag or --set (the transport's parts count as the whole).
    let group: Vec<&str> = if key.starts_with("machine.transport") {
        KEYS.iter().copied().filter(|k| k.starts_with("machine.transport")).collect()
    } else {
        vec![key]
    };
    if group.iter().any(|k| seen.contains(*k)) {
        return Err(err("set twice on the command line".into()));
    }
    if debug {
        crate::debug::set_text(&mut cfg.debug, key, text).map_err(err)?;
    } else {
        set_key(cfg, key, text).map_err(err)?;
    }
    seen.insert(key.to_string());
    cfg.given.insert(key.to_string());
    Ok(())
}

/// One of [`KEYS`] from its text.
fn set_key(cfg: &mut Config, key: &str, text: &str) -> Res<()> {
    let path = || PathBuf::from(text);
    let count = || format!("bad count {text:?}");
    match key {
        "machine.ram" => cfg.ram = Some(size(text)?),
        "machine.vcpus" => cfg.vcpus = Some(text.parse().map_err(|_| count())?),
        "machine.transport" => {
            // `nic=` is the key's name for the flag's `net=`; both are accepted.
            let spec: Vec<String> = text
                .split(',')
                .map(|p| p.strip_prefix("nic=").map_or(p.to_string(), |v| format!("net={v}")))
                .collect();
            let arg = transport_arg(&spec.join(","))?;
            (cfg.transports, cfg.transports_named) = (arg.transports, arg.named);
        }
        "machine.transport.disk" => (cfg.transports.disk, cfg.transports_named[0]) = (transport_word(text)?, true),
        "machine.transport.nic" => (cfg.transports.net, cfg.transports_named[1]) = (transport_word(text)?, true),
        "machine.transport.rng" => (cfg.transports.rng, cfg.transports_named[2]) = (transport_word(text)?, true),
        "machine.transport.console" => (cfg.transports.console, cfg.transports_named[3]) = (transport_word(text)?, true),
        "machine.pvpanic" => cfg.pvpanic = boolish(text)?,
        "machine.smbios" => cfg.smbios = boolish(text)?,
        "machine.ps2" => cfg.ps2 = boolish(text)?,
        "machine.tablet" => cfg.tablet = boolish(text)?,
        "machine.host_info" => cfg.host_info = boolish(text)?,
        "machine.hyperv" => cfg.hyperv = boolish(text)?,
        "machine.rtc" => cfg.rtc_local = rtc_local(text)?,
        "machine.mailbox" => cfg.mailbox = boolish(text)?,
        "machine.on_reset" => cfg.on_reset = Some(OnReset::parse(text)?),
        "machine.shadow_pool_pages" => cfg.shadow_pool_pages = Some(natemu::execution::parse_shadow_pool_pages(text)?),
        "machine.shared_code_mib" => cfg.shared_code_mib = Some(natemu::execution::parse_shared_code_mib(text)?),
        "serial.output" => cfg.serial_output = (text != "stdout").then(path),
        "serial.stdin" => cfg.serial_stdin = boolish(text)?,
        "engine.fexc" => cfg.fexc = Some(path()),
        "engine.runtime" => cfg.runtime = Some(path()),
        "engine.renderer" => cfg.renderer = Some(path()),
        "engine.fp" => cfg.fp = natemu::execution::parse_fp(text)?,
        "engine.compile_cache" => cfg.compile_cache = Some(path()),
        "engine.compile_cache_mb" => cfg.compile_cache_mb = Some(text.parse().map_err(|_| count())?),
        "engine.speculation_barriers" => cfg.speculation_barriers = Some(boolish(text)?),
        "boot.kernel.image" => cfg.kernel = Some(path()),
        "boot.kernel.initrd" => cfg.initrd = Some(path()),
        "boot.kernel.cmdline" => cfg.cmdline = text.to_string(), // a string stays a string: --set boot.kernel.cmdline=3
        "boot.firmware.image" => cfg.firmware = Some(path()),
        "boot.firmware.start" => cfg.firmware_start = natemu::boot::firmware::Start::parse(text)?,
        "boot.uefi.image" => cfg.uefi_image = Some(path()),
        "boot.uefi.code" => cfg.uefi_code = Some(path()),
        "boot.uefi.vars" => cfg.uefi_vars = Some(path()),
        "boot.uefi.nvram" => cfg.uefi_nvram = Some(path()),
        "boot.uefi.legacy_video" => cfg.uefi_legacy_video = boolish(text)?,
        "control.socket" if text.is_empty() => return Err("an empty path".into()),
        "control.socket" => cfg.control_socket = Some(path()),
        "display.device" => set_display_device(cfg, display_device(text)?),
        "display.vram_mib" => cfg.display.vram_mib = text.parse().map_err(|_| count())?,
        "display.width" => cfg.display.width = text.parse().map_err(|_| count())?,
        "display.height" => cfg.display.height = text.parse().map_err(|_| count())?,
        "display.max_width" => cfg.display.max_width = text.parse().map_err(|_| count())?,
        "display.max_height" => cfg.display.max_height = text.parse().map_err(|_| count())?,
        "display.acceleration.venus.enabled" => cfg.display.acceleration.venus.enabled = boolish(text)?,
        "display.acceleration.venus.backend" => cfg.display.acceleration.venus.backend = Backend::parse(text)?,
        "display.acceleration.neptune.enabled" => cfg.display.acceleration.neptune.enabled = boolish(text)?,
        "display.acceleration.neptune.backend" => cfg.display.acceleration.neptune.backend = Direct3d::parse(text)?,
        "audio.device" => cfg.audio_on = audio_device(text)?,
        _ => return Err("internal error: no handler for this key".into()),
    }
    Ok(())
}

// ---- validation and the build ---------------------------------------------------------------------------------------------

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// The checks every launch needs (no VM; nothing is opened, the disks are only stat'ed for the same-file test): the
/// display's values, the debug settings, the devices.
pub fn validate_settings(cfg: &Config) -> Res<()> {
    let who = cfg.who();
    // [display]'s values, whether or not the device is on: the framebuffer's size and the preferred mode.
    cfg.display_spec().check().map_err(|e| format!("{who}: {e}"))?;
    let a = &cfg.display.acceleration;
    if a.on() && !(cfg.display_on && cfg.display.device == natemu::display::Device::VirtioGpu) {
        return Err(format!("{who}: display.acceleration.{}.enabled: needs display.device = \"virtio-gpu\"", if a.venus.enabled { "venus" } else { "neptune" }));
    }
    cfg.debug.validate().map_err(|e| format!("{who}: {e}"))?;
    let p = &cfg.debug.profile;
    if p.name.is_none() && (p.interval_us.is_some() || p.start != natemu::debug::ProfileStart::Run || !p.objects) {
        return Err(format!(
            "{who}: debug.profile.interval_us, debug.profile.start and debug.profile.objects need a profile (debug.profile.name)"
        ));
    }
    if p.interval_us == Some(0) {
        return Err(format!("{who}: debug.profile.interval_us: at least 1"));
    }
    let ids = cfg
        .disks
        .iter()
        .enumerate()
        .map(|(i, d)| (&d.id, "disk", i + 1))
        .chain(cfg.nics.iter().enumerate().map(|(i, d)| (&d.id, "nic", i + 1)))
        .chain(cfg.rngs.iter().enumerate().map(|(i, d)| (&d.id, "rng", i + 1)))
        .chain(cfg.consoles.iter().enumerate().map(|(i, d)| (&d.id, "console", i + 1)));
    let mut first: Vec<(&String, &str, usize)> = vec![];
    for (id, kind, n) in ids {
        if !id_ok(id) {
            return Err(format!("{who}: device id {id:?} must match [a-z0-9_-]+ ({kind} {n})"));
        }
        if let Some((_, k0, n0)) = first.iter().find(|(i, ..)| *i == id) {
            return Err(format!("{who}: device id {id:?} is used twice ({k0} {n0} and {kind} {n})"));
        }
        first.push((id, kind, n));
    }
    if cfg.nics.len() > 1 {
        return Err(format!("{who}: at most one [[nic]] is supported in M1; found {}", cfg.nics.len()));
    }
    if cfg.rngs.len() > 1 {
        return Err(format!("{who}: at most one [[rng]] is supported in M1; found {}", cfg.rngs.len()));
    }
    for d in &cfg.disks {
        if d.media == DiskMedia::Cdrom {
            if d.effective_bus() != DiskBus::Sata {
                return Err(format!("{who}: disk {:?}: cdrom media requires bus = \"sata\"", d.id));
            }
            if d.readonly == Some(false) {
                return Err(format!("{who}: disk {:?}: cdrom media is always read-only", d.id));
            }
            if d.backing.is_some() || d.snapshot {
                return Err(format!(
                    "{who}: disk {:?}: cdrom media supports neither backing nor snapshot",
                    d.id
                ));
            }
        }
    }
    let sata_count = cfg.disks.iter().filter(|d| d.effective_bus() == DiskBus::Sata).count();
    if sata_count > 32 {
        return Err(format!(
            "{who}: at most 32 SATA disks/CD-ROMs are supported on AHCI; found {sata_count}"
        ));
    }
    // The same file twice: by device and inode, or for a missing file (an overlay not created yet) by its canonical
    // folder and name. Two read-only uses of an existing file share the shared lock, as do overlays on one base and a
    // base that is also a read-only disk; a writable use and any other use would collide on the exclusive lock, or let
    // one disk change another's base.
    let key = |p: &Path| file_id(p);
    for (i, a) in cfg.disks.iter().enumerate() {
        for b in &cfg.disks[i + 1..] {
            match (key(&a.path), key(&b.path)) {
                (Some(FileId::Missing(x)), Some(FileId::Missing(y)))
                    if x == y && (a.media, b.media) != (DiskMedia::Cdrom, DiskMedia::Cdrom) =>
                {
                    return Err(format!(
                        "{who}: disks {:?} and {:?} both name {}, which does not exist yet; one new image can be one disk's only",
                        a.id,
                        b.id,
                        x.display()
                    ));
                }
                (Some(x), Some(y)) if x == y => {
                    if (a.effective_readonly() || a.snapshot) && (b.effective_readonly() || b.snapshot) {
                        continue; // two read-only uses of one image share the lock (a snapshot only reads its file)
                    }
                    return Err(format!(
                        "{who}: disks {:?} and {:?} are the same file; that is allowed only when both are readonly or snapshot",
                        a.id, b.id
                    ));
                }
                _ => {}
            }
        }
        let Some(base) = a.backing.as_deref() else {
            continue;
        };
        if key(base).is_some() && key(base) == key(&a.path) {
            return Err(format!("{who}: disk {:?} is its own backing file", a.id));
        }
        if let Some(b) = cfg
            .disks
            .iter()
            .find(|b| !b.effective_readonly() && !b.snapshot && key(base).is_some() && key(base) == key(&b.path))
        {
            return Err(format!(
                "{who}: the backing file of disk {:?} is disk {:?}, which is writable; a base must not change under its overlay",
                a.id, b.id
            ));
        }
    }
    Ok(())
}

/// The checks a boot needs: exactly one of a kernel, a firmware image and UEFI firmware; fexc; an initrd and a command
/// line only with a kernel; a firmware boot's devices on PCI; a restart that can keep what the run made.
pub fn validate_boot(cfg: &Config) -> Res<()> {
    let who = cfg.who();
    if cfg.kernel.is_none() && cfg.kernel_table {
        return Err(format!("{who}: [boot.kernel] needs image (or pass --kernel FILE)"));
    }
    if cfg.firmware.is_none() && cfg.firmware_table {
        return Err(format!("{who}: [boot.firmware] needs image (or pass --firmware FILE)"));
    }
    // A UEFI boot's firmware: one file, or the pair.
    let uefi = cfg.uefi_asked();
    if uefi && cfg.uefi().is_none() {
        return Err(match (&cfg.uefi_image, &cfg.uefi_code, &cfg.uefi_vars) {
            (None, None, None) => format!(
                "{who}: [boot.uefi] needs the firmware: image (one file, OVMF.fd), or code and vars (OVMF_CODE.fd and OVMF_VARS.fd); or pass --uefi FILE[,VARS]"
            ),
            (Some(_), ..) => {
                format!("{who}: boot.uefi: image is the whole firmware in one file; give it, or code and vars, not both")
            }
            (None, Some(_), None) => format!(
                "{who}: boot.uefi: code needs vars, the firmware's variables file (OVMF_VARS.fd); a single file that holds both is image"
            ),
            (None, None, Some(_)) | (None, Some(_), Some(_)) => {
                format!("{who}: boot.uefi: vars needs code, the firmware's code file (OVMF_CODE.fd)")
            }
        });
    }
    if cfg.uefi_legacy_video && !uefi {
        return Err(format!(
            "{who}: boot.uefi.legacy_video is for a VM that starts through UEFI ([boot.uefi] or --uefi), and this one does not"
        ));
    }
    let methods = usize::from(cfg.kernel.is_some()) + usize::from(cfg.firmware.is_some()) + usize::from(uefi);
    if methods > 1 {
        return Err(format!(
            "{who}: two boot methods: give one of a kernel (--kernel or [boot.kernel]), UEFI firmware (--uefi or [boot.uefi]) and a firmware image (--firmware or [boot.firmware])"
        ));
    }
    if methods == 0 {
        return Err(format!(
            "{who}: no boot method: --kernel FILE or --uefi FILE, or [boot.kernel] or [boot.uefi] in a --config file (or a firmware image: --firmware FILE)"
        ));
    }
    if cfg.firmware.is_none() && cfg.firmware_start != natemu::boot::firmware::Start::Reset {
        return Err(format!("{who}: boot.firmware.start without a firmware image (--firmware FILE or [boot.firmware] image)"));
    }
    // A firmware boot loads no initrd or command line, and finds its virtio devices on PCI only (UEFI plan P2).
    let firmware = cfg.firmware.is_some() || uefi;
    let boot = if uefi { "UEFI" } else { "firmware" };
    if firmware && (cfg.initrd.is_some() || !cfg.cmdline.is_empty()) {
        return Err(format!("{who}: a {boot} boot takes no initrd or kernel command line"));
    }
    if firmware {
        use natemu::linux::Transport::Mmio;
        let t = cfg.transports;
        for (what, key, on_mmio) in [
            ("a virtio disk", "disk", cfg.disks.iter().any(|d| d.effective_bus() == DiskBus::Virtio) && t.disk == Mmio),
            ("the nic", "nic", !cfg.nics.is_empty() && t.net == Mmio),
            ("the rng", "rng", !cfg.rngs.is_empty() && t.rng == Mmio),
            ("the console", "console", !cfg.consoles.is_empty() && t.console == Mmio),
        ] {
            if on_mmio {
                return Err(format!(
                    "{who}: a {boot} boot finds virtio devices on PCI only (OVMF does not look for virtio-mmio devices), and {what} is on mmio: set machine.transport = \"pci\" (or machine.transport.{key})"
                ));
            }
        }
    }
    // `machine.on_reset = "restart"` where a restart cannot keep what the run made.
    if cfg.on_reset == Some(OnReset::Restart) {
        cfg.restarts().map_err(|e| format!("{who}: machine.on_reset = \"restart\": {e}"))?;
    }
    if cfg.fexc.is_none() {
        return Err(format!("{who}: no fexc: name it in [engine] fexc or --fexc FILE; natemu-run passes the workspace's"));
    }
    Ok(())
}

/// What makes two disk paths one file.
#[derive(PartialEq)]
enum FileId {
    /// An existing file: device and inode.
    File(u64, u64),
    /// A missing file in an existing folder: the folder's canonical path joined with the name.
    Missing(PathBuf),
}
/// `None`: neither the file nor its folder exists (the open reports it).
fn file_id(p: &Path) -> Option<FileId> {
    if let Ok(m) = std::fs::metadata(p) {
        return Some(FileId::File(m.dev(), m.ino()));
    }
    let folder = p.parent().filter(|f| !f.as_os_str().is_empty()).unwrap_or(Path::new("."));
    Some(FileId::Missing(std::fs::canonicalize(folder).ok()?.join(p.file_name()?)))
}

/// The library's launch description from the final configuration (the input files already read; nothing is opened here).
pub fn to_boot(cfg: &Config, runtime: PathBuf, kernel: Vec<u8>, initrd: Option<Vec<u8>>) -> Res<Boot> {
    let mut boot = Boot::new(runtime, cfg.fexc.clone().ok_or("no fexc")?, kernel);
    boot.compile_cache = natemu::compile_cache::Config::new(
        cfg.compile_cache.as_deref().map(|p| p.as_os_str()),
        cfg.compile_cache_mb,
        cfg.ram.unwrap_or(boot.ram),
    )?;
    boot.speculation_barriers =
        cfg.speculation_barriers.unwrap_or_else(natemu::linux::Boot::speculation_barriers_by_default);
    boot.accurate_fp = cfg.fp;
    boot.rng = !cfg.rngs.is_empty();
    boot.disks = cfg
        .disks
        .iter()
        .map(|d| natemu::linux::DiskSpec {
            id: d.id.clone(),
            path: d.path.clone(),
            transport: cfg.transports.disk,
            readonly: d.effective_readonly(),
            backing: d.backing.clone(),
            snapshot: d.snapshot,
            bus: d.effective_bus(),
            media: d.media,
        })
        .collect();
    boot.net = !cfg.nics.is_empty();
    boot.net_options = cfg.net_options();
    boot.consoles = cfg
        .consoles
        .iter()
        .map(|c| natemu::linux::ConsoleSpec {
            id: c.id.clone(),
            backend: c.backend.clone(),
            transport: cfg.transports.console,
        })
        .collect();
    boot.debug = std::sync::Arc::new(cfg.debug.clone());
    boot.display = cfg.display_on.then(|| cfg.display_spec());
    boot.renderer = cfg.renderer.clone();
    boot.audio = cfg.audio_on;
    boot.profile = profile(&cfg.debug);
    boot.transports = cfg.transports;
    boot.pvpanic = cfg.pvpanic;
    boot.smbios = cfg.smbios;
    boot.ps2 = cfg.ps2;
    boot.tablet = cfg.tablet;
    boot.host_info = cfg.host_info;
    boot.hyperv = cfg.hyperv;
    boot.rtc_local = cfg.rtc_local;
    boot.legacy_video = cfg.uefi_legacy_video;
    boot.mailbox = cfg.mailbox;
    if let Some(pages) = cfg.shadow_pool_pages {
        boot.shadow_pool_pages = pages;
    }
    boot.shared_code_mib = cfg.shared_code_mib;
    boot.initrd = initrd;
    boot.cmdline = cfg.cmdline.clone();
    boot.ram = cfg.ram.unwrap_or(boot.ram);
    boot.vcpus = cfg.vcpus.unwrap_or(boot.vcpus);
    boot.watchdog = cfg.debug.run.watchdog_or(boot.watchdog);
    Ok(boot)
}

/// The EL0 sampler's options from `debug.profile` (`None`: no profile).
pub fn profile(debug: &natemu::debug::Settings) -> Option<natemu::sampler::Options> {
    let p = &debug.profile;
    p.name.as_ref().map(|name| natemu::sampler::Options {
        name: name.clone(),
        interval_us: p.interval_us.unwrap_or(natemu::sampler::Options::INTERVAL_US),
        from_start: p.start == natemu::debug::ProfileStart::Run,
        objects: p.objects,
    })
}

#[cfg(test)]
mod tests;
