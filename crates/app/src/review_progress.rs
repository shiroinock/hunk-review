//! Review decisions shared by the window and capture.
use std::collections::HashMap;

use hunk_review_core::hunk::{FileChange, HunkSpan};
use hunk_review_core::i18n::t;
use hunk_review_core::marks::{self, MarkTarget, Marks, Progress};

pub enum Hunks {
    Pending(usize),
    Known(Vec<HunkSpan>),
    Binary,
}

impl Hunks {
    pub fn spans(&self) -> Option<&[HunkSpan]> {
        match self {
            Self::Known(spans) => Some(spans),
            Self::Pending(_) | Self::Binary => None,
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }
}

pub struct FileProgress {
    pub hunks: Hunks,
    pub count: Option<Progress>,
    has_marks: bool,
}

impl FileProgress {
    pub fn new(change: &FileChange, marks: Option<&Marks>) -> Self {
        let hunks = if change.binary {
            Hunks::Binary
        } else if change.hunks.is_empty()
            && !change.needs_whole_hunk(|| change.raw.old_oid != change.raw.new_oid)
        {
            Hunks::Known(Vec::new())
        } else {
            Hunks::Pending(change.hunks.len())
        };
        let mut file = Self {
            hunks,
            count: None,
            has_marks: false,
        };
        file.refresh(&change.path(), marks);
        file
    }

    pub fn refresh(&mut self, path: &str, marks: Option<&Marks>) {
        self.has_marks = self.hunks.is_pending() && marks.is_some_and(|marks| marks.has_path(path));
        self.count = match &self.hunks {
            Hunks::Binary => None,
            Hunks::Pending(total) => Some(Progress {
                viewed: 0,
                total: *total,
            }),
            Hunks::Known(spans) => Some(match marks {
                Some(marks) => marks::progress(marks, path, spans),
                None => Progress {
                    viewed: 0,
                    total: spans.len(),
                },
            }),
        };
    }

