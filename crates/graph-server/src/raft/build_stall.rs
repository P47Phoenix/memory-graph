//! Stall detection for a running snapshot build (issue #339).
//!
//! A build that hangs (an NFS stall, a lock it waits on) used to keep
//! logging its progress at info level with the same counts forever. The
//! build's progress (issue #337) records when its counts last changed
//! ([`BuildProgress::last_change`](super::snapshot_dir::BuildProgress));
//! [`StallDetector`] turns that into one warning per stall and one line
//! when the build moves again, and [`stalled_for`] is what `cluster status`
//! shows.
//!
//! Pure functions of the instants they are given, so the tests drive them
//! with `Instant + Duration` instead of a clock.

use std::time::{Duration, Instant};

/// `serve --snapshot-stall-warn` default: a build whose counts have not
/// moved for this long is reported stalled.
pub const DEFAULT_SNAPSHOT_STALL_WARN: Duration = Duration::from_secs(10 * 60);

/// How long a build has been stalled at `now`: `Some` once its counts have
/// not changed since `last_change` for at least `threshold`; `None` while it
/// moves, and always with a zero `threshold` (detection off).
pub fn stalled_for(last_change: Instant, now: Instant, threshold: Duration) -> Option<Duration> {
    if threshold.is_zero() {
        return None;
    }
    let flat = now.saturating_duration_since(last_change);
    (flat >= threshold).then_some(flat)
}

/// What [`StallDetector::observe`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallEvent {
    /// The build has made no progress for `stalled_for` (reported once per
    /// stall).
    Stalled { stalled_for: Duration },
    /// A build reported stalled moved again after `stalled_for` without
    /// progress.
    Resumed { stalled_for: Duration },
}

/// One build's stall state, fed by the progress thread on every tick.
#[derive(Debug, Clone)]
pub struct StallDetector {
    threshold: Duration,
    /// The `last_change` seen when the stall was reported (`None`: not
    /// stalled, or not reported yet).
    warned_at: Option<Instant>,
}

