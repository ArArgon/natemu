//! The 3D renderer's folder (`engine.renderer`) as a launch with `display.3d` checks it: built by `tools/natemu-setup renderer`
//! (tools/renderer/build.sh) from the versions in `renderer.pins`, which the build copies into the folder and this natemu has inside,
//! so that a renderer left from another natemu is named instead of failing in the guest. [`super::venus`] uses it.
use std::path::{Path, PathBuf};

/// The sources' commits, MoltenVK's release and the build's own number, a `NAME VERSION` a line; build.sh takes the commits from this file too.
const PINS: &str = include_str!("renderer.pins");
/// The memory window of a display with 3D, in MiB: address space alone until the guest maps the Mac's GPU memory there.
pub const WINDOW_MIB: u64 = 4096;
const KOSMICKRISP: &str = "kosmickrisp";
const MOLTENVK: &str = "moltenvk";
const BUILD: &str = "tools/natemu-setup renderer";

/// The renderer a launch uses.
#[derive(Debug, PartialEq)]
pub struct Renderer {
    pub folder: PathBuf,
    /// A folder of `drivers/`.
    pub driver: String,
}

fn pin<'a>(pins: &'a str, name: &str) -> &'a str {
    let commit = pins.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).unwrap_or("none");
    &commit[..commit.len().min(8)]
}

