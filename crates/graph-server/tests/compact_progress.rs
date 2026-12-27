//! Issue #340: a long compaction of the Raft log logs its progress. It
//! logs a start line, "in progress" lines while it runs, and an end line
//! with how long it took. All are constant messages with the values in
//! fields, and no progress line comes after the end.
//!
//! `tracing` caches whether a callsite is enabled process-wide, and another
//! test logging the same lines on other threads at the same time can leave
//! the cache saying "never" for the subscriber this test installs. The test
//! holds `testing::second_dispatcher` against that (#391), and a second test
//! here compacts with no subscriber to keep it honest.
mod support;

use graph_server::raft::log_store::RedbLogStore;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::layer::SubscriberExt;

type Line = (String, Vec<&'static str>);

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

struct Visit(String, Vec<&'static str>);

impl tracing::field::Visit for Visit {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            self.0 = format!("{v:?}");
        } else {
            self.1.push(f.name());
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(&self, e: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut v = Visit(String::new(), Vec::new());
        e.record(&mut v);
        self.0.lock().unwrap().push((v.0, v.1));
    }
}

/// Fills `path` with a raft log that is mostly free pages, for a compaction
/// to shrink.
fn sparse_log(path: &std::path::Path) {
    drop(RedbLogStore::open(path).unwrap());
    {
        // 4 MiB of live log for the compaction to move (it reads no entry,
        // so raw bytes do).
        const LOG: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("raft_log");
        let db = redb::Database::create(path).unwrap();
        let wt = db.begin_write().unwrap();
        {
            let mut t = wt.open_table(LOG).unwrap();
            for i in 1..=64u64 {
                t.insert(i, vec![i as u8; 64 << 10].as_slice()).unwrap();
            }
        }
        wt.commit().unwrap();
    }
    support::pad_raft_log(path);
}

/// Compacts logs with no subscriber while the test below runs. It can reach
/// the compaction callsites first, and without
/// `graph_server::testing::second_dispatcher` tracing would then cache them
/// as "never" for the other test's subscriber too (#391). It is the
/// regression trigger for that guard: keep it, even though it asserts
/// little itself.
#[test]
fn a_compaction_with_no_subscriber_does_not_hide_the_lines_from_another_test() {
    for _ in 0..3 {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        sparse_log(&path);
        let log = RedbLogStore::open(&path).unwrap();
        log.set_compact_progress_every(Duration::from_millis(1));
        assert!(log.compact_on_start(), "compacted");
    }
}

/// A compaction may end before the thread that logs its progress got to run
/// at all (a busy machine): then there is nothing to log, and the next one
/// has to show it.
#[test]
fn a_compaction_logs_its_start_progress_and_end() {
    let _second = graph_server::testing::second_dispatcher();
    assert!(
        (0..50).any(|_| logged_progress() > 0),
        "no progress line in 50 compactions"
    );
}

/// Compact a sparse log, check the lines it logs, and count the progress
/// lines among them.
fn logged_progress() -> usize {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("raft.redb");
    sparse_log(&path);
    let before = std::fs::metadata(&path).unwrap().len();
    let log = RedbLogStore::open(&path).unwrap();
    log.set_compact_progress_every(Duration::from_millis(1));
    let lines = Lines::default();
    let sub = tracing_subscriber::registry().with(lines.clone());
    let done = tracing::subscriber::with_default(sub, || log.compact_on_start());
    assert!(done, "compacted");
    assert!(
        log.file_bytes() < before / 2,
        "{before} B -> {} B",
        log.file_bytes()
    );
    // A ticker left running would go on logging (every 1 ms) after the
    // end line: give it time to.
    std::thread::sleep(Duration::from_millis(20));
    let lines = lines.0.lock().unwrap().clone();
    let at = |m: &str| lines.iter().position(|(msg, _)| msg == m);
    let start = at("raft log: compacting a mostly empty log file at start-up")
        .unwrap_or_else(|| panic!("no start line: {lines:?}"));
    let end = at("raft log compacted").unwrap_or_else(|| panic!("no end line: {lines:?}"));
    assert!(lines[end].1.contains(&"took_ms"), "{:?}", lines[end]);
    let progress: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, (m, _))| m == "raft log: compaction in progress")
        .map(|(i, _)| i)
        .collect();
    for i in &progress {
        assert!(
            start < *i && *i < end,
            "progress line {i} outside {start}..{end}"
        );
        for f in ["file", "before", "elapsed_ms", "ticks"] {
            assert!(lines[*i].1.contains(&f), "{f} missing: {:?}", lines[*i]);
        }
    }
    progress.len()
}
