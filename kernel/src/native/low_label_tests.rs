use super::label_low_mandatory;
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn labels(path: &Path) -> String {
    let out = Command::new("icacls")
        .arg(path)
        .output()
        .expect("icacls available on Windows");
    assert!(out.status.success(), "icacls failed for {path:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn low_label_on_fresh_build_dir_is_inherited_by_children_only() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("hrt-low-label-{}-{nanos}", std::process::id()));
    let staging = base.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let base_before = labels(&base);
    label_low_mandatory(&staging).unwrap();
    assert!(super::win::has_build_label(&staging));
    let marked = labels(&staging);
    assert!(
        marked.contains("Low Mandatory Level"),
        "staging label: {marked}"
    );
    let child = staging.join("child.tmp");
    std::fs::write(&child, b"reviewed build input").unwrap();
    let sub = staging.join("subdir");
    std::fs::create_dir(&sub).unwrap();
    assert!(super::win::has_build_label(&sub));
    assert!(!super::win::has_build_label(&child));
    for path in [&child, &sub] {
        let text = labels(path);
        assert!(
            text.contains("Low Mandatory Level"),
            "{path:?} did not inherit Low: {text}"
        );
    }
    assert_eq!(labels(&base), base_before, "parent must not be relabeled");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn existing_caller_build_dir_is_never_relabelled_by_prepare_or_public_compile() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base =
        std::env::temp_dir().join(format!("hrt-existing-scope-{}-{nanos}", std::process::id()));
    let existing = base.join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    let marker = existing.join("marker.txt");
    std::fs::write(&marker, b"caller-owned").unwrap();
    let child = existing.join("child.tmp");
    std::fs::write(&child, b"existing child").unwrap();
    let source = existing.join("main.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();
    let base_before = labels(&base);
    let dir_before = labels(&existing);
    let marker_before = labels(&marker);
    let child_before = labels(&child);
    // prepare_staging sees AlreadyExists: it must not relabel the caller's
    // directory or its existing contents. Returning paths is fine; later
    // compilation under the low-IL token may fail closed.
    let _ = super::prepare_staging(&existing);
    assert_eq!(
        labels(&existing),
        dir_before,
        "prepare_staging relabeled existing dir"
    );
    assert_eq!(
        labels(&marker),
        marker_before,
        "prepare_staging changed marker label"
    );
    assert_eq!(
        labels(&base),
        base_before,
        "prepare_staging changed parent label"
    );
    // Public compile_confined on the same existing caller directory: either
    // proceeds with the caller's existing access or fails closed, but never
    // lowers labels of the directory, its marker/child, or its parent.
    let limits = super::CompileLimits {
        timeout: std::time::Duration::from_secs(10),
        ..Default::default()
    };
    let _outcome = super::compile_confined(
        super::Language::Rust,
        &source,
        &existing,
        &limits,
        &std::sync::atomic::AtomicBool::new(false),
    );
    assert_eq!(
        labels(&existing),
        dir_before,
        "compile_confined relabeled existing dir"
    );
    assert_eq!(
        labels(&marker),
        marker_before,
        "compile_confined changed marker label"
    );
    assert_eq!(
        labels(&child),
        child_before,
        "compile_confined changed child label"
    );
    assert_eq!(
        labels(&base),
        base_before,
        "compile_confined changed parent label"
    );
    assert_eq!(std::fs::read(&marker).unwrap(), b"caller-owned");
    let _ = std::fs::remove_dir_all(&base);
}
