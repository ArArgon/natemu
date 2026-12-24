//! `boot-linux`: load a bzImage with the 64-bit boot protocol ([`crate::boot`]) and run it on the library's boot entry
//! ([`natemu::linux::Boot`]): no hook, no fixture. This driver adds the load-only path, the dump, the clock trace, the
//! saves and the JSON report.
//!
//!   natemu-host RUNTIME.elf boot-linux --config LAUNCH [--set KEY=VALUE]... [--rsdp ADDR] [--code-cache BYTES]
//!       [--load-only] [--dump FILE] [--stop-at ADDR] [--save ADDR LEN FILE] [--max-block N] [--code-shape]
//!       [--strict-unassigned] [--lost-ticks SPEC] [--clock-trace FILE] [--debug-exit]
//!
//! The machine is natemu's launch format (`natemu_launch::config`; [`LINUX_USES`] the keys read, the others listed once
//! on stderr): the image `boot.kernel.image` (with `boot.kernel.initrd` and `boot.kernel.cmdline`) or, the firmware boot
//! mode, `boot.firmware.image` (`boot.firmware.start`); fexc `engine.fexc`; RAM, processors, devices and the debug
//! settings by their keys. Where the launch says nothing, boot-linux's machine has no pvpanic, SMBIOS or PS/2 device,
//! its virtio devices on MMIO and no speculation barriers (natemu's defaults differ). `debug.translation.check_reuse`:
//! every translation reused at another RIP than its own is compiled there too and the two must be equal
//! (`Compiler::check_reuse`). `--code-shape` (debug, off by default): admission's code-shape check on every object.
//!
//! L4a: and the I/O APIC and 8259 pair ([`crate::irq`]). L4b: the PIT, the RTC and the ACPI PM block ([`crate::clock::install`]);
//! S5 or the reset register end the run with the stop `poweroff` or `reset`. L5: `--lost-ticks pit=reinject|discard,rtc=..,
//! lapic=..` sets the periodic sources' lost-tick policies (`clock::LostTicks`); the result gains `ticks` (each source's
//! counts), and `--clock-trace FILE` writes them every 20 ms against the guest's TSC. L3: the VM has COM1, a 16550A at ports 3F8H-3FFH ([`crate::uart`]), whose output goes to `serial.output` as it is
//! sent; every other port and every device-range page is unassigned (all-ones reads, ignored writes, counted; with
//! `--strict-unassigned` a typed stop). The result gains `ports` and `unassigned_pages` (counts) and `serial_bytes`.
//!
//! The ACPI tables ([`boot::acpi`]) describe `machine.vcpus` processors (default 1, at most `cache::MAX_VCPUS`) and start with
//! the RSDP at `--rsdp` (default the ACPI NVS range's start). X4: the VM has that many vCPUs; vCPU 0 is the BSP, each
//! other one starts as an AP in the firmware's waiting state on the tables' wakeup mailbox (`State::mailbox`), with
//! the loader's AP wake state (`Loaded::ap`) and a reset local APIC. The run ends when any vCPU's run ends (the BSP's
//! `--stop-at`, a stop, its watchdog): the others are cancelled. The result's `stop`, `state` and `stats` are the BSP's;
//! `ended_first` names the vCPU whose end ended the run and its stop; `vcpus` lists every vCPU's stop, RIP, blocks,
//! compiles, shootdowns asked and mailbox record ([GPA still waited on, sleeps, the guest TSC at its acknowledgement, us
//! spent marking the page]).
//! `machine.ram` is installed RAM (default 2 GiB); low RAM ends at 3 GiB and additional RAM starts at 4 GiB.
//! `--code-cache BYTES` sets the code each vCPU wants room for in the store (the D9 budget's floor, `cache::store::floor_regions`). `--load-only` loads into host memory and runs nothing (no VM: RUNTIME and fexc are not opened).
//! `--dump FILE` writes what the loader wrote into guest RAM (before any run) as records `[u64 gpa][u64 length][bytes]`,
//! one per write ([`Loaded::writes`]; guest RAM is zero elsewhere). `--stop-at ADDR` ends the run when the BSP is about to
//! execute linear ADDR (the execution mode's stop RIP: a block boundary, nothing fetched there). `--save` writes guest-physical
//! bytes after the run. Prints one JSON object: the placement (kernel, window, zero page, command line, initrd, e820,
//! entry state) and, after a run, the stop and the final state. SIGINT or SIGTERM cancels the run (the library's
//! canceller; the report is still printed), a second one exits 130 at once, as the `natemu` stub.
//!
//! M2 Part 2 (boot-interpreter plan sections 6, 7): `machine.mailbox = false` leaves the multiprocessor wakeup mailbox out of the
//! MADT, and each AP starts in the INIT state waiting for a SIPI (`Boot::mailbox`), which starts it in the boot-time
//! interpreter (Linux's real-mode trampoline). Each vCPU's report says where it waited at the end (`waiting`: `sipi`,
//! `mailbox` or `halted`; absent while it ran). An image without the bzImage magic but with a Multiboot header is
//! loaded by Multiboot (`boot::multiboot`: `boot.kernel.initrd` its one module, the command line QEMU's `-kernel` gives, the image's
//! path then `boot.kernel.cmdline`; no ACPI tables; its APs wait for a SIPI; the placement's `version` is 0, `zero_page` the
//! information structure). `--debug-exit` (test only) adds QEMU's isa-debug-exit device at ports F4H-F7H: a write of V
//! ends the run with the stop `debug_exit` and the result's `debug_exit` [V, (V << 1) | 1] (QEMU's exit status).
//! `machine.transport = "pci"` puts the virtio devices (`[[rng]]`) on PCI instead of MMIO (`Boot::transports`); `debug.io.pci_testdev`
//! (test only) adds the PCI test function (`Boot::debug` `io.pci_testdev`: two functions at the lowest free slot, the root bridge's
//! I/O window). With `--load-only` both shape the tables and the memory map as a run's (`Boot::tables`).
//!
//! Platform devices (platform-devices plan; all off by default, so a run without the keys is today's machine):
//! `machine.pvpanic` adds the pvpanic device at port 505H (`natemu::pvpanic`) and its `\_SB.PEVT` to the DSDT, in a run and in
//! a `--load-only` dump alike: the guest's PANICKED write ends the run with the stop `panic`, and the result gains
//! `pvpanic` (`crash_loaded`: the guest's CRASH_LOADED writes). `machine.smbios` adds the SMBIOS 3.0 tables (`natemu::boot::smbios`):
//! the structure table after the ACPI tables, the entry point in the read-only legacy ROM page at F0000H, in a run and in a
//! `--load-only` dump alike (the dump's records gain the table, a loader write, and last the 24-byte entry point at F0000H,
//! which is not guest RAM). A Multiboot image gets neither. `machine.ps2` adds the 8042 keyboard controller with a PS/2 keyboard
//! and mouse at ports 60H and 64H (`natemu::ps2`; port 64H is otherwise the reset-only register, `natemu::pm`) and its
//! `\_SB.KBD_` and `\_SB.MOU_` with the FADT's 8042 bit, in a run and in a `--load-only` dump alike (a Multiboot image gets
//! the device without tables).
//!
//! M2 Part 2, the firmware boot mode (docs/restructure/firmware-mode.md): `boot.firmware.image` boots that image as a firmware image
//! instead of a kernel (`Boot::firmware`): at guest-physical [4 GiB - its size, 4 GiB), vCPU 0 at the reset vector in the
//! power-on state (`boot.firmware.start = "flat32"`: in flat 32-bit protected mode at FFFFFFF0H), the others waiting for a SIPI,
//! the MTRRs at their power-on values; no tables, no mailbox (`boot.kernel.initrd`, `boot.kernel.cmdline`, `--rsdp`, `machine.mailbox = false`,
//! `[[rng]]`, `--load-only` and `--dump` are refused). The placement's `kernel` and `window` are the image's range.
//!
//! Performance phase (perf plan §2): `debug.run.perf_log` turns on the library's timing log (`natemu::perf`): process
//! phases and one line per vCPU in FILE, one line per translation request in FILE.vN. The resident's buckets need a
//! runtime built with `--features perf` (else they read zero and `"magic":false`).
use super::super::*;
use crate::boot::{self, Inputs, Layout, Loaded};
use crate::execution::{self, Stop};
use natemu::linux::{Transport, Transports};
use natemu::report::{Hex, hexes};
use natemu_abi::execution::{self as exec, Cpu, State};
use natemu_abi::guest_memory::GuestRam;
use natemu_launch::config::Config;
use serde::Serialize;

