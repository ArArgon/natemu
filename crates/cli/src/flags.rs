//! natemu's flags as a layer of the launch ([`natemu_launch::config`]): the file, then the flags given on the command line,
//! then `--set`. A flag sets the key of the same meaning; a key set by a flag and again by `--set` is an error. The
//! device flags (`--disk`, `--net`, `--rng`) make one device each with a fixed id and are refused when the file lists
//! devices of that kind.
use crate::Cli;
use natemu_launch::config::{self, Config, Disk, Nic, Rng};
use natemu::linux::Transport;
use std::collections::BTreeSet;

type Res<T> = Result<T, String>;

/// Applies the flags given on the command line (`cli.given`, clap's ids) as typed assignments. `seen` collects the keys
/// set, for the duplicate check of `--set`.
pub fn apply_flags(cfg: &mut Config, cli: &Cli, seen: &mut BTreeSet<String>) -> Res<()> {
    let mut on = |id: &str, keys: &[&str]| {
        debug_assert!(
            keys.iter().all(|k| config::KEYS.contains(k) || k.starts_with("disk.") || k.starts_with("nic.")),
            "{keys:?}"
        );
        let hit = cli.given.contains(id);
        if hit {
            seen.extend(keys.iter().map(|k| k.to_string()));
        }
        hit
    };
    if on("runtime", &["engine.runtime"]) {
        cfg.runtime = cli.runtime.clone();
    }
    if on("fexc", &["engine.fexc"]) {
        cfg.fexc = cli.fexc.clone();
    }
    if on("kernel", &["boot.kernel.image"]) {
        cfg.kernel = cli.kernel.clone();
    }
    if on("firmware", &["boot.firmware.image"]) {
        cfg.firmware = cli.firmware.clone();
    }
    // --uefi names the whole firmware: it replaces what the file's table gave.
    if on("uefi", &["boot.uefi.image", "boot.uefi.code", "boot.uefi.vars"]) {
        let (first, vars) = cli.uefi.clone().unwrap();
        match vars {
            None => (cfg.uefi_image, cfg.uefi_code, cfg.uefi_vars) = (Some(first), None, None),
            Some(vars) => (cfg.uefi_image, cfg.uefi_code, cfg.uefi_vars) = (None, Some(first), Some(vars)),
        }
    }
    if on("initrd", &["boot.kernel.initrd"]) {
        cfg.initrd = cli.initrd.clone();
    }
    if on("cmdline", &["boot.kernel.cmdline"]) {
        cfg.cmdline = cli.cmdline.clone().unwrap_or_default();
    }
    if on("ram", &["machine.ram"]) {
        cfg.ram = cli.ram;
    }
    if on("vcpus", &["machine.vcpus"]) {
        cfg.vcpus = cli.vcpus;
    }
    if on("serial", &["serial.output"]) {
        cfg.serial_output = cli.serial.clone();
    }
    if on("serial_stdin", &["serial.stdin"]) {
        cfg.serial_stdin = cli.serial_stdin;
    }
    if on("speculation_barriers", &["engine.speculation_barriers"]) {
        cfg.speculation_barriers = Some(cli.speculation_barriers);
    }
    if on("fp", &["engine.fp"]) {
        cfg.fp = cli.fp;
    }
    if on("compile_cache", &["engine.compile_cache"]) {
        cfg.compile_cache = cli.compile_cache.clone();
    }
    if on("compile_cache_mb", &["engine.compile_cache_mb"]) {
        cfg.compile_cache_mb = cli.compile_cache_mb;
    }
    if on(
        "virtio_transport",
        &[
            "machine.transport",
            "machine.transport.disk",
            "machine.transport.nic",
            "machine.transport.rng",
            "machine.transport.console",
        ],
    ) {
        // The kinds the flag does not name take mmio (the old command lines), except in a UEFI boot ([`load`]).
        cfg.transports = cli.virtio_transport.transports;
        cfg.transports_named = cli.virtio_transport.named;
    }
    // The device flags: each makes one device with the old fixed id, and is refused when the file lists that kind.
    let refuse = |flag: &str, kind: &str, key: &str| {
        format!("{flag}: the config file lists [[{kind}]] devices; use --set {kind}.ID.{key}=... or edit the file")
    };
    if on("disk", &["disk.disk0.path"]) {
        if !cfg.disks.is_empty() {
            return Err(refuse("--disk", "disk", "path"));
        }
        let path = cli.disk.clone().unwrap();
        cfg.disks.push(Disk {
            id: "disk0".into(),
            path,
            readonly: None,
            backing: None,
            snapshot: false,
            bus: None,
            media: natemu::linux::DiskMedia::Disk,
        });
    }
    // --net claims no key of its own; its options claim theirs.
    on("net_forward", &["nic.net0.forward"]);
    on("net_host_loopback", &["nic.net0.host_loopback"]);
    if on("net", &[]) && cli.net {
        if !cfg.nics.is_empty() {
            return Err(refuse("--net", "nic", "forward"));
        }
        cfg.nics.push(Nic { id: "net0".into(), forward: cli.net_forward.clone(), host_loopback: cli.net_host_loopback });
    }
    if on("rng", &[]) && cli.rng {
        if !cfg.rngs.is_empty() {
            return Err("--rng: the config file lists [[rng]] devices; edit the file".into());
        }
        cfg.rngs.push(Rng { id: "rng0".into() });
    }
    Ok(())
}

/// Builds the launch: defaults, the file, the flags, `--set`; then validates it.
#[cfg(test)]
pub fn load(cli: &Cli) -> Res<Config> {
    load_with_default_fexc(cli, None)
}

/// Like [`load`], filling `[engine] fexc` from `default_fexc` when neither the file, `--fexc` nor `--set engine.fexc` gave one.
pub fn load_with_default_fexc(cli: &Cli, default_fexc: Option<std::path::PathBuf>) -> Res<Config> {
    let file = cli.config.as_deref();
    let mut cfg = match file {
        Some(f) => config::load_file(f)?,
        None => Config::new(None),
    };
    let mut seen = BTreeSet::new();
    apply_flags(&mut cfg, cli, &mut seen)?;
    for arg in &cli.set {
        config::set(&mut cfg, arg, &mut seen)?;
    }
    if cfg.fexc.is_none() {
        cfg.fexc = default_fexc;
    }
    // A UEFI boot without a file: PCI for every device kind whose transport the command line did not name (the
    // firmware finds virtio devices nowhere else; with a file the default is PCI already). `--virtio-transport disk=pci`
    // names the disk only.
    if file.is_none() && cfg.uefi_asked() {
        let t = &mut cfg.transports;
        for (slot, named) in [&mut t.disk, &mut t.net, &mut t.rng, &mut t.console].into_iter().zip(cfg.transports_named) {
            if !named {
                *slot = Transport::Pci;
            }
        }
    }
    config::validate_settings(&cfg)?;
    config::validate_boot(&cfg)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests;
