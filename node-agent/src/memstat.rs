//! Process-memory instrumentation and teardown trimming (#419, #1788).
//!
//! [`rss_kib`] samples `/proc/self/statm` at each session boundary; [`maybe_trim`] runs
//! `malloc_trim(0)` at each session teardown by default (#1788) so glibc returns freed
//! arena pages to the system instead of letting RSS climb across sessions
//! (`QUASAR_MALLOC_TRIM=0` disables it). `MALLOC_ARENA_MAX` is the companion env-only
//! knob, wired as a compose passthrough; [`allocator_env_summary`] logs which arm a run
//! was captured under.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use tracing::{debug, info, warn};

/// Resident set size in KiB. `None` when `/proc` is unreadable; callers must treat that as
/// "no sample" and log nothing rather than fail. Page size comes from
/// `sysconf(_SC_PAGESIZE)` — a hardcoded 4096 mis-scales on a 16K-page kernel.
pub fn rss_kib() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(resident_pages.saturating_mul(page_size_bytes()) / 1024)
}

fn page_size_bytes() -> u64 {
    static PAGE: OnceLock<u64> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf` is a pure query with no pointer arguments.
        let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if sz > 0 {
            sz as u64
        } else {
            4096
        }
    })
}

// Declared locally: `libc`'s binding is target/version-gated, and the `cfg` keeps musl and
// non-Linux builds compiling. Plain `//` because rustdoc rejects a doc comment on an
// extern block and the crate builds under `clippy -D warnings`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
extern "C" {
    fn malloc_trim(pad: libc::size_t) -> libc::c_int;
}

/// Parse `QUASAR_MALLOC_TRIM` (case-insensitive, trimmed). Defaults ON (#1788): unset or
/// empty (recovery recipes pass `""`) enables trimming; `0`/`false`/`no`/`off` disables
/// it; `1`/`true`/`yes`/`on` enables it; any other value warns once and keeps the default.
fn parse_trim_enabled(raw: Option<&str>) -> bool {
    let Some(v) = raw.map(str::trim) else {
        return true;
    };
    match v.to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => {
            warn!(
                target: "quasar.mem",
                token = "knob-invalid-malloc-trim",
                "QUASAR_MALLOC_TRIM='{v}' is not a recognised value (expected one of \
                 1/true/yes/on/0/false/no/off) — ignoring it and leaving malloc_trim enabled"
            );
            true
        }
    }
}

/// `QUASAR_MALLOC_TRIM`, read once: the teardown path must not touch the environment per
/// session. Defaults ON (#1788).
fn trim_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| parse_trim_enabled(std::env::var("QUASAR_MALLOC_TRIM").ok().as_deref()))
}

/// `malloc_trim(0)` if `QUASAR_MALLOC_TRIM` is on (the default, #1788) →
/// `(freed_anything, rss_kib_after)`; `None` when disabled so the caller skips logging.
/// `malloc_trim` never invalidates a live allocation but takes every arena lock, so call
/// it once per session teardown, never on a hot path.
pub fn maybe_trim() -> Option<(bool, Option<u64>)> {
    if !trim_enabled() {
        return None;
    }
    Some((trim(), rss_kib()))
}

