use super::*;
fn stored(width: u32, height: u32) -> Arc<StoredFrame> {
    Arc::new(StoredFrame {
        id: 1,
        width,
        height,
        pixels: Vec::new(),
        encoded: true,
        captured_us: 1,
        sequence: 1,
        scene: 1,
        geometry: Roi::new(0, 0, 1, 1).unwrap(),
    })
}
#[test]
fn checked_tiny_classification_never_wraps_or_panics_on_extreme_pixels_or_formats() {
    let normal: Vec<_> = (0..11).map(|_| stored(64, 48)).collect();
    assert!(
        encode_work_is_tiny(&normal, 2),
        "64x48 x11 x raw+flow = 67584 is tiny"
    );
    assert!(encode_work_is_tiny(&normal, 3), "101376 tiny");
    assert!(!encode_work_is_tiny(&normal, 4), "135168 above budget");
    let huge = vec![stored(u32::MAX, u32::MAX), stored(u32::MAX, u32::MAX)];
    assert!(
        !encode_work_is_tiny(&huge, 1),
        "checked pixel sum overflow is non-tiny, not wrapped"
    );
    assert!(
        !encode_work_is_tiny(&vec![stored(u32::MAX, 65_536)], usize::MAX),
        "checked format multiply overflow is non-tiny"
    );
    assert!(!encode_work_is_tiny(
        &vec![stored(u32::MAX, 65_536); 65_536],
        2
    ));
}
