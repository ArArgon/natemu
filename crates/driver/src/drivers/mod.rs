//! The test driver's subcommands, over the natemu library. `run-program` builds a program description's fixture (tables,
//! bytes, initial state, test devices) and calls the emulator mechanisms (vm, memory, owners, execution) through their
//! ordinary operations; its test-only behaviour (tampers, the logging IDT, CPL switches, event sources) is its
//! `execution::Hook`, so no library module knows a test case. `boot-linux` runs a bzImage on the library's boot entry
//! ([`natemu::linux::Boot`]), with no fixture or hook. `admit-corpus` runs admission alone on a folder of fexc objects (no VM).
use crate::*;

mod linux;
mod program;
mod test_devices;

// The test driver's command line (clap; `natemu-host RUNTIME.elf run-program --help`): the positional layout and option
// names the runners use; a repeated option's last value wins, as before. The machine comes from `--config FILE` and
// `--set KEY=VALUE`, natemu's launch format (`natemu_launch::config`); each subcommand's own options are what it alone
// needs (the program description, the dump, the test hooks).
#[derive(clap::Parser)]
#[command(
    name = "natemu-host",
    about = "natemu's test driver",
    disable_help_subcommand = true
)]
struct Cli {
    /// The resident runtime ELF (`unused` with boot-linux --load-only)
    runtime: String,
    /// The launch file (natemu's format, docs/guide/configuration.md; `natemu --help-debug` lists the debug keys)
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<std::path::PathBuf>,
    /// Override one setting of the launch, e.g. `machine.ram=0x4000000` or `debug.pcid.slots=2` (repeatable)
    #[arg(long = "set", global = true, value_name = "KEY=VALUE", allow_hyphen_values = true)]
    set: Vec<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    #[command(args_override_self = true)]
    RunProgram(program::Args),
    #[command(args_override_self = true)]
    BootLinux(linux::Args),
    /// Admit every fexc object of a folder (NAME.obj compiled from NAME.src), offline; RUNTIME is `unused`
    AdmitCorpus { dir: std::path::PathBuf },
}

/// Whether `key` (a key the launch gave) is one `uses` names, itself or a key under it (`debug.pcid` for
/// `debug.pcid.slots`).
fn used(key: &str, uses: &[&str]) -> bool {
    uses.iter().any(|u| key == *u || key.strip_prefix(u).is_some_and(|rest| rest.starts_with('.')))
}

/// The launch: the file, then `--set`, then the checks every launch needs (a key unknown to the format is an error; a
/// boot's own checks are the subcommand's). A `--set` key that `uses` does not name is refused; those of the file, which
/// may serve other programs too, are listed once on stderr.
fn launch(cli: &Cli, subcommand: &str, uses: &[&str]) -> Result<natemu_launch::config::Config> {
    use natemu_launch::config;
    let mut cfg = match &cli.config {
        Some(file) => config::load_file(file)?,
        None => config::Config::new(None),
    };
    let mut seen = std::collections::BTreeSet::new();
    for arg in &cli.set {
        config::set(&mut cfg, arg, &mut seen)?;
    }
    if let Some(key) = seen.iter().find(|k| !used(k, uses)) {
        return Err(format!("natemu-host {subcommand}: --set {key}: not used here"));
    }
    config::validate_settings(&cfg)?;
    let unused = unused(&cfg, uses);
    if !unused.is_empty() {
        eprintln!("natemu-host {subcommand}: not used here: {}", unused.join(", "));
    }
    Ok(cfg)
}

/// The keys the launch gave that `uses` does not name.
fn unused<'a>(cfg: &'a natemu_launch::config::Config, uses: &[&str]) -> Vec<&'a str> {
    cfg.given.iter().map(String::as_str).filter(|k| !used(k, uses)).collect()
}

/// Refuses `debug.translation.KEY` where the launch gives it and the command line's option `by` would turn it round.
fn not_overruled(cfg: &natemu_launch::config::Config, key: &str, overruled: bool, by: &str) -> Result<()> {
    let key = format!("debug.translation.{key}");
    if overruled && cfg.gave(&key) { Err(format!("{key}: {by} overrules it")) } else { Ok(()) }
}

