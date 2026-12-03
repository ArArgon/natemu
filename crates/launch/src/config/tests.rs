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
    assert!(cfg.disks[2].readonly && !cfg.disks[0].readonly);
    assert!(cfg.disks[3].snapshot && !cfg.disks[3].readonly && !cfg.disks[0].snapshot);
    assert_eq!(cfg.disks[0].backing, Some(d.join("debian13.raw")));
    assert_eq!((cfg.nics.len(), cfg.rngs.len()), (1, 1));
    assert_eq!(cfg.nics[0].forward.len(), 2);
    assert_eq!(cfg.ram, Some(4 << 30));
    assert_eq!(cfg.fexc, Some(d.join("../build/fexc")));
    assert_eq!(cfg.debug, natemu::debug::Settings::default(), "no debug settings in a user's example");
}
