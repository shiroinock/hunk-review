//! Comparisons against the displayed PR version.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;

use anyhow::Result;

use crate::catchup::HunkState;
use crate::hunk::{self, Block, FileChange, HunkSpan, Layout, Status, Text};
use crate::i18n::{t, t_args};
use crate::marks::{MarkTarget, Marks};
use crate::pr::is_oid;
use crate::proc::{Runner, redact};
use crate::repo::{FetchVia, Git, Repo};
use crate::session::{FileView, load_file};

/// (base, head) ごとの `Repo::diff` の結果。取れなかったものは None。
type HistoricalFiles = HashMap<(String, String), Option<Vec<FileChange>>>;

/// The displayed version T and the cache clone used for comparisons.
/// Reuse it across files at T. Create a new one when the displayed version changes.
pub struct Review<'a> {
    pub runner: &'a Runner,
    pub git: &'a Git,
    pub repo: &'a Repo,
    pub url: &'a str,
    pub number: u64,
    pub via: FetchVia<'a>,
    pub head: &'a str,
    /// The merge-base of the PR base and T, as used by Repo::diff.
    pub merge_base: &'a str,
    /// Ancestors of T when detecting against a timeline.
    pub eligible: Option<HashSet<String>>,
    historical_files: RefCell<HistoricalFiles>,
    available_heads: RefCell<HashMap<String, bool>>,
    mark_orders: RefCell<HashMap<String, MarkOrder>>,
}

