//! Mark targets and the history behind changes outside the PR diff.
use std::collections::HashSet;
use std::ops::Range;

use anyhow::Result;

use crate::hunk::{Block, Layout, Status};
use crate::interdiff::{PreviousDiff, Review, hunk_ranges, overlaps};
use crate::pr::is_oid;
use crate::session::{FileView, load_file};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpaceTarget {
    Mark(Vec<usize>),
    NotMarked,
}

pub fn targets(compare: &PreviousDiff, selected: usize, current: &Layout) -> SpaceTarget {
    let Some(span) = compare.layout.hunks.get(selected) else {
        return SpaceTarget::NotMarked;
    };
    let selected_ranges = hunk_ranges(&compare.layout, span);
    let targets: Vec<_> = current
        .hunks
        .iter()
        .enumerate()
        .filter(|(_, span)| {
            hunk_ranges(current, span).iter().any(|range| {
                selected_ranges
                    .iter()
                    .any(|selected| overlaps(range, selected))
            })
        })
        .map(|(index, _)| index)
        .collect();
    if targets.is_empty() {
        SpaceTarget::NotMarked
    } else {
        SpaceTarget::Mark(targets)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    pub subject: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotMarkedReason {
    pub introduced: Option<Commit>,
    pub removed: Option<Commit>,
}

/// `selected_range` uses zero-based lines on the comparison's old side.
pub fn explain_not_marked(
    review: &Review<'_>,
    path: &[u8],
    compare_from: &str,
    selected_range: Range<u32>,
    attempted: &mut HashSet<String>,
) -> Result<NotMarkedReason> {
    if !review.ensure_version(compare_from, attempted) {
        return Ok(NotMarkedReason::default());
    }
    let introduced = if overlaps_change(
        review,
        path,
        review.merge_base,
        compare_from,
        &selected_range,
        Side::New,
    ) == Overlap::Yes
    {
        // Name no commit rather than a wrong one: the search stops at the first commit
        // it cannot read (a rename, a binary file, a failed read).
        first_commit(review, review.merge_base, compare_from, &[], |sha| {
            overlaps_change(review, path, sha, compare_from, &selected_range, Side::New)
                .known()
                .map(|overlap| !overlap)
        })
    } else {
        None
    };
    // For an old branch, begin after the point it split from the displayed history.
    let removed = review
        .repo
        .merge_base(review.runner, review.git, compare_from, review.head)
        .ok()
        .and_then(|cutoff| {
            first_commit(
                review,
                review.merge_base,
                review.head,
                &[&format!("^{cutoff}")],
                |sha| {
                    overlaps_change(review, path, compare_from, sha, &selected_range, Side::Old)
                        .known()
                },
            )
        });
    Ok(NotMarkedReason {
        introduced,
        removed,
    })
}

fn first_commit(
    review: &Review<'_>,
    from: &str,
    to: &str,
    filters: &[&str],
    test: impl Fn(&str) -> Option<bool>,
) -> Option<Commit> {
    if !is_oid(from) || !is_oid(to) {
        return None;
    }
    let range = format!("{from}..{to}");
    let out = review
        .runner
        .run(
            &review
                .repo
                .git(review.git, "git rev-list")
                .args([
                    "rev-list",
                    "--reverse",
                    "--topo-order",
                    "--no-commit-header",
                    "--encoding=UTF-8",
                    "--format=%H%x00%s",
                    &range,
                ])
                .args(filters.iter().copied())
                .arg("--"),
        )
        .ok()?;
    for line in String::from_utf8_lossy(&out).lines() {
        let (sha, subject) = line.split_once('\0')?;
        if !is_oid(sha) {
            return None;
        }
        if test(sha)? {
            return Some(Commit {
                sha: sha.into(),
                subject: subject.into(),
            });
        }
    }
    None
}

enum Side {
    Old,
    New,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overlap {
    Yes,
    No,
    /// A rename, a submodule, a binary file, or a failed read: no answer for this commit.
    Skip,
}

impl Overlap {
    fn known(self) -> Option<bool> {
        match self {
            Self::Yes => Some(true),
            Self::No => Some(false),
            Self::Skip => None,
        }
    }
}

fn overlaps_change(
    review: &Review<'_>,
    path: &[u8],
    from: &str,
    to: &str,
    selected_range: &Range<u32>,
    side: Side,
) -> Overlap {
    if from == to {
        return Overlap::No;
    }
    let files = match review.repo.diff(review.runner, review.git, from, to) {
        Ok(files) => files,
        Err(error) => {
            review.warn_compare(&error);
            return Overlap::Skip;
        }
    };
    let Some(file) = files
        .into_iter()
        .find(|file| file.raw.path() == path || file.raw.old_path.as_slice() == path)
    else {
        return Overlap::No;
    };
    if matches!(file.raw.status, Status::Renamed(_))
        || file.raw.old_mode.is_gitlink()
        || file.raw.new_mode.is_gitlink()
    {
        return Overlap::Skip;
    }
    let layout = match load_file(review.runner, review.git, review.repo, &file) {
        Ok(FileView::Text { layout, .. }) => layout,
        Ok(_) => return Overlap::Skip,
        Err(error) => {
            review.warn_compare(&error);
            return Overlap::Skip;
        }
    };
    let hit = layout.blocks.iter().any(|block| match block {
        Block::Change { old, new } => overlaps(
            selected_range,
            match side {
                Side::Old => old,
                Side::New => new,
            },
        ),
        Block::Context { .. } => false,
    });
    if hit { Overlap::Yes } else { Overlap::No }
}
