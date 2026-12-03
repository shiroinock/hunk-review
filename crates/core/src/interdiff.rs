//! The diff from the version a hunk was viewed at to the current PR head.
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;

use anyhow::Result;

use crate::hunk::{self, Block, FileChange, HunkSpan, Layout, Status, Text};
use crate::marks::{MarkTarget, Marks};
use crate::pr::is_oid;
use crate::proc::{Runner, redact};
use crate::repo::{FetchVia, Git, Repo};
use crate::session::{FileView, load_file};

/// The current PR and the cache clone used for both versions of the file.
pub struct Review<'a> {
    pub runner: &'a Runner,
    pub git: &'a Git,
    pub repo: &'a Repo,
    pub url: &'a str,
    pub number: u64,
    pub via: FetchVia<'a>,
    pub head: &'a str,
    /// The current PR's merge-base, as used by Repo::diff.
    pub merge_base: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    MarkedHunkGone,
    PreviousVersionUnavailable,
}

#[derive(Clone, Debug, Default)]
pub struct Detection {
    pub changed: Vec<ChangedHunk>,
    /// Apply this note to unviewed hunks at this path.
    pub note: Option<Note>,
    /// At least one selected previous version used a different merge-base.
    pub base_moved: bool,
}

#[derive(Clone, Debug)]
pub struct ChangedHunk {
    /// The index in the current PR's layout.
    pub hunk: usize,
    pub previous: Arc<PreviousDiff>,
    /// Indices in the previous-to-current layout. Clip the changes to the current PR hunk.
    pub interdiff_hunks: Vec<usize>,
    /// The current PR hunk's new-side ranges, including its context for a non-deletion hunk.
    pub current_ranges: Vec<Range<u32>>,
}

#[derive(Clone, Debug)]
pub struct PreviousDiff {
    pub head: String,
    pub old: Text,
    pub new: Text,
    pub layout: Layout,
}

impl Review<'_> {
    /// Detects changed hunks in a file from the current PR's diff. Share the same
    /// attempted set across files, PRs, and reloads for the life of the process.
    pub fn detect(
        &self,
        file: &FileChange,
        layout: &Layout,
        marks: &Marks,
        attempted: &mut HashSet<String>,
    ) -> Result<Detection> {
        let mut result = Detection::default();
        let raw = &file.raw;
        if file.binary || raw.new_mode.is_gitlink() || matches!(raw.status, Status::Renamed(_)) {
            return Ok(result);
        }
        let path = file.path();
        let mut older: Vec<_> = marks
            .uncarried(&path, &layout.hunks)
            .into_iter()
            .filter_map(|mark| Some((mark, mark.merge_base?)))
            .collect();
        if older.is_empty() {
            return Ok(result);
        }
        let unseen: Vec<_> = layout
            .hunks
            .iter()
            .enumerate()
            .filter(|(_, span)| !marks.is_viewed(&MarkTarget::new(&path, span)))
            .map(|(index, span)| (index, span, hunk_ranges(layout, span)))
            .collect();
        if unseen.is_empty() {
            return Ok(result);
        }
        let current_object = file_object(self.head, raw.path());
        let current_object = OsStr::from_bytes(&current_object);
        if !self.has_object(current_object) || !raw.has_new() {
            result.note = Some(Note::MarkedHunkGone);
            return Ok(result);
        }

        let mut diffs = HashMap::new();
        let mut historical = HashMap::new();
        let mut matched = HashSet::new();
        // Saved timestamps use UTC with second precision. A tie keeps the mark order.
        older.sort_by(|(a, _), (b, _)| b.viewed_at.cmp(a.viewed_at));
        for (mark, base) in older {
            let previous = diffs.entry(mark.head).or_insert_with(|| {
                self.previous_diff(raw.path(), mark.head, current_object, attempted)
            });
            let previous = match previous {
                Ok(Some(previous)) => previous,
                Ok(None) => continue,
                Err(()) => {
                    result.note = Some(Note::PreviousVersionUnavailable);
                    continue;
                }
            };
            let old_layout = match historical.entry((base, mark.head)) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(self.historical_layout(raw.path(), base, mark.head)?)
                }
            };
            let Some(old_layout) = old_layout else {
                continue;
            };
            let Some(old_span) = old_layout
                .hunks
                .iter()
                .find(|span| span.key == mark.key && span.occurrence == mark.occurrence)
            else {
                continue;
            };
            let mapped: Vec<_> = change_ranges(old_layout, old_span)
                .flat_map(|range| map_range(&previous.layout, &range))
                .collect();
            if mapped.is_empty() {
                result.note.get_or_insert(Note::MarkedHunkGone);
                continue;
            }
            for (index, span, ranges) in &unseen {
                if !ranges
                    .iter()
                    .any(|range| mapped.iter().any(|m| overlaps(range, m)))
                    || !matched.insert(*index)
                {
                    continue;
                }
                // The latest mark still governs a hunk whose content stayed the same.
                if span.key == mark.key {
                    continue;
                }
                let interdiff_hunks = previous
                    .layout
                    .hunks
                    .iter()
                    .enumerate()
                    .filter(|(_, old)| {
                        change_ranges(&previous.layout, old)
                            .any(|range| ranges.iter().any(|current| overlaps(current, &range)))
                    })
                    .map(|(index, _)| index)
                    .collect();
                result.base_moved |= base != self.merge_base;
                result.changed.push(ChangedHunk {
                    hunk: *index,
                    previous: Arc::clone(previous),
                    interdiff_hunks,
                    current_ranges: ranges.clone(),
                });
            }
        }
        result.changed.sort_by_key(|changed| changed.hunk);
        Ok(result)
    }

    fn has_object(&self, object: &OsStr) -> bool {
        self.runner
            .run(
                &self
                    .repo
                    .git(self.git, "git cat-file")
                    .args(["cat-file", "-e"])
                    .arg(object),
            )
            .is_ok()
    }

    fn previous_diff(
        &self,
        path: &[u8],
        head: &str,
        current_object: &OsStr,
        attempted: &mut HashSet<String>,
    ) -> Result<Option<Arc<PreviousDiff>>, ()> {
        if !self.repo.ensure_commit(
            self.runner,
            self.git,
            self.url,
            self.number,
            head,
            self.via.clone(),
            attempted,
        ) {
            return Err(());
        }
        let object = file_object(head, path);
        let object = OsStr::from_bytes(&object);
        if !self.has_object(object)
            || !self
                .runner
                .run(
                    &self
                        .repo
                        .git(self.git, "git cat-file")
                        .args(["cat-file", "-t"])
                        .arg(object),
                )
                .is_ok_and(|kind| kind.as_slice() == b"blob\n")
        {
            return Ok(None);
        }
        self.blob_diff(path, head, object, current_object)
            .map_err(|error| {
                self.runner.warn(&redact(&format!(
                    "付けたときの版との差分を取れない: {error:#}"
                )));
            })
    }

    fn blob_diff(
        &self,
        path: &[u8],
        head: &str,
        old_object: &OsStr,
        new_object: &OsStr,
    ) -> Result<Option<Arc<PreviousDiff>>> {
        let text = |object: &OsStr| {
            self.runner
                .run(
                    &self
                        .repo
                        .git(self.git, "git cat-file")
                        .args(["cat-file", "blob"])
                        .arg(object),
                )
                .map(Text::new)
        };
        let old = text(old_object)?;
        let new = text(new_object)?;
        if old.is_binary() || new.is_binary() {
            return Ok(None);
        }
        let patch = self.runner.run(
            &self
                .repo
                .git(self.git, "git diff")
                .args([
                    "diff",
                    "-U3",
                    "--no-ext-diff",
                    "--no-color",
                    "--no-textconv",
                    "--no-relative",
                ])
                .arg(old_object)
                .arg(new_object)
                .arg("--"),
        )?;
        let mut files = hunk::parse_patch(&patch)?;
        anyhow::ensure!(files.len() <= 1, "blob の差分に複数のファイルがある");
        let file = files.pop().unwrap_or_default();
        if file.binary {
            return Ok(None);
        }
        let layout = Layout::build(path, &old, &new, &file.hunks)?;
        Ok(Some(Arc::new(PreviousDiff {
            head: head.into(),
            old,
            new,
            layout,
        })))
    }

    fn historical_layout(&self, path: &[u8], base: &str, head: &str) -> Result<Option<Layout>> {
        if !is_oid(base) {
            return Ok(None);
        }
        let files = self.repo.diff(self.runner, self.git, base, head)?;
        let Some(file) = files.iter().find(|file| file.raw.path() == path) else {
            return Ok(None);
        };
        if matches!(file.raw.status, Status::Renamed(_)) {
            return Ok(None);
        }
        Ok(match load_file(self.runner, self.git, self.repo, file)? {
            FileView::Text { layout, .. } => Some(layout),
            FileView::Binary => None,
        })
    }
}

