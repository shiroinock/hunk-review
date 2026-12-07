use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div, px,
};
use hunk_review_core::comments::{
    self, AnchorBlobs, CommentAnchor, GhSink, Placement, ReviewSink, Side, Thread, Threads,
    TimelineRow,
};
use hunk_review_core::i18n::{t, t_args, t_plural};
use hunk_review_core::proc::redact;
use hunk_review_core::session::Opened;
use lievre_gpui::tokens::{radius, space, text};
use lievre_gpui::ui::button::Badge;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::versions::short_sha;
use super::{DiffView, FileState, Review, Session, State, TabId};

mod blocks;
mod edit;
mod range;
mod refresh;
mod resolve;
mod section;
mod submission;
mod write;

#[derive(Default)]
pub(super) struct ReviewComments {
    writing: write::Writing,
    posted: edit::PostedComments,
    refresh: refresh::Refresh,
    read_generation: u64,
    read_task: Option<Task<()>>,
    threads: Option<Arc<Threads>>,
    known_reply_roots: HashMap<String, u64>,
    comment_versions: HashMap<String, bool>,
    read_failed: bool,
    placement_generation: u64,
    placement_task: Option<Task<()>>,
    retry_epoch: u64,
    placement_failed: Option<u64>,
    placement_stale: bool,
    placed: Option<Placed>,
    historical_task: Option<Task<()>>,
    historical_retry_epoch: u64,
    historical_failed: Option<u64>,
    comparison_column: Option<(usize, String)>,
    historical_matches: HashMap<usize, HashMap<String, Vec<bool>>>,
    targets: OnceCell<CommentTargets>,
    last_buried: Option<String>,
    section: Option<section::Section>,
    reveal: Option<Reveal>,
    block_revision: u64,
    panel_heights: RefCell<blocks::PanelHeightCache>,
    panel_typography: Option<blocks::PanelTypography>,
    expanded_resolved: HashSet<String>,
    show_resolved_list: bool,
    resolving: HashMap<String, (u64, Task<()>)>,
    resolve_failed: Option<&'static str>,
    resolve_read_pending: bool,
}

struct Placed {
    placement: Placement,
    locations: Vec<Vec<Target>>,
    file_lines: HashMap<usize, CommentFileLines>,
    anchors: Arc<AnchorBlobs>,
}

struct CommentFileLines {
    old: u32,
    new: u32,
}

#[derive(Default)]
struct CommentTargets {
    threads: Vec<CommentTarget>,
    buried_by_file: HashMap<usize, Vec<usize>>,
}

struct CommentTarget {
    destination: Option<ResolvedTarget>,
    buried: bool,
}

#[derive(Clone, Copy)]
struct ResolvedTarget {
    target: Target,
    row: Option<usize>,
    after: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    file: usize,
    side: ColumnSide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnSide {
    Old,
    New,
    Historical,
}

struct Reveal {
    thread: Thread,
    target: Option<Target>,
    comparison_hunk: Option<usize>,
    pending: bool,
    placement_generation: Option<u64>,
}

fn timeline_comment_preview(thread: &Thread) -> String {
    match thread.root() {
        Some(comment) if comment.minimized => section::hidden_label(comment),
        Some(comment) => comment.body.lines().next().unwrap_or_default().to_owned(),
        None => String::new(),
    }
}

fn comment_location_label(anchor: Option<&CommentAnchor>) -> String {
    let Some(anchor) = anchor else {
        return t("comments.file").to_owned();
    };
    let range = anchor.range();
    let start = range.start + 1;
    if range.len() <= 1 {
        format!("L{start}")
    } else {
        format!("L{start}–{}", range.end)
    }
}

fn extra_version_rows(threads: &[Thread], placement: &Placement) -> Vec<TimelineRow> {
    let mut kept = HashMap::new();
    let mut unavailable = false;
    for (thread, placed) in threads.iter().zip(&placement.threads) {
        match &placed.row {
            TimelineRow::Kept(sha) => {
                let time = thread
                    .comments
                    .first()
                    .and_then(|comment| comment.timestamp());
                let order = (time.is_none(), time);
                kept.entry(sha)
                    .and_modify(|earliest| *earliest = order.min(*earliest))
                    .or_insert(order);
            }
            TimelineRow::Unavailable => unavailable = true,
            TimelineRow::Commit(_) => {}
        }
    }
    let mut kept: Vec<_> = kept.into_iter().collect();
    kept.sort_unstable_by_key(|&(sha, time)| (time, sha));
    kept.into_iter()
        .map(|(sha, _)| TimelineRow::Kept(sha.clone()))
        .chain(unavailable.then_some(TimelineRow::Unavailable))
        .collect()
}

fn warn_comments(session: &Session, key: &str, error: &anyhow::Error) {
    session.runner.warn(&redact(&t_args(
        key,
        &[("error", &format_args!("{error:#}"))],
    )));
}

fn fetch_review_comments(
    sink: &dyn ReviewSink,
    opened: &Opened,
    session: &Session,
    automatic: bool,
) -> anyhow::Result<(Threads, HashMap<String, bool>)> {
    let threads = if automatic {
        sink.threads_for_refresh(&opened.pr)?
    } else {
        sink.threads_with_pending(&opened.pr)?
    };
    let versions = retain_comment_versions(&threads, opened, session);
    Ok((threads, versions))
}

fn retain_comment_versions(
    threads: &Threads,
    opened: &Opened,
    session: &Session,
) -> HashMap<String, bool> {
    let url = opened.pr.https_url();
    let review = opened.interdiff(session, &url);
    opened.with_attempted(|attempted| comments::retain_commits(threads, &review, attempted));

    threads
        .threads
        .iter()
        .filter_map(|thread| thread.commit.as_deref())
        .filter(|oid| hunk_review_core::pr::is_oid(oid))
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|oid| {
            let available = opened
                .repo
                .rev_parse(&session.runner, &session.git, oid)
                .is_some();
            (oid.to_owned(), available)
        })
        .collect()
}