impl StallDetector {
    /// A detector warning after `threshold` without progress (zero: never).
    pub fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            warned_at: None,
        }
    }

    /// The build's counts last changed at `last_change`; it is now `now`.
    /// Answers [`StallEvent::Stalled`] the first time the build has been
    /// flat for the threshold, nothing while it stays flat, and
    /// [`StallEvent::Resumed`] once `last_change` moves past the stall.
    pub fn observe(&mut self, last_change: Instant, now: Instant) -> Option<StallEvent> {
        if let Some(at) = self.warned_at {
            if last_change != at {
                self.warned_at = None;
                return Some(StallEvent::Resumed {
                    stalled_for: last_change.saturating_duration_since(at),
                });
            }
            return None;
        }
        let stalled_for = stalled_for(last_change, now, self.threshold)?;
        self.warned_at = Some(last_change);
        Some(StallEvent::Stalled { stalled_for })
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot_dir::BuildProgress;
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn a_build_that_keeps_moving_never_warns() {
        let t0 = Instant::now();
        let mut d = StallDetector::new(10 * S);
        for i in 0..100u32 {
            // Progress every 5 s, checked every second.
            let now = t0 + i * S;
            let last = t0 + (i / 5) * 5 * S;
            assert_eq!(d.observe(last, now), None, "tick {i}");
        }
    }

    #[test]
    fn a_flat_build_warns_once_then_resumes_once() {
        let t0 = Instant::now();
        let mut d = StallDetector::new(10 * S);
        assert_eq!(d.observe(t0, t0 + 9 * S), None);
        assert_eq!(
            d.observe(t0, t0 + 10 * S),
            Some(StallEvent::Stalled {
                stalled_for: 10 * S
            })
        );
        // Still flat: no second warning, however long.
        for i in 11..1000u32 {
            assert_eq!(d.observe(t0, t0 + i * S), None, "tick {i}");
        }
        // It moved (its counts changed at t0 + 1000 s).
        assert_eq!(
            d.observe(t0 + 1000 * S, t0 + 1001 * S),
            Some(StallEvent::Resumed {
                stalled_for: 1000 * S
            })
        );
        assert_eq!(d.observe(t0 + 1000 * S, t0 + 1002 * S), None);
        // A second stall warns again, once.
        assert_eq!(
            d.observe(t0 + 1000 * S, t0 + 1010 * S),
            Some(StallEvent::Stalled {
                stalled_for: 10 * S
            })
        );
        assert_eq!(d.observe(t0 + 1000 * S, t0 + 1020 * S), None);
    }

    #[test]
    fn a_zero_threshold_turns_detection_off() {
        let t0 = Instant::now();
        let mut d = StallDetector::new(Duration::ZERO);
        for i in 0..100u32 {
            assert_eq!(d.observe(t0, t0 + i * 60 * S), None);
        }
        assert_eq!(stalled_for(t0, t0 + 3600 * S, Duration::ZERO), None);
    }

    fn progress(rows: (u64, u64), tables: (u32, u32), bytes: u64) -> BuildProgress {
        let t0 = Instant::now();
        BuildProgress {
            export: graph_store::ExportProgress {
                bytes_written: bytes,
                rows_written: rows.0,
                rows_total: rows.1,
                tables_done: tables.0,
                tables_total: tables.1,
                table: "t".into(),
            },
            // Three times the copied bytes: free pages and page overhead.
            store_bytes: 3 * bytes.max(1),
            started: t0,
            last_change: t0,
            phase: super::super::snapshot_dir::PHASE_COPY,
        }
    }

    /// Issue #339: the percentage is rows copied of the rows to copy, so a
    /// finished copy is at 100 whatever the store file's free pages (it was
    /// bytes against the file's size, ending near 32%).
    #[test]
    fn approx_percent_is_rows_done_and_reaches_100() {
        assert_eq!(
            progress((0, 0), (0, 0), 0).approx_percent(),
            0,
            "nothing reported"
        );
        assert_eq!(progress((0, 1000), (0, 15), 0).approx_percent(), 0);
        assert_eq!(progress((250, 1000), (3, 15), 1 << 20).approx_percent(), 25);
        assert_eq!(
            progress((999, 1000), (14, 15), 1 << 30).approx_percent(),
            99
        );
        assert_eq!(
            progress((1000, 1000), (15, 15), 1 << 30).approx_percent(),
            100
        );
        // Clamped, and an empty store is done once its tables are.
        assert_eq!(progress((1001, 1000), (15, 15), 1).approx_percent(), 100);
        assert_eq!(progress((0, 0), (2, 15), 0).approx_percent(), 0);
        assert_eq!(progress((0, 0), (15, 15), 0).approx_percent(), 100);
    }

    /// A report with the same bytes, rows and tables is not progress (the
    /// stall clock keeps running); any of them changing is.
    #[test]
    fn only_changed_counts_are_progress() {
        let p = progress((10, 100), (1, 15), 500);
        assert!(!p.moved_from(&p.export.clone()));
        let mut same_but_table = p.export.clone();
        same_but_table.table = "other".into();
        assert!(!p.moved_from(&same_but_table));
        let bumps: [fn(&mut graph_store::ExportProgress); 3] = [
            |e| e.bytes_written += 1,
            |e| e.rows_written += 1,
            |e| e.tables_done += 1,
        ];
        for f in bumps {
            let mut e = p.export.clone();
            f(&mut e);
            assert!(p.moved_from(&e), "{e:?}");
        }
    }

    /// The export callback's rule: a report with unchanged counts keeps the
    /// previous `last_change` (so the stall clock keeps running); changed
    /// counts, or the first report, take the report's instant.
    #[test]
    fn a_report_with_unchanged_counts_keeps_last_change() {
        let prev = progress((10, 100), (1, 15), 500);
        let t0 = prev.last_change;
        let later = t0 + 30 * S;
        let mut same = prev.export.clone();
        same.table = "other".into();
        assert_eq!(
            BuildProgress::next_last_change(Some(&prev), &same, later),
            t0
        );
        let mut moved = prev.export.clone();
        moved.rows_written += 1;
        assert_eq!(
            BuildProgress::next_last_change(Some(&prev), &moved, later),
            later
        );
        assert_eq!(BuildProgress::next_last_change(None, &same, later), later);
    }

    #[test]
    fn stalled_for_counts_from_the_last_change() {
        let t0 = Instant::now();
        assert_eq!(stalled_for(t0, t0 + 9 * S, 10 * S), None);
        assert_eq!(stalled_for(t0, t0 + 10 * S, 10 * S), Some(10 * S));
        assert_eq!(stalled_for(t0, t0 + 75 * S, 10 * S), Some(75 * S));
        // A last change after `now` (read out of order) is not a stall.
        assert_eq!(stalled_for(t0 + 5 * S, t0, 10 * S), None);
    }
}
