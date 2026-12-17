//! Host hardware identity probe (macOS / Apple Silicon): reads CPU brand string, machine model, P-core cache sizes
//! (`sysctlbyname`) and P-core frequency table (`IOKit` `AppleARMIODevice`/`pmgr` `voltage-states5-sram`, no subprocess).
//! Cached once per process in [`host_info`]; any unavailable field stays `None` so callers fall back cleanly to the static
//! CPU/SMBIOS profile.
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::OnceLock;

/// Bus (reference) clock frequency in MHz reported in CPUID leaf `0x16` ECX alongside host P-core MHz.
pub const BUS_MHZ: u32 = 100;
const BRAND_SUFFIX: &str = " (natemu)";
const MAX_BRAND_BYTES: usize = 47; // 48-byte CPUID brand buffer with guaranteed trailing NUL.

/// Host CPU and machine identity probed once at startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostInfo {
    /// Raw host CPU brand string (e.g. `"Apple M2 Max"`).
    pub raw_brand: Option<String>,
    /// Guest-facing brand string (e.g. `"Apple M2 Max (natemu)"`), printable ASCII, <= 47 bytes.
    pub brand: Option<String>,
    /// Host machine model identifier (`hw.model`, e.g. `"Mac14,5"`).
    pub model: Option<String>,
    /// Minimum P-core frequency in MHz from `pmgr` `voltage-states5-sram`.
    pub min_mhz: Option<u32>,
    /// Maximum P-core frequency in MHz from `pmgr` `voltage-states5-sram`.
    pub max_mhz: Option<u32>,
    /// P-core L1 data cache size in KiB.
    pub l1d_kib: Option<u32>,
    /// P-core L1 instruction cache size in KiB.
    pub l1i_kib: Option<u32>,
    /// P-core cluster L2 unified cache size in KiB.
    pub l2_kib: Option<u32>,
}

impl HostInfo {
    /// `(l1d_kib, l1i_kib, l2_kib)` when all three P-core cache sizes were probed.
    pub fn caches(&self) -> Option<(u32, u32, u32)> {
        Some((self.l1d_kib?, self.l1i_kib?, self.l2_kib?))
    }

    /// Encodes the probed host overrides into the EL1 resident's [`natemu_abi::cpu::HostCpu`] record.
    pub fn to_abi(&self) -> natemu_abi::cpu::HostCpu {
        let mut out = natemu_abi::cpu::HostCpu::NONE;
        if let Some(brand) = &self.brand {
            let bytes = brand.as_bytes();
            let n = bytes.len().min(MAX_BRAND_BYTES);
            out.brand[..n].copy_from_slice(&bytes[..n]);
        }
        if let Some(max_mhz) = self.max_mhz.filter(|&m| m > 0) {
            out.base_mhz = max_mhz;
            out.max_mhz = max_mhz;
            out.bus_mhz = BUS_MHZ;
        }
        if let Some((l1d, l1i, l2)) = self.caches() {
            out.l1d_kib = l1d;
            out.l1i_kib = l1i;
            out.l2_kib = l2;
            out.l3_kib = 0;
        }
        out
    }
}

/// Formats a raw host CPU brand string as `"<brand> (natemu)"`, keeping printable ASCII and cleanly truncating to at
/// most 47 bytes so it fits CPUID `0x80000002..=0x80000004` with a trailing NUL byte.
pub fn format_brand(raw: &str) -> Option<String> {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    let max_prefix = MAX_BRAND_BYTES - BRAND_SUFFIX.len();
    let prefix = if trimmed.len() <= max_prefix {
        trimmed
    } else {
        trimmed[..max_prefix].trim_end()
    };
    if prefix.is_empty() {
        return None;
    }
    Some(format!("{prefix}{BRAND_SUFFIX}"))
}

/// Parses Apple Silicon `pmgr` `voltage-states5-sram` raw bytes (`(freq: u32, mv: u32)` little-endian pairs) into
/// `(min_mhz, max_mhz)`.
///
/// On M1/M2/M3 the frequency entries are stored in Hz (`702_000_000..=3_504_000_000`); on M4+ they are stored in kHz
/// (`912_000..=4_464_000`). Any entry above `100_000_000` is normalized from Hz, otherwise from kHz.
pub fn parse_voltage_states(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut min_mhz = u32::MAX;
    let mut max_mhz = 0u32;
    for chunk in bytes.chunks_exact(8) {
        let raw = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if raw == 0 {
            continue;
        }
        let mhz = if raw > 100_000_000 {
            raw / 1_000_000
        } else {
            raw / 1_000
        };
        if mhz > 0 {
            min_mhz = min_mhz.min(mhz);
            max_mhz = max_mhz.max(mhz);
        }
    }
    (max_mhz > 0 && min_mhz <= max_mhz).then_some((min_mhz, max_mhz))
}