fn place(
    threads: &Threads,
    timeline: &hunk_review_core::timeline::Timeline,
    opened: &Opened,
    session: &super::Session,
) -> anyhow::Result<Placed> {
    let paths: HashSet<_> = threads
        .threads
        .iter()
        .map(|thread| thread.path.as_bytes())
        .collect();
    let mut columns = Vec::new();
    let mut targets = Vec::new();
    for (file, change) in opened.files.iter().enumerate() {
        if change.binary {
            continue;
        }
        let raw = &change.raw;
        let mut add = |version, path, side| {
            if paths.contains(path) {
                columns.push((version, path));
                targets.push(Target { file, side });
            }
        };
        if raw.has_new() {
            add(opened.shown_head(), raw.path(), ColumnSide::New);
        }
        if raw.has_old() {
            add(&opened.merge_base, &raw.old_path, ColumnSide::Old);
        }
    }
    let url = opened.pr.https_url();
    let review = opened.interdiff(session, &url);
    let (placement, anchors) = comments::place_with_anchors(
        threads,
        timeline,
        &review,
        &opened.info.base_ref_oid,
        &columns,
    )?;
    let locations: Vec<Vec<Target>> = placement
        .threads
        .iter()
        .map(|thread| {
            thread
                .columns
                .iter()
                .zip(&targets)
                .filter_map(|(matches, target)| matches.then_some(*target))
                .collect()
        })
        .collect();
    let files: HashSet<_> = locations
        .iter()
        .flatten()
        .map(|target| target.file)
        .collect();
    let file_lines = files
        .into_iter()
        .filter_map(|file| {
            use hunk_review_core::hunk::Block;
            use hunk_review_core::session::FileView;

            let FileView::Text { layout, .. } =
                opened.load_file(session, &opened.files[file]).ok()?
            else {
                return None;
            };
            // Both columns include all lines, including context outside hunks.
            let lines = match layout.blocks.last() {
                Some(Block::Context { old, new } | Block::Change { old, new }) => {
                    CommentFileLines {
                        old: old.end,
                        new: new.end,
                    }
                }
                None => CommentFileLines { old: 0, new: 0 },
            };
            Some((file, lines))
        })
        .collect();
    Ok(Placed {
        placement,
        locations,
        file_lines,
        anchors: Arc::new(anchors),
    })
}

impl Review {
    pub(super) fn cancel_comment_read(&mut self) {
        self.comments.read_generation += 1;
        self.comments.read_task = None;
    }

