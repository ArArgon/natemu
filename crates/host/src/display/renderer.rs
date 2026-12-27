//! The 3D renderer's folder (`engine.renderer`) as a launch with `display.acceleration` checks it: built by `tools/workspace build`
//! (tools/renderer/build.sh) from the versions in `renderer.pins`, which the build copies into the folder and this natemu has inside,
//! so that a renderer left from another natemu is named instead of failing in the guest. [`super::venus`] uses it.
use std::path::{Path, PathBuf};

/// The sources' commits, MoltenVK's release and the build's own number, a `NAME VERSION` a line; build.sh takes the commits from this file too.
const PINS: &str = include_str!("renderer.pins");
/// The memory window of a display with 3D, in MiB: address space alone until the guest maps the Mac's GPU memory there.
pub const WINDOW_MIB: u64 = 4096;
const KOSMICKRISP: &str = "kosmickrisp";
const MOLTENVK: &str = "moltenvk";
const BUILD: &str = "tools/workspace config graphics.enabled=true";
/// Where macOS keeps Rosetta, which runs Intel programs.
const ROSETTA: &str = "/Library/Apple/usr/share/rosetta/rosetta";

/// What the guest may use of the Mac's GPU (`[display.acceleration]`): either alone, or both. 3D is on when one is enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Acceleration {
    /// Vulkan, through Mesa's Venus driver in the guest.
    pub venus: Route<Backend>,
    /// Direct3D, through the Neptune driver in Windows.
    pub neptune: Route<Direct3d>,
}
impl Acceleration {
    pub fn on(&self) -> bool {
        self.venus.enabled || self.neptune.enabled
    }
}
/// `enabled` and `backend` of one of its tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Route<B> {
    pub enabled: bool,
    pub backend: B,
}

/// `display.acceleration.neptune.backend`: what carries out Direct3D on the Mac.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direct3d {
    #[default]
    Dxmt,
    D3dMetal,
}
impl Direct3d {
    const ALL: [Direct3d; 2] = [Direct3d::Dxmt, Direct3d::D3dMetal];
    pub fn parse(text: &str) -> crate::Result<Self> {
        Self::ALL.into_iter().find(|b| b.name() == text).ok_or_else(|| format!("unknown backend {text:?}: dxmt or d3dmetal"))
    }
    /// As in the launch file, in `neptune/` of the renderer's folder and in the renderer's `NPT_BACKEND`.
    pub fn name(self) -> &'static str {
        match self {
            Direct3d::Dxmt => "dxmt",
            Direct3d::D3dMetal => "d3dmetal",
        }
    }
    /// Its files in the renderer's folder, the library first. D3DMetal is Intel code: it has a render server of its own.
    fn files(self) -> &'static [&'static str] {
        match self {
            Direct3d::Dxmt => &["neptune/dxmt/libdxmt-native.dylib"],
            Direct3d::D3dMetal => {
                &["neptune/d3dmetal/libd3dmetal-native.dylib", "neptune/d3dmetal/virgl_render_server", "neptune/d3dmetal/D3DMetal.framework/D3DMetal"]
            }
        }
    }
    pub fn library(self) -> &'static str {
        self.files()[0]
    }
}

/// `display.acceleration.venus.backend`: the Mac's Vulkan driver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    /// KosmicKrisp on macOS 26 and later, MoltenVK before.
    #[default]
    Auto,
    KosmicKrisp,
    MoltenVk,
}
impl Backend {
    pub fn parse(text: &str) -> crate::Result<Self> {
        match text {
            "auto" => Ok(Backend::Auto),
            KOSMICKRISP => Ok(Backend::KosmicKrisp),
            MOLTENVK => Ok(Backend::MoltenVk),
            _ => Err(format!("unknown backend {text:?}: auto, {KOSMICKRISP} or {MOLTENVK}")),
        }
    }
}

/// The renderer a launch uses.
#[derive(Debug, PartialEq)]
pub struct Renderer {
    pub folder: PathBuf,
    /// A folder of `drivers/`, with Venus.
    pub driver: Option<&'static str>,
    pub direct3d: Option<Direct3d>,
}
impl Renderer {
    /// The render server, which is also the program of each context's process.
    pub fn server(&self) -> PathBuf {
        self.folder.join(if self.direct3d == Some(Direct3d::D3dMetal) { "neptune/d3dmetal/virgl_render_server" } else { "libexec/virgl_render_server" })
    }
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
        return Err(format!("display.acceleration: macOS's version: {}", std::io::Error::last_os_error()));
    }
    Ok(String::from_utf8_lossy(&text[..len.saturating_sub(1)]).into_owned())
}
/// Whether this macOS has the Metal that KosmicKrisp needs.
fn has_metal4(macos: &str) -> bool {
    macos.split('.').next().and_then(|v| v.parse().ok()).is_some_and(|v: u32| v >= 26)
}

