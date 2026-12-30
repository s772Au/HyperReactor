use super::*;
#[test]
fn each_pool_has_general_workers_and_a_separate_tiny_lane() {
    // Global spawn/join deltas require an isolated test process. See
    // tests/encoder_thread_counts.rs. Inspect this pool's own handles here.
    for general in [1usize, 2] {
        let joined = Arc::new(AtomicUsize::new(0));
        let pool = EncodePool::with_counter(general, Arc::clone(&joined), None);
        assert_eq!(
            pool.threads.len(),
            general,
            "configured general pool threads reported separately"
        );
        assert!(pool.tiny_thread.is_some(), "dedicated tiny lane is present");
        assert_eq!(joined.load(Ordering::Relaxed), 0);
        drop(pool);
        assert_eq!(joined.load(Ordering::Relaxed), general);
    }
}