/// macOS's version, `26.1`.
pub fn macos() -> crate::Result<String> {
    let (mut text, mut len) = ([0u8; 32], 32);
    // SAFETY: writes at most `len` bytes of the version and its NUL.
    let error = unsafe { libc::sysctlbyname(c"kern.osproductversion".as_ptr(), text.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if error != 0 {
        return Err(format!("display.3d: macOS's version: {}", std::io::Error::last_os_error()));
    }
    Ok(String::from_utf8_lossy(&text[..len.saturating_sub(1)]).into_owned())
}
/// Whether this macOS has the Metal that KosmicKrisp needs.
fn has_metal4(macos: &str) -> bool {
    macos.split('.').next().and_then(|v| v.parse().ok()).is_some_and(|v: u32| v >= 26)
}

/// The renderer in `folder` (`engine.renderer`) with the driver for this macOS or `debug.display.venus_driver`'s. `Err` says what
/// is missing and how to get it.
pub fn find(folder: Option<&Path>, driver: Option<&str>, macos: &str) -> crate::Result<Renderer> {
    let folder = folder.ok_or_else(|| {
        format!("display.3d: there is no 3D renderer beside natemu (../lib/renderer): build it with {BUILD}, or name its folder in engine.renderer")
    })?;
    let error = |what: &str| format!("engine.renderer: {}: {what} with {BUILD}, and remove engine.renderer if it names another folder than the one that command fills", folder.display());
    let has = |file: &str| folder.join(file).is_file();
    if let Some(file) = ["lib/libvirglrenderer.dylib", "lib/libepoxy.0.dylib", "libexec/virgl_render_server"].iter().find(|f| !has(f)) {
        return Err(error(&format!("no {file}, so this is not a whole 3D renderer: build one")));
    }
    let pins = std::fs::read_to_string(folder.join("pins")).unwrap_or_default();
    if pins != PINS {
        let names = PINS.lines().filter_map(|l| l.split_once(' ')).map(|(name, _)| name);
        let name = names.filter(|n| *n != "#").find(|n| pin(&pins, n) != pin(PINS, n)).unwrap_or("pins");
        return Err(error(&format!(
            "built for another version of natemu ({name} {}; this natemu needs {}): build it again",
            pin(&pins, name),
            pin(PINS, name)
        )));
    }
    let chosen = driver.unwrap_or(if has_metal4(macos) { KOSMICKRISP } else { MOLTENVK });
    if chosen.contains('/') || !["libvulkan.dylib", "icd.json"].iter().all(|f| has(&format!("drivers/{chosen}/{f}"))) {
        let why = if driver.is_some() { "debug.display.venus_driver names".into() } else { format!("macOS {macos} needs") };
        return Err(error(&format!("no drivers/{chosen}, the Vulkan driver that {why}: build it again")));
    }
    Ok(Renderer { folder: folder.canonicalize().map_err(|e| error(&format!("{e}: build it again")))?, driver: chosen.into() })
}

/// What the launch says on standard error of the renderer it uses.
pub fn describe(driver: &str, macos: &str) -> String {
    let named = match driver {
        KOSMICKRISP => format!("KosmicKrisp (Mesa {})", pin(PINS, "mesa")),
        MOLTENVK => format!("MoltenVK {}", pin(PINS, "moltenvk")),
        other => other.into(),
    };
    let mut text = format!("natemu: 3D: virglrenderer {} with {named} on macOS {macos}", pin(PINS, "virglrenderer"));
    if !has_metal4(macos) {
        text += "\nnatemu: 3D is limited on this macOS: MoltenVK lacks features that some OpenGL programs and WebGL 2 need; macOS 26 and later use KosmicKrisp";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder with everything `find` asks for, and both drivers.
    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("natemu-renderer-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["lib/libvirglrenderer.dylib", "lib/libepoxy.0.dylib", "libexec/virgl_render_server", "drivers/kosmickrisp/libvulkan.dylib",
            "drivers/kosmickrisp/icd.json", "drivers/moltenvk/libvulkan.dylib", "drivers/moltenvk/icd.json"]
        {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "").unwrap();
        }
        std::fs::write(d.join("pins"), PINS).unwrap();
        d
    }

    #[test]
    fn the_driver_goes_by_macos() {
        let d = folder("driver");
        let driver = |given, macos| find(Some(&d), given, macos).unwrap().driver;
        assert_eq!([driver(None, "15.7.2"), driver(None, "26.0"), driver(None, "27.3.1")], [MOLTENVK, KOSMICKRISP, KOSMICKRISP]);
        assert_eq!([driver(Some(MOLTENVK), "27.3.1"), driver(Some(KOSMICKRISP), "15.7.2")], [MOLTENVK, KOSMICKRISP]);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn an_unusable_renderer_is_refused_with_the_command_that_builds_it() {
        let refused = |d: Option<&Path>, given, says: &[&str]| {
            let e = find(d, given, "26.0").unwrap_err();
            assert!(says.iter().chain(&[BUILD]).all(|s| e.contains(s)), "{e}");
        };
        refused(None, None, &["display.3d: ", "engine.renderer"]);
        refused(Some(Path::new("/nowhere")), None, &["engine.renderer: /nowhere: no lib/libvirglrenderer.dylib"]);
        for file in ["lib/libepoxy.0.dylib", "libexec/virgl_render_server"] {
            let d = folder("file");
            std::fs::remove_file(d.join(file)).unwrap();
            refused(Some(&d), None, &["engine.renderer: ", &format!("no {file}")]);
        }
        let d = folder("other");
        std::fs::write(d.join("pins"), PINS.replace("virglrenderer 9", "virglrenderer 0")).unwrap();
        refused(Some(&d), None, &["another version of natemu", &format!("needs {})", pin(PINS, "virglrenderer"))]);
        for line in ["moltenvk ", "build "] {
            std::fs::write(d.join("pins"), PINS.replace(&format!("\n{line}"), &format!("\n{line}0"))).unwrap();
            refused(Some(&d), None, &[&format!("another version of natemu ({line}0"), "remove engine.renderer"]);
        }
        std::fs::remove_file(d.join("pins")).unwrap();
        refused(Some(&d), None, &["another version of natemu (virglrenderer none"]);
        std::fs::write(d.join("pins"), PINS).unwrap();
        refused(Some(&d), Some("lavapipe"), &["no drivers/lavapipe", "debug.display.venus_driver"]);
        std::fs::remove_file(d.join("drivers/kosmickrisp/icd.json")).unwrap();
        refused(Some(&d), None, &["no drivers/kosmickrisp", "macOS 26.0 needs"]);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn the_start_line_names_the_driver_and_the_limits() {
        assert!(macos().unwrap().split('.').all(|n| n.parse::<u32>().is_ok()));
        let new = describe(KOSMICKRISP, "27.3.1");
        assert!(new.contains("KosmicKrisp (Mesa ") && new.ends_with("on macOS 27.3.1") && !new.contains("limited"), "{new}");
        let old = describe(MOLTENVK, "15.7.2");
        assert!(old.contains("with MoltenVK 1.") && old.contains(" on macOS 15.7.2\n") && old.contains("3D is limited"), "{old}");
    }
}
