//! The `natemu-host` binary refuses a removed environment variable before anything else, naming the key that replaced it.
use std::process::Command;

#[test]
fn natemu_host_refuses_a_removed_variable() {
    let mut c = Command::new(env!("CARGO_BIN_EXE_natemu-host"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("NATEMU_") {
            c.env_remove(name);
        }
    }
    let out = c.args(["unused", "run-program", "f", "p", "w"]).env("NATEMU_RAM", "0x1000000").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let e = String::from_utf8_lossy(&out.stderr);
    assert!(e.contains("NATEMU_RAM is no longer read: use --set machine.ram=... or [machine] ram"), "{e}");
}
