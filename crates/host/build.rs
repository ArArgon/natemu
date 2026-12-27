// What the crate links and embeds: libslirp, and the legacy video helper.
//
// libslirp (the user-mode network backend, virtio/slirp.rs): Homebrew's `libslirp`.
use std::path::{Path, PathBuf};
use std::process::Command;

fn has_libslirp(dir: &str) -> bool {
    !dir.is_empty() && Path::new(dir).join("libslirp.dylib").is_file()
}

/// `src/boot/legacy_video.c`, an EFI program for x86-64, as `OUT_DIR/legacy_video.efi`: compiled by Apple's clang (by its path: the
/// command line tools have it, whatever is first on PATH) and linked by the linker of the Rust toolchain. The same tools
/// give the same bytes.
fn legacy_video() {
    const SOURCE: &str = "src/boot/legacy_video.c";
    println!("cargo:rerun-if-changed={SOURCE}");
    let var = |name| PathBuf::from(std::env::var_os(name).unwrap());
    let run = |command: &mut Command| {
        let status = command.status().unwrap_or_else(|e| panic!("{:?}: {e}", command.get_program()));
        assert!(status.success(), "{command:?}: {status}");
    };
    let (object, program) = (var("OUT_DIR").join("legacy_video.o"), var("OUT_DIR").join("legacy_video.efi"));
    run(Command::new("/usr/bin/clang")
        .args("--target=x86_64-unknown-windows -ffreestanding -fno-stack-protector -fshort-wchar -mno-red-zone -Os".split(' '))
        .args(["-Wall", "-Wextra", "-c", SOURCE, "-o"])
        .arg(&object));
    let sysroot = Command::new(var("RUSTC")).args(["--print", "sysroot"]).output().expect("rustc --print sysroot").stdout;
    let lld = Path::new(String::from_utf8(sysroot).unwrap().trim())
        .join("lib/rustlib")
        .join(var("HOST"))
        .join("bin/rust-lld");
    run(Command::new(lld)
        .args("-flavor link /subsystem:efi_application /entry:efi_main /nodefaultlib /timestamp:0".split(' '))
        .arg(format!("/out:{}", program.display()))
        .arg(&object));
}

fn main() {
    legacy_video();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    let pkg = Command::new("pkg-config")
        .args(["--variable=libdir", "slirp"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|d| has_libslirp(d));
    let dir = pkg
        .or_else(|| {
            ["/opt/homebrew/opt/libslirp/lib", "/usr/local/opt/libslirp/lib"]
                .into_iter()
                .find(|d| has_libslirp(d))
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            panic!(
                "libslirp not found (checked pkg-config and Homebrew). Install it with: brew install pkgconf libslirp"
            )
        });
    println!("cargo:rustc-link-search=native={dir}");
    println!("cargo:rustc-link-lib=dylib=slirp");
}
