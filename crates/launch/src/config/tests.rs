//! The launch format alone: the file and `--set` (natemu's flags over it are tested in `crates/cli`).
use super::*;
use crate::debug::{KEYS as DEBUG_KEYS, Kind};
use std::sync::atomic::{AtomicUsize, Ordering};

/// `toml` written as vm.toml in a new folder; its folder and the configuration it loads to.
fn file(toml: &str) -> (PathBuf, Res<Config>) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!("natemu-launch-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&d).unwrap();
    let f = d.join("vm.toml");
    std::fs::write(&f, toml).unwrap();
    (d, load_file(&f))
}
fn sets(cfg: &mut Config, args: &[&str]) -> Res<()> {
    let mut seen = BTreeSet::new();
    args.iter().try_for_each(|a| set(cfg, a, &mut seen))
}

#[test]
fn grouped_debug_tables_set_the_settings() {
    let (d, c) = file(
        "[debug.pcid]\nslots = 2\nlow_cr3 = \"always\"\n[debug.translation]\nstop_at = \"rep-entry\"\nhide_features = [\"afp\"]\n\
         [debug.memory]\nfault_around = \"off\"\n[debug.run]\nperf_log = \"p.log\"\nwatchdog = 5\n[debug.pool]\nenabled = false\n",
    );
    let c = c.unwrap();
    let s = &c.debug;
    assert_eq!((s.pcid.slots, s.pcid.low_cr3), (2, natemu::debug::LowCr3::Always));
    assert_eq!(s.translation.stop_at, natemu::debug::StopAt::RepEntry);
    assert_eq!(s.translation.hide_features, ["afp"]);
    assert_eq!(s.memory.fault_around, natemu::debug::FaultAround(0));
    assert_eq!((s.run.perf_log.clone(), s.run.watchdog), (Some(d.join("p.log")), Some(5.0)), "paths from the file's folder");
    assert!(!s.pool.enabled && s.pool.lookup, "the rest keeps its default");
    for key in ["debug.pcid.slots", "debug.pcid.low_cr3", "debug.run.watchdog", "debug.pool.enabled"] {
        assert!(c.given.contains(key), "{key}: {:?}", c.given);
    }
    validate_settings(&c).unwrap();
    // A value out of range: refused by the checks, naming the key.
    let (_, c) = file("[debug.pcid]\nslots = 0\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.pcid.slots"));
    let (_, c) = file("[debug.translation]\npromotion = \"fexc\"\npromotion_threshold = 8\npromotion_budget_bytes = 1048576\npromotion_force_rip = 0x401000\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"fexc\"\npromotion_threshold = 0\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion_threshold"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"fexc\"\npromotion_threshold = 8\npromotion_budget_bytes = 1048576\npromotion_force_rip = 0x401000\n");
    let c = c.unwrap();
    validate_settings(&c).unwrap();
    assert_eq!(c.debug.translation.promotion_force_rip, Some(0x401000));
    // Stage 1 hot-page promotion parsing and validation.
    let (_, c) = file("[debug.translation]\npromotion = \"hot-page\"\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_interval_us = 0\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion_interval_us"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_warm_threshold = 0\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion_warm_threshold"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_warm_threshold = 3\npromotion_hot_threshold = 2\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion_hot_threshold"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_interval_us = 5000\npromotion_warm_threshold = 2\npromotion_hot_threshold = 4\npromotion_fallback_samples = 1\n");
    let c = c.unwrap();
    validate_settings(&c).unwrap();
    assert_eq!(c.debug.translation.promotion, natemu::debug::Promotion::HotPage);
    assert_eq!(c.debug.translation.promotion_interval_us, Some(5000));
    assert_eq!(c.debug.translation.effective_promotion_interval_us(), 5000);
    assert_eq!(c.debug.translation.promotion_warm_threshold, 2);
    assert_eq!(c.debug.translation.promotion_hot_threshold, 4);
    assert_eq!(c.debug.translation.promotion_fallback_samples, 1);
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_hot_threshold = 0\n");
    let c = c.unwrap();
    validate_settings(&c).unwrap();
    assert_eq!(c.debug.translation.promotion_hot_threshold, 0);
    assert_eq!(c.debug.translation.effective_promotion_interval_us(), 10_000);
    // Stage 2 multiblock Variant C parsing and validation (B3).
    let (_, c) = file("[debug.translation]\nmultiblock = \"variant-c\"\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.multiblock"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"fexc\"\nmultiblock = \"variant-c\"\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.multiblock"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_hot_threshold = 0\nmultiblock = \"variant-c\"\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.multiblock"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\npromotion_region_threshold = 0\nmultiblock = \"variant-c\"\n");
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("debug.translation.promotion_region_threshold"));
    let (_, c) = file("[debug.translation]\ntier0 = true\npromotion = \"hot-page\"\nmultiblock = \"variant-c\"\npromotion_region_threshold = 15\n");
    let c = c.unwrap();
    validate_settings(&c).unwrap();
    assert_eq!(c.debug.translation.multiblock, natemu::debug::Multiblock::VariantC);
    assert_eq!(c.debug.translation.promotion_region_threshold, 15);
    // Unknown groups, keys and words name their path.
    for (toml, path) in [
        ("[debug.pcids]\n", "debug.pcids: unknown field `pcids`"),
        ("[debug.pcid]\nslot = 1\n", "debug.pcid.slot: unknown field `slot`"),
        ("[debug.translation]\nstop_at = \"bogus\"\n", "debug.translation.stop_at"),
        ("[debug.pcid]\nslots = \"two\"\n", "debug.pcid.slots"),
    ] {
        let e = file(toml).1.unwrap_err();
        assert!(e.contains(path) && !e.contains('\n'), "{toml}: {e}");
    }
}