#[derive(Clone, Debug)]
pub enum PreviousVersion {
    Available(Arc<PreviousDiff>),
    Unavailable,
    NoBlob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareFrom {
    Last,
    Pinned(String),
    Main,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MarkOrder {
    Ancestor,
    Gone,
    Excluded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    MarkedHunkGone,
    PreviousVersionUnavailable,
}

impl Note {
    /// A key for the note shown alongside the current hunk.
    pub fn message_key(self) -> &'static str {
        match self {
            Self::MarkedHunkGone => "interdiff.marked_hunk_gone",
            Self::PreviousVersionUnavailable => "interdiff.previous_version_unavailable",
        }
    }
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

impl<'a> Review<'a> {
    #[allow(clippy::too_many_arguments)] // The repo, fetch settings, and current snapshot.
    pub fn new(
        runner: &'a Runner,
        git: &'a Git,
        repo: &'a Repo,
        url: &'a str,
        number: u64,
        via: FetchVia<'a>,
        head: &'a str,
        merge_base: &'a str,
    ) -> Self {
        Self {
            runner,
            git,
            repo,
            url,
            number,
            via,
            head,
            merge_base,
            eligible: None,
            historical_files: RefCell::default(),
            available_heads: RefCell::default(),
            mark_orders: RefCell::default(),
        }
    }

    /// Detects changed hunks in a file from the current PR's diff. Share the same
    /// attempted set across files, PRs, and reloads for the life of the process.
    pub fn detect(
        &self,
        file: &FileChange,
        layout: &Layout,
        marks: &Marks,
        attempted: &mut HashSet<String>,
    ) -> Result<Detection> {
        self.detect_scoped(
            file,
            layout,
            marks,
            |head| self.ensure_version(head, attempted),
            |head| {
                self.eligible
                    .as_ref()
                    .map_or(MarkOrder::Ancestor, |eligible| {
                        self.mark_order(head, eligible.contains(head))
                    })
            },
            || Ok(()),
        )
    }

    pub(crate) fn mark_order(&self, head: &str, ancestor: bool) -> MarkOrder {
        if ancestor || head == self.head {
            return MarkOrder::Ancestor;
        }
        let mut mark_orders = self.mark_orders.borrow_mut();
        let order = mark_orders.entry(head.to_owned()).or_insert_with(|| {
            if !is_oid(head) {
                MarkOrder::Gone
            } else if self.repo.contains(self.runner, self.git, self.head, head) {
                MarkOrder::Excluded
            } else if self.repo.contains(self.runner, self.git, head, self.head) {
                // A real ancestor outside the timeline (for example, a commit that reached
                // the merge-base through main) is not a force-pushed version.
                MarkOrder::Ancestor
            } else {
                MarkOrder::Gone
            }
        });
        *order
    }

    pub(crate) fn detect_scoped(
        &self,
        file: &FileChange,
        layout: &Layout,
        marks: &Marks,
        mut ensure_version: impl FnMut(&str) -> bool,
        mark_order: impl Fn(&str) -> MarkOrder,
        check_cancelled: impl Fn() -> Result<()>,
    ) -> Result<Detection> {
        check_cancelled()?;
        let mut result = Detection::default();
        let raw = &file.raw;
        if file.binary || raw.new_mode.is_gitlink() || matches!(raw.status, Status::Renamed(_)) {
            return Ok(result);
        }
        let path = file.path();
        let mut older = Vec::new();
        for mark in marks.uncarried(&path, &layout.hunks) {
            check_cancelled()?;
            let order = mark_order(mark.head);
            if order != MarkOrder::Excluded {
                older.push((order, mark));
            }
        }
        if older.is_empty() {
            return Ok(result);
        }
        let mut unseen = Vec::new();
        for (index, span) in layout.hunks.iter().enumerate() {
            check_cancelled()?;
            if !marks
                .viewed_heads(&MarkTarget::new(&path, span))
                .iter()
                .any(|(head, _)| mark_order(head) != MarkOrder::Excluded)
            {
                unseen.push((index, span, hunk_ranges(layout, span)));
            }
        }
        if unseen.is_empty() {
            return Ok(result);
        }
        if !raw.has_new() {
            result.note = Some(Note::MarkedHunkGone);
            return Ok(result);
        }
        let current_object = file_object(self.head, raw.path());
        let current_object = OsStr::from_bytes(&current_object);
        check_cancelled()?;
        match self.has_blob(current_object) {
            Ok(true) => (),
            Ok(false) => {
                result.note = Some(Note::MarkedHunkGone);
                return Ok(result);
            }
            Err(error) => {
                self.warn_object_probe(&error);
                return Ok(result);
            }
        }

        let mut diffs = HashMap::new();
        let mut historical = HashMap::new();
        let mut matched = HashSet::new();
        // Saved timestamps use UTC with second precision. A tie keeps the mark order.
        older.sort_by(|(a_order, a), (b_order, b)| {
            a_order
                .cmp(b_order)
                .then_with(|| b.viewed_at.cmp(a.viewed_at))
        });
        for (_, mark) in older {
            check_cancelled()?;
            if matched.len() == unseen.len() {
                break;
            }
            let Some(base) = mark.merge_base else {
                // A legacy mark could overlap any hunk that is still unclaimed.
                break;
            };
            let previous = diffs.entry(mark.head).or_insert_with(|| {
                self.previous_diff(
                    raw.path(),
                    mark.head,
                    current_object,
                    &mut ensure_version,
                    &check_cancelled,
                )
            });
            check_cancelled()?;
            let previous = match previous {
                Ok(PreviousVersion::Available(previous)) => previous,
                Ok(PreviousVersion::Unavailable) => {
                    result.note = Some(Note::PreviousVersionUnavailable);
                    break;
                }
                Ok(PreviousVersion::NoBlob) => break,
                Err(error) => {
                    self.warn_object_probe(error);
                    break;
                }
            };
            let old_layout = historical
                .entry((base, mark.head))
                .or_insert_with(|| self.historical_layout(raw.path(), base, mark.head))
                .as_ref();
            check_cancelled()?;
            let Some(old_layout) = old_layout else {
                // Without the old layout, any still-unclaimed hunk could overlap this mark.
                break;
            };
            let old_span = old_layout
                .hunks
                .iter()
                .find(|span| span.key == mark.key && span.occurrence == mark.occurrence);
            // If the identity cannot be recovered, any old hunk is a possible source.
            let candidates = old_span.map_or(old_layout.hunks.as_slice(), std::slice::from_ref);
            let mapped: Vec<_> = candidates
                .iter()
                .flat_map(|span| change_ranges(old_layout, span))
                .flat_map(|range| map_range(&previous.layout, &range))
                .collect();
            if mapped.is_empty() {
                if old_span.is_some() {
                    result.note.get_or_insert(Note::MarkedHunkGone);
                }
                continue;
            }
            for (index, span, ranges) in &unseen {
                check_cancelled()?;
                if !ranges
                    .iter()
                    .any(|range| mapped.iter().any(|m| overlaps(range, m)))
                    || !matched.insert(*index)
                {
                    continue;
                }
                if old_span.is_none() {
                    continue;
                }
                result.base_moved |= base != self.merge_base;
                // The latest mark still governs a hunk whose content stayed the same.
                if span.key == mark.key {
                    continue;
                }
                let interdiff_hunks: Vec<_> = previous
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
                if interdiff_hunks.is_empty() {
                    continue;
                }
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

    fn has_blob(&self, object: &OsStr) -> Result<bool> {
        // The batch protocol reports missing objects separately from process failures.
        // NUL-delimited input also supports paths containing newlines.
        let object = object.as_bytes();
        let mut command = self.repo.git(self.git, "git cat-file").args([
            "cat-file",
            "--batch-check=%(objecttype)",
            "-z",
        ]);
        command.stdin = Some([object, b"\0"].concat());
        let answer = self.runner.run(&command)?;
        match answer.as_slice() {
            b"blob\n" => Ok(true),
            b"tree\n" | b"commit\n" | b"tag\n" => Ok(false),
            answer if answer.strip_suffix(b" missing\n") == Some(object) => Ok(false),
            _ => anyhow::bail!(t("interdiff.invalid_cat_file")),
        }
    }

    fn warn_object_probe(&self, error: &anyhow::Error) {
        self.runner.warn(&redact(&t_args(
            "interdiff.object_probe",
            &[("error", &format_args!("{error:#}"))],
        )));
    }

    pub(crate) fn warn_compare(&self, error: &anyhow::Error) {
        self.runner.warn(&redact(&t_args(
            "interdiff.compare_failed",
            &[("error", &format_args!("{error:#}"))],
        )));
    }

    pub fn diff_from(
        &self,
        path: &[u8],
        from: &str,
        attempted: &mut HashSet<String>,
    ) -> Result<PreviousVersion> {
        self.diff_from_paths(path, path, from, attempted)
    }

    pub fn diff_from_paths(
        &self,
        old_path: &[u8],
        path: &[u8],
        from: &str,
        attempted: &mut HashSet<String>,
    ) -> Result<PreviousVersion> {
        match self.try_diff_from(old_path, path, from, attempted) {
            Ok(previous) => Ok(previous),
            Err(error) => {
                self.warn_compare(&error);
                Ok(PreviousVersion::Unavailable)
            }
        }
    }

    fn try_diff_from(
        &self,
        old_path: &[u8],
        path: &[u8],
        from: &str,
        attempted: &mut HashSet<String>,
    ) -> Result<PreviousVersion> {
        let current_object = file_object(self.head, path);
        let current_object = OsStr::from_bytes(&current_object);
        if !self.has_blob(current_object)? {
            return Ok(PreviousVersion::NoBlob);
        }
        if !self.ensure_version(from, attempted) {
            return Ok(PreviousVersion::Unavailable);
        }
        let old_object = file_object(from, old_path);
        let old_object = OsStr::from_bytes(&old_object);
        if self.has_blob(old_object)? {
            return Ok(self.compare_blobs(path, from, old_object, current_object));
        }
        if old_path != path {
            return Ok(PreviousVersion::NoBlob);
        }
        // An explicit comparison can show a file added since its starting version.
        // Use the full tree diff to distinguish an addition from a rename.
        let files = self.repo.diff(self.runner, self.git, from, self.head)?;
        let Some(file) = files
            .iter()
            .find(|file| file.raw.path() == path && file.raw.status == Status::Added)
        else {
            return Ok(PreviousVersion::NoBlob);
        };
        match load_file(self.runner, self.git, self.repo, file)? {
            FileView::Text {
                old, new, layout, ..
            } => Ok(PreviousVersion::Available(Arc::new(PreviousDiff {
                head: from.into(),
                old,
                new,
                layout,
            }))),
            FileView::Binary => Ok(PreviousVersion::NoBlob),
        }
    }

    pub fn compare_from(
        &self,
        from: &CompareFrom,
        file: &FileChange,
        hunk_state: &HunkState,
        attempted: &mut HashSet<String>,
    ) -> Result<Option<Arc<PreviousDiff>>> {
        self.compare_from_with_note(from, file, hunk_state, attempted)
            .map(|(diff, _)| diff)
    }

    /// Supplies the note for the selected comparison, independently of the hunk's state.
    pub fn compare_from_with_note(
        &self,
        from: &CompareFrom,
        file: &FileChange,
        hunk_state: &HunkState,
        attempted: &mut HashSet<String>,
    ) -> Result<(Option<Arc<PreviousDiff>>, Option<Note>)> {
        let raw = &file.raw;
        let from = match from {
            CompareFrom::Last => {
                return Ok(match hunk_state {
                    HunkState::Changed { change, .. } => (Some(Arc::clone(&change.previous)), None),
                    HunkState::Note(note) => (None, Some(*note)),
                    _ => (None, None),
                });
            }
            CompareFrom::Pinned(sha) => sha.as_str(),
            CompareFrom::Main => self.merge_base,
        };
        if file.binary
            || raw.new_mode.is_gitlink()
            || matches!(raw.status, Status::Renamed(_))
            || !raw.has_new()
        {
            return Ok((None, None));
        }
        Ok(match self.diff_from(raw.path(), from, attempted)? {
            PreviousVersion::Available(diff) => (Some(diff), None),
            PreviousVersion::Unavailable => (None, Some(Note::PreviousVersionUnavailable)),
            PreviousVersion::NoBlob => (None, None),
        })
    }

    pub fn ensure_version(&self, head: &str, attempted: &mut HashSet<String>) -> bool {
        let head_key = head.to_ascii_lowercase();
        let available = self.available_heads.borrow().get(&head_key).copied();
        available.unwrap_or_else(|| {
            let available = self.repo.ensure_commit(
                self.runner,
                self.git,
                self.url,
                self.number,
                head,
                self.via.clone(),
                attempted,
            );
            self.available_heads
                .borrow_mut()
                .insert(head_key, available);
            available
        })
    }

    fn previous_diff(
        &self,
        path: &[u8],
        head: &str,
        current_object: &OsStr,
        ensure_version: impl FnOnce(&str) -> bool,
        check_cancelled: impl Fn() -> Result<()>,
    ) -> Result<PreviousVersion> {
        if !ensure_version(head) {
            return Ok(PreviousVersion::Unavailable);
        }
        check_cancelled()?;
        let object = file_object(head, path);
        let object = OsStr::from_bytes(&object);
        if !self.has_blob(object)? {
            return Ok(PreviousVersion::NoBlob);
        }
        check_cancelled()?;
        Ok(self.compare_blobs(path, head, object, current_object))
    }

    fn compare_blobs(
        &self,
        path: &[u8],
        head: &str,
        old_object: &OsStr,
        new_object: &OsStr,
    ) -> PreviousVersion {
        match self.blob_diff(path, head, old_object, new_object) {
            Ok(Some(previous)) => PreviousVersion::Available(previous),
            Ok(None) => PreviousVersion::NoBlob,
            Err(error) => {
                self.runner.warn(&redact(&t_args(
                    "interdiff.previous_diff",
                    &[("error", &format_args!("{error:#}"))],
                )));
                PreviousVersion::Unavailable
            }
        }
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
        anyhow::ensure!(files.len() <= 1, t("interdiff.multiple_files"));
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

    fn historical_layout(&self, path: &[u8], base: &str, head: &str) -> Option<Layout> {
        let mut cache = self.historical_files.borrow_mut();
        let files = cache.entry((base.into(), head.into())).or_insert_with(|| {
            if !is_oid(base) {
                self.runner.warn(t("interdiff.invalid_merge_base"));
                return None;
            }
            match self.repo.diff(self.runner, self.git, base, head) {
                Ok(files) => Some(files),
                Err(error) => {
                    self.warn_historical_layout(&error);
                    None
                }
            }
        });
        let file = files
            .as_ref()?
            .iter()
            .find(|file| file.raw.path() == path)?;
        if matches!(file.raw.status, Status::Renamed(_)) {
            return None;
        }
        match load_file(self.runner, self.git, self.repo, file) {
            Ok(FileView::Text { layout, .. }) => Some(layout),
            Ok(FileView::Binary) => None,
            Err(error) => {
                self.warn_historical_layout(&error);
                None
            }
        }
    }

    fn warn_historical_layout(&self, error: &anyhow::Error) {
        self.runner.warn(&redact(&t_args(
            "interdiff.historical_layout",
            &[("error", &format_args!("{error:#}"))],
        )));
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

pub(crate) fn hunk_ranges(layout: &Layout, span: &HunkSpan) -> Vec<Range<u32>> {
    let mut ranges: Vec<_> = change_ranges(layout, span).collect();
    if ranges.iter().any(|range| !range.is_empty()) {
        let start = span.new_start - 1;
        ranges.clear();
        ranges.push(start..start + span.new_len);
    }
    ranges
}

pub(crate) fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
    if a.is_empty() || b.is_empty() {
        a.start <= b.end && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}

pub(crate) fn map_range(layout: &Layout, range: &Range<u32>) -> Vec<Range<u32>> {
    map_range_inner(layout, range, false)
}

pub(crate) fn map_range_with_deletions(layout: &Layout, range: &Range<u32>) -> Vec<Range<u32>> {
    map_range_inner(layout, range, true)
}

fn map_range_inner(layout: &Layout, range: &Range<u32>, keep_deletions: bool) -> Vec<Range<u32>> {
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
                // A replacement is one unit in git's patch. Keep a pure deletion's
                // position when projecting a LEFT comment into its original commit.
                // An insertion within the range is included, but one at either edge is not.
                (range.start < old.end
                    && old.start < range.end
                    && (keep_deletions || !new.is_empty()))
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
