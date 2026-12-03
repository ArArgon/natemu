//! The `natemu` binary's start: `--help-debug`, and the refusal of a removed environment variable before anything else.
use std::process::{Command, Output};

/// `natemu ARGS` with `vars` set and no other `NATEMU_*` variable (the caller's own environment may hold some).
fn natemu(args: &[&str], vars: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_natemu"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("NATEMU_") {
            c.env_remove(name);
        }
    }
    c.args(args).envs(vars.iter().copied()).output().unwrap()
}
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn help_debug_prints_the_table() {
    let out = natemu(&["--help-debug"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let help = text(&out.stdout);
    assert!(help.contains("debug.pcid.slots") && help.contains("(default 8)"), "{help}");
}

#[test]
fn help_debug_works_with_a_removed_variable_set() {
    let out = natemu(&["--help-debug"], &[("NATEMU_FP", "accurate")]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("debug.translation.stop_at"));
}

#[test]
fn main_refuses_a_removed_variable_before_parsing_the_file() {
    let out = natemu(&["--config", "/nonexistent/vm.toml"], &[("NATEMU_FP", "accurate")]);
    assert_eq!(out.status.code(), Some(1));
    let e = text(&out.stderr);
    assert!(e.contains("NATEMU_FP is no longer read: use --set engine.fp=... or [engine] fp"), "{e}");
    assert!(!e.contains("nonexistent"), "refused before the file is read: {e}");
    // Without it the file is what fails; a variable natemu never read is left alone.
    let out = natemu(&["--config", "/nonexistent/vm.toml"], &[("NATEMU_RAW_ROOT", "/x")]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("/nonexistent/vm.toml"));
}
