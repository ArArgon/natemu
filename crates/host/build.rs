// libslirp (the user-mode network backend, virtio/slirp.rs): Homebrew's `libslirp`.
use std::path::Path;

fn has_libslirp(dir: &str) -> bool {
    !dir.is_empty() && Path::new(dir).join("libslirp.dylib").is_file()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    let pkg = std::process::Command::new("pkg-config")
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