const INTEL: u32 = 0x0100_0007;
const APPLE_SILICON: u32 = 0x0100_000c;
/// Whether the program `path` has a part for this processor (a universal file, or one for it alone).
fn runs_on(path: &Path, processor: u32) -> bool {
    let mut head = [0; 4096];
    let len = std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
    let be = |at: usize| if at + 4 <= len { u32::from_be_bytes(head[at..at + 4].try_into().unwrap()) } else { 0 };
    match be(0) {
        0xcafe_babe => (0..be(4).min(8) as usize).any(|i| be(8 + 20 * i) == processor),
        0xcffa_edfe => be(4).swap_bytes() == processor,
        _ => false,
    }
}

/// The renderer in `folder` (`engine.renderer`) for what `wants` enables. `Err` says what is missing and how to get it.
pub fn find(folder: Option<&Path>, wants: &Acceleration, macos: &str) -> crate::Result<Renderer> {
    let driver = match wants.venus.backend {
        _ if !wants.venus.enabled => None,
        Backend::KosmicKrisp if !has_metal4(macos) => {
            return Err(format!("display.acceleration.venus.backend: {KOSMICKRISP} needs macOS 26 or later, and this is macOS {macos}: use auto or {MOLTENVK}"));
        }
        Backend::MoltenVk => Some(MOLTENVK),
        Backend::Auto if !has_metal4(macos) => Some(MOLTENVK),
        _ => Some(KOSMICKRISP),
    };
    let direct3d = wants.neptune.enabled.then_some(wants.neptune.backend);
    if direct3d.is_some() && !has_metal4(macos) {
        return Err(format!("display.acceleration.neptune: needs macOS 26 or later, and this is macOS {macos}"));
    }
    let folder = folder.ok_or_else(|| {
        format!("display.acceleration: there is no 3D renderer: build it with {BUILD} and start the VM with natemu-run, or name its folder in engine.renderer")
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
    if let Some(chosen) = driver
        && !["libvulkan.dylib", "icd.json"].iter().all(|f| has(&format!("drivers/{chosen}/{f}")))
    {
        return Err(error(&format!("no drivers/{chosen}, the Vulkan driver this launch uses: build it again")));
    }
    if let Some(chosen) = direct3d
        && let Some(file) = chosen.files().iter().find(|f| !has(f))
    {
        // (With those there are, as the setting names all.)
        let all: Vec<_> = Direct3d::ALL.into_iter().filter(|b| *b == chosen || b.files().iter().all(|f| has(f))).map(Direct3d::name).collect();
        return Err(format!(
            "display.acceleration.neptune.backend: {} is not built (no {}): add it with tools/workspace config graphics.windows={}",
            chosen.name(),
            folder.join(file).display(),
            all.join(",")
        ));
    }
    let found = Renderer { folder: folder.canonicalize().map_err(|e| error(&format!("{e}: build it again")))?, driver, direct3d };
    if direct3d == Some(Direct3d::D3dMetal) {
        if !Path::new(ROSETTA).exists() {
            return Err("display.acceleration.neptune.backend: d3dmetal needs Rosetta: install it with softwareupdate --install-rosetta".into());
        }
        // Built on its own (tools/renderer/d3dmetal.sh), so it can be older than the renderer around it, whose library its server must match.
        let built = std::fs::read_to_string(found.folder.join("neptune/d3dmetal/pins")).unwrap_or_default();
        let [has, needs] = [&built, PINS].map(|pins| pin(pins, "virglrenderer"));
        if has != needs {
            return Err(format!(
                "display.acceleration.neptune.backend: d3dmetal was built for another version of natemu (virglrenderer {has}; this natemu needs {needs}): build it again with tools/workspace build"
            ));
        }
        // One program is every context's: D3DMetal needs its Intel part, Venus its Apple silicon one.
        let server = found.server();
        if !runs_on(&server, INTEL) {
            return Err(format!(
                "display.acceleration.neptune.backend: {} has no part for Intel, which d3dmetal needs: build it again with tools/workspace build",
                server.display()
            ));
        }
        if driver.is_some() && !runs_on(&server, APPLE_SILICON) {
            return Err(format!(
                "display.acceleration: {} is for Intel alone, so Venus cannot run beside d3dmetal: turn one of them off, or build it again with tools/workspace build",
                server.display()
            ));
        }
    }
    Ok(found)
}

/// What the launch says on standard error of the renderer it uses.
pub fn describe(found: &Renderer, macos: &str) -> String {
    let vulkan = found.driver.map(|driver| match driver {
        MOLTENVK => format!("MoltenVK {}", pin(PINS, "moltenvk")),
        _ => format!("KosmicKrisp (Mesa {})", pin(PINS, "mesa")),
    });
    let direct3d = found.direct3d.map(|b| match b {
        Direct3d::Dxmt => "DXMT for Direct3D".into(),
        Direct3d::D3dMetal => "D3DMetal for Direct3D".into(),
    });
    let named: Vec<String> = vulkan.into_iter().chain(direct3d).collect();
    let mut text = format!("natemu: 3D: virglrenderer {} with {} on macOS {macos}", pin(PINS, "virglrenderer"), named.join(" and "));
    if found.driver == Some(MOLTENVK) {
        text += "\nnatemu: 3D is limited: MoltenVK lacks features that some OpenGL programs and WebGL 2 need; KosmicKrisp, on macOS 26 and later, has them";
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
            "drivers/kosmickrisp/icd.json", "drivers/moltenvk/libvulkan.dylib", "drivers/moltenvk/icd.json"].iter().chain(Direct3d::Dxmt.files())
        {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "").unwrap();
        }
        std::fs::write(d.join("pins"), PINS).unwrap();
        d
    }
    fn vulkan(backend: Backend) -> Acceleration {
        Acceleration { venus: Route { enabled: true, backend }, ..Default::default() }
    }
    fn direct3d(backend: Direct3d) -> Acceleration {
        Acceleration { neptune: Route { enabled: true, backend }, ..Default::default() }
    }

    #[test]
    fn the_driver_goes_by_macos() {
        let d = folder("driver");
        let driver = |given, macos| find(Some(&d), &vulkan(given), macos).unwrap().driver.unwrap();
        assert_eq!([driver(Backend::Auto, "15.7.2"), driver(Backend::Auto, "26.0"), driver(Backend::Auto, "27.3.1")], [MOLTENVK, KOSMICKRISP, KOSMICKRISP]);
        assert_eq!([driver(Backend::MoltenVk, "27.3.1"), driver(Backend::MoltenVk, "15.7.2"), driver(Backend::KosmicKrisp, "26.0")], [MOLTENVK, MOLTENVK, KOSMICKRISP]);
        let e = find(Some(&d), &vulkan(Backend::KosmicKrisp), "15.7.2").unwrap_err();
        assert!(e.starts_with("display.acceleration.venus.backend: kosmickrisp needs macOS 26") && e.contains("15.7.2"), "{e}");
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn an_unusable_renderer_is_refused_with_the_command_that_builds_it() {
        let refused = |d: Option<&Path>, says: &[&str]| {
            let e = find(d, &vulkan(Backend::Auto), "26.0").unwrap_err();
            assert!(says.iter().chain(&[BUILD]).all(|s| e.contains(s)), "{e}");
        };
        refused(None, &["display.acceleration: ", "engine.renderer"]);
        refused(Some(Path::new("/nowhere")), &["engine.renderer: /nowhere: no lib/libvirglrenderer.dylib"]);
        for file in ["lib/libepoxy.0.dylib", "libexec/virgl_render_server"] {
            let d = folder("file");
            std::fs::remove_file(d.join(file)).unwrap();
            refused(Some(&d), &["engine.renderer: ", &format!("no {file}")]);
        }
        let d = folder("other");
        std::fs::write(d.join("pins"), PINS.replace("virglrenderer ", "virglrenderer 0")).unwrap();
        refused(Some(&d), &["another version of natemu", &format!("needs {})", pin(PINS, "virglrenderer"))]);
        for line in ["moltenvk ", "build "] {
            std::fs::write(d.join("pins"), PINS.replace(&format!("\n{line}"), &format!("\n{line}0"))).unwrap();
            refused(Some(&d), &[&format!("another version of natemu ({line}0"), "remove engine.renderer"]);
        }
        std::fs::remove_file(d.join("pins")).unwrap();
        refused(Some(&d), &["another version of natemu (virglrenderer none"]);
        std::fs::write(d.join("pins"), PINS).unwrap();
        std::fs::remove_file(d.join("drivers/kosmickrisp/icd.json")).unwrap();
        refused(Some(&d), &["no drivers/kosmickrisp", "this launch uses"]);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn neptune_needs_its_backend_and_no_vulkan_driver() {
        let d = folder("neptune");
        std::fs::remove_dir_all(d.join("drivers")).unwrap();
        let found = find(Some(&d), &direct3d(Direct3d::Dxmt), "26.0").unwrap();
        assert_eq!((found.driver, found.direct3d), (None, Some(Direct3d::Dxmt)));
        assert!(found.server().ends_with("libexec/virgl_render_server"));
        assert!(find(Some(&d), &direct3d(Direct3d::Dxmt), "15.7.2").unwrap_err().contains("neptune: needs macOS 26"));
        // Not built: the command that adds it names what is there too.
        let missing = |b| find(Some(&d), &direct3d(b), "26.0").unwrap_err();
        let e = missing(Direct3d::D3dMetal);
        assert!(e.starts_with("display.acceleration.neptune.backend: d3dmetal is not built") && e.ends_with("tools/workspace config graphics.windows=dxmt,d3dmetal"), "{e}");
        std::fs::remove_dir_all(d.join("neptune")).unwrap();
        let e = missing(Direct3d::Dxmt);
        assert!(e.starts_with("display.acceleration.neptune.backend: dxmt is not built") && e.ends_with("tools/workspace config graphics.windows=dxmt"), "{e}");
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn d3dmetal_has_its_own_server_of_this_version_for_the_processors_it_needs() {
        let d = folder("d3dmetal");
        for f in Direct3d::D3dMetal.files() {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "").unwrap();
        }
        let alone = direct3d(Direct3d::D3dMetal);
        let both = Acceleration { neptune: alone.neptune, ..vulkan(Backend::Auto) };
        if !Path::new(ROSETTA).exists() {
            assert!(find(Some(&d), &both, "26.0").unwrap_err().contains("softwareupdate --install-rosetta"));
            return;
        }
        let (server, pins) = (d.join("neptune/d3dmetal/virgl_render_server"), d.join("neptune/d3dmetal/pins"));
        let (intel, arm) = (INTEL, APPLE_SILICON);
        let thin = |cpu: u32| [0xfeed_facfu32.to_le_bytes(), cpu.to_le_bytes()].concat();
        let fat = |cpus: &[u32]| {
            let parts = cpus.iter().flat_map(|c| [*c, 0, 0, 0, 0]);
            [0xcafe_babe, cpus.len() as u32].into_iter().chain(parts).flat_map(u32::to_be_bytes).collect::<Vec<u8>>()
        };
        let virglrenderer = PINS.lines().find(|l| l.starts_with("virglrenderer ")).unwrap();
        std::fs::write(&pins, format!("{virglrenderer}\nd3dmetal-native 0\n")).unwrap();
        // What each program can serve: D3DMetal alone, and Venus beside it.
        let no_intel = Some("no part for Intel");
        let no_arm = Some("Venus cannot run beside d3dmetal");
        for (program, says_alone, says_both) in [
            (thin(intel), None, no_arm),
            (fat(&[intel]), None, no_arm),
            (fat(&[intel, arm]), None, None),
            (thin(arm), no_intel, no_intel),
            (fat(&[arm]), no_intel, no_intel),
            (vec![], no_intel, no_intel),
        ] {
            std::fs::write(&server, &program).unwrap();
            for (wants, says) in [(&alone, says_alone), (&both, says_both)] {
                match (find(Some(&d), wants, "26.0"), says) {
                    (Ok(found), None) => assert_eq!(found.server(), server.canonicalize().unwrap()),
                    (Err(e), Some(says)) => assert!(e.contains(says) && e.contains("tools/workspace build"), "{e}"),
                    (found, _) => panic!("{program:x?}: {found:?}, not {says:?}"),
                }
            }
        }
        // Left from another natemu, though the renderer around it is this one's.
        std::fs::write(&server, fat(&[intel, arm])).unwrap();
        for (stale, has) in [(Some(virglrenderer.replace(' ', " 0")), "virglrenderer 0"), (Some("d3dmetal-native 0\n".into()), "virglrenderer none"), (None, "virglrenderer none")] {
            match stale {
                Some(text) => std::fs::write(&pins, text).unwrap(),
                None => std::fs::remove_file(&pins).unwrap(),
            }
            let e = find(Some(&d), &alone, "26.0").unwrap_err();
            assert!(e.contains("d3dmetal") && e.contains(has) && e.contains("build it again with tools/workspace build"), "{e}");
        }
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn the_start_line_names_the_driver_and_the_limits() {
        let describe = |driver, direct3d, macos| describe(&Renderer { folder: PathBuf::new(), driver, direct3d }, macos);
        assert!(macos().unwrap().split('.').all(|n| n.parse::<u32>().is_ok()));
        let new = describe(Some(KOSMICKRISP), None, "27.3.1");
        assert!(new.contains("KosmicKrisp (Mesa ") && new.ends_with("on macOS 27.3.1") && !new.contains("limited"), "{new}");
        assert!(describe(None, Some(Direct3d::Dxmt), "26.0").ends_with(" with DXMT for Direct3D on macOS 26.0"));
        assert!(describe(Some(KOSMICKRISP), Some(Direct3d::D3dMetal), "26.0").contains(") and D3DMetal for Direct3D on"));
        let old = describe(Some(MOLTENVK), None, "15.7.2");
        assert!(old.contains("with MoltenVK 1.") && old.contains(" on macOS 15.7.2\n") && old.contains("3D is limited"), "{old}");
    }
}
