#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ContentKind {
    Text,
    Sqlite,
    Binary,
}

impl ContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ContentKind::Text => "text",
            ContentKind::Sqlite => "sqlite",
            ContentKind::Binary => "binary",
        }
    }
}

pub fn detect_kind(bytes: &[u8]) -> ContentKind {
    if bytes.starts_with(b"SQLite format 3\0") {
        return ContentKind::Sqlite;
    }
    if is_textual(bytes) {
        ContentKind::Text
    } else {
        ContentKind::Binary
    }
}

fn is_textual(b: &[u8]) -> bool {
    if b.is_empty() {
        return true;
    }
    if b.contains(&0) {
        return false;
    }
    std::str::from_utf8(b).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentConflict {
    pub kind: ContentKind,
    pub markers: Option<String>,
    pub diff_ours: Option<String>,
    pub diff_theirs: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ContentMergeResult {
    Clean(Vec<u8>),
    Conflict(ContentConflict),
}

pub trait ContentMerger: Send + Sync {
    fn handles(&self, kind: ContentKind) -> bool;
    fn merge(&self, base: Option<&[u8]>, ours: &[u8], theirs: &[u8]) -> ContentMergeResult;
}

pub struct TextMerger;

impl ContentMerger for TextMerger {
    fn handles(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Text
    }

    fn merge(&self, base: Option<&[u8]>, ours: &[u8], theirs: &[u8]) -> ContentMergeResult {
        let (Ok(ours_s), Ok(theirs_s)) = (std::str::from_utf8(ours), std::str::from_utf8(theirs))
        else {
            return ContentMergeResult::Conflict(binary_conflict(ContentKind::Binary));
        };
        let base_s = match base {
            Some(b) => match std::str::from_utf8(b) {
                Ok(s) => s.to_string(),
                Err(_) => String::new(),
            },
            None => String::new(),
        };

        match diffy::merge(&base_s, ours_s, theirs_s) {
            Ok(merged) => ContentMergeResult::Clean(merged.into_bytes()),
            Err(conflicted) => ContentMergeResult::Conflict(ContentConflict {
                kind: ContentKind::Text,
                markers: Some(conflicted),
                diff_ours: Some(diffy::create_patch(&base_s, ours_s).to_string()),
                diff_theirs: Some(diffy::create_patch(&base_s, theirs_s).to_string()),
            }),
        }
    }
}

fn binary_conflict(kind: ContentKind) -> ContentConflict {
    ContentConflict {
        kind,
        markers: None,
        diff_ours: None,
        diff_theirs: None,
    }
}

pub fn default_mergers() -> Vec<Box<dyn ContentMerger>> {
    vec![Box::new(TextMerger)]
}

pub fn merge_content(
    mergers: &[Box<dyn ContentMerger>],
    base: Option<&[u8]>,
    ours: &[u8],
    theirs: &[u8],
) -> ContentMergeResult {
    let kind = detect_kind(ours);
    let theirs_kind = detect_kind(theirs);
    if kind != theirs_kind {
        return ContentMergeResult::Conflict(binary_conflict(ContentKind::Binary));
    }
    for m in mergers {
        if m.handles(kind) {
            return m.merge(base, ours, theirs);
        }
    }
    ContentMergeResult::Conflict(binary_conflict(kind))
}