    pub(super) fn read_comments_during_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.comments.resolving.is_empty() {
            self.read_comments(cx);
        }
    }

    pub(super) fn read_comments(&mut self, cx: &mut Context<Self>) {
        if self.comments.posted.sending()
            || (self.comments.posted.verifying() && self.comments.read_task.is_some())
        {
            return;
        }
        if self
            .comments
            .resolving
            .values()
            .any(|(generation, _)| *generation == self.generation)
        {
            self.comments.resolve_read_pending = true;
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        let session = self.session.clone();
        self.comments.resolve_read_pending = false;
        self.cancel_comment_read();
        self.cancel_auto_comment_read();
        let read_order = self
            .comments
            .refresh
            .begin_graphql(cx.background_executor().now());
        let started = std::time::SystemTime::now();
        let generation = self.comments.read_generation;
        let task = cx.background_executor().spawn(async move {
            let sink = GhSink {
                runner: &session.runner,
                gh: &session.gh,
            };
            fetch_review_comments(&sink, &opened, &session, false)
        });
        self.comments.read_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.comments.read_generation != generation {
                    return;
                }
                this.comments.read_task = None;
                if this.comments.refresh.read_is_stale(read_order) {
                    if this.comments.posted.verifying() {
                        this.read_comments_for_drafts(cx);
                    }
                    this.schedule_comment_refresh(cx);
                    cx.notify();
                    return;
                }
                let install = this.finish_posted_read(&result, cx);
                match result {
                    Ok((threads, versions)) if install => {
                        this.install_manual_comment_read(
                            read_order, started, threads, versions, cx,
                        );
                    }
                    Ok(_) => {
                        this.comments.posted.deferred_read = true;
                        this.comments.read_failed = false;
                    }
                    Err(error) => {
                        this.comments.read_failed = true;
                        this.comments.refresh.clear_comment_etags();
                        warn_comments(&this.session, "comments.error", &error);
                    }
                }
                this.sync_comment_placement(cx);
                this.schedule_comment_refresh(cx);
                cx.notify();
            });
        }));
    }

    pub(super) fn invalidate_thread_controls(&mut self) {
        self.comments.block_revision += 1;
    }

    /// Update thread details and report whether the placement was invalidated.
    fn update_comment_threads(&mut self, threads: Threads, cx: &mut Context<Self>) -> bool {
        self.comments.refresh.raw_threads = None;
        let previous = self.comments.threads.as_deref();
        if previous == Some(&threads) {
            return false;
        }
        self.comments.known_reply_roots = threads
            .threads
            .iter()
            .filter_map(|thread| {
                let root = if thread.rootless == comments::Rootless::Unknown {
                    self.comments
                        .known_reply_roots
                        .get(&thread.id)
                        .copied()
                        .or_else(|| {
                            previous?
                                .threads
                                .iter()
                                .find(|previous| previous.id == thread.id)
                                .and_then(write::thread_root)
                        })
                } else {
                    write::thread_root(thread)
                }?;
                Some((thread.id.clone(), root))
            })
            .collect();
        let same_placement = previous.is_some_and(|previous| {
            previous.viewer == threads.viewer
                && previous.threads.len() == threads.threads.len()
                && previous
                    .threads
                    .iter()
                    .zip(&threads.threads)
                    .all(|(old, new)| {
                        old.id == new.id
                            && old.path == new.path
                            && old.anchor == new.anchor
                            && old.commit == new.commit
                            && old.comments == new.comments
                    })
        });
        self.comments.expanded_resolved.retain(|id| {
            threads
                .threads
                .iter()
                .any(|thread| thread.resolved && &thread.id == id)
        });
        if threads.resolution_counts().0 == 0 {
            self.comments.show_resolved_list = false;
        }
        self.refresh_comment_view(&threads, cx);
        self.comments
            .panel_heights
            .get_mut()
            .retain_threads(&threads.threads);
        self.comments.threads = Some(Arc::new(threads));
        if same_placement {
            self.update_placement_resolution_counts();
            self.invalidate_comment_targets();
        } else {
            self.invalidate_comment_placement();
        }
        !same_placement
    }

    fn update_placement_resolution_counts(&mut self) {
        let (resolved, unresolved) = self.comment_resolution_counts();
        if let Some(placed) = &mut self.comments.placed {
            placed.placement.resolved = resolved;
            placed.placement.unresolved = unresolved;
        }
    }

    fn comment_resolution_counts(&self) -> (usize, usize) {
        self.comments
            .threads
            .as_deref()
            .map_or((0, 0), Threads::resolution_counts)
    }

    pub(super) fn comment_version_available(&self, sha: &str) -> Option<bool> {
        self.comments.comment_versions.get(sha).copied()
    }

    pub(super) fn invalidate_comment_placement(&mut self) {
        self.comments.placed = None;
        self.refresh_comment_placement();
    }

    pub(super) fn refresh_comment_placement(&mut self) {
        self.invalidate_comment_targets();
        if self
            .comments
            .reveal
            .as_ref()
            .is_some_and(|reveal| reveal.placement_generation.is_some())
        {
            self.comments.reveal = None;
        }
        self.comments.placement_generation += 1;
        self.comments.placement_task = None;
        self.comments.placement_failed = None;
        self.comments.placement_stale = true;
        self.invalidate_historical_matches();
    }

    fn invalidate_historical_matches(&mut self) {
        self.comments.historical_task = None;
        self.comments.historical_failed = None;
        self.comments.historical_matches.clear();
    }

    pub(super) fn retry_comment_placement(&mut self) {
        self.comments.retry_epoch += 1;
    }

    pub(super) fn retry_historical_comments(&mut self) {
        self.comments.historical_retry_epoch += 1;
    }

    pub(super) fn sync_comment_placement(&mut self, cx: &mut Context<Self>) {
        let comparison = self.comment_comparison();
        let previous = self
            .comments
            .comparison_column
            .as_ref()
            .map(|(file, sha)| (*file, sha.as_str()));
        if comparison != previous {
            self.comments.comparison_column = comparison.map(|(file, sha)| (file, sha.to_owned()));
            self.retry_historical_comments();
        }
        if self.comments.placed.is_some()
            && (!self.comments.placement_stale || self.comment_placement_failed())
        {
            self.sync_historical_comments(cx);
            return;
        }
        let (State::Ready(ready), Some(threads), Some(timeline)) =
            (&self.state, &self.comments.threads, &self.timeline)
        else {
            return;
        };
        let attempt = self.comments.retry_epoch;
        if self.comments.placement_task.is_some() || self.comments.placement_failed == Some(attempt)
        {
            return;
        }
        let generation = self.comments.placement_generation;
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let threads = threads.clone();
        let timeline = timeline.clone();
        let task = cx
            .background_executor()
            .spawn(async move { place(&threads, &timeline, &opened, &session) });
        self.comments.placement_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.comments.placement_generation != generation {
                    return;
                }
                this.comments.placement_task = None;
                match result {
                    Ok(placed) => {
                        // A failed placement can leave historical matches for the old anchors.
                        this.comments.placement_generation += 1;
                        this.invalidate_historical_matches();
                        this.comments.placement_stale = false;
                        this.comments.placement_failed = None;
                        this.comments.placed = Some(placed);
                        this.update_placement_resolution_counts();
                        this.invalidate_comment_targets();
                    }
                    Err(error) => {
                        this.comments.placement_failed = Some(attempt);
                        // Rebuild any blocks installed with provisional thread rows.
                        this.comments.block_revision += 1;
                        if this.comments.placed.is_none()
                            && this
                                .comments
                                .reveal
                                .as_ref()
                                .is_some_and(|reveal| reveal.pending && reveal.target.is_none())
                        {
                            this.comments.reveal = None;
                        }
                        warn_comments(&this.session, "comments.place_failed", &error);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn sync_historical_comments(&mut self, cx: &mut Context<Self>) {
        let (State::Ready(ready), Some(placed), Some((file, sha))) = (
            &self.state,
            &self.comments.placed,
            self.comment_comparison(),
        ) else {
            return;
        };
        let attempt = self.comments.historical_retry_epoch;
        if self.comments.historical_task.is_some()
            || self.comments.historical_failed == Some(attempt)
            || self
                .comments
                .historical_matches
                .get(&file)
                .is_some_and(|versions| versions.contains_key(sha))
        {
            return;
        }
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let anchors = placed.anchors.clone();
        let sha = sha.to_owned();
        let version = sha.clone();
        let generation = self.comments.placement_generation;
        let task = cx.background_executor().spawn(async move {
            let url = opened.pr.https_url();
            let review = opened.interdiff(&session, &url);
            anchors.column_matches(&review, &version, opened.files[file].raw.path())
        });
        self.comments.historical_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.comments.placement_generation != generation {
                    return;
                }
                this.comments.historical_task = None;
                match result {
                    Ok(matches) => {
                        this.comments.historical_failed = None;
                        this.comments
                            .historical_matches
                            .entry(file)
                            .or_default()
                            .insert(sha, matches);
                        this.invalidate_comment_targets();
                    }
                    Err(error) => {
                        this.comments.historical_failed = Some(attempt);
                        warn_comments(&this.session, "comments.historical_failed", &error);
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn comments_warning(&self, cx: &Context<Self>) -> Option<AnyElement> {
        (self.comments.read_failed
            || self.comments.placement_failed == Some(self.comments.retry_epoch)
            || (self.comments.historical_failed == Some(self.comments.historical_retry_epoch)
                && self.comment_comparison().is_some())
            || (self.comments.threads.is_some() && self.timeline_failed && self.timeline.is_none()))
        .then(|| {
            let p = cx.palette();
            div()
                .id("comments-unavailable")
                .debug_selector(|| "comments-unavailable".into())
                .px(px(space::S3))
                .py(px(space::S2))
                .bg(hsla(p.warning_soft))
                .text_color(hsla(p.warning))
                .child(t("comments.unavailable"))
                .into_any_element()
        })
    }

    fn threads(&self) -> &[Thread] {
        self.comments
            .threads
            .as_ref()
            .map_or(&[], |threads| &threads.threads)
    }

    #[cfg(any(feature = "capture", test))]
    pub(crate) fn capture_comments_settled(&self) -> bool {
        self.comments.read_task.is_none()
            && self.timeline_task.is_none()
            && (self.comments.threads.is_none()
                || self.timeline.is_none()
                || !self.comment_placement_is_loading())
    }

    /// The comparison's column of the shown file and its comments are loaded.
    /// The PR's comments are waited for once before the files, not here: after
    /// that wait times out, files are shot without their placed threads.
    #[cfg(feature = "capture")]
    pub(crate) fn capture_file_settled(&self) -> bool {
        let catching_up = match &self.state {
            State::Ready(ready) => {
                self.timeline.is_some()
                    && ready
                        .selected
                        .is_some_and(|i| ready.catchup_pending.contains(&i))
            }
            _ => false,
        };
        !catching_up && self.comments.historical_task.is_none() && !self.comparison_is_loading()
    }

    #[cfg(any(feature = "capture", test))]
    pub(crate) fn open_capture_thread(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (thread, _) = self
            .threads()
            .iter()
            .enumerate()
            .filter(|(_, thread)| !thread.resolved && !thread.root_pending())
            .nth(index)
            .ok_or_else(|| t_args("capture.missing_thread", &[("thread", &index)]))?;
        if self.comments.placed.is_none() && self.timeline.is_some() {
            self.open_comment_section(self.threads()[thread].clone(), cx);
        } else {
            self.open_thread(thread, cx);
        }
        self.capture_thread_ready()
            .map(|_| ())
            .ok_or_else(|| t_args("capture.thread_unavailable", &[("thread", &index)]))
    }

    /// None if opening the thread failed or the thread view closed.
    #[cfg(any(feature = "capture", test))]
    pub(crate) fn capture_thread_ready(&self) -> Option<bool> {
        if let Some(section) = &self.comments.section {
            return Some(section.loaded());
        }
        self.comments.reveal.as_ref().map(|reveal| !reveal.pending)
    }

    pub(super) fn invalidate_comment_targets(&mut self) {
        self.comments.targets.take();
        self.comments.block_revision += 1;
    }

    fn comment_targets(&self, cx: &App) -> &CommentTargets {
        // Placement, file loads and comparison splices clear this when row indices change.
        self.comments
            .targets
            .get_or_init(|| self.collect_comment_targets(cx))
    }

    fn collect_comment_targets(&self, cx: &App) -> CommentTargets {
        let (State::Ready(ready), Some(placed)) = (&self.state, &self.comments.placed) else {
            return CommentTargets::default();
        };
        let mut files_by_path = HashMap::<&[u8], Vec<usize>>::new();
        for (file, change) in ready.opened.files.iter().enumerate() {
            let raw = &change.raw;
            files_by_path.entry(raw.path()).or_default().push(file);
            if raw.old_path != raw.path() {
                files_by_path.entry(&raw.old_path).or_default().push(file);
            }
        }
        let mut targets = CommentTargets::default();
        for (index, thread) in self.threads().iter().enumerate() {
            let location = self.resolve_comment_target(index, thread, ready, placed, cx);
            if !thread.resolved
                && location.buried
                && let Some(files) = files_by_path.get(thread.path.as_bytes())
            {
                for &file in files {
                    targets.buried_by_file.entry(file).or_default().push(index);
                }
            }
            targets.threads.push(location);
        }
        for buried in targets.buried_by_file.values_mut() {
            buried.sort_by_key(|&index| {
                let thread = &self.threads()[index];
                let range = thread.anchor.as_ref().map(|anchor| {
                    let range = anchor.range();
                    (range.start, range.end)
                });
                (&thread.path, range)
            });
        }
        targets
    }

    fn target(&self, index: usize, cx: &App) -> Option<Target> {
        self.comment_targets(cx)
            .threads
            .get(index)?
            .destination
            .map(|resolved| resolved.target)
    }

    fn resolve_comment_target(
        &self,
        index: usize,
        thread: &Thread,
        ready: &super::Ready,
        placed: &Placed,
        cx: &App,
    ) -> CommentTarget {
        let anchor = thread.anchor.as_ref();
        let historical = self.comment_comparison().and_then(|(file, sha)| {
            self.comments
                .historical_matches
                .get(&file)?
                .get(sha)?
                .get(index)
                .copied()
                .filter(|matches| *matches)
                .map(|_| Target {
                    file,
                    side: ColumnSide::Historical,
                })
        });
        let resolve = |target: Target| {
            let (row, after) = match (ready.files.get(&target.file), anchor) {
                (Some(FileState::Shown { view, .. }), Some(anchor)) => {
                    let row = self.anchor_row(view, target, anchor.range().start + 1, cx);
                    let after = self.block_anchor_row(view, target, anchor.end, cx);
                    if row.is_none() && after.is_none() {
                        return None;
                    }
                    (row, after)
                }
                _ => (None, None),
            };
            if target.side == ColumnSide::Historical && row.is_none() && after.is_none() {
                return None;
            }
            let lines = placed.file_lines.get(&target.file);
            let end = match target.side {
                ColumnSide::Old => lines.map(|lines| lines.old),
                ColumnSide::New => lines.map(|lines| lines.new),
                ColumnSide::Historical => None,
            };
            if anchor
                .zip(end)
                .is_some_and(|(anchor, end)| anchor.range().start >= end)
            {
                return None;
            }
            Some(ResolvedTarget { target, row, after })
        };
        let preferred = match anchor.map(|anchor| anchor.side) {
            Some(Side::Left) => ColumnSide::Old,
            _ => ColumnSide::New,
        };
        let normal = placed.locations[index]
            .iter()
            .copied()
            .filter_map(resolve)
            .min_by_key(|resolved| (resolved.after.is_none(), resolved.target.side != preferred));
        let historical = historical.and_then(resolve);
        CommentTarget {
            destination: normal.or(historical),
            buried: normal.is_none() && !thread.root_pending(),
        }
    }

    fn anchor_row(&self, view: &DiffView, target: Target, line: u32, cx: &App) -> Option<usize> {
        match target.side {
            ColumnSide::Old => {
                let State::Ready(ready) = &self.state else {
                    return None;
                };
                let Some(FileState::Shown {
                    normal: Some(normal),
                    ..
                }) = ready.files.get(&target.file)
                else {
                    return view.diff(cx).row_of_old(line);
                };
                Some(self.comment_base_row(target.file, normal.diff.row_of_old(line)?))
            }
            ColumnSide::New => view.diff(cx).row_of_new(line).or_else(|| {
                let State::Ready(ready) = &self.state else {
                    return None;
                };
                let FileState::Shown {
                    normal: Some(normal),
                    ..
                } = ready.files.get(&target.file)?
                else {
                    return None;
                };
                Some(self.comment_base_row(target.file, normal.diff.row_of_new(line)?))
            }),
            ColumnSide::Historical => self.comment_historical_row(target.file, line),
        }
    }

    fn open_thread(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.guard_write(
            format!("open-thread-{index}"),
            move |this, cx| this.open_thread(index, cx),
            cx,
        ) {
            return;
        }
        let Some(thread) = self.threads().get(index).cloned() else {
            return;
        };
        if self.comments.placed.is_none() {
            if self.timeline.is_none() {
                return;
            }
            self.leave_comment_view(cx);
            self.deferred_navigation = None;
            self.comments.reveal = Some(Reveal {
                thread,
                target: None,
                comparison_hunk: None,
                pending: true,
                placement_generation: Some(self.comments.placement_generation),
            });
            if self.comments.placement_failed == Some(self.comments.retry_epoch) {
                self.retry_comment_placement();
                self.sync_comment_placement(cx);
            }
            cx.notify();
            return;
        }
        if let Some(target) = self.target(index, cx) {
            let comparison_hunk = (target.side == ColumnSide::Historical)
                .then(|| self.selected_comparison_hunk(cx))
                .flatten();
            self.leave_comment_view(cx);
            self.deferred_navigation = None;
            self.open_file(target.file, cx);
            self.comments.reveal = Some(Reveal {
                thread,
                target: Some(target),
                comparison_hunk,
                pending: true,
                placement_generation: None,
            });
            cx.notify();
        } else if self.timeline.is_some() {
            self.open_comment_section(thread, cx);
        }
    }

    pub(super) fn cancel_pending_comment_reveal(&mut self, cx: &mut Context<Self>) {
        if self
            .comments
            .reveal
            .as_ref()
            .is_some_and(|reveal| reveal.pending)
        {
            self.comments.reveal = None;
            cx.notify();
        }
    }

    pub(super) fn finish_comment_reveal(&mut self, cx: &mut Context<Self>) {
        if self.in_comment_section() || self.writing_is_open() {
            return;
        }
        let Some(reveal) = self.comments.reveal.as_ref() else {
            return;
        };
        if !reveal.pending && self.posted_controls(&reveal.thread, cx).active() {
            return;
        }
        if !reveal.pending
            && !reveal
                .target
                .is_some_and(|target| target.side == ColumnSide::Historical)
        {
            return;
        }
        if !reveal.pending
            && let (Some(opened), Some(current)) =
                (reveal.comparison_hunk, self.selected_comparison_hunk(cx))
            && opened != current
        {
            self.comments.reveal = None;
            return;
        }
        if self.comment_placement_is_loading() {
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let index = self
            .threads()
            .iter()
            .position(|thread| thread.id == reveal.thread.id);
        let Some(target) = reveal.target else {
            if let Some(index) = index {
                self.comments.reveal = None;
                self.open_thread(index, cx);
            }
            return;
        };
        let destination =
            index.and_then(|index| self.comment_targets(cx).threads.get(index)?.destination);
        let thread = &reveal.thread;
        if !reveal.pending {
            if target.side == ColumnSide::Historical
                && !destination.is_some_and(|destination| destination.target == target)
            {
                // The column or its comment placement can be rebuilt independently.
                if matches!(
                    ready.files.get(&target.file),
                    None | Some(FileState::Loading)
                ) || self.historical_reveal_is_loading(target.file)
                    || self.comparison_is_loading()
                {
                    return;
                }
                if self.timeline.is_some() {
                    self.open_comment_section(thread.clone(), cx);
                } else {
                    self.comments.reveal = None;
                }
            }
            return;
        }
        if target.side == ColumnSide::Historical
            && self.comments.placed.is_some()
            && (self.historical_reveal_is_loading(target.file) || self.comparison_is_loading())
        {
            return;
        }
        let latest = destination.map_or(target, |destination| destination.target);
        if latest.file != target.file {
            let mut reveal = self.comments.reveal.take().unwrap();
            self.open_file(latest.file, cx);
            reveal.target = Some(latest);
            self.comments.reveal = Some(reveal);
            cx.notify();
            return;
        }
        let revealed = match ready.files.get(&latest.file) {
            None | Some(FileState::Loading) => return,
            Some(FileState::Shown { view, .. }) => {
                let rows = view.diff(cx).rows.len();
                if let Some(destination) = destination {
                    let scroll = view.scroll(cx);
                    let draw = |row: Option<usize>| {
                        row.and_then(|row| view.drawn_row(row.min(rows.saturating_sub(1)), cx))
                    };
                    let first = draw(destination.row);
                    let top = if let Some(block) = self.thread_block_rows(view, thread) {
                        let height = scroll.0.borrow().base_handle.bounds().size.height;
                        // A newly opened diff may not have been laid out yet.
                        let height = if height > px(0.0) {
                            height
                        } else {
                            self.list_body_height(view)
                        };
                        blocks::thread_reveal_top(first, draw(destination.after), block.end, height)
                    } else {
                        first.or_else(|| draw(destination.after))
                    };
                    if let Some(top) = top {
                        scroll.scroll_to_item_strict(top, gpui::ScrollStrategy::Top);
                        true
                    } else {
                        latest.side != ColumnSide::Historical
                    }
                } else {
                    // Matching content can still have an empty displayed diff.
                    rows == 0
                        && index
                            .and_then(|index| self.comments.placed.as_ref()?.locations.get(index))
                            .is_some_and(|locations| locations.contains(&latest))
                }
            }
            _ => false,
        };
        if revealed {
            let comparison_hunk = (latest.side == ColumnSide::Historical)
                .then(|| self.selected_comparison_hunk(cx))
                .flatten();
            if let Some(reveal) = &mut self.comments.reveal {
                reveal.target = Some(latest);
                reveal.comparison_hunk = comparison_hunk;
                reveal.pending = false;
            }
        } else if self.timeline.is_some() {
            self.open_comment_section(thread.clone(), cx);
        } else {
            self.comments.reveal = None;
        }
    }

    fn comment_placement_failed(&self) -> bool {
        self.comments.placement_failed == Some(self.comments.retry_epoch)
    }

    fn comment_placement_is_loading(&self) -> bool {
        !self.comment_placement_failed()
            && (self.comments.placed.is_none()
                || self.comments.placement_stale
                || self.comments.placement_task.is_some())
    }

    fn historical_reveal_is_loading(&self, file: usize) -> bool {
        self.comment_comparison().is_some_and(|(compared, sha)| {
            compared == file
                && (self.comment_placement_is_loading()
                    || self.comments.historical_task.is_some()
                    || (self.comments.placed.is_some()
                        && self.comments.historical_failed
                            != Some(self.comments.historical_retry_epoch)
                        && !self
                            .comments
                            .historical_matches
                            .get(&file)
                            .is_some_and(|versions| versions.contains_key(sha))))
        })
    }

    pub(super) fn revealed_thread(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let reveal = self
            .comments
            .reveal
            .as_ref()
            .filter(|reveal| !reveal.pending)?;
        if let State::Ready(ready) = &self.state
            && let Some(target) = reveal.target
            && let Some(FileState::Shown { view, .. }) = ready.files.get(&target.file)
            && (self.thread_block_rows(view, &reveal.thread).is_some()
                || ((self.comment_placement_is_loading() || self.comments.placed.is_none())
                    && self
                        .installed_thread_block_rows(view, &reveal.thread)
                        .is_some())
                || (target.side == ColumnSide::Historical
                    && self.historical_reveal_is_loading(target.file)))
        {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .child(section::thread_panel(
                    &reveal.thread,
                    None,
                    self.thread_controls(&reveal.thread, false, cx),
                    cx,
                ))
                .children(self.fallback_thread_drafts(&reveal.thread, cx))
                .into_any_element(),
        )
    }

    fn buried_in_file(&self, cx: &App) -> Option<&[usize]> {
        self.timeline.as_ref()?;
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let Some(TabId::Pr(file)) = ready.active_tab() else {
            return None;
        };
        self.comment_targets(cx)
            .buried_by_file
            .get(&file)
            .map(Vec::as_slice)
    }

    pub(super) fn has_openable_comment(&self, cx: &App) -> bool {
        self.buried_in_file(cx).is_some()
    }

    pub(super) fn open_buried(&mut self, cx: &mut Context<Self>) {
        let Some(buried) = self.buried_in_file(cx) else {
            return;
        };
        let next = self
            .comments
            .last_buried
            .as_ref()
            .and_then(|id| {
                buried
                    .iter()
                    .position(|&index| self.threads()[index].id == *id)
            })
            .map_or(0, |position| (position + 1) % buried.len());
        let thread = self.threads()[buried[next]].clone();
        self.comments.last_buried = Some(thread.id.clone());
        self.open_comment_section(thread, cx);
    }

    pub(super) fn buried_pill(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let count = self.buried_in_file(cx)?.len();
        (count > 0).then(|| {
            let p = *cx.palette();
            div()
                .id("comments-buried-pill")
                .debug_selector(|| "comments-buried-pill".into())
                .role(gpui::Role::Button)
                .cursor_pointer()
                .flex_none()
                .self_start()
                .px(px(space::S3))
                .py(px(space::S1))
                .rounded_full()
                .border_1()
                .border_dashed()
                .border_color(hsla(p.muted))
                .hover(move |row| row.bg(hsla(p.frame_hover)))
                .child(t_args("comments.buried_open", &[("count", &count)]))
                .on_click(cx.listener(|this, _, _, cx| this.open_buried(cx)))
                .into_any_element()
        })
    }

    pub(super) fn comment_progress(&self) -> Option<gpui::Div> {
        self.comment_progress_label()
            .map(|label| div().child(label))
    }

    fn comment_progress_label(&self) -> Option<String> {
        let (resolved, unresolved) = self.comment_resolution_counts();
        let total = resolved + unresolved;
        (total > 0).then(|| {
            t_plural(
                "comments.progress",
                total as u64,
                &[("resolved", &resolved)],
            )
        })
    }

    fn timeline_indices<'a>(&'a self, row: &'a TimelineRow) -> impl Iterator<Item = usize> + 'a {
        self.comments
            .placed
            .iter()
            .flat_map(|placed| &placed.placement.threads)
            .enumerate()
            .filter_map(move |(index, thread)| (&thread.row == row).then_some(index))
    }

    pub(super) fn timeline_comment_count(
        &self,
        row: &TimelineRow,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let count = self
            .timeline_indices(row)
            .filter(|&index| !self.threads()[index].root_pending())
            .count();
        (count > 0).then(|| {
            div()
                .flex_none()
                .text_color(hsla(cx.palette().muted))
                .child(t_plural("comments.timeline_count", count as u64, &[]))
        })
    }

    /// The threads and drafts placed on a timeline row, each with whether it is buried.
    pub(super) fn timeline_comment_items(
        &self,
        row: &TimelineRow,
        cx: &Context<Self>,
    ) -> Vec<(AnyElement, bool)> {
        let indices: Vec<_> = self.timeline_indices(row).collect();
        let drafts = self.drafts().filter(|draft| {
            let sha = match row {
                TimelineRow::Commit(sha) | TimelineRow::Kept(sha) => sha,
                TimelineRow::Unavailable => return false,
            };
            match draft {
                hunk_review_core::drafts::Draft::Comment { commit, .. } => commit == sha,
                hunk_review_core::drafts::Draft::Reply { reply_to, .. } => {
                    self.threads().iter().any(|thread| {
                        self.reply_root(thread) == Some(*reply_to)
                            && thread.commit.as_ref() == Some(sha)
                    })
                }
            }
        });
        let p = *cx.palette();
        let mut items: Vec<(AnyElement, bool)> = indices
            .into_iter()
            .map(|index| {
                let thread = &self.threads()[index];
                let buried = self.comment_targets(cx).threads[index].buried;
                let root = thread.root();
                let pending = thread.root_pending();
                let replies = thread
                    .comments
                    .iter()
                    .skip(1)
                    .filter(|reply| !reply.pending)
                    .count();
                let bubble = self
                    .thread_button("timeline-comment", index, self.timeline.is_some(), cx)
                    .px(px(space::S2))
                    .rounded(px(radius::MD))
                    .border_1()
                    .border_color(hsla(if buried { p.muted } else { p.border }))
                    .bg(hsla(if buried { p.surface_sunken } else { p.bg }))
                    .when(buried, |bubble| bubble.border_dashed())
                    .when(thread.resolved || pending, |bubble| bubble.opacity(0.65))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(80.0))
                            .truncate()
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(section::comment_author(root).to_owned()),
                    )
                    .when(thread.outdated, |bubble| {
                        bubble.child(section::outdated_badge(format!(
                            "timeline-comment-outdated-{index}"
                        )))
                    })
                    .when(pending, |bubble| {
                        bubble.child(section::pending_badge(format!(
                            "timeline-comment-pending-{index}"
                        )))
                    })
                    .children(buried.then(|| {
                        div()
                            .flex_none()
                            .text_color(hsla(p.muted))
                            .child(t("comments.buried"))
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(timeline_comment_preview(thread)),
                    )
                    .children((!pending && replies > 0).then(|| {
                        div()
                            .id(("comment-replies", index))
                            .debug_selector(move || format!("comment-replies-{index}"))
                            .flex_none()
                            .child(format!("+{replies}"))
                    }))
                    .children(thread.resolved.then(|| {
                        div()
                            .id(("comment-resolved", index))
                            .debug_selector(move || format!("comment-resolved-{index}"))
                            .child(Badge::new(t("comments.resolved")))
                    }));
                (bubble.into_any_element(), buried)
            })
            .collect();
        items.extend(
            drafts
                .map(|draft| (self.draft_list_entry(draft, cx), false))
                .collect::<Vec<_>>(),
        );
        items
    }

    fn thread_button(
        &self,
        id: &'static str,
        index: usize,
        enabled: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let thread_id = self.threads()[index].id.clone();
        let generation = self.comments.read_generation;
        let p = *cx.palette();
        div()
            .id((id, index))
            .debug_selector(move || format!("{id}-{index}"))
            .flex()
            .items_center()
            .gap(px(space::S2))
            .text_size(px(text::SM))
            .when(!enabled, |row| row.opacity(0.65))
            .when(enabled, |row| {
                row.role(gpui::Role::Button)
                    .cursor_pointer()
                    .hover(move |row| row.bg(hsla(p.frame_hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.comments.read_generation == generation
                            && this
                                .threads()
                                .get(index)
                                .is_some_and(|thread| thread.id == thread_id)
                        {
                            this.open_thread(index, cx);
                        }
                    }))
            })
    }

    /// Timeline rows for comment versions that are not commits on the timeline.
    pub(super) fn extra_timeline_rows(&self) -> Vec<TimelineRow> {
        self.comments
            .placed
            .as_ref()
            .map(|placed| extra_version_rows(self.threads(), &placed.placement))
            .unwrap_or_default()
    }

    pub(super) fn threads_group(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let threads = self.threads();
        let drafts = self
            .drafts()
            .map(|draft| self.draft_list_entry(draft, cx))
            .collect::<Vec<_>>();
        if threads.is_empty() && drafts.is_empty() {
            return None;
        }
        let (resolved, unresolved) = self.comment_resolution_counts();
        let pending = threads.len() - resolved - unresolved;
        let mut title = t_plural("comments.threads", unresolved as u64, &[]);
        if pending > 0 {
            title.push_str(&t_args("comments.pending_count", &[("count", &pending)]));
        }
        let p = *cx.palette();
        let show_resolved = self.comments.show_resolved_list;
        let entries = threads.iter().enumerate();
        let resolved_entry = |entry: &(usize, &Thread)| entry.1.resolved && !entry.1.root_pending();
        Some(
            div()
                .id("comment-threads")
                .debug_selector(|| "comment-threads".into())
                .child(
                    div()
                        .px(px(space::S4))
                        .py(px(space::S1))
                        .text_color(hsla(p.muted))
                        .child(title),
                )
                .children(
                    entries
                        .clone()
                        .filter(|entry| !resolved_entry(entry))
                        .map(|(index, thread)| self.thread_list_entry(index, thread, cx)),
                )
                .children((resolved > 0).then(|| {
                    div()
                        .id("comments-resolved-hidden")
                        .debug_selector(|| "comments-resolved-hidden".into())
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .px(px(space::S4))
                        .py(px(space::S1))
                        .text_color(hsla(p.muted))
                        .hover(move |row| row.bg(hsla(p.frame_hover)))
                        .child(t_args(
                            if show_resolved {
                                "comments.resolved_shown"
                            } else {
                                "comments.resolved_hidden"
                            },
                            &[("count", &resolved)],
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.comments.show_resolved_list = !this.comments.show_resolved_list;
                            cx.notify();
                        }))
                }))
                .children(
                    entries
                        .filter(resolved_entry)
                        .filter(|_| show_resolved)
                        .map(|(index, thread)| self.thread_list_entry(index, thread, cx)),
                )
                .children(drafts)
                .into_any_element(),
        )
    }

    fn thread_list_entry(
        &self,
        index: usize,
        thread: &Thread,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let root = thread.root();
        let location = comment_location_label(thread.anchor.as_ref());
        let buried = self
            .comment_targets(cx)
            .threads
            .get(index)
            .is_some_and(|location| location.buried);
        self.thread_button(
            "comment-thread",
            index,
            self.target(index, cx).is_some() || self.timeline.is_some(),
            cx,
        )
        .px(px(space::S4))
        .py(px(space::S1))
        .when(thread.resolved || thread.root_pending(), |row| {
            row.opacity(0.65)
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(thread.path.clone()),
        )
        .child(div().flex_none().child(location))
        .child(div().min_w_0().truncate().child(
            root.filter(|comment| comment.minimized).map_or_else(
                || section::comment_author(root).to_owned(),
                section::hidden_label,
            ),
        ))
        .when(thread.outdated, |row| {
            row.child(section::outdated_badge(format!("comment-outdated-{index}")))
        })
        .when(thread.root_pending(), |row| {
            row.child(section::pending_badge(format!("comment-pending-{index}")))
        })
        .children(buried.then(|| {
            div()
                .id(("comment-buried", index))
                .debug_selector(move || format!("comment-buried-{index}"))
                .child(Badge::new(t("comments.buried")))
        }))
    }
}