/// Cached host hardware probe for the current process.
pub fn host_info() -> &'static HostInfo {
    static INFO: OnceLock<HostInfo> = OnceLock::new();
    INFO.get_or_init(probe)
}

#[cfg(target_os = "macos")]
fn probe() -> HostInfo {
    let raw_brand = sysctl_string(c"machdep.cpu.brand_string");
    let brand = raw_brand.as_deref().and_then(format_brand);
    let model = sysctl_string(c"hw.model").and_then(|m| {
        let clean: String = m
            .chars()
            .filter(|c| c.is_ascii() && !c.is_ascii_control())
            .collect();
        let trimmed = clean.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });
    let freq = probe_pmgr_freq();
    let l1d_kib = sysctl_kib(c"hw.perflevel0.l1dcachesize").or_else(|| sysctl_kib(c"hw.l1dcachesize"));
    let l1i_kib = sysctl_kib(c"hw.perflevel0.l1icachesize").or_else(|| sysctl_kib(c"hw.l1icachesize"));
    let l2_kib = sysctl_kib(c"hw.perflevel0.l2cachesize").or_else(|| sysctl_kib(c"hw.l2cachesize"));
    HostInfo {
        raw_brand,
        brand,
        model,
        min_mhz: freq.map(|(min, _)| min),
        max_mhz: freq.map(|(_, max)| max),
        l1d_kib,
        l1i_kib,
        l2_kib,
    }
}

#[cfg(not(target_os = "macos"))]
fn probe() -> HostInfo {
    HostInfo::default()
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &CStr) -> Option<String> {
    let mut len: usize = 0;
    // SAFETY: `name` is NUL-terminated; querying the required buffer length with a null output pointer.
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr(), ptr::null_mut(), &mut len, ptr::null_mut(), 0)
    };
    if rc != 0 || len == 0 || len > 1024 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has `len` writable bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let s = String::from_utf8(buf).ok()?;
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated; `buf` holds 8 writable bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    match len {
        8 => Some(u64::from_ne_bytes(buf)),
        4 => Some(u64::from(u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]))),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn sysctl_kib(name: &CStr) -> Option<u32> {
    let bytes = sysctl_u64(name)?;
    let kib = bytes / 1024;
    (kib > 0 && kib <= u32::MAX as u64).then_some(kib as u32)
}

