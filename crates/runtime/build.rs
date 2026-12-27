//! 80-bit x87: SoftFloat and the 128-bit cephes functions of the FEX tree, with `src/f80.c`, for the resident. The tree is
//! third_party/FEX, or the folder NATEMU_FEX names: the test framework builds from copies whose third_party/FEX is empty.
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let here = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let external = env::var("NATEMU_FEX").map_or(here.join("../../third_party/FEX"), PathBuf::from).join("External");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=src/f80.c\ncargo:rerun-if-env-changed=NATEMU_FEX");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "none" {
        return;
    }
    for d in ["SoftFloat-3e", "cephes"] {
        println!("cargo:rerun-if-changed={}", external.join(d).display());
    }
    let list = fs::read_to_string(external.join("SoftFloat-3e/CMakeLists.txt")).expect("no FEX sources: git submodule update --init --depth 1 third_party/FEX");
    let mut sources = vec![here.join("src/f80.c")];
    for w in list.split_whitespace().filter(|w| w.starts_with("src/") && w.ends_with(".c") && !["f128_to_f16.c", "f128_mulAdd.c", "f128_to_ui32.c"].iter().any(|x| w.ends_with(x))) {
        sources.push(external.join("SoftFloat-3e").join(w));
    }
    for e in fs::read_dir(external.join("cephes/src/128bit")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "c") {
            sources.push(p);
        }
    }
    // (not in FEX's list: it never converts a float NaN there)
    let nan = external.join("SoftFloat-3e/src/s_f32UIToCommonNaN.c");
    if nan.exists() && !sources.contains(&nan) {
        sources.push(nan);
    }
    sources.sort();
    for s in &sources {
        let o = out.join(s.with_extension("o").file_name().unwrap());
        let ok = Command::new("clang")
            .args(["-target", "aarch64-none-elf", "-O2", "-ffreestanding", "-fno-builtin", "-fno-jump-tables", "-fno-stack-protector", "-w"])
            .args(["-ffunction-sections", "-fdata-sections", "-DSOFTFLOAT_FAST_INT64=1", "-DSOFTFLOAT_FAST_DIV32TO16=1"])
            .args(["-DSOFTFLOAT_FAST_DIV64TO32=1", "-DSOFTFLOAT_BUILTIN_CLZ=1", "-DINLINE_LEVEL=4", "-DFEXCORE_PRESERVE_ALL_ATTR="])
            .arg("-DINLINE=static inline")
            .arg("-I").arg(external.join("SoftFloat-3e/include"))
            .arg("-I").arg(external.join("SoftFloat-3e/include/SoftFloat-3e"))
            .arg("-I").arg(external.join("cephes/include"))
            .arg("-c").arg(s).arg("-o").arg(&o)
            .status()
            .expect("clang");
        assert!(ok.success(), "{}", s.display());
        println!("cargo:rustc-link-arg={}", o.display());
    }
    println!("cargo:rustc-link-arg=--gc-sections");
}
