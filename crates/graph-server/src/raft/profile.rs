//! Opt-in timing of the Raft log append path (issue #319).
//!
//! With `MG_PROFILE_RAFT=1` in the environment of `serve`, every
//! [`super::log_store::RedbLogStore`] append adds the time spent encoding and
//! inserting its entries, and the time spent in the redb commit (page writes and the fsync),
//! to two process-wide counters, exported on `/metrics` as
//! `mg_raft_append_encode_seconds_total` and
//! `mg_raft_append_commit_seconds_total`. Off (the default) the environment
//! is read once into a static, nothing is timed and neither family is
//! exported, so the metric contract (`observe::METRIC_NAMES`, the OTLP
//! mapping, the golden file) is unchanged: these are diagnostics, not part
//! of it. The state-machine apply time is `mg_apply_duration_seconds`;
//! issue #406 adds its split for `IndexChunk` entries (decode, prepare,
//! store commit) as `mg_apply_{decode,prepare,commit}_seconds_total` and
//! `mg_apply_index_chunks_total`, under the same switch.
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// The environment variable that turns profiling on (`1`).
pub const ENV: &str = "MG_PROFILE_RAFT";

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
static ENCODE_NANOS: AtomicU64 = AtomicU64::new(0);
static COMMIT_NANOS: AtomicU64 = AtomicU64::new(0);
static APPENDS: AtomicU64 = AtomicU64::new(0);
// Issue #406: where an IndexChunk apply spends its time.
static APPLY_DECODE_NANOS: AtomicU64 = AtomicU64::new(0);
static APPLY_PREPARE_NANOS: AtomicU64 = AtomicU64::new(0);
static APPLY_COMMIT_NANOS: AtomicU64 = AtomicU64::new(0);
static APPLY_CHUNKS: AtomicU64 = AtomicU64::new(0);

/// Issue #406: adds one IndexChunk apply's decode (log command bytes to a
/// message), prepare (parse, tokenize and encode every file) and commit
/// (the marked store write, its fsync included) times.
pub fn record_apply(
    decode: std::time::Duration,
    prepare: std::time::Duration,
    commit: std::time::Duration,
) {
    APPLY_DECODE_NANOS.fetch_add(nanos(decode), Ordering::Relaxed);
    APPLY_PREPARE_NANOS.fetch_add(nanos(prepare), Ordering::Relaxed);
    APPLY_COMMIT_NANOS.fetch_add(nanos(commit), Ordering::Relaxed);
    APPLY_CHUNKS.fetch_add(1, Ordering::Relaxed);
}

/// Whether profiling is on: the environment, read once.
#[inline]
pub fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var(ENV).is_ok_and(|v| v == "1");
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// Tests: force profiling on or off for this process.
#[doc(hidden)]
pub fn force(on: bool) {
    STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// Adds one append's encode+insert and commit times.
pub fn record_append(encode: std::time::Duration, commit: std::time::Duration) {
    ENCODE_NANOS.fetch_add(nanos(encode), Ordering::Relaxed);
    COMMIT_NANOS.fetch_add(nanos(commit), Ordering::Relaxed);
    APPENDS.fetch_add(1, Ordering::Relaxed);
}

fn nanos(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The totals so far: (encode seconds, commit seconds, appends).
pub fn totals() -> (f64, f64, u64) {
    (
        ENCODE_NANOS.load(Ordering::Relaxed) as f64 / 1e9,
        COMMIT_NANOS.load(Ordering::Relaxed) as f64 / 1e9,
        APPENDS.load(Ordering::Relaxed),
    )
}

/// Appends the profiling families to a `/metrics` document, when on.
pub fn render_into(out: &mut String) {
    if !enabled() {
        return;
    }
    let (encode, commit, appends) = totals();
    let secs = |a: &AtomicU64| format!("{}", a.load(Ordering::Relaxed) as f64 / 1e9);
    for (name, help, v) in [
        (
            "mg_apply_decode_seconds_total",
            "Seconds spent decoding IndexChunk log commands in apply (MG_PROFILE_RAFT=1).",
            secs(&APPLY_DECODE_NANOS),
        ),
        (
            "mg_apply_prepare_seconds_total",
            "Seconds spent preparing (parsing) IndexChunk files in apply (MG_PROFILE_RAFT=1).",
            secs(&APPLY_PREPARE_NANOS),
        ),
        (
            "mg_apply_commit_seconds_total",
            "Seconds spent in the marked store write of IndexChunk applies (MG_PROFILE_RAFT=1).",
            secs(&APPLY_COMMIT_NANOS),
        ),
        (
            "mg_apply_index_chunks_total",
            "IndexChunk applies timed (MG_PROFILE_RAFT=1).",
            APPLY_CHUNKS.load(Ordering::Relaxed).to_string(),
        ),
        (
            "mg_raft_append_encode_seconds_total",
            "Seconds spent encoding and inserting Raft log entries (MG_PROFILE_RAFT=1).",
            format!("{encode}"),
        ),
        (
            "mg_raft_append_commit_seconds_total",
            "Seconds spent in the Raft log commit, including the fsync (MG_PROFILE_RAFT=1).",
            format!("{commit}"),
        ),
        (
            "mg_raft_appends_total",
            "Raft log appends timed (MG_PROFILE_RAFT=1).",
            appends.to_string(),
        ),
    ] {
        let _ = writeln!(
            out,
            "# HELP {name} {help}\n# TYPE {name} counter\n{name} {v}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Flips the process-wide flag: no other lib test may assert on these
    // families' presence in /metrics (tests/profile_raft.rs is its own binary).
    #[test]
    fn families_are_absent_when_off_and_present_when_on() {
        force(false);
        let mut off = String::new();
        render_into(&mut off);
        assert!(off.is_empty(), "{off}");
        force(true);
        let before = totals();
        record_append(
            std::time::Duration::from_millis(3),
            std::time::Duration::from_millis(5),
        );
        let after = totals();
        assert!(after.0 >= before.0 + 0.003 && after.1 >= before.1 + 0.005);
        assert!(after.2 > before.2);
        let mut on = String::new();
        render_into(&mut on);
        for name in [
            "mg_raft_append_encode_seconds_total",
            "mg_raft_append_commit_seconds_total",
            "mg_raft_appends_total",
        ] {
            assert!(on.contains(&format!("# TYPE {name} counter")), "{on}");
        }
        force(false);
    }
}
