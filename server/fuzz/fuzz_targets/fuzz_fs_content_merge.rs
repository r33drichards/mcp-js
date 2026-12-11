#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use server::engine::fs_content_merge::{
    default_mergers, detect_kind, merge_content, ContentKind, ContentMergeResult,
};

const MAX_LEN: usize = 8 * 1024;

#[derive(Arbitrary, Debug)]
struct Input {
    base: Option<Vec<u8>>,
    ours: Vec<u8>,
    theirs: Vec<u8>,
}

fn check_kind(bytes: &[u8]) -> ContentKind {
    let kind = detect_kind(bytes);
    if bytes.starts_with(b"SQLite format 3\0") {
        assert_eq!(kind, ContentKind::Sqlite);
    } else if bytes.contains(&0) {
        assert_eq!(kind, ContentKind::Binary, "NUL byte means binary");
    } else if std::str::from_utf8(bytes).is_ok() {
        assert_eq!(kind, ContentKind::Text, "NUL-free UTF-8 means text");
    } else {
        assert_eq!(kind, ContentKind::Binary);
    }
    assert!(!kind.as_str().is_empty());
    kind
}

fuzz_target!(|input: Input| {
    let mut base = input.base;
    if let Some(b) = &mut base {
        b.truncate(MAX_LEN);
    }
    let mut ours = input.ours;
    ours.truncate(MAX_LEN);
    let mut theirs = input.theirs;
    theirs.truncate(MAX_LEN);

    if let Some(b) = &base {
        check_kind(b);
    }
    let ours_kind = check_kind(&ours);
    let theirs_kind = check_kind(&theirs);

    let mergers = default_mergers();
    let result = merge_content(&mergers, base.as_deref(), &ours, &theirs);

    match result {
        ContentMergeResult::Clean(merged) => {
            assert_eq!(ours_kind, ContentKind::Text);
            assert_eq!(theirs_kind, ContentKind::Text);
            assert!(
                std::str::from_utf8(&merged).is_ok(),
                "clean text merge must produce valid UTF-8"
            );
        }
        ContentMergeResult::Conflict(c) => {
            if ours_kind != theirs_kind {
                assert_eq!(c.kind, ContentKind::Binary);
            }
            if c.kind == ContentKind::Text {
                assert!(c.markers.is_some());
                assert!(c.diff_ours.is_some());
                assert!(c.diff_theirs.is_some());
            } else {
                assert!(c.markers.is_none());
            }
        }
    }
});