    pub fn label(&self) -> Option<String> {
        if self.has_marks {
            return None;
        }
        self.count.and_then(progress_label)
    }
}

/// Resolve marked paths first, keeping the file list order within each group.
pub fn pending_order(files: &[FileProgress]) -> Vec<usize> {
    let mut order: Vec<_> = files
        .iter()
        .enumerate()
        .filter_map(|(i, file)| file.hunks.is_pending().then_some(i))
        .collect();
    order.sort_by_key(|&i| !files[i].has_marks);
    order
}

pub fn progress_label(progress: Progress) -> Option<String> {
    match (progress.viewed, progress.total) {
        (_, 0) => None,
        (viewed, total) if viewed == total => Some(t("review_progress.done").into()),
        (viewed, total) => Some(format!("{viewed}/{total}")),
    }
}

#[cfg(any(feature = "capture", test))]
pub fn total_label(progress: Progress) -> String {
    hunk_review_core::i18n::t_args(
        "review_progress.total",
        &[("viewed", &progress.viewed), ("total", &progress.total)],
    )
}

pub fn mark_target(path: &str, hunks: &[HunkSpan], hunk: usize) -> Option<MarkTarget> {
    Some(MarkTarget::new(path, hunks.get(hunk)?))
}

pub fn restore_tabs(
    before: &[FileChange],
    after: &[FileChange],
    tabs: &[usize],
    selected: Option<usize>,
) -> (Vec<usize>, Option<usize>) {
    let by_path: HashMap<_, _> = after
        .iter()
        .enumerate()
        .map(|(i, f)| (f.raw.path(), i))
        .collect();
    let remap = |i: usize| by_path.get(before.get(i)?.raw.path()).copied();
    let mut tabs: Vec<_> = tabs.iter().filter_map(|&i| remap(i)).collect();
    let selected = selected
        .and_then(remap)
        .or_else(|| tabs.first().copied())
        .or_else(|| (!after.is_empty()).then_some(0));
    if tabs.is_empty() {
        tabs.extend(selected);
    }
    (tabs, selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hunk_review_core::hunk::{Hunk, LineKind, Mode, RawEntry, Status};

    fn file(path: &[u8]) -> FileChange {
        FileChange {
            raw: RawEntry {
                status: Status::Modified,
                old_mode: Mode(0o100644),
                new_mode: Mode(0o100644),
                old_oid: String::new(),
                new_oid: String::new(),
                old_path: path.into(),
                new_path: path.into(),
            },
            hunks: Vec::new(),
            binary: false,
        }
    }

    #[test]
    fn progress_uses_short_labels() {
        hunk_review_core::i18n::set_test_locale("ja");
        assert_eq!(progress_label(Progress::default()), None);
        assert_eq!(
            progress_label(Progress {
                viewed: 0,
                total: 1
            })
            .as_deref(),
            Some("0/1")
        );
        assert_eq!(
            progress_label(Progress {
                viewed: 1,
                total: 3
            })
            .as_deref(),
            Some("1/3")
        );
        assert_eq!(
            progress_label(Progress {
                viewed: 3,
                total: 3
            })
            .as_deref(),
            Some("\u{6e08}")
        );
        assert_eq!(
            total_label(Progress {
                viewed: 3,
                total: 11
            }),
            "\u{898b}\u{305f} 3/11"
        );
    }

    #[test]
    fn pending_marks_hide_the_label_but_still_count_toward_the_total() {
        let mut file = FileProgress {
            hunks: Hunks::Pending(3),
            count: None,
            has_marks: false,
        };
        file.refresh("f", None);
        assert_eq!(file.label().as_deref(), Some("0/3"));
        file.has_marks = true;
        assert_eq!(file.label(), None);
        assert_eq!(
            file.count,
            Some(Progress {
                viewed: 0,
                total: 3
            })
        );
        file.hunks = Hunks::Binary;
        file.refresh("f", None);
        assert_eq!(file.label(), None);
        assert_eq!(file.count, None);
    }

    #[test]
    fn prioritizes_marked_paths_and_skips_resolved_files() {
        let pending = |has_marks| FileProgress {
            hunks: Hunks::Pending(1),
            count: None,
            has_marks,
        };
        let mut binary = file(b"bin");
        binary.binary = true;
        let mode_only = file(b"mode");
        let mut type_change = file(b"type");
        type_change.raw.status = Status::TypeChanged;
        let files = [
            pending(false),
            FileProgress::new(&binary, None),
            pending(true),
            FileProgress::new(&mode_only, None),
            pending(false),
            pending(true),
            FileProgress::new(&type_change, None),
        ];
        assert_eq!(pending_order(&files), [2, 5, 0, 4, 6]);
        assert_eq!(files[3].count, Some(Progress::default()));
        assert_eq!(files[3].label(), None);
    }

    #[test]
    fn waits_for_text_hunks_when_the_type_or_object_id_changes() {
        let mut change = file(b"path");
        change.raw.new_mode = Mode(0o100755);
        assert!(matches!(
            FileProgress::new(&change, None).hunks,
            Hunks::Known(spans) if spans.is_empty()
        ));
        change.raw.status = Status::TypeChanged;
        assert!(matches!(
            FileProgress::new(&change, None).hunks,
            Hunks::Pending(0)
        ));
        change.raw.status = Status::Modified;
        change.raw.new_oid = "different".into();
        assert!(matches!(
            FileProgress::new(&change, None).hunks,
            Hunks::Pending(0)
        ));
        change.hunks.push(Hunk {
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            lines: vec![LineKind::Del, LineKind::Add],
        });
        assert!(matches!(
            FileProgress::new(&change, None).hunks,
            Hunks::Pending(1)
        ));
    }

    #[test]
    fn keeps_tab_order_and_selection_by_raw_path() {
        let before = [file(b"gone"), file(b"a\xff"), file(b"a\xfe")];
        let after = [file(b"added"), file(b"a\xfe"), file(b"a\xff")];
        assert_eq!(
            restore_tabs(&before, &after, &[0, 1, 2], Some(2)),
            (vec![2, 1], Some(1))
        );
        assert_eq!(
            restore_tabs(&before, &after, &[0, 1, 2], Some(0)),
            (vec![2, 1], Some(2))
        );
        assert_eq!(
            restore_tabs(&before, &after, &[0], Some(0)),
            (vec![0], Some(0))
        );
        assert_eq!(restore_tabs(&before, &[], &[1], Some(1)), (vec![], None));
    }

    #[test]
    fn each_index_targets_the_current_span_with_its_occurrence_and_count() {
        let span = HunkSpan {
            blocks: 0..1,
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            header: String::new(),
            key: "sha256:example".into(),
            occurrence: 0,
            count: 2,
        };
        let spans = [
            span.clone(),
            HunkSpan {
                occurrence: 1,
                ..span
            },
        ];
        assert_eq!(
            mark_target("path", &spans, 0),
            Some(MarkTarget::new("path", &spans[0]))
        );
        assert_eq!(
            mark_target("path", &spans, 1),
            Some(MarkTarget::new("path", &spans[1]))
        );
        assert_eq!(mark_target("path", &spans, 2), None);
    }
}
