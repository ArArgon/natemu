//! The environment variables natemu and natemu-host no longer read. A launch with one of them set refuses to start and
//! names the key that replaced it, so a shell or a parent process that still sets one never runs a different machine
//! silently. Transitional: deleted at the start of milestone M4 (test-framework clean-up spec). This table is the only
//! place the names are listed; names natemu never read (the framework's own, `NATEMU_DEVICE_MEMORY_CHILD`, the cargo
//! tests' inputs) are left alone.
use std::ffi::OsString;

/// Every removed variable with the key that replaced it (`None`: the setting was deleted).
pub const REMOVED: &[(&str, Option<&str>)] = &[
    // Settings natemu still has, as keys.
    ("NATEMU_SERIAL_STDIN", Some("serial.stdin")),
    ("NATEMU_SPECULATION_BARRIERS", Some("engine.speculation_barriers")),
    ("NATEMU_FP", Some("engine.fp")),
    ("NATEMU_COMPILE_CACHE", Some("engine.compile_cache")),
    ("NATEMU_COMPILE_CACHE_MB", Some("engine.compile_cache_mb")),
    ("NATEMU_RAM", Some("machine.ram")),
    ("NATEMU_PAGE_CURRENCY", Some("debug.translation.page_currency")),
    ("NATEMU_CHECK_REUSE", Some("debug.translation.check_reuse")),
    ("NATEMU_INLINE_GATHER", Some("debug.translation.inline_gather")),
    ("NATEMU_INLINE_STRING", Some("debug.translation.inline_string")),
    ("NATEMU_PIC", Some("debug.translation.pic")),
    ("NATEMU_PIC_TEST", Some("debug.translation.pic_test")),
    ("NATEMU_STOP_TEST", Some("debug.translation.stop_at")),
    ("NATEMU_CHECK_LINKS", Some("debug.translation.check_links")),
    ("NATEMU_CHECK_BLOCK_AT", Some("debug.translation.check_block_at")),
    ("NATEMU_MISS_FAST", Some("debug.translation.fast_miss")),
    ("NATEMU_GUARDS", Some("debug.translation.guards")),
    ("NATEMU_GUARD_FAR_TEST", Some("debug.translation.guard_far_test")),
    ("NATEMU_GUARD_STOP_TEST", Some("debug.translation.guard_stop")),
    ("NATEMU_INTERPRETER", Some("debug.translation.interpreter")),
    ("NATEMU_L1_ARENA_CAP", Some("debug.translation.l1_arena_cap")),
    ("NATEMU_FEXC_FEATURE_OFF", Some("debug.translation.hide_features")),
    ("NATEMU_FEXC_RECORD", Some("debug.translation.record_requests")),
    ("NATEMU_STORE_CODE_LIMIT", Some("debug.store.code_limit")),
    ("NATEMU_STORE_RECORD_LIMIT", Some("debug.store.record_limit")),
    ("NATEMU_STORE_L2_LIMIT", Some("debug.store.l2_limit")),
    ("NATEMU_STORE_L2_WINDOW", Some("debug.store.l2_window")),
    ("NATEMU_STORE_REGION_CAP", Some("debug.store.region_chunks")),
    ("NATEMU_REGION_CAP", Some("debug.store.region_bytes")),
    ("NATEMU_STORE_TEST", Some("debug.store.trampoline_test")),
    ("NATEMU_STORE_TEST_WATCH", Some("debug.store.trampoline_watch")),
    ("NATEMU_POOL", Some("debug.pool.enabled")),
    ("NATEMU_POOL_LOOKUP", Some("debug.pool.lookup")),
    ("NATEMU_POOL_RING_KB", Some("debug.pool.ring_kib")),
    ("NATEMU_POOL_INDEX_SLOTS", Some("debug.pool.index_slots")),
    ("NATEMU_PCID_SLOTS", Some("debug.pcid.slots")),
    ("NATEMU_PCID_CHECK", Some("debug.pcid.check")),
    ("NATEMU_PCID_LIST_MAX", Some("debug.pcid.list_max")),
    ("NATEMU_PCID_SUBPOOL", Some("debug.pcid.subpool_pages")),
    ("NATEMU_LOW_CR3", Some("debug.pcid.low_cr3")),
    ("NATEMU_WRITABLE_ON_READ", Some("debug.memory.writable_on_read")),
    ("NATEMU_FAULT_AROUND", Some("debug.memory.fault_around")),
    ("NATEMU_RAM_IPA", Some("debug.memory.ram_ipa")),
    ("NATEMU_PERF_LOG", Some("debug.run.perf_log")),
    ("NATEMU_FP_TRAP_COUNTS", Some("debug.run.counters")),
    // Deleted settings.
    ("NATEMU_FP_TRAPS", None),
    ("NATEMU_HALT_POLL_US", None),
    ("NATEMU_ANSWER_CACHE_MB", None),
    ("NATEMU_PAGE_GEN_SEED", None),
    ("NATEMU_IO_SPIN_MAX_US", None),
    ("NATEMU_IO_SPIN_US", None),
    ("NATEMU_BLK_HOLD", None),
    ("NATEMU_BLK_QUEUES", None),
    ("NATEMU_PLACE", None),
    ("NATEMU_EXIT_LOG", None),
    ("NATEMU_PCID_STUDY_PTI", None),
];