/// Dispatches the host CLI (`natemu-host RUNTIME.elf run-program|boot-linux ...`) to its driver. A refused command line
/// exits 1 (`--help` 0), as any driver error; so does a removed variable set in the environment, before anything else.
pub(crate) fn run() -> Result<()> {
    natemu_launch::removed::refuse_removed(std::env::vars_os())
        .map_err(|refused| refused.lines().map(|l| format!("natemu-host: {l}")).collect::<Vec<_>>().join("\n"))?;
    let cli = match <Cli as clap::Parser>::try_parse() {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => e.exit(),
        Err(e) => return Err(e.render().to_string().trim_end().into()),
    };
    let cfg = match &cli.command {
        Command::RunProgram(_) => Some(launch(&cli, "run-program", program::PROGRAM_USES)?),
        Command::BootLinux(_) => Some(launch(&cli, "boot-linux", linux::LINUX_USES)?),
        Command::AdmitCorpus { .. } => {
            if cli.config.is_some() || !cli.set.is_empty() {
                eprintln!("natemu-host admit-corpus: --config and --set are not used here");
            }
            None
        }
    };
    match (cli.command, cfg) {
        (Command::RunProgram(args), Some(cfg)) => program::run(&cli.runtime, args, &cfg),
        (Command::BootLinux(args), Some(cfg)) => linux::run(&cli.runtime, args, &cfg),
        (Command::AdmitCorpus { dir }, _) => {
            let (summary, refused) = natemu::admit_corpus(&dir, false);
            println!("{summary}");
            if refused.is_empty() { Ok(()) } else { Err(refused.join("\n").into()) }
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use clap::{ArgMatches, CommandFactory as _, Parser as _};

    /// The runners' forms: RUNTIME before the subcommand, the block size limit after WORKDIR or among the options, a
    /// repeated option's last value, repeatable options, `--config` and `--set` before or after the subcommand.
    #[test]
    fn command_lines() {
        let parse = |args: &[&str]| -> Result<ArgMatches, clap::Error> {
            let m = super::Cli::command().try_get_matches_from([&["natemu-host", "r"], args].concat())?;
            Ok(m.subcommand().unwrap().1.clone())
        };
        let a = parse(&[
            "boot-linux",
            "--code-cache",
            "0x4000000",
            "--code-cache",
            "0x8000000",
            "--save",
            "0",
            "1",
            "a",
            "--save",
            "0x10",
            "2",
            "b",
            "--load-only",
        ])
        .unwrap();
        assert_eq!(a.get_one::<u64>("code_bytes"), Some(&0x8000000));
        assert_eq!(a.get_many::<String>("save").unwrap().count(), 6);
        assert!(a.get_flag("load_only"));
        for (args, limit) in [(&["5", "--code-shape"][..], Some(&5)), (&["--code-shape", "5"], Some(&5)), (&["--code-shape"], None)] {
            let p = parse(&[&["run-program", "f", "p", "w"], args].concat()).unwrap();
            assert_eq!((p.get_one::<u32>("max_instructions"), p.get_flag("code_shape")), (limit, true));
        }
        let p = parse(&[
            "run-program", "f", "p", "w", "--device-at", "fee00", "--device-at", "0x1000", "--tamper", "offset", "--tamper",
            "site", "--kick-vcpu", "1", "--kick-vcpu", "0",
        ])
        .unwrap();
        assert_eq!(p.get_many::<u64>("device_at").unwrap().copied().collect::<Vec<_>>(), [0xfee00, 0x1000]);
        assert_eq!(p.get_many::<usize>("kicked").unwrap().copied().collect::<Vec<_>>(), [1, 0]);
        assert_eq!(p.get_one::<String>("tamper").unwrap(), "site");
        assert!(parse(&["run-program", "f", "p", "w", "5", "6"]).is_err());
        assert!(parse(&["run-program", "f", "p", "w", "--kill-compiler", "1", "--stall-compiler", "1"]).is_err());
        for args in [
            &["--config", "l.toml", "run-program", "f", "p", "w", "--set", "machine.ram=0x4000000"][..],
            &["run-program", "f", "p", "w", "--config", "l.toml", "--set", "machine.ram=0x4000000"],
        ] {
            let cli = super::Cli::try_parse_from([&["natemu-host", "r"], args].concat()).unwrap();
            assert_eq!((cli.config.unwrap().to_str(), cli.set.as_slice()), (Some("l.toml"), &["machine.ram=0x4000000".to_string()][..]));
        }
    }

    /// The machine flags are gone from both subcommands: each is an unknown argument (its setting is a key).
    #[test]
    fn machine_flags_are_refused() {
        let parse = |args: &[&str]| super::Cli::try_parse_from([&["natemu-host", "r"], args].concat());
        for flag in ["--ram", "--fp", "--shadow-pool-pages", "--shared-code"] {
            let e = parse(&["run-program", "f", "p", "w", flag, "1"]).err().unwrap();
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "run-program {flag}");
        }
        for flag in ["--pool", "--page-currency=on", "--check-reuse"] {
            let e = parse(&["run-program", "f", "p", "w", flag]).err().unwrap();
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "run-program {flag}");
        }
        for flag in [
            "--ram=1", "--vcpus=1", "--initrd=i", "--cmdline=c", "--fp=fast", "--pool", "--page-currency=on", "--check-reuse",
            "--speculation-barriers", "--serial=s", "--serial-stdin", "--compile-cache=off", "--compile-cache-mb=1",
            "--perf-log=p", "--shadow-pool-pages=300", "--shared-code=126", "--rng", "--pvpanic", "--smbios", "--ps2",
            "--transport=pci", "--pci-testdev", "--no-mailbox", "--firmware", "--firmware-start=flat32",
        ] {
            let e = parse(&["boot-linux", flag]).err().unwrap_or_else(|| panic!("boot-linux {flag}"));
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "boot-linux {flag}");
        }
        // boot-linux's image and fexc are keys too.
        assert!(parse(&["boot-linux", "f", "k"]).is_err());
    }

    /// A launch file in a new folder, and `natemu-host r SUBCOMMAND... --config FILE ARGS`'s launch.
    fn launch(toml: &str, subcommand: &[&str], args: &[&str]) -> Result<natemu_launch::config::Config, String> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!("natemu-host-launch-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("launch.toml");
        std::fs::write(&f, toml).unwrap();
        let file = f.to_str().unwrap();
        let cli = super::Cli::try_parse_from([&["natemu-host", "r"], subcommand, &["--config", file], args].concat()).unwrap();
        let (name, uses) = match cli.command {
            super::Command::RunProgram(_) => ("run-program", super::program::PROGRAM_USES),
            _ => ("boot-linux", super::linux::LINUX_USES),
        };
        super::launch(&cli, name, uses)
    }
    const PROGRAM: [&str; 4] = ["run-program", "f", "p", "w"];
    const LINUX: [&str; 1] = ["boot-linux"];

    #[test]
    fn config_and_set_reach_both_subcommands() {
        let toml = "[machine]\nram = \"64M\"\n[engine]\nfp = \"accurate\"\n[debug.pcid]\nslots = 2\n";
        for sub in [&PROGRAM[..], &LINUX[..]] {
            let c = launch(toml, sub, &["--set", "debug.pcid.check=on", "--set", "machine.shadow_pool_pages=300"]).unwrap();
            assert_eq!((c.ram, c.fp, c.debug.pcid.slots, c.debug.pcid.check), (Some(64 << 20), true, 2, true), "{sub:?}");
            assert_eq!(c.shadow_pool_pages, Some(300));
            // `--set` wins over the file; a key set twice by `--set` is an error.
            let c = launch(toml, sub, &["--set", "machine.ram=128M"]).unwrap();
            assert_eq!(c.ram, Some(128 << 20));
            let e = launch(toml, sub, &["--set", "engine.fp=fast", "--set", "engine.fp=accurate"]).unwrap_err();
            assert!(e.contains("set twice"), "{e}");
            // The settings checks run; the boot's do not (run-program has no kernel).
            let e = launch("[debug.pcid]\nslots = 99\n", sub, &[]).unwrap_err();
            assert!(e.contains("debug.pcid.slots"), "{e}");
        }
    }

    #[test]
    fn an_unknown_key_is_an_error() {
        for sub in [&PROGRAM[..], &LINUX[..]] {
            assert!(launch("[machine]\nramm = 1\n", sub, &[]).unwrap_err().contains("ramm"));
            assert!(launch("", sub, &["--set", "machine.ramm=1"]).unwrap_err().contains("unknown key"));
            assert!(launch("[debug]\npool = false\n", sub, &[]).unwrap_err().contains("debug.pool is now debug.pool.enabled"));
        }
    }

    /// The launch the framework renders for a run-program case (a kernel, a disk, PCID settings) is accepted; the keys
    /// run-program does not use are listed.
    #[test]
    fn a_rendered_run_program_launch_is_accepted() {
        let toml = "[machine]\nram = \"0x4000000\"\nvcpus = 2\n[engine]\nfexc = \"/b/fexc\"\ncompile_cache = \"/c\"\n\
            [boot.kernel]\nimage = \"/k/bzImage\"\ncmdline = \"console=ttyS0\"\n[[disk]]\nid = \"root\"\npath = \"/d/root.raw\"\n\
            [debug.pcid]\nslots = 2\ncheck = true\n";
        let c = launch(toml, &PROGRAM, &[]).unwrap();
        assert_eq!((c.ram, c.debug.pcid.slots), (Some(0x4000000), 2));
        assert_eq!(
            super::unused(&c, super::program::PROGRAM_USES),
            ["boot.kernel.cmdline", "boot.kernel.image", "disk.root", "engine.compile_cache", "engine.fexc", "machine.vcpus"]
        );
        let c = launch(toml, &LINUX, &[]).unwrap();
        assert_eq!(super::unused(&c, super::linux::LINUX_USES), ["disk.root"]);
    }

    /// A `--set` key the subcommand does not read is an error, though the file may hold it.
    #[test]
    fn a_set_that_is_not_used_is_refused() {
        for (sub, arg) in [(&PROGRAM[..], "machine.vcpus=2"), (&LINUX[..], "engine.runtime=r")] {
            let e = launch("[machine]\nvcpus = 4\n[engine]\nruntime = \"f\"\n", sub, &["--set", arg]).unwrap_err();
            assert!(e.contains("not used here"), "{e}");
        }
    }

    /// A debug setting the launch gives and the command line's options overrule is an error; the same options with the
    /// defaults, or with the value they stand for, go on (to the error of the missing input).
    #[test]
    fn a_setting_the_options_overrule_is_refused() {
        let run = |sub: &[&str], options: &[&str], set: &str| {
            let cfg = launch(&if set.is_empty() { String::new() } else { format!("[debug.translation]\n{set}\n") }, &sub[..], options).unwrap();
            match super::Cli::try_parse_from([&["natemu-host", "r"], sub, options].concat()).unwrap().command {
                super::Command::RunProgram(args) => super::program::run("r", args, &cfg),
                super::Command::BootLinux(args) => super::linux::run("r", args, &cfg),
                _ => unreachable!(),
            }
            .unwrap_err()
            .contains("overrules it")
        };
        for (sub, cap) in [(&PROGRAM[..], &["1"][..]), (&LINUX[..], &["--max-block", "1"])] {
            for key in ["tier0", "promotion"] {
                assert!(run(sub, cap, &format!("{key} = true")), "{sub:?} {key}");
                assert!(!run(sub, cap, &format!("{key} = false")) && !run(sub, &[], &format!("{key} = true")), "{sub:?} {key}");
            }
            assert!(!run(sub, cap, "") && !run(sub, &["--code-shape"], ""), "{sub:?}");
        }
        assert!(run(&PROGRAM, &["--code-shape"], "check_reuse = false"));
        assert!(!run(&PROGRAM, &["--code-shape"], "check_reuse = true") && !run(&PROGRAM, &[], "check_reuse = false"));
    }

    /// run-program's template pool stays off unless the launch turns it on; boot-linux's machine keeps its defaults where
    /// the launch says nothing.
    #[test]
    fn run_program_keeps_its_pool_default() {
        assert!(!super::program::pool(&launch("", &PROGRAM, &[]).unwrap()));
        assert!(!super::program::pool(&launch("[debug.pcid]\nslots = 2\n", &PROGRAM, &[]).unwrap()));
        assert!(super::program::pool(&launch("[debug.pool]\nenabled = true\n", &PROGRAM, &[]).unwrap()));
        assert!(super::program::pool(&launch("", &PROGRAM, &["--set", "debug.pool.enabled=on"]).unwrap()));
        assert!(!super::program::pool(&launch("", &PROGRAM, &["--set", "debug.pool.enabled=off"]).unwrap()));
    }
}
