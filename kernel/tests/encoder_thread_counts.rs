//! Keep this as a single-test binary. The two public counters are process-wide,
//! so another lib test warming its own encoder pool can change either delta.
use hyperreactor_kernel::host::preroll::{
    EncodePool, encode_threads_joined, encode_threads_started,
};

#[test]
fn started_delta_equals_joined_delta_and_actual_worker_total_including_tiny_lane() {
    for (general, expected_total) in [(1usize, 2usize), (2, 3)] {
        let started0 = encode_threads_started();
        let joined0 = encode_threads_joined();
        {
            let pool = EncodePool::new(general);
            drop(pool);
        }
        let started = encode_threads_started() - started0;
        let joined = encode_threads_joined() - joined0;
        assert_eq!(
            started, expected_total,
            "general workers + tiny lane all counted as started"
        );
        assert_eq!(
            joined, expected_total,
            "all of them, including tiny lane, counted as joined"
        );
        assert_eq!(started, joined, "no started/joined drift per pool");
    }
}