#[cfg(target_os = "macos")]
fn probe_pmgr_freq() -> Option<(u32, u32)> {
    const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingServices(
            main_port: u32,
            matching: *mut c_void,
            existing: *mut u32,
        ) -> i32;
        fn IOIteratorNext(iterator: u32) -> u32;
        fn IORegistryEntryGetName(entry: u32, name: *mut c_char) -> i32;
        fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
        fn IOObjectRelease(object: u32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(the_data: *const c_void) -> isize;
        fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
        fn CFRelease(cf: *const c_void);
    }

    // SAFETY: Direct read-only IOKit/CoreFoundation FFI; every retained object (`iter`, `key`, `entry`, `prop`)
    // is released before returning. `IOServiceGetMatchingServices` consumes one reference to `matching`.
    unsafe {
        let matching = IOServiceMatching(c"AppleARMIODevice".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: u32 = 0;
        let kr = IOServiceGetMatchingServices(K_IO_MAIN_PORT_DEFAULT, matching, &mut iter);
        if kr != 0 || iter == 0 {
            return None;
        }
        let key = CFStringCreateWithCString(
            ptr::null(),
            c"voltage-states5-sram".as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if key.is_null() {
            IOObjectRelease(iter);
            return None;
        }
        let data_type_id = CFDataGetTypeID();
        let mut result = None;
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            let mut name_buf = [0 as c_char; 128];
            if IORegistryEntryGetName(entry, name_buf.as_mut_ptr()) == 0 {
                name_buf[127] = 0;
                if CStr::from_ptr(name_buf.as_ptr()) == c"pmgr" {
                    let prop = IORegistryEntryCreateCFProperty(entry, key, ptr::null(), 0);
                    if !prop.is_null() {
                        if CFGetTypeID(prop) == data_type_id {
                            let len = CFDataGetLength(prop);
                            let ptr = CFDataGetBytePtr(prop);
                            if len > 0 && !ptr.is_null() {
                                let bytes = std::slice::from_raw_parts(ptr, len as usize);
                                result = parse_voltage_states(bytes);
                            }
                        }
                        CFRelease(prop);
                    }
                }
            }
            IOObjectRelease(entry);
            if result.is_some() {
                break;
            }
        }
        CFRelease(key);
        IOObjectRelease(iter);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_brand_appends_suffix_and_truncates_cleanly() {
        assert_eq!(format_brand("Apple M2 Max").as_deref(), Some("Apple M2 Max (natemu)"));
        assert_eq!(format_brand("  Apple M4  ").as_deref(), Some("Apple M4 (natemu)"));
        assert_eq!(format_brand(""), None);
        assert_eq!(format_brand("   \n\t "), None);
        // Long string gets truncated cleanly to <= 47 bytes including " (natemu)".
        let long = "Very Long Imaginary Processor Name Version 9999 Ultra Max";
        let formatted = format_brand(long).unwrap();
        assert!(formatted.len() <= MAX_BRAND_BYTES, "len {}", formatted.len());
        assert!(formatted.ends_with(BRAND_SUFFIX), "{formatted}");
        assert!(!formatted.contains('\0'));
    }

    #[test]
    fn parse_voltage_states_handles_hz_and_khz() {
        // M1/M2/M3: Hz pairs (702 MHz .. 3504 MHz).
        let mut hz = Vec::new();
        for (f, mv) in [(702_000_000u32, 790u32), (2_400_000_000, 915), (3_504_000_000, 1153)] {
            hz.extend_from_slice(&f.to_le_bytes());
            hz.extend_from_slice(&mv.to_le_bytes());
        }
        assert_eq!(parse_voltage_states(&hz), Some((702, 3504)));

        // M4+: kHz pairs (912 MHz .. 4464 MHz), with a leading 0 entry skipped.
        let mut khz = Vec::new();
        for (f, mv) in [(0u32, 0u32), (912_000, 700), (2_500_000, 850), (4_464_000, 1100)] {
            khz.extend_from_slice(&f.to_le_bytes());
            khz.extend_from_slice(&mv.to_le_bytes());
        }
        assert_eq!(parse_voltage_states(&khz), Some((912, 4464)));

        // Empty / all zeros / truncated < 8 bytes -> None.
        assert_eq!(parse_voltage_states(&[]), None);
        assert_eq!(parse_voltage_states(&[0; 16]), None);
        assert_eq!(parse_voltage_states(&[1, 2, 3]), None);
    }

    #[test]
    fn to_abi_packs_brand_freq_and_caches() {
        let info = HostInfo {
            raw_brand: Some("Apple M4".into()),
            brand: format_brand("Apple M4"),
            model: Some("Mac16,10".into()),
            min_mhz: Some(912),
            max_mhz: Some(4464),
            l1d_kib: Some(128),
            l1i_kib: Some(192),
            l2_kib: Some(16384),
        };
        let abi = info.to_abi();
        assert!(abi.has_brand() && abi.has_freq() && abi.has_caches());
        let nul = abi.brand.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&abi.brand[..nul], b"Apple M4 (natemu)");
        assert_eq!((abi.base_mhz, abi.max_mhz, abi.bus_mhz), (4464, 4464, 100));
        assert_eq!((abi.l1d_kib, abi.l1i_kib, abi.l2_kib, abi.l3_kib), (128, 192, 16384, 0));
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn macos_apple_silicon_probe_returns_plausible_values() {
        let info = host_info();
        let brand = info.brand.as_deref().expect("brand");
        assert!(brand.ends_with(" (natemu)"), "{brand}");
        assert!(brand.len() <= MAX_BRAND_BYTES);
        assert!(info.model.as_deref().is_some_and(|m| !m.is_empty()));
        let (min, max) = (info.min_mhz.expect("min_mhz"), info.max_mhz.expect("max_mhz"));
        assert!((400..=10_000).contains(&min) && (min..=10_000).contains(&max), "{min}..={max}");
        let (l1d, l1i, l2) = info.caches().expect("caches");
        assert!(l1d >= 32 && l1i >= 32 && l2 >= 512, "caches: {l1d}/{l1i}/{l2} KiB");
    }
}
