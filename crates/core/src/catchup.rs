//! Review state for each hunk at the displayed version.
use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::hunk::{FileChange, Layout};
use crate::interdiff::{ChangedHunk, MarkOrder, Note, Review};
use crate::marks::{MarkTarget, Marks};
use crate::timeline::{CommitState, Timeline, TimelineEntry};

#[derive(Clone, Debug)]
pub enum HunkState {
    Viewed {
        last: Option<String>,
    },
    Changed {
        from: String,
        gone: bool,
        change: ChangedHunk,
    },
    Never,
    Note(Note),
}

pub fn classify(
    review: &Review<'_>,
    file: &FileChange,
    layout: &Layout,
    marks: &Marks,
    timeline: &Timeline,
    attempted: &mut HashSet<String>,
) -> Result<Vec<HunkState>> {
    classify_cancellable(
        review,
        file,
        layout,
        marks,
        timeline,
        |head| review.ensure_version(head, attempted),
        || Ok(()),
    )
}

/// Allow the caller to check for cancellation and share fetch attempts one head at a time.
pub fn classify_cancellable(
    review: &Review<'_>,
    file: &FileChange,
    layout: &Layout,
    marks: &Marks,
    timeline: &Timeline,
    ensure_version: impl FnMut(&str) -> bool,
    check_cancelled: impl Fn() -> Result<()>,
) -> Result<Vec<HunkState>> {
    check_cancelled()?;
    let ancestors = timeline.ancestors_of(review.head);
    let ranks: HashMap<_, _> = timeline
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| match entry {
            TimelineEntry::Base { merge_base } => (merge_base.as_str(), (index, true)),
            TimelineEntry::Commit(commit) => (
                commit.sha.as_str(),
                (index, commit.state == CommitState::Current),
            ),
        })
        .collect();
    let order = |head: &str| {
        let ancestor = ancestors.contains(head) || head == review.merge_base;
        if !ancestor && head != review.head && ranks.get(head).is_some_and(|(_, current)| *current)
        {
            return MarkOrder::Excluded;
        }
        review.mark_order(head, ancestor)
    };
    let detection =
        review.detect_scoped(file, layout, marks, ensure_version, order, &check_cancelled)?;
    let mut changes = detection.changed.into_iter().peekable();
    let path = file.path();
    layout
        .hunks
        .iter()
        .enumerate()
        .map(|(index, span)| {
            check_cancelled()?;
            let last = marks
                .viewed_heads(&MarkTarget::new(&path, span))
                .into_iter()
                .filter_map(|(head, viewed_at)| match order(head) {
                    MarkOrder::Ancestor => {
                        let rank = ranks.get(head).map(|(rank, _)| *rank);
                        Some((true, head == review.head, rank, viewed_at, head))
                    }
                    MarkOrder::Gone => Some((false, false, None, viewed_at, head)),
                    MarkOrder::Excluded => None,
                })
                .max()
                .map(|(_, _, _, _, head)| head.to_owned());
            if last.is_some() {
                return Ok(HunkState::Viewed { last });
            }
            if changes.peek().is_some_and(|change| change.hunk == index) {
                let change = changes.next().unwrap();
                let from = change.previous.head.clone();
                // Not a current commit of the timeline (force-pushed, or an ancestor that only
                // reached the merge-base through main): the UI cannot place it as a version.
                let gone = order(&from) != MarkOrder::Ancestor
                    || ranks.get(from.as_str()).is_none_or(|(_, current)| !current);
                return Ok(HunkState::Changed { from, gone, change });
            }
            Ok(detection.note.map_or(HunkState::Never, HunkState::Note))
        })
        .collect()
}