/// Largest image or initrd read (the protocol's 32-bit sizes).
const MAX_INPUT: usize = 1 << 32;

fn number(text: &str) -> Result<u64> {
    match text.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16),
        None => text.parse(),
    }
    .map_err(|_| format!("bad number {text}"))
}

/// Boot a bzImage on the library's boot entry and print one JSON report. The machine comes from the launch file and
/// `--set` (`natemu-host --config FILE --set KEY=VALUE`, natemu's format): the image is `boot.kernel.image` (or
/// `boot.firmware.image`, the firmware boot mode), fexc `engine.fexc`. Numbers are decimal or 0x hex.
#[derive(clap::Args)]
pub(crate) struct Args {
    /// The RSDP's address [default: the ACPI NVS range's start]
    #[arg(long, value_name = "ADDR", value_parser = number)]
    rsdp: Option<u64>,
    /// The code cache [default: the largest]
    #[arg(long = "code-cache", value_name = "BYTES", value_parser = number)]
    code_bytes: Option<u64>,
    /// Load into host memory and run nothing (RUNTIME and engine.fexc are not opened)
    #[arg(long)]
    load_only: bool,
    /// Write the loader's writes as records [u64 gpa][u64 length][bytes]
    #[arg(long, value_name = "FILE")]
    dump: Option<String>,
    /// End the run when the BSP is about to execute linear ADDR
    #[arg(long, value_name = "ADDR", value_parser = number)]
    stop_at: Option<u64>,
    /// Write guest-physical bytes after the run (repeatable)
    #[arg(long, num_args = 3, value_names = ["ADDR", "LEN", "FILE"])]
    save: Vec<String>,
    #[arg(long, value_name = "N", value_parser = number)]
    max_block: Option<u64>,
    #[arg(long)]
    code_shape: bool,
    #[arg(long = "strict-unassigned")]
    strict: bool,
    /// pit=reinject|discard,rtc=..,lapic=..
    #[arg(long = "lost-ticks", value_name = "SPEC", value_parser = crate::clock::LostTicks::parse)]
    lost: Option<crate::clock::LostTicks>,
    #[arg(long = "clock-trace", value_name = "FILE")]
    trace: Option<String>,
    /// Test only: QEMU's isa-debug-exit device at ports F4H-F7H (a write ends the run)
    #[arg(long)]
    debug_exit: bool,
}

/// The launch keys boot-linux uses ([`super::launch`] lists the others a launch gives as not used here).
pub(crate) const LINUX_USES: &[&str] = &[
    "machine.ram",
    "machine.vcpus",
    "machine.shadow_pool_pages",
    "machine.shared_code_mib",
    "machine.pvpanic",
    "machine.smbios",
    "machine.ps2",
    "machine.host_info",
    "machine.mailbox",
    "machine.transport",
    "serial.output",
    "serial.stdin",
    "engine.fexc",
    "engine.fp",
    "engine.speculation_barriers",
    "engine.compile_cache",
    "engine.compile_cache_mb",
    "boot.kernel.image",
    "boot.kernel.initrd",
    "boot.kernel.cmdline",
    "boot.firmware.image",
    "boot.firmware.start",
    "rng",
    "debug.translation",
    "debug.store",
    "debug.pool",
    "debug.pcid",
    "debug.memory",
    "debug.io",
    "debug.profile",
    "debug.run.perf_log",
    "debug.run.watchdog",
    "debug.run.counters",
];

