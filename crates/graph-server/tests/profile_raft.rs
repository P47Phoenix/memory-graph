//! Issue #319: the opt-in `MG_PROFILE_RAFT` append timers. Its own test
//! binary, so forcing profiling on cannot leak into other tests' documents.
mod support;

use graph_server::raft::profile;
use graph_server::testing::ClusterTestbed;
use support::*;

fn sample(text: &str, name: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .map(|v| v.parse().unwrap())
}

#[test]
fn append_timers_are_absent_when_off_and_grow_when_on() {
    let _w = watchdog(
        "append_timers_are_absent_when_off_and_grow_when_on",
        TEST_LIMIT,
    );
    profile::force(false);
    let tb = ClusterTestbed::new(1, exts());
    index_files(&tb.client(1), "o", "r", &[small_file(0)]);
    let off = tb.client(1).admin_metrics().unwrap();
    assert!(!off.contains("mg_raft_append_"), "{off}");
    assert_eq!(profile::totals().2, 0, "nothing is timed when off");

    profile::force(true);
    index_files(&tb.client(1), "o", "r", &[small_file(1)]);
    let first = tb.client(1).admin_metrics().unwrap();
    let appends = sample(&first, "mg_raft_appends_total").expect("appends");
    let commit = sample(&first, "mg_raft_append_commit_seconds_total").expect("commit");
    assert!(sample(&first, "mg_raft_append_encode_seconds_total").is_some());
    // Issue #406: the IndexChunk apply split.
    assert!(
        sample(&first, "mg_apply_index_chunks_total").unwrap() >= 1.0,
        "{first}"
    );
    assert!(
        sample(&first, "mg_apply_prepare_seconds_total").unwrap() > 0.0,
        "{first}"
    );
    assert!(
        sample(&first, "mg_apply_commit_seconds_total").unwrap() > 0.0,
        "{first}"
    );
    assert!(sample(&first, "mg_apply_decode_seconds_total").is_some());
    assert!(appends >= 1.0 && commit > 0.0, "{first}");
    index_files(&tb.client(1), "o", "r", &[small_file(2)]);
    let second = tb.client(1).admin_metrics().unwrap();
    assert!(sample(&second, "mg_raft_appends_total").unwrap() > appends);
    assert!(sample(&second, "mg_raft_append_commit_seconds_total").unwrap() > commit);
}