fn file_object(head: &str, path: &[u8]) -> Vec<u8> {
    [head.as_bytes(), b":", path].concat()
}

fn change_ranges<'a>(
    layout: &'a Layout,
    span: &HunkSpan,
) -> impl Iterator<Item = Range<u32>> + use<'a> {
    layout.blocks[span.blocks.clone()]
        .iter()
        .filter_map(|block| match block {
            Block::Change { new, .. } => Some(new.clone()),
            Block::Context { .. } => None,
        })
}

fn hunk_ranges(layout: &Layout, span: &HunkSpan) -> Vec<Range<u32>> {
    let mut ranges: Vec<_> = change_ranges(layout, span).collect();
    if ranges.iter().any(|range| !range.is_empty()) {
        let start = span.new_start - 1;
        ranges.clear();
        ranges.push(start..start + span.new_len);
    }
    ranges
}

fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
    if a.is_empty() || b.is_empty() {
        a.start <= b.end && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}

fn map_range(layout: &Layout, range: &Range<u32>) -> Vec<Range<u32>> {
    if range.is_empty() {
        let p = map_point(layout, range.start);
        return std::iter::once(p..p).collect();
    }
    layout
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Context { old, new } => {
                let start = range.start.max(old.start);
                let end = range.end.min(old.end);
                (start < end)
                    .then(|| new.start + (start - old.start)..new.start + (end - old.start))
            }
            Block::Change { old, new } => {
                // A replacement is one unit in git's patch. A pure deletion has no image.
                // An insertion within the range is included, but one at either edge is not.
                (range.start < old.end && old.start < range.end && !new.is_empty())
                    .then(|| new.clone())
            }
        })
        .collect()
}

fn map_point(layout: &Layout, point: u32) -> u32 {
    // A deletion is anchored at the next line. At EOF use the end of the new file.
    for block in &layout.blocks {
        match block {
            Block::Context { old, new } if old.contains(&point) => {
                return new.start + (point - old.start);
            }
            Block::Change { old, new } if old.contains(&point) => return new.start,
            _ => (),
        }
    }
    match layout.blocks.last() {
        Some(Block::Context { new, .. } | Block::Change { new, .. }) => new.end,
        None => 0,
    }
}