/// boot-linux's machine where the launch does not say otherwise: no pvpanic, SMBIOS or PS/2 device, every virtio device
/// on MMIO, no speculation barriers (its runners' machine; natemu's defaults differ).
fn transports(cfg: &Config) -> Transports {
    let mut t = Transports::all(Transport::Mmio);
    let [disk, nic, rng, console] = cfg.transports_named;
    if disk {
        t.disk = cfg.transports.disk;
    }
    if nic {
        t.net = cfg.transports.net;
    }
    if rng {
        t.rng = cfg.transports.rng;
    }
    if console {
        t.console = cfg.transports.console;
    }
    t
}

pub(crate) fn run(resident: &str, args: Args, cfg: &Config) -> Result<()> {
    let Args { rsdp, code_bytes, load_only, dump, stop_at, save, max_block, code_shape, strict, lost, trace, debug_exit } =
        args;
    let t = &cfg.debug.translation;
    super::not_overruled(cfg, "tier0", max_block.is_some() && t.tier0, "--max-block")?;
    super::not_overruled(cfg, "promotion", max_block.is_some() && t.promotion, "--max-block")?;
    let (pvpanic, smbios, ps2, host_info) = (
        cfg.gave("machine.pvpanic") && cfg.pvpanic,
        cfg.gave("machine.smbios") && cfg.smbios,
        cfg.gave("machine.ps2") && cfg.ps2,
        cfg.gave("machine.host_info") && cfg.host_info,
    );
    let (mailbox, rng, transports) = (cfg.mailbox, !cfg.rngs.is_empty(), transports(cfg));
    let firmware = cfg.firmware.is_some();
    let (initrd, cmdline) = (cfg.initrd.clone(), cfg.cmdline.clone());
    if firmware && cfg.kernel.is_some() {
        return Err("boot-linux: boot.kernel.image and boot.firmware.image: one of them".into());
    }
    if firmware && (initrd.is_some() || !cmdline.is_empty() || rsdp.is_some() || !mailbox || rng || load_only || dump.is_some())
    {
        return Err("boot-linux: a firmware boot (boot.firmware.image) takes no boot.kernel.initrd, boot.kernel.cmdline, --rsdp, machine.mailbox = false, [[rng]], --load-only or --dump".into());
    }
    let image = match (&cfg.kernel, &cfg.firmware) {
        (Some(path), _) | (None, Some(path)) => path.display().to_string(),
        (None, None) => return Err("boot-linux: no image: boot.kernel.image (or boot.firmware.image)".into()),
    };
    let fexc = match &cfg.fexc {
        Some(path) => path.display().to_string(),
        None if load_only => "unused".to_string(),
        None => return Err("boot-linux: no fexc: engine.fexc".into()),
    };
    if let Some(path) = &cfg.debug.run.perf_log {
        natemu::perf::enable(path)?;
        natemu::perf::mark("main");
    }
    let (fexc, image, rsdp, vcpus) = (&fexc, &image, rsdp.unwrap_or(boot::ACPI_NVS.0), cfg.vcpus.unwrap_or(1));
    let code_bytes = code_bytes.map_or(exec::cache::CODE_BYTES_MAX - exec::cache::HEAD_BYTES, |b| b as usize);
    let max_block = max_block.map(|n| u32::try_from(n).map_err(|_| "--max-block: too large")).transpose()?;
    let saves = save
        .chunks(3)
        .map(|s| Ok((number(&s[0])?, number(&s[1])?, s[2].clone())))
        .collect::<Result<Vec<_>>>()?;
    let lost = lost.unwrap_or(crate::clock::LostTicks::DEFAULT);
    let image_path = image.clone();
    let image = memory::read_input(image, MAX_INPUT)?;
    // Multiboot (QEMU's `-kernel`): the information's command line is the image's name, a space, then the arguments.
    let cmdline = if !firmware && boot::is_multiboot(&image) {
        format!("{image_path} {cmdline}")
    } else {
        cmdline
    };
    let initrd = initrd
        .map(|p| memory::read_input(&p.to_string_lossy(), MAX_INPUT))
        .transpose()?;
    if !(1..=exec::cache::MAX_VCPUS).contains(&vcpus) {
        return Err(format!("machine.vcpus {vcpus}: 1..={}", exec::cache::MAX_VCPUS));
    }
    let ram = cfg.ram.unwrap_or(Layout::DEFAULT.low_end);
    if ram > exec::MAX_GUEST_RAM_BYTES as u64 {
        return Err("RAM exceeds the resident page-table layout capacity".into());
    }
    let layout = Layout {
        low_end: ram.min(exec::LOW_RAM_END),
        high: ram.saturating_sub(exec::LOW_RAM_END),
        pci: false,
    };
    layout.e820().map_err(|e| e.to_string())?; // before allocating L bytes
    if load_only {
        // The launch's own tables and map: nothing is opened (RUNTIME and FEXC are names only).
        let (layout, tables) = natemu::linux::Boot {
            ram,
            vcpus,
            rsdp,
            rng,
            transports,
            debug: {
                let mut d = cfg.debug.clone();
                if max_block.is_some() {
                    d.translation.tier0 = false;
                    d.translation.promotion = false;
                }
                std::sync::Arc::new(d)
            },
            mailbox,
            pvpanic,
            ps2,
            ..natemu::linux::Boot::new(resident, fexc, Vec::new())
        }
        .tables()?;
        let host = host_info.then(natemu::host_info::host_info);
        let smbios = (smbios && !boot::is_multiboot(&image))
            .then(|| boot::smbios::for_board(vcpus, layout, &tables, host));
        let inputs = Inputs {
            image: &image,
            cmdline: &cmdline,
            initrd: initrd.as_deref(),
            acpi: Some(&tables),
            smbios: smbios.as_ref(),
        };
        // Zero-filled on demand: only the pages the loader writes are touched.
        let mut host = vec![0u64; exec::ram_end(ram) as usize / 8];
        // SAFETY: `host` backs [0, L) and outlives `guest`.
        let guest = unsafe { exec::guest_ram(ram, host.as_mut_ptr() as u64) };
        let loaded = boot::load_kernel(&guest, &layout, &inputs).map_err(|e| e.to_string())?;
        if let Some(path) = &dump {
            let rom = smbios.as_ref().map(|s| (boot::smbios::ENTRY_POINT, &s.entry[..]));
            write_dump(path, &guest, &loaded, rom)?;
        }
        let _ = (guest, &mut host); // `guest` is not used past here; `host` lives to the end of this block
        let placement = Placement::new(&loaded, &layout);
        println!("{}", serde_json::to_string(&placement).unwrap());
        return Ok(());
    }

    let mut boot = natemu::linux::Boot {
        initrd,
        cmdline,
        ram,
        vcpus,
        rsdp,
        code_bytes,
        shadow_pool_pages: cfg.shadow_pool_pages.unwrap_or(natemu_abi::shadow::POOL_MAX_PAGES),
        shared_code_mib: cfg.shared_code_mib,
        strict_unassigned: strict,
        lost_ticks: lost,
        watchdog: cfg.debug.run.watchdog_or(std::time::Duration::from_secs(60)),
        max_block,
        stop_at,
        compile_cache: crate::compile_cache::Config::new(
            cfg.compile_cache.as_deref().map(|p| p.as_os_str()),
            cfg.compile_cache_mb,
            ram,
        )?,
        code_shape,
        speculation_barriers: cfg.speculation_barriers.unwrap_or(false),
        accurate_fp: cfg.fp,
        rng,
        mailbox,
        debug_exit,
        pvpanic,
        smbios,
        ps2,
        host_info,
        transports,
        debug: {
            let mut d = cfg.debug.clone();
            if max_block.is_some() {
                d.translation.tier0 = false;
                d.translation.promotion = false;
            }
            std::sync::Arc::new(d)
        },
        profile: natemu_launch::config::profile(&cfg.debug),
        ..if firmware {
            natemu::linux::Boot {
                firmware: Some(natemu::boot::firmware::Firmware {
                    image,
                    start: cfg.firmware_start,
                }),
                ..natemu::linux::Boot::new(resident, fexc, Vec::new())
            }
        } else {
            natemu::linux::Boot::new(resident, fexc, image)
        }
    };
    if let Some(path) = &cfg.serial_output {
        boot.serial = Some(Box::new(fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?));
    }
    let trace = match &trace {
        Some(path) => Some(std::io::BufWriter::new(
            fs::File::create(path).map_err(|e| format!("{path}: {e}"))?,
        )),
        None => None,
    };
    let prepared = boot.prepare()?;
    natemu::perf::mark("prepared");
    let (backing, loaded, board, devices) = (
        prepared.backing(),
        prepared.loaded(),
        prepared.board(),
        prepared.devices(),
    );
    // SAFETY: `guest` is used only while `prepared` lives (this function).
    let guest = unsafe { prepared.guest() };
    if let Some(path) = &dump {
        let rom = backing.read_legacy_rom::<24>(boot::smbios::ENTRY_POINT);
        write_dump(path, &guest, loaded, rom.as_ref().map(|e| (boot::smbios::ENTRY_POINT, &e[..])))?;
    }
    let started = std::time::Instant::now();
    // L5: `--clock-trace FILE`, every 20 ms: TSC ns since the VM's epoch (the guest's TSC), then the PIT's and RTC's tick
    // counts (`clock::TickStats`) and the LAPIC timer's expiries taken, merged and reinjected (its record, read racily).
    let tracing = std::sync::atomic::AtomicBool::new(trace.is_some());
    prepared.canceller().on_signals();
    if cfg.serial_stdin {
        prepared.serial_input(natemu::linux::serial_stdin()); // the stub's `--serial-stdin`, after the signals
    }
    let outcome = std::thread::scope(|scope| -> Result<_> {
        if let Some(mut file) = trace {
            let tracing = &tracing;
            scope.spawn(move || {
                use std::io::Write as _;
                let area = backing.vcpu(0);
                let n =
                    |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::SeqCst);
                while tracing.load(std::sync::atomic::Ordering::SeqCst) {
                    let t = execution::ticks_ns(crate::clock::now())
                        - execution::ticks_ns(area.epoch());
                    let (p, r, l) = (&board.pit, &board.rtc, execution::lapic(area));
                    let _ = writeln!(
                        file,
                        "{t} pit {} {} {} {} {} {} rtc {} {} {} lapic {} {} {}",
                        n(&p.rises),
                        n(&p.fresh),
                        n(&p.coalesced),
                        n(&p.dropped),
                        n(&p.missed),
                        n(&p.reinjected),
                        n(&r.rises),
                        n(&r.missed),
                        n(&r.reinjected),
                        l.fired,
                        l.missed,
                        l.reinjected
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            });
        }
        let outcome = prepared.run();
        tracing.store(false, std::sync::atomic::Ordering::SeqCst);
        outcome
    })?;
    let (stop, compiles) = outcome.each[0].as_ref().unwrap();
    let compiles = *compiles;
    let each: Vec<(String, u64)> = outcome
        .each
        .iter()
        .map(|o| {
            o.as_ref()
                .map_or(("none".into(), 0), |(s, c)| (stop_name(s), *c))
        })
        .collect();
    let vcpus: Vec<VcpuReport> = each
        .into_iter()
        .enumerate()
        .map(|(v, (stop, compiles))| {
            let s: State = backing.vcpu(v).read_record(exec::STATE_OFFSET);
            let acked = if s.mailbox_acked == 0 {
                0
            } else {
                execution::ticks_ns(s.mailbox_acked) - execution::ticks_ns(backing.vcpu(v).epoch())
            };
            // Perf chunk 10: its host requests and its blocks copied in the resident (refused by kind, checked).
            let c: exec::cache::Control = backing
                .vcpu(v)
                .read_record(exec::cache::LOOKUP_OFFSET + exec::cache::CONTROL);
            VcpuReport {
                stop,
                waiting: execution::waiting(backing.vcpu(v)),
                rip: Hex(s.cpu.rip),
                blocks: s.blocks,
                compiles,
                requests: s.requests,
                decodes: outcome.decodes.get(v).copied().filter(|&n| n != 0),
                reuse: (c.reuse_copies, c.reuse_refused, c.reuse_checks),
                halts: s.halts,
                interrupts: s.interrupts,
                mailbox: (
                    Hex(s.mailbox),
                    s.mailbox_wakes,
                    acked,
                    execution::ticks_ns(s.mailbox_mark_ticks) / 1000,
                ),
                shootdowns: s.shootdowns,
                evictions: s.evictions,
                fault: format!("{:x?}", s.fault),
                native: s.native.map(Hex),
                state: CpuReport::new(&s.cpu),
                apic: Some({
                    // The local APIC and event record at the end (distro-boot design 2.4).
                    let l = execution::lapic(backing.vcpu(v));
                    let e = execution::events_snapshot(backing.vcpu(v).memory(), v);
                    let w = |f: usize| e[f / 8];
                    let irr = std::mem::offset_of!(exec::cache::Events, vectors);
                    ApicReport {
                        irr: [Hex(w(irr)), Hex(w(irr + 8)), Hex(w(irr + 16)), Hex(w(irr + 24))],
                        isr: l.isr.map(Hex),
                        tpr: Hex(s.cpu.cr8),
                        svr: Hex(l.svr),
                        lvt_timer: Hex(l.lvt[0]),
                        initial: l.initial,
                        deadline: Hex(l.deadline),
                        spent: l.spent,
                        fired: l.fired,
                        pending: Hex(w(std::mem::offset_of!(exec::cache::Events, pending))),
                        halted: Hex(w(std::mem::offset_of!(exec::cache::Events, halted))),
                        posts: w(std::mem::offset_of!(exec::cache::Events, posts)),
                        now: Hex(natemu::clock::now()),
                    }
                }),
            }
        })
        .collect();
    let first = outcome.ended_first;
    let ended_first = vcpus.get(first).map(|v| EndedFirst {
        vcpu: first,
        stop: v.stop.clone(),
    });
    for (gpa, length, path) in &saves {
        let mut bytes = vec![0u8; *length as usize];
        if !guest.copy_out(*gpa, &mut bytes) {
            return Err(format!("--save {gpa:#x}+{length:#x}: outside guest RAM"));
        }
        fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))?;
    }
    natemu::perf::mark("report");
    let s: State = backing.vcpu(0).read_record(exec::STATE_OFFSET);
    let lapic_end = execution::lapic(backing.vcpu(0));
    // M1 pool use: the code cache and metadata arena filled since the last flush, and the shadow pool's resets.
    let c: exec::cache::Control = backing
        .vcpu(0)
        .read_record(exec::cache::LOOKUP_OFFSET + exec::cache::CONTROL);
    let (kind, reason) = match stop {
        Stop::Reached => ("reached".to_string(), String::new()),
        Stop::Resident {
            stop: exec::stop::SHUTDOWN,
            ..
        } => ("shutdown".into(), format!("fault {:x?}", s.fault)),
        Stop::Power(p) => (super::program::power_name(*p).into(), String::new()),
        Stop::Resident {
            stop,
            status,
            detail,
        } => {
            let m: exec::Mmio = backing.vcpu(0).read_record(exec::MMIO_OFFSET);
            // The access only where the host answered for it (a refusal before any request names none: just its status).
            let access = match m.status {
                exec::mmio::UNASSIGNED | exec::mmio::DEVICE => format!(
                    " access={:#x}/{}/{} {}",
                    m.gpa,
                    m.width,
                    if m.write != 0 { "w" } else { "r" },
                    exec::mmio::name(m.status)
                ),
                status => format!(" mmio={}", exec::mmio::name(status)),
            };
            (
                "resident".into(),
                format!(
                    "{} status={status} detail={detail} fault={:x?}{access}",
                    exec::stop::name(*stop),
                    s.fault
                ),
            )
        }
        other => (
            format!("{other:?}")
                .split(['(', ' ', '{'])
                .next()
                .unwrap()
                .to_lowercase(),
            format!("{other:?}"),
        ),
    };
    let report = Report {
        placement: Placement::new(&loaded, &layout),
        stop: kind,
        reason,
        state: CpuReport::new(&s.cpu),
        stats: Stats {
            blocks: s.blocks,
            compiles,
            systems: s.systems,
            flushes: s.generation,
            interrupts: s.interrupts,
            evictions: s.evictions,
            retries: s.retries,
            shadow_resets: execution::shadow_resets(backing.vcpu(0)),
            cache: CacheUse {
                code_used: c.store_code_used,
                code_bytes: c.store_regions * natemu_abi::execution::cache::store::REGION_CODE,
                meta_used: c.meta_used,
            },
            seconds: three_decimals(started.elapsed().as_secs_f64()),
            requests: s.requests,
            invalidations: s.invalidations,
            steps: s.steps,
            links: s.links,
            k1: execution::k1_stats(backing.vcpu(0)),
        },
        devices: devices.report(),
        pvpanic: prepared.pvpanic(),
        serial_bytes: prepared.serial_bytes(),
        serial_error: prepared.serial_error(),
        ticks: Ticks {
            pit: &board.pit,
            rtc: &board.rtc,
            lapic: LapicTicks {
                fired: lapic_end.fired,
                missed: lapic_end.missed,
                reinjected: lapic_end.reinjected,
            },
        },
        ended_first,
        vcpus,
        debug_exit: prepared
            .debug_exit()
            .map(|v| [v, natemu::debug_exit::DebugExit::status(v)]),
    };
    println!("{}", serde_json::to_string(&report).unwrap());
    natemu::perf::mark("exit");
    Ok(())
}