/// `malloc_trim(0)` unconditionally → whether anything was released (always `false` off
/// glibc). Same cost rule as [`maybe_trim`].
pub fn trim() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: no arguments to validate; malloc_trim is thread-safe.
        unsafe { malloc_trim(0) != 0 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

/// Allocator-relevant environment, logged once at startup so a soak artifact records which
/// A/B arm it was captured under.
pub fn allocator_env_summary() -> String {
    let get = |k: &str| std::env::var(k).unwrap_or_else(|_| "<unset>".to_string());
    format!(
        "MALLOC_ARENA_MAX={} MALLOC_TRIM_THRESHOLD_={} MALLOC_MMAP_THRESHOLD_={} QUASAR_MALLOC_TRIM={} (trim {})",
        get("MALLOC_ARENA_MAX"),
        get("MALLOC_TRIM_THRESHOLD_"),
        get("MALLOC_MMAP_THRESHOLD_"),
        get("QUASAR_MALLOC_TRIM"),
        if trim_enabled() { "on" } else { "off" },
    )
}

/// Idempotent: safe to call from more than one entry point.
pub fn log_startup() {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    info!(
        target: "quasar.mem",
        "allocator env: {} | rss_kib={:?}",
        allocator_env_summary(),
        rss_kib()
    );
}

/// Sample RSS at a session boundary; `phase` is `"start"` or `"stop"`. INFO under the
/// `quasar.mem` target so a soak greps one token for the whole series.
pub fn log_session_boundary(phase: &str, session_id: &str) {
    let Some(rss) = rss_kib() else {
        return;
    };
    info!(
        target: "quasar.mem",
        "session {session_id}: {phase} rss_kib={rss}"
    );
}

/// Logs both sides of the trim so the reclaimable fraction of a cycle's growth is
/// attributable from the log alone.
pub fn on_session_teardown(session_id: &str) {
    let before = rss_kib();
    match maybe_trim() {
        Some((released, after)) => {
            info!(
                target: "quasar.mem",
                "session {session_id}: stop rss_kib={before:?} -> malloc_trim(released={released}) \
                 rss_kib={after:?}"
            );
        }
        None => {
            if let Some(before) = before {
                info!(target: "quasar.mem", "session {session_id}: stop rss_kib={before}");
            }
        }
    }
    debug!(target: "quasar.mem", "allocator env: {}", allocator_env_summary());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_is_plausible_on_linux() {
        match rss_kib() {
            // Catches a unit mix-up (pages vs bytes vs KiB).
            Some(kib) => assert!(kib > 0 && kib < 1_000_000_000, "implausible rss {kib} KiB"),
            // Non-Linux / no /proc must return None, not panic.
            None => assert!(!cfg!(target_os = "linux") || !std::path::Path::new("/proc").exists()),
        }
    }

    #[test]
    fn parse_trim_enabled_table() {
        let cases: &[(&str, Option<&str>, bool)] = &[
            ("unset", None, true),
            ("empty", Some(""), true),
            ("whitespace", Some("   "), true),
            ("1", Some("1"), true),
            ("true", Some("true"), true),
            ("yes", Some("yes"), true),
            ("on", Some("on"), true),
            ("0", Some("0"), false),
            ("false", Some("false"), false),
            ("no", Some("no"), false),
            ("off", Some("off"), false),
            ("mixed on: TRUE", Some("TRUE"), true),
            ("mixed on: True", Some("True"), true),
            ("mixed on: YES", Some("YES"), true),
            ("mixed on: Yes", Some("Yes"), true),
            ("mixed on: ON", Some("ON"), true),
            ("mixed on: On", Some("On"), true),
            ("mixed off: FALSE", Some("FALSE"), false),
            ("mixed off: False", Some("False"), false),
            ("mixed off: NO", Some("NO"), false),
            ("mixed off: No", Some("No"), false),
            ("mixed off: OFF", Some("OFF"), false),
            ("mixed off: Off", Some("Off"), false),
            ("trimmed on", Some(" yes "), true),
            ("trimmed off", Some(" 0 "), false),
            ("garbage: maybe", Some("maybe"), true),
            ("garbage: 2", Some("2"), true),
            ("garbage: disabled", Some("disabled"), true),
        ];
        for &(label, raw, want) in cases {
            assert_eq!(
                parse_trim_enabled(raw),
                want,
                "QUASAR_MALLOC_TRIM case {label} ({raw:?})"
            );
        }
    }

    #[test]
    fn env_summary_names_every_knob() {
        let s = allocator_env_summary();
        for k in [
            "MALLOC_ARENA_MAX",
            "MALLOC_TRIM_THRESHOLD_",
            "MALLOC_MMAP_THRESHOLD_",
            "QUASAR_MALLOC_TRIM",
        ] {
            assert!(s.contains(k), "summary missing {k}: {s}");
        }
    }
}