/// For every debug key, a value other than its default given in the file and by `--set` makes the same settings.
#[test]
fn file_and_set_agree() {
    for k in DEBUG_KEYS {
        let text = crate::debug::tests::sample(k);
        let value = match k.kind {
            Kind::Bool | Kind::Unsigned | Kind::Seconds => text.clone(),
            Kind::List => format!("[{}]", text.split(',').map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")),
            Kind::Text | Kind::Path | Kind::Choice(_) => format!("\"{text}\""),
        };
        let (_, from_file) = file(&format!("[debug.{}]\n{} = {value}\n", k.group, k.name));
        let from_file = from_file.unwrap_or_else(|e| panic!("{}: {e}", k.path()));
        let mut from_set = Config::new(None);
        sets(&mut from_set, &[&format!("{}={text}", k.path())]).unwrap();
        assert_eq!(from_file.debug, from_set.debug, "{}", k.path());
        assert_ne!(from_set.debug, natemu::debug::Settings::default(), "{}", k.path());
        assert!(from_file.given.contains(&k.path()) && from_set.given.contains(&k.path()), "{}", k.path());
    }
}

/// The old flat `[debug]` keys, in the file and by `--set`, are refused naming their new key (not "unknown field").
#[test]
fn old_debug_keys_name_their_new_place() {
    for (old, new) in crate::debug::MOVED {
        let field = old.strip_prefix("debug.").unwrap();
        let e = file(&format!("[debug]\n{field} = true\n")).1.unwrap_err();
        assert!(e.ends_with(&format!("vm.toml: {old} is now {new}")), "{e}");
        let e = sets(&mut Config::new(None), &[&format!("{old}=1")]).unwrap_err();
        assert_eq!(e, format!("--set {old}: {old} is now {new}"));
    }
    // `pool` and `profile` are groups now: as tables they are the new keys.
    let (_, c) = file("[debug.pool]\nenabled = false\n[debug.profile]\nname = \"/p\"\n");
    assert!(!c.unwrap().debug.pool.enabled);
}

/// `given` holds what the file and `--set` assigned, a listed device as `KIND.ID`; `gave` takes a key or a table.
#[test]
fn given_keys() {
    let (_, c) = file(
        "[machine]\nram = \"1G\"\ntransport = { disk = \"pci\" }\n[boot.kernel]\nimage = \"k\"\n[[disk]]\nid = \"root\"\npath = \"r\"\n",
    );
    let mut c = c.unwrap();
    sets(&mut c, &["machine.pvpanic=off", "debug.pcid.check=on", "disk.root.readonly=yes"]).unwrap();
    let given: Vec<&str> = c.given.iter().map(String::as_str).collect();
    assert_eq!(
        given,
        [
            "boot.kernel.image",
            "debug.pcid.check",
            "disk.root",
            "machine.pvpanic",
            "machine.ram",
            "machine.transport.disk"
        ]
    );
    assert!(c.gave("machine.transport") && c.gave("debug.pcid") && c.gave("disk") && !c.gave("machine.smbios"));
    assert!(!c.gave("machine.ra"), "a key, not a prefix of one");
    assert!(Config::new(None).given.is_empty());
}

/// The settings checks need no boot method; the boot checks do.
#[test]
fn settings_and_boot_checks_are_apart() {
    let mut c = Config::new(None);
    sets(&mut c, &["machine.ram=64M", "debug.pcid.slots=2"]).unwrap();
    validate_settings(&c).unwrap();
    assert!(validate_boot(&c).unwrap_err().contains("no boot method"));
    sets(&mut c, &["boot.kernel.image=k"]).unwrap();
    assert!(validate_boot(&c).unwrap_err().contains("no fexc"));
    sets(&mut c, &["engine.fexc=f"]).unwrap();
    validate_boot(&c).unwrap();
    sets(&mut c, &["debug.profile.interval_us=5"]).unwrap();
    assert!(validate_settings(&c).unwrap_err().contains("need a profile"));
}

#[test]
fn every_set_key_has_a_handler() {
    for key in KEYS {
        for value in ["on", "1", "x", "mmio", "fast", "2G"] {
            let e = set(&mut Config::new(None), &format!("{key}={value}"), &mut BTreeSet::new()).err().unwrap_or_default();
            assert!(!e.contains("unknown key") && !e.contains("no handler"), "{key}={value}: {e}");
        }
    }
    let e = set(&mut Config::new(None), "machine.ramm=1", &mut BTreeSet::new()).unwrap_err();
    assert!(e.contains("unknown key; expected one of machine.ram") && e.contains("natemu --help-debug"), "{e}");
    let e = set(&mut Config::new(None), "debug.pcid.slot=1", &mut BTreeSet::new()).unwrap_err();
    assert!(e.contains("unknown debug key debug.pcid.slot"), "{e}");
}

/// The annotated example in docs/guide/configuration.md is the file crates/launch/tests/example.toml, and it loads.
#[test]
fn the_documented_example_is_in_the_doc_and_loads() {
    let example = include_str!("../../tests/example.toml");
    assert!(include_str!("../../../../docs/guide/configuration.md").contains(example));
    let (d, c) = file(example);
    let cfg = c.unwrap();
    validate_settings(&cfg).unwrap();
    assert_eq!(cfg.disks.len(), 4);
    assert!(cfg.disks[2].effective_readonly() && !cfg.disks[0].effective_readonly());
    assert!(cfg.disks[3].snapshot && !cfg.disks[3].effective_readonly() && !cfg.disks[0].snapshot);
    assert_eq!(cfg.disks[0].backing, Some(d.join("debian13.raw")));
    assert_eq!((cfg.nics.len(), cfg.rngs.len()), (1, 1));
    assert_eq!(cfg.nics[0].forward.len(), 2);
    assert_eq!(cfg.ram, Some(4 << 30));
    assert_eq!(cfg.fexc, Some(d.join("../build/fexc")));
    assert_eq!(cfg.debug, natemu::debug::Settings::default(), "no debug settings in a user's example");
}

#[test]
fn disk_bus_and_media_defaults_overrides_and_validation() {
    use natemu::linux::{DiskBus, DiskMedia};
    let (d, c) = file(
        "[engine]\nfexc = \"f\"\n[boot.kernel]\nimage = \"k\"\n\
         [[disk]]\nid = \"d0\"\npath = \"d0.raw\"\n\
         [[disk]]\nid = \"cd0\"\npath = \"cd0.iso\"\nmedia = \"cdrom\"\n\
         [[disk]]\nid = \"sata0\"\npath = \"sata0.raw\"\nbus = \"sata\"\n",
    );
    let mut c = c.unwrap();
    validate_settings(&c).unwrap();
    // Defaults: plain disk is virtio rw; cdrom is sata ro; explicit sata disk is sata rw.
    assert_eq!((c.disks[0].bus, c.disks[0].media, c.disks[0].readonly), (None, DiskMedia::Disk, None));
    assert_eq!((c.disks[0].effective_bus(), c.disks[0].effective_readonly()), (DiskBus::Virtio, false));
    assert_eq!((c.disks[1].bus, c.disks[1].media, c.disks[1].readonly), (None, DiskMedia::Cdrom, None));
    assert_eq!((c.disks[1].effective_bus(), c.disks[1].effective_readonly()), (DiskBus::Sata, true));
    assert_eq!((c.disks[2].bus, c.disks[2].media, c.disks[2].readonly), (Some(DiskBus::Sata), DiskMedia::Disk, None));
    assert_eq!((c.disks[2].effective_bus(), c.disks[2].effective_readonly()), (DiskBus::Sata, false));

    let boot = to_boot(&c, "RT".into(), vec![], None).unwrap();
    assert_eq!((boot.disks[0].bus, boot.disks[0].media, boot.disks[0].readonly), (DiskBus::Virtio, DiskMedia::Disk, false));
    assert_eq!((boot.disks[1].bus, boot.disks[1].media, boot.disks[1].readonly), (DiskBus::Sata, DiskMedia::Cdrom, true));
    assert_eq!((boot.disks[2].bus, boot.disks[2].media, boot.disks[2].readonly), (DiskBus::Sata, DiskMedia::Disk, false));

    // --set disk.ID.media=cdrom and disk.ID.bus=sata work on unresolved defaults.
    sets(&mut c, &["disk.d0.media=cdrom"]).unwrap();
    validate_settings(&c).unwrap();
    assert_eq!((c.disks[0].effective_bus(), c.disks[0].effective_readonly()), (DiskBus::Sata, true));
    assert_eq!(to_boot(&c, "RT".into(), vec![], None).unwrap().disks[0].bus, DiskBus::Sata);

    let (_, c2) = file("[engine]\nfexc = \"f\"\n[boot.kernel]\nimage = \"k\"\n[[disk]]\nid = \"d0\"\npath = \"d0.raw\"\n");
    let mut c2 = c2.unwrap();
    sets(&mut c2, &["disk.d0.bus=sata", "disk.d0.readonly=yes"]).unwrap();
    validate_settings(&c2).unwrap();
    assert_eq!((c2.disks[0].effective_bus(), c2.disks[0].effective_readonly()), (DiskBus::Sata, true));

    // Unknown bus (including reserved "nvme") and unknown media are refused clearly.
    for bus in ["nvme", "ide"] {
        let e = file(&format!("[[disk]]\nid = \"d\"\npath = \"d.raw\"\nbus = \"{bus}\"\n")).1.unwrap_err();
        assert!(e.contains("unknown bus") && e.contains("expected virtio or sata"), "{e}");
        let mut c3 = Config::new(None);
        c3.disks.push(Disk { id: "d".into(), path: "d".into(), readonly: None, backing: None, snapshot: false, bus: None, media: DiskMedia::Disk });
        let e = sets(&mut c3, &[&format!("disk.d.bus={bus}")]).unwrap_err();
        assert!(e.contains("expected virtio or sata"), "{e}");
    }
    let e = file("[[disk]]\nid = \"d\"\npath = \"d.raw\"\nmedia = \"tape\"\n").1.unwrap_err();
    assert!(e.contains("unknown media") && e.contains("expected disk or cdrom"), "{e}");

    // Refused cdrom combinations (both from file and via --set).
    for bad in [
        "[[disk]]\nid = \"cd\"\npath = \"a.iso\"\nmedia = \"cdrom\"\nbus = \"virtio\"\n",
        "[[disk]]\nid = \"cd\"\npath = \"a.iso\"\nmedia = \"cdrom\"\nreadonly = false\n",
        "[[disk]]\nid = \"cd\"\npath = \"a.iso\"\nmedia = \"cdrom\"\nbacking = \"b.raw\"\n",
        "[[disk]]\nid = \"cd\"\npath = \"a.iso\"\nmedia = \"cdrom\"\nsnapshot = true\n",
    ] {
        let (_, c) = file(bad);
        assert!(validate_settings(&c.unwrap()).is_err(), "{bad}");
    }
    let (_, c) = file("[[disk]]\nid = \"cd\"\npath = \"a.iso\"\n");
    let mut c = c.unwrap();
    sets(&mut c, &["disk.cd.media=cdrom", "disk.cd.readonly=no"]).unwrap();
    assert!(validate_settings(&c).unwrap_err().contains("always read-only"));

    let (_, c) = file("[[disk]]\nid = \"cd\"\npath = \"a.iso\"\nmedia = \"cdrom\"\n");
    let mut c = c.unwrap();
    sets(&mut c, &["disk.cd.bus=virtio"]).unwrap();
    assert!(validate_settings(&c).unwrap_err().contains("requires bus = \"sata\""));

    // At most 32 SATA devices; virtio devices do not count toward the 32 SATA limit.
    let mut toml = String::new();
    for i in 0..32 {
        toml.push_str(&format!("[[disk]]\nid = \"s{i}\"\npath = \"s{i}.raw\"\nbus = \"sata\"\n"));
    }
    toml.push_str("[[disk]]\nid = \"v0\"\npath = \"v0.raw\"\n");
    validate_settings(&file(&toml).1.unwrap()).unwrap();
    toml.push_str("[[disk]]\nid = \"s32\"\npath = \"s32.raw\"\nmedia = \"cdrom\"\n");
    let e = validate_settings(&file(&toml).1.unwrap()).unwrap_err();
    assert!(e.contains("at most 32 SATA disks/CD-ROMs are supported on AHCI"), "{e}");

    // Shared ISO validation: two CD-ROMs on one file pass; CD-ROM + writable disk fails; overlay over CD-ROM base passes.
    let iso = d.join("shared.iso");
    let top = d.join("top.qcow2");
    std::fs::write(&iso, b"iso").unwrap();
    let (_, c) = file(&format!(
        "[[disk]]\nid = \"cd1\"\npath = \"{p}\"\nmedia = \"cdrom\"\n\
         [[disk]]\nid = \"cd2\"\npath = \"{p}\"\nmedia = \"cdrom\"\n\
         [[disk]]\nid = \"ovl\"\npath = \"{t}\"\nbacking = \"{p}\"\n",
        p = iso.display(),
        t = top.display()
    ));
    validate_settings(&c.unwrap()).unwrap();
    let (_, c) = file(&format!(
        "[[disk]]\nid = \"cd1\"\npath = \"{p}\"\nmedia = \"cdrom\"\n\
         [[disk]]\nid = \"rw1\"\npath = \"{p}\"\n",
        p = iso.display()
    ));
    assert!(validate_settings(&c.unwrap()).unwrap_err().contains("same file"));

    // SATA-only UEFI boot passes even when machine.transport.disk = "mmio"; adding a virtio disk fails.
    let (_, c) = file(
        "[machine]\ntransport = { disk = \"mmio\" }\n[engine]\nfexc = \"f\"\n[boot.uefi]\nimage = \"OVMF.fd\"\n\
         [[disk]]\nid = \"cd0\"\npath = \"a.iso\"\nmedia = \"cdrom\"\n",
    );
    let mut c = c.unwrap();
    validate_settings(&c).unwrap();
    validate_boot(&c).unwrap();
    c.disks.push(Disk { id: "v0".into(), path: "v0.raw".into(), readonly: None, backing: None, snapshot: false, bus: None, media: DiskMedia::Disk });
    let e = validate_boot(&c).unwrap_err();
    assert!(e.contains("a virtio disk is on mmio"), "{e}");
}
