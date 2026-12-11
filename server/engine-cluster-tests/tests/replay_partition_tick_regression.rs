use engine_cluster_tests::scenario::replay_file;

#[cfg(not(feature = "real-sled"))]
#[test]
fn partition_tick_cas_wedge_converges_after_heal() {
    let result = replay_file(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/partition-tick-cas-wedge.json"
    ))
    .expect("scenario parses");
    result.expect_status("all assertions passed");
    assert!(
        result.acked.len() >= 2,
        "expected the pre-partition ack plus a post-heal ack: {:?}",
        result.acked
    );
    let heads: std::collections::BTreeSet<_> = result.final_heads.values().collect();
    assert_eq!(
        heads.len(),
        1,
        "replicas must converge on a single head: {:?}",
        result.final_heads
    );
}