/// A stop as the result names it: its kind, and for a resident stop its reason.
fn stop_name(stop: &Stop) -> String {
    match stop {
        Stop::Resident {
            stop,
            status,
            detail,
        } => format!(
            "resident {} status={status} detail={detail}",
            exec::stop::name(*stop)
        ),
        other => format!("{other:?}").chars().take(200).collect(),
    }
}

/// The loader's writes, read back from guest RAM.
/// The dump: one record per loader write, then `rom` (the legacy ROM page's bytes and their address, outside guest RAM).
fn write_dump(path: &str, guest: &GuestRam, loaded: &Loaded, rom: Option<(u64, &[u8])>) -> Result<()> {
    let mut out = Vec::new();
    let mut record = |gpa: u64, data: &[u8]| {
        out.extend(gpa.to_le_bytes().into_iter().chain((data.len() as u64).to_le_bytes()).chain(data.iter().copied()))
    };
    for &(gpa, length) in &loaded.writes {
        let mut data = vec![0u8; length as usize];
        guest.copy_out(gpa, &mut data);
        record(gpa, &data);
    }
    if let Some((gpa, data)) = rom {
        record(gpa, data);
    }
    fs::write(path, out).map_err(|e| format!("{path}: {e}"))
}

/// `x` as written with three decimals (`{:.3}`), for the report's seconds.
fn three_decimals(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap()
}
/// The run's result line (standard output).
#[derive(Serialize)]
struct Report<'a> {
    #[serde(flatten)]
    placement: Placement,
    stop: String,
    reason: String,
    state: CpuReport,
    stats: Stats,
    #[serde(flatten)]
    devices: natemu::devices::AccessCounts,
    /// `--pvpanic`: the device's counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pvpanic: Option<&'a natemu::pvpanic::PvPanicStats>,
    serial_bytes: usize,
    serial_error: Option<String>,
    ticks: Ticks<'a>,
    ended_first: Option<EndedFirst>,
    vcpus: Vec<VcpuReport>,
    /// `--debug-exit`: the value written to its port and QEMU's exit status for it, [V, (V << 1) | 1].
    #[serde(skip_serializing_if = "Option::is_none")]
    debug_exit: Option<[u64; 2]>,
}
#[derive(Serialize)]
struct Stats {
    blocks: u64,
    compiles: u64,
    systems: u64,
    flushes: u64,
    interrupts: u64,
    evictions: u64,
    retries: u64,
    shadow_resets: u64,
    cache: CacheUse,
    seconds: f64,
    requests: u64,
    invalidations: u64,
    steps: u64,
    links: u64,
    k1: execution::K1,
}
/// M1 pool use: vCPU 0's code fill point in its store chunks, the store's code, and its metadata arena's bytes.
#[derive(Serialize)]
struct CacheUse {
    code_used: u64,
    code_bytes: u64,
    meta_used: u64,
}
#[derive(Serialize)]
struct Ticks<'a> {
    pit: &'a natemu::clock::TickStats,
    rtc: &'a natemu::clock::TickStats,
    lapic: LapicTicks,
}
#[derive(Serialize)]
struct LapicTicks {
    fired: u64,
    missed: u64,
    reinjected: u64,
}
#[derive(Serialize)]
struct EndedFirst {
    vcpu: usize,
    stop: String,
}
/// One vCPU's end: its stop, counters, mailbox `[address, wakes, acknowledged ns, mark us]` and state.
#[derive(Serialize)]
struct VcpuReport {
    stop: String,
    /// M2 Part 2: where it waited at the end (`execution::waiting`: `sipi`, `mailbox`, `halted`), absent while it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting: Option<&'static str>,
    rip: Hex,
    blocks: u64,
    compiles: u64,
    requests: u64,
    /// M2 Part 2: its boot-time interpreter decode requests (`Outcome::decodes`), absent when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    decodes: Option<u64>,
    reuse: (u64, [u64; 5], u64),
    halts: u64,
    interrupts: u64,
    mailbox: (Hex, u64, u64, u64),
    shootdowns: u64,
    /// Its shadow pool's full resets (`State::evictions`; the top-level `stats` holds vCPU 0's).
    evictions: u64,
    fault: String,
    /// The resident's detail of its stop (`State::native`: e.g. a reuse mismatch's RIP, code offset and failed checks).
    native: [Hex; 3],
    state: CpuReport,
    /// The local APIC and event record at the end (absent only in the format tests' hand-built reports).
    #[serde(skip_serializing_if = "Option::is_none")]
    apic: Option<ApicReport>,
}
/// One vCPU's local APIC and event record at the end (distro-boot design 2.4).
#[derive(Serialize)]
struct ApicReport {
    irr: [Hex; 4],
    isr: [Hex; 4],
    tpr: Hex,
    svr: Hex,
    lvt_timer: Hex,
    initial: u64,
    deadline: Hex,
    spent: u64,
    fired: u64,
    pending: Hex,
    halted: Hex,
    posts: u64,
    now: Hex,
}
/// The placement and the entry state.
#[derive(Serialize)]
struct Placement {
    low_end: Hex,
    kernel: Hex,
    window: Hex,
    zero_page: Hex,
    cmdline: Hex,
    initrd: Option<[Hex; 2]>,
    version: Hex,
    memory_map: Vec<(Hex, Hex, u32)>,
    entry: CpuReport,
}
impl Placement {
    fn new(l: &Loaded, layout: &Layout) -> Self {
        Self {
            low_end: Hex(layout.low_end),
            kernel: Hex(l.kernel),
            window: Hex(l.window),
            zero_page: Hex(l.zero_page),
            cmdline: Hex(l.cmdline),
            initrd: l.initrd.map(|(a, n)| [Hex(a), Hex(n)]),
            version: Hex(l.setup.as_ref().map_or(0, |s| s.version.into())),
            memory_map: l
                .map
                .iter()
                .map(|e| (Hex(e.addr), Hex(e.size), e.kind))
                .collect(),
            entry: CpuReport::new(&l.cpu),
        }
    }
}
#[derive(Serialize)]
struct CpuReport {
    gpr: Vec<Hex>,
    rip: Hex,
    rflags: Hex,
    cr0: Hex,
    cr2: Hex,
    cr3: Hex,
    cr4: Hex,
    efer: Hex,
    cpl: u64,
    seg: Vec<Hex>,
    fs_base: Hex,
    gs_base: Hex,
    gdtr: [Hex; 2],
    idtr: [Hex; 2],
}
impl CpuReport {
    fn new(c: &Cpu) -> Self {
        Self {
            gpr: hexes(&c.gpr),
            rip: Hex(c.rip),
            rflags: Hex(c.rflags),
            cr0: Hex(c.cr0),
            cr2: Hex(c.cr2),
            cr3: Hex(c.cr3),
            cr4: Hex(c.cr4),
            efer: Hex(c.efer),
            cpl: c.cpl,
            seg: c.seg.iter().map(|s| Hex(s.selector.into())).collect(),
            fs_base: Hex(c.seg[exec::SREG_FS].base),
            gs_base: Hex(c.seg[exec::SREG_GS].base),
            gdtr: [Hex(c.gdtr.base), Hex(c.gdtr.limit)],
            idtr: [Hex(c.idtr.base), Hex(c.idtr.limit)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    // The former formatters (`placement` over its values: a `Loaded` cannot be built here).
    fn hex(v: u64) -> String {
        format!("\"{v:#x}\"")
    }
    fn cpu_json(c: &Cpu) -> String {
        let gpr: Vec<String> = c.gpr.iter().map(|&v| hex(v)).collect();
        let seg: Vec<String> = c.seg.iter().map(|s| hex(s.selector.into())).collect();
        format!(
            "{{\"gpr\":[{}],\"rip\":{},\"rflags\":{},\"cr0\":{},\"cr2\":{},\"cr3\":{},\"cr4\":{},\"efer\":{},\"cpl\":{},\"seg\":[{}],\"fs_base\":{},\"gs_base\":{},\"gdtr\":[{},{}],\"idtr\":[{},{}]}}",
            gpr.join(","),
            hex(c.rip),
            hex(c.rflags),
            hex(c.cr0),
            hex(c.cr2),
            hex(c.cr3),
            hex(c.cr4),
            hex(c.efer),
            c.cpl,
            seg.join(","),
            hex(c.seg[exec::SREG_FS].base),
            hex(c.seg[exec::SREG_GS].base),
            hex(c.gdtr.base),
            hex(c.gdtr.limit),
            hex(c.idtr.base),
            hex(c.idtr.limit)
        )
    }
    fn placement(
        p: &Placement,
        map: &[(u64, u64, u32)],
        initrd: Option<(u64, u64)>,
        entry: &Cpu,
    ) -> String {
        let h = |x: &Hex| hex(x.0);
        let map: Vec<String> = map
            .iter()
            .map(|e| format!("[{},{},{}]", hex(e.0), hex(e.1), e.2))
            .collect();
        let initrd = initrd.map_or("null".into(), |(a, n)| format!("[{},{}]", hex(a), hex(n)));
        format!(
            "{{\"low_end\":{},\"kernel\":{},\"window\":{},\"zero_page\":{},\"cmdline\":{},\"initrd\":{initrd},\"version\":{},\"memory_map\":[{}],\"entry\":{}",
            h(&p.low_end),
            h(&p.kernel),
            h(&p.window),
            h(&p.zero_page),
            h(&p.cmdline),
            h(&p.version),
            map.join(","),
            cpu_json(entry)
        )
    }
    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }
    fn cpu(seed: u64) -> Cpu {
        // SAFETY: `Cpu` is plain integers.
        let mut c: Cpu = unsafe { std::mem::zeroed() };
        c.gpr = std::array::from_fn(|i| seed << 8 | i as u64);
        (c.rip, c.rflags, c.cr0, c.cr2, c.cr3, c.cr4, c.efer, c.cpl) =
            (seed + 1, 2, 0x8000_0011, 0, 0x1000, 0x20, 0x500, 3);
        (c.seg[exec::SREG_FS].base, c.seg[exec::SREG_GS].base) = (u64::MAX, 7);
        (c.gdtr.base, c.gdtr.limit) = (0x9000, 0xffff);
        c.seg[1].selector = 0x10;
        c
    }
    fn placement_new(
        entry: &Cpu,
        map: &[(u64, u64, u32)],
        initrd: Option<(u64, u64)>,
    ) -> Placement {
        Placement {
            low_end: Hex(0xc000_0000),
            kernel: Hex(0x100_0000),
            window: Hex(0x200_0000),
            zero_page: Hex(0x7000),
            cmdline: Hex(0x2_0000),
            initrd: initrd.map(|(a, n)| [Hex(a), Hex(n)]),
            version: Hex(0x20f),
            memory_map: map.iter().map(|&(a, n, k)| (Hex(a), Hex(n), k)).collect(),
            entry: CpuReport::new(entry),
        }
    }
    fn vcpu_old(v: &VcpuReport, stop: &str, c: &Cpu, fault: [u64; 4]) -> String {
        let acked = v.mailbox.2;
        let compiles = v.compiles;
        format!(
            "{{\"stop\":\"{}\",\"rip\":{},\"blocks\":{},\"compiles\":{compiles},\"requests\":{},\"reuse\":[{},{:?},{}],\"halts\":{},\"interrupts\":{},\"mailbox\":[{},{},{acked},{}],\"shootdowns\":{},\"evictions\":{},\"fault\":\"{:x?}\",\"native\":[{},{},{}],\"state\":{}}}",
            stop.replace('"', "'"),
            hex(v.rip.0),
            v.blocks,
            v.requests,
            v.reuse.0,
            v.reuse.1,
            v.reuse.2,
            v.halts,
            v.interrupts,
            hex(v.mailbox.0.0),
            v.mailbox.1,
            v.mailbox.3,
            v.shootdowns,
            v.evictions,
            fault,
            hex(v.native[0].0),
            hex(v.native[1].0),
            hex(v.native[2].0),
            cpu_json(c)
        )
    }
    fn vcpu_new(stop: &str, c: &Cpu, fault: [u64; 4]) -> VcpuReport {
        VcpuReport {
            stop: stop.into(),
            waiting: None,
            rip: Hex(c.rip),
            blocks: 11,
            compiles: 12,
            requests: 13,
            decodes: None,
            reuse: (14, [1, 2, 3, 4, 5], 15),
            halts: 16,
            interrupts: 17,
            mailbox: (Hex(0xfee0_0000), 18, 19, 20),
            shootdowns: 21,
            evictions: 22,
            fault: format!("{fault:x?}"),
            native: [Hex(1), Hex(0x22), Hex(0x333)],
            state: CpuReport::new(c),
            apic: None,
        }
    }

    #[test]
    fn placement_and_cpu_match_the_former_format() {
        let entry = cpu(1);
        let map = [
            (0, 0x9_fc00, 1),
            (0x10_0000, 0xbff0_0000, 1),
            (0xf_0000, 0x1_0000, 2),
        ];
        for initrd in [Some((0x800_0000, 0x12_3456)), None] {
            let new = placement_new(&entry, &map, initrd);
            let old = placement(&new, &map, initrd, &entry) + "}";
            assert_eq!(parse(&old), serde_json::to_value(&new).unwrap());
        }
        assert_eq!(
            parse(&cpu_json(&entry)),
            serde_json::to_value(CpuReport::new(&entry)).unwrap()
        );
    }

    #[test]
    fn result_line_matches_the_former_format() {
        let (state, entry) = (cpu(2), cpu(3));
        let fault = [14, 0xdead_beef, 2, 0x40_1000];
        let vcpus = vec![
            vcpu_new("reached", &state, fault),
            vcpu_new("resident halted status=1 detail=0", &entry, [0; 4]),
        ];
        let map = [(0, 0x9_fc00, 1)];
        let pit = natemu::clock::TickStats::default();
        pit.rises.store(5, std::sync::atomic::Ordering::SeqCst);
        let rtc = natemu::clock::TickStats::default();
        for (serial_error, ended_first, seconds) in [
            (Some("broken pipe"), Some(1), 12.345_678),
            (None, None, 0.0005),
        ] {
            let report = Report {
                placement: placement_new(&entry, &map, None),
                stop: "shutdown".into(),
                reason: "fault [e, 0, 0, 1000]".into(),
                state: CpuReport::new(&state),
                stats: Stats {
                    blocks: 1,
                    compiles: 2,
                    systems: 3,
                    flushes: 4,
                    interrupts: 5,
                    evictions: 6,
                    retries: 7,
                    shadow_resets: 8,
                    cache: CacheUse {
                        code_used: 9,
                        code_bytes: 10,
                        meta_used: 11,
                    },
                    seconds: three_decimals(seconds),
                    requests: 13,
                    invalidations: 14,
                    steps: 15,
                    links: 16,
                    k1: execution::K1::default(),
                },
                devices: Default::default(),
                pvpanic: None,
                serial_bytes: 18,
                serial_error: serial_error.map(Into::into),
                ticks: Ticks {
                    pit: &pit,
                    rtc: &rtc,
                    lapic: LapicTicks {
                        fired: 19,
                        missed: 20,
                        reinjected: 21,
                    },
                },
                ended_first: ended_first.map(|v: usize| EndedFirst {
                    vcpu: v,
                    stop: vcpus[v].stop.clone(),
                }),
                vcpus: vec![
                    vcpu_new("reached", &state, fault),
                    vcpu_new("resident halted status=1 detail=0", &entry, [0; 4]),
                ],
                debug_exit: None,
            };
            let (r, st, cache) = (&report, &report.stats, &report.stats.cache);
            let compiles = st.compiles;
            let kind = &r.stop;
            let first_json = match ended_first {
                Some(first) => format!(
                    "{{\"vcpu\":{first},\"stop\":\"{}\"}}",
                    vcpus[first].stop.replace('"', "'")
                ),
                None => "null".into(),
            };
            let vcpu_json = [
                vcpu_old(&vcpus[0], "reached", &state, fault),
                vcpu_old(
                    &vcpus[1],
                    "resident halted status=1 detail=0",
                    &entry,
                    [0; 4],
                ),
            ];
            let old = format!(
                "{},\"stop\":\"{kind}\",\"reason\":\"{}\",\"state\":{},\"stats\":{{\"blocks\":{},\"compiles\":{compiles},\"systems\":{},\"flushes\":{},\"interrupts\":{},\"evictions\":{},\"retries\":{},\"shadow_resets\":{},\"cache\":{{\"code_used\":{},\"code_bytes\":{},\"meta_used\":{}}},\"seconds\":{:.3},\"requests\":{},\"invalidations\":{},\"steps\":{},\"links\":{},\"k1\":{}}},{},\"serial_bytes\":{},\"serial_error\":{},\"ticks\":{{\"pit\":{},\"rtc\":{},\"lapic\":{{\"fired\":{},\"missed\":{},\"reinjected\":{}}}}},\"ended_first\":{},\"vcpus\":[{}]}}",
                placement(&r.placement, &map, None, &entry),
                r.reason.replace('"', "'"),
                cpu_json(&state),
                st.blocks,
                st.systems,
                st.flushes,
                st.interrupts,
                st.evictions,
                st.retries,
                st.shadow_resets,
                cache.code_used,
                cache.code_bytes,
                cache.meta_used,
                seconds,
                st.requests,
                st.invalidations,
                st.steps,
                st.links,
                serde_json::to_string(&st.k1).unwrap(),
                "\"ports\":[],\"unassigned_pages\":[]",
                r.serial_bytes,
                serial_error.map_or("null".into(), |e| format!("\"{}\"", e.replace('"', "'"))),
                serde_json::to_string(&pit).unwrap(),
                serde_json::to_string(&rtc).unwrap(),
                r.ticks.lapic.fired,
                r.ticks.lapic.missed,
                r.ticks.lapic.reinjected,
                first_json,
                vcpu_json.join(",")
            );
            assert_eq!(parse(&old), serde_json::to_value(&report).unwrap());
        }
    }

    /// Free text (stop reasons, the serial error) is now escaped: it round-trips, where the former output replaced `"`
    /// with `'` and left a backslash or control character to make the line invalid JSON.
    #[test]
    fn free_text_round_trips() {
        let text = "Error { message: \"q\\b\u{1}\" }";
        let v = vcpu_new(text, &cpu(0), [0; 4]);
        assert_eq!(serde_json::to_value(&v).unwrap()["stop"], text);
        let old = vcpu_old(&v, text, &cpu(0), [0; 4]);
        assert!(serde_json::from_str::<Value>(&old).is_err());
        let e = EndedFirst {
            vcpu: 0,
            stop: text.into(),
        };
        assert_eq!(serde_json::to_value(&e).unwrap()["stop"], text);
    }
}