/// Why `name` is refused (`None`: not a removed variable).
fn refusal(name: &str) -> Option<String> {
    let (_, key) = REMOVED.iter().find(|(n, _)| *n == name)?;
    Some(match key {
        Some(key) => {
            let (table, field) = key.rsplit_once('.').unwrap();
            format!("{name} is no longer read: use --set {key}=... or [{table}] {field} in the launch file")
        }
        None => format!("{name} is no longer read: the setting was removed"),
    })
}

/// Refuses a launch whose environment (`std::env::vars_os()`) sets a removed variable: one line per name set.
pub fn refuse_removed(vars: impl Iterator<Item = (OsString, OsString)>) -> Result<(), String> {
    let mut lines: Vec<String> = vars.filter_map(|(name, _)| refusal(name.to_str()?)).collect();
    lines.sort();
    if lines.is_empty() { Ok(()) } else { Err(lines.join("\n")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(names: &[&str]) -> impl Iterator<Item = (OsString, OsString)> {
        names.iter().map(|n| (OsString::from(n), OsString::from("1"))).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn refuses_every_removed_variable() {
        assert_eq!(REMOVED.len(), 56);
        for (name, key) in REMOVED {
            let e = refuse_removed(vars(&[name])).unwrap_err();
            assert!(e.starts_with(&format!("{name} is no longer read")), "{e}");
            match key {
                Some(key) => {
                    assert!(e.contains(&format!("--set {key}=")), "{e}");
                    // Each key is a key of the launch format.
                    if let Some(debug) = key.strip_prefix("debug.") {
                        assert!(crate::debug::KEYS.iter().any(|k| format!("{}.{}", k.group, k.name) == debug), "{key}");
                    } else {
                        assert!(crate::config::KEYS.contains(key), "{key}");
                    }
                }
                None => assert!(e.ends_with("the setting was removed"), "{e}"),
            }
        }
        assert_eq!(
            refuse_removed(vars(&["NATEMU_PCID_SLOTS"])).unwrap_err(),
            "NATEMU_PCID_SLOTS is no longer read: use --set debug.pcid.slots=... or [debug.pcid] slots in the launch file"
        );
        // Names natemu never read, and its own child's marker, pass.
        refuse_removed(vars(&["NATEMU_RAW_ROOT", "NATEMU_DEVICE_MEMORY_CHILD", "NATEMU_REPLAY", "NATEMU_ANSWERS", "PATH"]))
            .unwrap();
        // One line per name set.
        assert_eq!(refuse_removed(vars(&["NATEMU_FP", "NATEMU_RAM", "HOME"])).unwrap_err().lines().count(), 2);
    }
}
