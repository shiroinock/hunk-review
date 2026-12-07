use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, AvailableSpace, Context, EntityId, Global, InteractiveElement,
    IntoElement, ParentElement, Pixels, ScrollStrategy, StatefulInteractiveElement, Styled, Task,
    UniformListScrollHandle, Window, canvas, div, point, px, size, uniform_list,
};
use hunk_review_core::comments::{
    self, Comment, CommentAnchor, Fallback, FallbackRow, Side, SinceStatus, Thread, Threads,
};
use hunk_review_core::hunk::{Layout, Mode, Text};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::interdiff::PreviousVersion;
use hunk_review_core::session::{FileView, Opened};
use hunk_review_core::timeline::Timeline;
use lievre_gpui::core::diff::{FileDiff, Kind};
use lievre_gpui::tokens::{space, text, weight};
use lievre_gpui::ui::button::{Badge, Button, Size, Variant};
use lievre_gpui::ui::code_view::{NUMBER_GAP, ROW};
use lievre_gpui::ui::diff::BlockSide;
use lievre_gpui::ui::markdown::MarkdownText;
use lievre_gpui::ui::split::SplitDiff;
use lievre_gpui::ui::{ActiveTheme, hsla, mono, sans};

use crate::jump::BannerSpec;

use super::super::versions::short_sha;
use super::super::{DiffBlocks, DiffMode, DiffView, Review, Session, State, file_diff};
use super::blocks::{PANEL_MAX_HEIGHT, POSTED_PANEL_MAX_HEIGHT, ThreadControls, thread_reveal_top};
use super::warn_comments;

#[cfg(test)]
mod tests;

pub(super) struct Section {
    thread: Thread,
    now: String,
    content: Option<SectionContent>,
    refresh_scroll: Option<crate::scroll_anchor::ScrollAnchor>,
    _task: Task<()>,
}

struct SectionContent {
    version: Option<String>,
    view: SectionView,
    pr_diff: Option<FileDiff>,
    history: History,
    initial_scroll_done: Rc<Cell<bool>>,
}

enum SectionView {
    Diff(DiffView),
    Binary,
    Snippet {
        rows: Rc<Fallback>,
        right: Rc<Text>,
        scroll: UniformListScrollHandle,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct History {
    status: SinceStatus,
    target_path: Vec<u8>,
    commits: Vec<Change>,
    fallback: Option<FallbackReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackReason {
    OriginalMissing,
    ComparisonUnavailable,
}

#[derive(Clone, PartialEq, Eq)]
struct Change {
    sha: String,
    message: String,
    time: Option<String>,
}

enum LoadedView {
    Diff {
        version: String,
        diff: FileDiff,
        pr_diff: Option<FileDiff>,
    },
    Snippet {
        rows: Fallback,
        right: Text,
    },
    Binary {
        version: Option<String>,
    },
}

enum Blob {
    Missing,
    Text(Text),
    Binary,
}

fn read_blob(
    session: &Session,
    opened: &Opened,
    version: &str,
    path: &[u8],
) -> anyhow::Result<Blob> {
    let pathspec = [b":(literal)", path].concat();
    let output = session.runner.run(
        &session
            .git
            .local("git ls-tree", Some(&opened.repo.git_dir))
            .args(["ls-tree", "-z", "--full-tree", version, "--"])
            .arg(OsStr::from_bytes(&pathspec)),
    )?;
    if output.is_empty() {
        return Ok(Blob::Missing);
    }
    let entry = String::from_utf8_lossy(&output);
    let mut fields = entry
        .split('\t')
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let bytes = match (fields.next(), fields.next(), fields.next()) {
        (Some(_), Some("blob"), Some(oid)) => {
            opened
                .repo
                .content(&session.runner, &session.git, oid, Mode(0o100644))?
        }
        _ => return Ok(Blob::Binary),
    };
    let text = Text::new(bytes);
    Ok(if text.is_binary() {
        Blob::Binary
    } else {
        Blob::Text(text)
    })
}

fn fetch_section(
    session: &Session,
    opened: &Opened,
    timeline: &Timeline,
    thread: &Thread,
) -> anyhow::Result<(LoadedView, History)> {
    let url = opened.pr.https_url();
    let review = opened.interdiff(session, &url);
    let since = comments::since(thread, timeline, &review, &opened.info.base_ref_oid)?;
    let original_path = thread.path.as_bytes();
    let target_path = &since.target_path;
    let mut history = History {
        status: since.status,
        target_path: target_path.clone(),
        commits: Vec::new(),
        fallback: None,
    };
    if let Some(version) = since.anchor_version {
        let previous = opened.with_attempted(|attempted| {
            review.diff_from_paths(original_path, target_path, &version, attempted)
        })?;
        let diff = match previous {
            PreviousVersion::Available(previous) => {
                Some(file_diff(&previous.layout, &previous.old, &previous.new))
            }
            PreviousVersion::NoBlob => {
                let old = read_blob(session, opened, &version, original_path)?;
                let new = read_blob(session, opened, opened.shown_head(), target_path)?;
                let empty = Text::new(Vec::new());
                let (old, new) = match (&old, &new) {
                    (Blob::Binary, _) | (_, Blob::Binary) => {
                        return Ok((
                            LoadedView::Binary {
                                version: Some(version),
                            },
                            history,
                        ));
                    }
                    (Blob::Text(old), Blob::Missing) => (old, &empty),
                    (Blob::Missing, Blob::Text(new)) => (&empty, new),
                    _ => {
                        return Ok(snippet_fallback(
                            session,
                            opened,
                            thread,
                            target_path,
                            since.original_missing,
                        ));
                    }
                };
                Some(file_diff(&Layout::whole(target_path, old, new), old, new))
            }
            PreviousVersion::Unavailable => None,
        };
        if let Some(diff) = diff {
            if !since.commits.is_empty() {
                let mut env = hunk_review_core::repo::Git::local_env();
                env.set.push(("TZ".into(), "UTC".into()));
                let dates = session
                    .runner
                    .run(
                        &session
                            .git
                            .local("git log", Some(&opened.repo.git_dir))
                            .env(env)
                            .args([
                                "log",
                                "--no-walk",
                                "--no-show-signature",
                                "--date=iso-strict-local",
                                "--format=%H%x09%cd",
                            ])
                            .args(since.commits.iter().map(|commit| &commit.sha))
                            .arg("--"),
                    )
                    .unwrap_or_else(|error| {
                        warn_comments(session, "comments.history_dates_failed", &error);
                        Vec::new()
                    });
                let dates = String::from_utf8_lossy(&dates);
                let dates: HashMap<_, _> = dates
                    .lines()
                    .filter_map(|line| line.split_once('\t'))
                    .collect();
                history.commits = since
                    .commits
                    .into_iter()
                    .map(|commit| Change {
                        time: dates
                            .get(commit.sha.as_str())
                            .map(|time| (*time).to_owned()),
                        sha: commit.sha,
                        message: commit.subject,
                    })
                    .collect();
                history
                    .commits
                    .sort_by(|a, b| (a.time.is_none(), &a.time).cmp(&(b.time.is_none(), &b.time)));
            }
            let pr_diff = opened
                .files
                .iter()
                .find(|file| !file.binary && file.raw.path() == target_path)
                .and_then(|file| match opened.load_file(session, file).ok()? {
                    FileView::Text {
                        layout, old, new, ..
                    } => Some(file_diff(&layout, &old, &new)),
                    _ => None,
                });
            return Ok((
                LoadedView::Diff {
                    version,
                    diff,
                    pr_diff,
                },
                history,
            ));
        }
    }
    Ok(snippet_fallback(
        session,
        opened,
        thread,
        target_path,
        since.original_missing,
    ))
}

fn snippet_fallback(
    session: &Session,
    opened: &Opened,
    thread: &Thread,
    target_path: &[u8],
    original_missing: bool,
) -> (LoadedView, History) {
    let right =
        read_blob(session, opened, opened.shown_head(), target_path).unwrap_or_else(|error| {
            warn_comments(session, "comments.snippet_context_failed", &error);
            Blob::Missing
        });
    let history = History {
        status: SinceStatus::CheckByComparing,
        target_path: target_path.to_vec(),
        commits: Vec::new(),
        fallback: Some(if original_missing {
            FallbackReason::OriginalMissing
        } else {
            FallbackReason::ComparisonUnavailable
        }),
    };
    let right = match right {
        Blob::Text(right) => right,
        Blob::Missing => Text::new(Vec::new()),
        Blob::Binary => {
            return (
                LoadedView::Binary { version: None },
                History {
                    fallback: None,
                    ..history
                },
            );
        }
    };
    (
        LoadedView::Snippet {
            rows: comments::fallback_rows(thread, &right),
            right,
        },
        history,
    )
}

impl Review {
    pub(in crate::review) fn open_comment_section(
        &mut self,
        thread: Thread,
        cx: &mut Context<Self>,
    ) {
        let retry = thread.clone();
        if !self.guard_write(
            format!("comment-section-{}", thread.id),
            move |this, cx| this.open_comment_section(retry, cx),
            cx,
        ) {
            return;
        }
        self.begin_comment_section(thread, cx);
    }

    fn begin_comment_section(&mut self, thread: Thread, cx: &mut Context<Self>) {
        let (State::Ready(ready), Some(timeline)) = (&self.state, &self.timeline) else {
            return;
        };
        let opened = ready.opened.clone();
        let timeline = timeline.clone();
        let session = self.session.clone();
        let now = opened.shown_head().to_owned();
        let expected_now = now.clone();
        let expected_base = opened.merge_base.clone();
        self.comments.reveal = None;
        self.clear_all_hover(cx);
        self.clear_note(cx);
        self.deferred_navigation = None;
        let request = thread.clone();
        let task = cx.background_executor().spawn(async move {
            fetch_section(&session, &opened, &timeline, &request).unwrap_or_else(|error| {
                warn_comments(&session, "comments.section_failed", &error);
                snippet_fallback(&session, &opened, &request, request.path.as_bytes(), false)
            })
        });
        let id = thread.id.clone();
        self.comments.section = Some(Section {
            thread,
            now,
            content: None,
            refresh_scroll: None,
            _task: cx.spawn(async move |this, cx| {
                let (loaded, history) = task.await;
                let _ =
                    this.update(cx, |this, cx| {
                        if !matches!(&this.state, State::Ready(ready)
                        if ready.opened.shown_head() == expected_now
                            && ready.opened.merge_base == expected_base)
                        {
                            return;
                        }
                        let blocks = this.new_diff_blocks(DiffMode::Split, false);
                        if let Some(section) = this.comments.section.as_mut().filter(|section| {
                            section.thread.id == id && section.now == expected_now
                        }) {
                            section.show(loaded, history, blocks, cx);
                            cx.notify();
                        }
                    });
            }),
        });
        cx.notify();
    }

    pub(in crate::review) fn refresh_comment_view(
        &mut self,
        threads: &Threads,
        cx: &mut Context<Self>,
    ) {
        self.prune_expanded_hidden_comments(&threads.threads, cx);
        let find = |id: &str| threads.threads.iter().find(|thread| thread.id == id);
        if let Some(mut section) = self.comments.section.take() {
            if let Some(thread) = find(&section.thread.id) {
                if same_anchor(&section.thread, thread) {
                    section.thread = thread.clone();
                    self.comments.section = Some(section);
                } else if self.timeline.is_some() {
                    let scroll = section.refresh_scroll.take().or_else(|| {
                        let SectionView::Diff(view) = &section.content.as_ref()?.view else {
                            return None;
                        };
                        Some(crate::scroll_anchor::ScrollAnchor::new(
                            &view.diff(cx).rows,
                            view.top_diff_row(cx),
                        ))
                    });
                    self.begin_comment_section(thread.clone(), cx);
                    if let Some(section) = &mut self.comments.section {
                        section.refresh_scroll = scroll;
                    }
                } else {
                    // Keep the thread and its comparison together until the timeline is usable.
                    self.comments.section = Some(section);
                }
            } else {
                self.note = Some(BannerSpec::note(t("comments.thread_removed")));
            }
        }
        if let Some(mut reveal) = self.comments.reveal.take() {
            if let Some(thread) = find(&reveal.thread.id) {
                let has_controls =
                    self.posted_controls(thread, cx).active() || self.composing_reply_to(thread);
                if !same_anchor(&reveal.thread, thread) && (reveal.pending || !has_controls) {
                    reveal.target = None;
                    reveal.pending = true;
                }
                reveal.thread = thread.clone();
                self.comments.reveal = Some(reveal);
            } else {
                self.note = Some(BannerSpec::note(t("comments.thread_removed")));
            }
        }
    }

    pub(in crate::review) fn rebuild_comment_section(&mut self, cx: &mut Context<Self>) {
        if let Some(section) = &self.comments.section {
            let thread = self
                .threads()
                .iter()
                .find(|thread| thread.id == section.thread.id)
                .unwrap_or(&section.thread)
                .clone();
            self.begin_comment_section(thread, cx);
        }
    }

    pub(in crate::review) fn leave_comment_view(&mut self, cx: &mut Context<Self>) {
        if self.comments.section.take().is_some() | self.comments.reveal.take().is_some() {
            cx.notify();
        }
    }

    pub(in crate::review) fn in_comment_section(&self) -> bool {
        self.comments.section.is_some()
    }

    pub(in crate::review) fn back_from_comment(&mut self, cx: &mut Context<Self>) {
        if self.comments.section.is_some()
            && !self.guard_write("back-from-comment", Self::back_from_comment, cx)
        {
            return;
        }
        if self.comments.section.take().is_some() {
            cx.notify();
        }
    }

    pub(in crate::review) fn comment_section(&self, cx: &Context<Self>) -> Option<AnyElement> {
        Some(self.comments.section.as_ref()?.element(self, cx))
    }

    pub(in crate::review) fn section_diff_view(&self) -> Option<&DiffView> {
        let content = self.comments.section.as_ref()?.content.as_ref()?;
        match &content.view {
            SectionView::Diff(view) => Some(view),
            _ => None,
        }
    }

    pub(super) fn section_line_destination(&self, cx: &App) -> Option<(String, CommentAnchor)> {
        let section = self.comments.section.as_ref()?;
        let content = section.content.as_ref()?;
        let view = self.section_diff_view()?;
        let DiffView::Split(split, ..) = view else {
            return None;
        };
        let split = split.read(cx);
        let (side, selection) = split.selection()?;
        if side != lievre_gpui::ui::split::Side::Right {
            return None;
        }
        let (first, last) = selection.ordered();
        let shown = view.diff(cx);
        let rows = shown
            .rows
            .get(first.line..=last.line)?
            .iter()
            .filter(|row| row.new.is_some())
            .map(|row| super::range::SelectedRow {
                row,
                side: Side::Right,
            })
            .collect::<Vec<_>>();
        let path = std::str::from_utf8(&content.history.target_path).ok()?;
        let anchor = super::range::selection(
            path,
            content.pr_diff.as_ref()?,
            &rows,
            false,
            self.gone(&section.now),
        )?;
        Some((section.now.clone(), anchor))
    }

    pub(super) fn sync_section_block(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = &self.comments.section else {
            return;
        };
        let Some(content) = &section.content else {
            return;
        };
        let SectionView::Diff(view) = &content.view else {
            return;
        };
        let revision = self.comments.block_revision;
        if view.blocks_are_current(revision) {
            return;
        }
        let block = section
            .thread
            .anchor
            .as_ref()
            .and_then(|anchor| view.diff(cx).row_of_old(anchor.end))
            .map(|after| {
                self.make_thread_block(
                    after,
                    BlockSide::Left,
                    &section.thread,
                    (Some(&content.history), view.blocks().borrow().width),
                    window,
                    cx,
                )
            });
        let mut blocks = block.into_iter().collect();
        self.section_writing_blocks(
            (&section.thread, &content.history.target_path),
            view,
            &mut blocks,
            window,
            cx,
        );
        view.set_blocks(revision, blocks, cx);
        view.blocks().borrow_mut().anchor_refresh_scroll = false;
    }
}

fn same_anchor(previous: &Thread, current: &Thread) -> bool {
    previous.path == current.path
        && previous.commit == current.commit
        && previous.anchor == current.anchor
        && previous.comments.first().map(|comment| &comment.diff_hunk)
            == current.comments.first().map(|comment| &comment.diff_hunk)
}

impl Section {
    #[cfg(any(feature = "capture", test))]
    pub(super) fn loaded(&self) -> bool {
        self.content.is_some()
    }

    fn show(
        &mut self,
        loaded: LoadedView,
        history: History,
        blocks: Rc<RefCell<DiffBlocks>>,
        cx: &mut Context<Review>,
    ) {
        let refresh_scroll = self.refresh_scroll.take();
        let restore_scroll = refresh_scroll.is_some();
        let (version, view, pr_diff) = match loaded {
            LoadedView::Binary { version } => (version, SectionView::Binary, None),
            LoadedView::Diff {
                version,
                diff,
                pr_diff,
            } => {
                let row = refresh_scroll.as_ref().map_or_else(
                    || {
                        self.thread
                            .anchor
                            .as_ref()
                            .and_then(|anchor| diff.row_of_old(anchor.range().start + 1))
                            .unwrap_or(0)
                    },
                    |anchor| anchor.restore_position(&diff.rows),
                );
                let view = cx.new(|cx| {
                    let mut view = SplitDiff::new(diff, cx);
                    view.show_hunks(false, cx);
                    view.scroll_to_line(row, cx);
                    view
                });
                (
                    Some(version),
                    SectionView::Diff(DiffView::Split(view, blocks)),
                    pr_diff,
                )
            }
            LoadedView::Snippet { rows, right } => {
                let scroll = UniformListScrollHandle::new();
                let (start, _) = snippet_offsets(&rows);
                scroll.scroll_to_item_strict(start, ScrollStrategy::Top);
                (
                    None,
                    SectionView::Snippet {
                        rows: Rc::new(rows),
                        right: Rc::new(right),
                        scroll,
                    },
                    None,
                )
            }
        };
        self.content = Some(SectionContent {
            version,
            view,
            pr_diff,
            history,
            initial_scroll_done: Rc::new(Cell::new(restore_scroll)),
        });
    }

    fn element(&self, review: &Review, cx: &Context<Review>) -> AnyElement {
        let p = *cx.palette();
        let fallback = self
            .content
            .as_ref()
            .and_then(|content| content.history.fallback);
        let version = self
            .content
            .as_ref()
            .and_then(|content| content.version.as_deref())
            .or(self.thread.commit.as_deref());
        let banner = div()
            .id("since-comment")
            .debug_selector(|| "since-comment".into())
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .px(px(space::S3))
            .py(px(space::S2))
            .bg(hsla(p.surface_raised))
            .child(t("comments.since"))
            .child(
                div()
                    .id("comments-back-control")
                    .debug_selector(|| "comments-back-control".into())
                    .child(
                        Button::new("comments-back", t("comments.back"))
                            .size(Size::Sm)
                            .on_click(cx.listener(|this, _, _, cx| this.back_from_comment(cx))),
                    ),
            );
        let heading = |id: &'static str, sha: &str, label: String, color| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_1()
                .min_w_0()
                .flex()
                .gap(px(space::S1))
                .overflow_hidden()
                .px(px(space::S2))
                .py(px(space::S1))
                .text_size(px(text::SM))
                .child(
                    div()
                        .flex_none()
                        .text_color(hsla(color))
                        .child(sha.to_owned()),
                )
                .child(div().truncate().child(label))
        };
        let current_label = t(if fallback.is_some() {
            "comments.full_file"
        } else {
            "comments.now"
        });
        let current_label = self
            .content
            .as_ref()
            .map(|content| content.history.target_path.as_slice())
            .filter(|path| *path != self.thread.path.as_bytes())
            .map_or_else(
                || current_label.to_owned(),
                |path| format!("{current_label} · {}", String::from_utf8_lossy(path)),
            );
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(space::S2))
            .child(banner)
            .children(fallback.is_some().then(|| {
                div()
                    .id("comment-fallback")
                    .debug_selector(|| "comment-fallback".into())
                    .px(px(space::S3))
                    .py(px(space::S2))
                    .bg(hsla(p.warning_soft))
                    .text_color(hsla(p.warning))
                    .child(t("comments.version_unavailable"))
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .child(heading(
                        "commented-version",
                        version
                            .map(short_sha)
                            .unwrap_or_else(|| t("comments.unknown_sha")),
                        t(if fallback.is_some() {
                            "comments.snippet"
                        } else {
                            "comments.commented_version"
                        })
                        .to_owned(),
                        p.info,
                    ))
                    .child(heading(
                        "comment-now",
                        short_sha(&self.now),
                        current_label,
                        p.text,
                    )),
            );
        let Some(content) = &self.content else {
            let controls = review.thread_controls(&self.thread, false, cx);
            return root
                .child("…")
                .children(
                    controls
                        .posted
                        .active()
                        .then(|| thread_panel(&self.thread, None, controls, cx)),
                )
                .children(review.fallback_composer(cx))
                .into_any_element();
        };
        let diff = match &content.view {
            SectionView::Binary => div()
                .id("comment-binary")
                .debug_selector(|| "comment-binary".into())
                .px(px(space::S3))
                .text_color(hsla(p.muted))
                .child(t("review.binary"))
                .into_any_element(),
            SectionView::Diff(view) => section_diff(
                view,
                self.thread.anchor.as_ref().map(|anchor| anchor.range()),
                review
                    .thread_block_rows(view, &self.thread)
                    .map(|rows| rows.end),
                content.initial_scroll_done.clone(),
                cx,
            ),
            SectionView::Snippet {
                rows,
                right,
                scroll,
            } => snippet_view(
                rows,
                right,
                scroll,
                self.thread
                    .anchor
                    .as_ref()
                    .map_or(Side::Right, |anchor| anchor.side),
                cx,
            ),
        };
        let inline = matches!(&content.view, SectionView::Diff(view)
            if review.thread_block_rows(view, &self.thread).is_some());
        root.child(div().flex_1().min_h_0().child(diff))
            .children((!inline).then(|| {
                thread_panel(
                    &self.thread,
                    Some(&content.history),
                    review.thread_controls(&self.thread, false, cx),
                    cx,
                )
            }))
            .children(
                (!inline)
                    .then(|| review.fallback_thread_drafts(&self.thread, cx))
                    .into_iter()
                    .flatten(),
            )
            .children(review.fallback_composer(cx))
            .into_any_element()
    }
}

fn section_diff(
    view: &DiffView,
    anchor: Option<Range<u32>>,
    block_end: Option<usize>,
    initial_scroll_done: Rc<Cell<bool>>,
    cx: &Context<Review>,
) -> AnyElement {
    let p = *cx.palette();
    // Use the measured section viewport before the list consumes its initial scroll.
    let initial_scroll = anchor
        .as_ref()
        .zip(block_end)
        .filter(|_| !initial_scroll_done.get())
        .map(|(range, block_end)| {
            let diff = view.diff(cx);
            let first = diff
                .row_of_old(range.start + 1)
                .and_then(|row| view.drawn_row(row, cx));
            let after = diff
                .row_of_old(range.end)
                .and_then(|row| view.drawn_row(row, cx));
            let scroll = view.scroll(cx).clone();
            canvas(
                move |bounds, _, _| {
                    if bounds.size.height > px(0.0)
                        && !initial_scroll_done.replace(true)
                        && let Some(top) =
                            thread_reveal_top(first, after, block_end, bounds.size.height)
                    {
                        scroll.scroll_to_item_strict(top, ScrollStrategy::Top);
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .size_full()
        });
    let diff = view.clone();
    let numbers = canvas(
        move |_, window, cx| {
            let DiffView::Split(view, blocks) = &diff else {
                return Vec::new();
            };
            let view = view.read(cx);
            let (bounds, offset) = {
                let scroll = view.scroll.0.borrow();
                (scroll.base_handle.bounds(), scroll.base_handle.offset().y)
            };
            let top = (-f32::from(offset) / ROW).floor().max(0.0) as usize;
            let visible = (f32::from(bounds.size.height) / ROW).ceil() as usize + 1;
            let width = px(view.number_width());
            let blocks = blocks.borrow();
            let visible_numbers: Vec<_> = (top..(top + visible).min(view.display_row_count()))
                .filter_map(|i| {
                    let (line, block) = blocks.line_at(i);
                    if block {
                        return None;
                    }
                    let row = &view.diff().rows[view.rows()[line].left?];
                    Some((i, row.old?, row.kind))
                })
                .collect();
            let mut cells = Vec::new();
            for (i, number, kind) in visible_numbers {
                let anchored = anchor
                    .as_ref()
                    .is_some_and(|range| range.contains(&(number - 1)));
                let mut cell = div()
                    .id(("comment-old-number", i))
                    .debug_selector(move || format!("comment-old-number-{number}"))
                    .w(width)
                    .h(px(ROW))
                    .pr(px(NUMBER_GAP))
                    .flex()
                    .items_center()
                    .justify_end()
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .bg(hsla(if anchored {
                        p.info_soft
                    } else if kind == Kind::Del {
                        p.danger_soft
                    } else {
                        p.surface_raised
                    }))
                    .text_color(hsla(p.info))
                    .child(number.to_string())
                    .into_any_element();
                cell.prepaint_as_root(
                    point(
                        bounds.origin.x + px(NUMBER_GAP),
                        bounds.origin.y + offset + px(ROW * i as f32),
                    ),
                    size(
                        AvailableSpace::Definite(width),
                        AvailableSpace::Definite(px(ROW)),
                    ),
                    window,
                    cx,
                );
                cells.push(cell);
            }
            cells
        },
        |_, mut cells, window, cx| {
            for cell in &mut cells {
                cell.paint(window, cx);
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .children(initial_scroll)
        .child(view.element(false, cx))
        .child(numbers)
        .into_any_element()
}

fn snippet_offsets(rows: &Fallback) -> (usize, usize) {
    let reference = rows
        .reference_index()
        .unwrap_or_else(|| rows.rows.len().saturating_sub(1));
    let right = rows.right_line.saturating_sub(1);
    (
        right.saturating_sub(reference),
        reference.saturating_sub(right),
    )
}

fn snippet_view(
    rows: &Rc<Fallback>,
    right: &Rc<Text>,
    scroll: &UniformListScrollHandle,
    side: Side,
    cx: &Context<Review>,
) -> AnyElement {
    let p = *cx.palette();
    let (left_start, right_start) = snippet_offsets(rows);
    let count = (left_start + rows.rows.len()).max(right_start + right.len());
    let rows = rows.clone();
    let right = right.clone();
    uniform_list("comment-snippet-lines", count, move |range, _, _| {
        let cell = |line: Option<(Option<u32>, String)>, left| {
            let cell = div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .overflow_hidden();
            match line {
                Some((number, content)) => cell
                    .child(
                        div()
                            .flex_none()
                            .w(px(52.0))
                            .pr(px(NUMBER_GAP))
                            .text_right()
                            .text_color(hsla(if left { p.info } else { p.muted }))
                            .child(number.map(|number| number.to_string()).unwrap_or_default()),
                    )
                    .child(div().whitespace_nowrap().child(content)),
                None => cell.bg(hsla(p.diff_filler)),
            }
        };
        range
            .map(|index| {
                let left = index
                    .checked_sub(left_start)
                    .and_then(|row| rows.rows.get(row))
                    .map(|row| (snippet_number(row, side), row.text.clone()));
                let new = index
                    .checked_sub(right_start)
                    .filter(|row| *row < right.len())
                    .map(|row| (Some(row as u32 + 1), right.line(row)));
                div()
                    .id(("comment-snippet-line", index))
                    .flex()
                    .w_full()
                    .h(px(ROW))
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .child(cell(left, true))
                    .child(div().w(px(1.0)).h_full().bg(hsla(p.border)))
                    .child(cell(new, false))
            })
            .collect::<Vec<_>>()
    })
    .track_scroll(scroll)
    .size_full()
    .into_any_element()
}

fn snippet_number(row: &FallbackRow, side: Side) -> Option<u32> {
    match side {
        Side::Left => row.old,
        Side::Right => row.new,
    }
}

pub(super) fn thread_panel(
    thread: &Thread,
    history: Option<&History>,
    controls: ThreadControls,
    cx: &App,
) -> AnyElement {
    thread_panel_element(thread, history, controls, false, cx)
}

pub(super) fn thread_panel_height(
    thread: &Thread,
    history: Option<&History>,
    controls: ThreadControls,
    width: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Pixels {
    // Let MarkdownText and the history use their normal layout without the panel's height limit.
    let inline = controls.inline;
    let contents = thread_panel_element(thread, history, controls, true, cx);
    div()
        .id(if history.is_some() {
            "measure-comment-section"
        } else {
            "measure-comment-inline"
        })
        .w(width)
        .when(inline, inline_panel_text_style)
        .child(contents)
        .into_any_element()
        .layout_as_root(
            size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
            window,
            cx,
        )
        .height
}

fn inline_panel_text_style<E: Styled>(element: E) -> E {
    element
        .font(sans(weight::REGULAR))
        .text_size(px(text::SM))
        .line_height(px(lievre_gpui::core::line::body(text::SM)))
}

pub(super) fn estimated_panel_width(cx: &App) -> Pixels {
    let text_system = cx.text_system();
    let font = text_system.resolve_font(&sans(weight::REGULAR));
    let digit = text_system.layout_width(font, px(text::SM), '0');
    digit * 40.0 + px(2.0 * space::S3)
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum HiddenCommentId {
    Node(String),
    Database(u64),
    Position(usize),
}

impl HiddenCommentId {
    fn new(comment: &Comment, index: usize) -> Self {
        if !comment.id.is_empty() {
            Self::Node(comment.id.clone())
        } else if let Some(id) = comment.database_id {
            Self::Database(id)
        } else {
            Self::Position(index)
        }
    }

    fn in_hidden_comments(&self, thread: &Thread) -> bool {
        thread.comments.iter().enumerate().any(|(index, comment)| {
            comment.minimized
                && match self {
                    Self::Node(id) => comment.id == *id,
                    Self::Database(id) => comment.id.is_empty() && comment.database_id == Some(*id),
                    Self::Position(position) => {
                        comment.id.is_empty() && comment.database_id.is_none() && index == *position
                    }
                }
        })
    }
}

type HiddenComment = (String, HiddenCommentId);

/// The inline blocks and the fixed thread panel share expansion state within a review.
#[derive(Default)]
struct ExpandedHiddenComments(HashMap<EntityId, HashSet<HiddenComment>>);

impl Global for ExpandedHiddenComments {}

impl Review {
    fn prune_expanded_hidden_comments(&self, threads: &[Thread], cx: &mut Context<Self>) {
        let review = cx.entity_id();
        if cx
            .try_global::<ExpandedHiddenComments>()
            .and_then(|state| state.0.get(&review))
            .is_none_or(HashSet::is_empty)
        {
            return;
        }
        let expanded = &mut cx.global_mut::<ExpandedHiddenComments>().0;
        expanded.get_mut(&review).unwrap().retain(|(id, key)| {
            let Some(thread) = threads.iter().find(|thread| thread.id == *id) else {
                return false;
            };
            if matches!(key, HiddenCommentId::Position(_))
                && !self
                    .threads()
                    .iter()
                    .any(|old| old.id == *id && old.comments == thread.comments)
            {
                // A position only identifies a comment within the unchanged list.
                return false;
            }
            key.in_hidden_comments(thread)
        });
    }

    fn toggle_hidden_comment(&mut self, comment: HiddenComment, cx: &mut Context<Self>) {
        if !self
            .threads()
            .iter()
            .any(|thread| thread.id == comment.0 && comment.1.in_hidden_comments(thread))
        {
            return;
        }
        let retained_panels = other_thread_panel_keys(self.threads(), &comment.0);
        let id = cx.entity_id();
        let reviews = &mut cx.default_global::<ExpandedHiddenComments>().0;
        let first_toggle = !reviews.contains_key(&id);
        let expanded = reviews.entry(id).or_default();
        if !expanded.remove(&comment) {
            expanded.insert(comment);
        }
        if first_toggle {
            cx.on_release(move |_, cx| {
                cx.global_mut::<ExpandedHiddenComments>().0.remove(&id);
            })
            .detach();
        }
        // The hidden row and the expanded Markdown have different measured heights.
        self.comments
            .panel_heights
            .get_mut()
            .retain_threads(&retained_panels);
        self.comments.block_revision += 1;
        cx.notify();
    }
}

fn other_thread_panel_keys(threads: &[Thread], toggled: &str) -> Vec<Thread> {
    // The cache's retention API reads only the thread ids.
    threads
        .iter()
        .filter(|thread| thread.id != toggled)
        .map(|thread| Thread {
            id: thread.id.clone(),
            ..Thread::default()
        })
        .collect()
}

pub(super) fn comment_author(comment: Option<&Comment>) -> &str {
    comment
        .and_then(|comment| comment.author.as_deref())
        .filter(|login| !login.eq_ignore_ascii_case("ghost"))
        .unwrap_or_else(|| t("comments.ghost"))
}

fn minimized_reason(reason: &str) -> &str {
    match reason.to_ascii_lowercase().replace('_', "-").as_str() {
        "spam" => t("comments.hidden_reason.spam"),
        "abuse" => t("comments.hidden_reason.abuse"),
        "off-topic" => t("comments.hidden_reason.off_topic"),
        "outdated" => t("comments.hidden_reason.outdated"),
        "duplicate" => t("comments.hidden_reason.duplicate"),
        "low-quality" => t("comments.hidden_reason.low_quality"),
        "resolved" => t("comments.hidden_reason.resolved"),
        _ => reason,
    }
}

pub(super) fn hidden_label(comment: &Comment) -> String {
    let login = comment_author(Some(comment));
    if let Some(reason) = comment.minimized_reason.as_deref() {
        t_args(
            "comments.hidden_with_reason",
            &[("reason", &minimized_reason(reason)), ("login", &login)],
        )
    } else {
        t_args("comments.hidden", &[("login", &login)])
    }
}

pub(super) fn outdated_badge(selector: impl Into<gpui::SharedString>) -> impl IntoElement {
    let selector = selector.into();
    div()
        .id(selector.clone())
        .debug_selector(move || selector.to_string())
        .flex_none()
        .child(Badge::new(t("comments.outdated")))
}

pub(super) fn pending_badge(selector: impl Into<gpui::SharedString>) -> impl IntoElement {
    let selector = selector.into();
    div()
        .id(selector.clone())
        .debug_selector(move || selector.to_string())
        .flex_none()
        .child(Badge::new(t("comments.pending_badge")))
}

fn thread_panel_element(
    thread: &Thread,
    history: Option<&History>,
    controls: ThreadControls,
    measure: bool,
    cx: &App,
) -> AnyElement {
    let p = cx.palette();
    let inline = controls.inline;
    let selector = if inline {
        format!("comment-inline-{}", thread.id)
    } else {
        "comment-thread-panel".to_owned()
    };
    let panel = div()
        .id(gpui::SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex_none()
        .w_full()
        .min_w_0()
        .when(inline, inline_panel_text_style)
        .when_some(
            controls.posted.panel_focus.as_ref().filter(|_| !measure),
            |panel, focus| panel.track_focus(focus).tab_group(),
        )
        .bg(hsla(p.surface))
        .border_t_1()
        .border_color(hsla(p.border));
    let id = thread.id.clone();
    let review = controls.review;
    let posted = controls.posted;
    let replying = controls.replying;
    let toggle = |action: &'static str, label: gpui::SharedString| {
        let selector = format!("comment-{action}-{id}");
        let id = id.clone();
        let review = review.clone();
        div()
            .id(action)
            .debug_selector(move || selector.clone())
            .flex_none()
            .child(
                Button::new(action, label)
                    .size(Size::Sm)
                    .disabled(posted.active() || replying)
                    .on_click(move |_, _, cx| {
                        let _ =
                            review.update(cx, |review, cx| review.toggle_resolved_thread(&id, cx));
                    }),
            )
    };
    if controls.collapsed {
        let root = thread.root();
        let label = format!("{} · {}", t("comments.resolved"), comment_author(root));
        return panel
            .flex()
            .items_center()
            .gap(px(space::S2))
            .child(toggle("expand", label.into()))
            .when(thread.outdated, |panel| {
                panel.child(outdated_badge("thread-panel-comment-outdated-0"))
            })
            .when(thread.root_pending(), |panel| {
                panel
                    .opacity(0.65)
                    .child(pending_badge("thread-panel-comment-pending-0"))
            })
            .into_any_element();
    }
    let action = thread.can_toggle_resolution().then(|| {
        let label = if thread.resolved {
            t("comments.unresolve")
        } else {
            t("comments.resolve")
        };
        Button::new("resolve", label)
            .size(Size::Sm)
            .disabled(controls.pending)
            .on_click({
                let id = id.clone();
                let review = review.clone();
                let resolved = !thread.resolved;
                move |_, _, cx| {
                    let _ =
                        review.update(cx, |review, cx| review.resolve_thread(&id, resolved, cx));
                }
            })
    });
    let reply = (thread.can_reply
        && !thread.root_pending()
        && super::write::reply_drafts_enabled(review.entity_id(), cx)
        && super::write::thread_root(thread).is_some())
    .then(|| {
        let id = id.clone();
        let review = review.clone();
        Button::new("reply", t("comments.reply"))
            .size(Size::Sm)
            .on_click(move |_, _, cx| {
                let _ = review.update(cx, |review, cx| review.start_reply(&id, cx));
            })
    });
    let expanded_hidden = cx
        .try_global::<ExpandedHiddenComments>()
        .and_then(|state| state.0.get(&review.entity_id()));
    let change = |(index, item): (usize, &Change)| {
        div()
            .id(("comment-change", index))
            .debug_selector(move || format!("comment-change-{index}"))
            .flex_none()
            .text_color(hsla(p.info))
            .child(hunk_review_core::i18n::t_args(
                "comments.changed_in",
                &[("sha", &short_sha(&item.sha)), ("message", &item.message)],
            ))
    };
    let mut changes = history
        .into_iter()
        .flat_map(|history| &history.commits)
        .enumerate()
        .peekable();
    let mut entries = Vec::new();
    let mut anonymous_comments = None;
    for (index, comment) in thread.comments.iter().enumerate() {
        while index > 0
            && changes.peek().is_some_and(|(_, item)| {
                // GitHub timestamps use UTC. Git's normalized timestamp has the same
                // calendar prefix and second precision.
                item.time
                    .as_deref()
                    .and_then(|time| time.get(..19))
                    .zip(comment.created_at.get(..19))
                    .is_some_and(|(a, b)| a <= b)
            })
        {
            entries.extend(changes.next().map(|item| change(item).into_any_element()));
        }
        let mut entry = div()
            .id(("comment-message", index))
            .debug_selector(move || format!("comment-message-{index}"))
            .when(comment.pending, |entry| entry.opacity(0.65))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(space::S1));
        let editing = posted.editing(comment);
        let replying_here = replying
            && comment.database_id.is_some()
            && comment.database_id == super::write::thread_root(thread);
        let mut show_body = true;
        if comment.minimized {
            let key = (id.clone(), HiddenCommentId::new(comment, index));
            let anonymous_list = matches!(key.1, HiddenCommentId::Position(_)).then(|| {
                Rc::clone(
                    anonymous_comments.get_or_insert_with(|| Rc::new(thread.comments.clone())),
                )
            });
            show_body = editing
                || replying_here
                || expanded_hidden.is_some_and(|expanded| expanded.contains(&key));
            let actions = (!show_body).then(|| posted.actions(comment, &review, cx));
            let database_id = comment.database_id;
            let review = review.clone();
            let button = Button::new(
                "hidden-toggle",
                t(if show_body {
                    "comments.hide"
                } else {
                    "comments.show"
                }),
            )
            .variant(Variant::Ghost)
            .size(Size::Sm)
            .disabled(editing || replying_here)
            .on_click(move |_, _, cx| {
                let _ = review.update(cx, |review, cx| {
                    if database_id.is_some() && review.posted_editor_id() == database_id {
                        return;
                    }
                    if anonymous_list.as_ref().is_none_or(|list| {
                        review
                            .threads()
                            .iter()
                            .any(|thread| thread.id == key.0 && thread.comments == **list)
                    }) {
                        review.toggle_hidden_comment(key.clone(), cx);
                    }
                });
            });
            entry = entry.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::S2))
                    .px(px(space::S2))
                    .bg(hsla(p.surface_sunken))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(p.muted))
                            .child(hidden_label(comment)),
                    )
                    .when(index == 0 && thread.outdated, |row| {
                        row.child(outdated_badge(format!(
                            "thread-panel-comment-outdated-{index}"
                        )))
                    })
                    .when(comment.pending, |row| {
                        row.child(pending_badge(format!(
                            "thread-panel-comment-pending-{index}"
                        )))
                    })
                    .children(actions)
                    .child(
                        div()
                            .id("comment-hidden-toggle-control")
                            .debug_selector(move || format!("comment-hidden-toggle-{index}"))
                            .flex_none()
                            .child(button),
                    ),
            );
        }
        if show_body {
            entry = entry.child(
                div()
                    .id("comment-detail")
                    .debug_selector(move || format!("comment-detail-{index}"))
                    .flex()
                    .flex_col()
                    .gap(px(space::S1))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::S2))
                            .child(comment_author(Some(comment)).to_owned())
                            .child(
                                div()
                                    .text_color(hsla(p.muted))
                                    .child(comment.created_at.clone()),
                            )
                            .when(comment.edited, |row| {
                                row.child(
                                    div()
                                        .id("comment-edited")
                                        .debug_selector(move || format!("comment-edited-{index}"))
                                        .text_color(hsla(p.muted))
                                        .child(format!("· {}", t("comments.edited"))),
                                )
                            })
                            .when(index == 0 && thread.outdated && !comment.minimized, |row| {
                                row.child(outdated_badge(format!(
                                    "thread-panel-comment-outdated-{index}"
                                )))
                            })
                            .when(comment.pending && !comment.minimized, |row| {
                                row.child(pending_badge(format!(
                                    "thread-panel-comment-pending-{index}"
                                )))
                            })
                            .when(editing, |row| row.child(t("comments.editing")))
                            .child(posted.actions(comment, &review, cx)),
                    )
                    .child(
                        posted
                            .editor(comment, &review, cx)
                            .unwrap_or_else(|| MarkdownText::new(&comment.body).into_any_element()),
                    ),
            );
        }
        entry = entry.children(posted.confirmation(comment, &review, cx));
        entries.push(entry.into_any_element());
        if index == 0
            && history
                .is_some_and(|history| history.fallback == Some(FallbackReason::OriginalMissing))
        {
            entries.push(
                div()
                    .id("comment-force-pushed")
                    .debug_selector(|| "comment-force-pushed".into())
                    .flex_none()
                    .text_color(hsla(p.muted))
                    .child(t("comments.force_pushed"))
                    .into_any_element(),
            );
        }
    }
    entries.extend(changes.map(|item| change(item).into_any_element()));
    let body_id = id.clone();
    let body = div()
        .id("comment-messages")
        .debug_selector(move || format!("comment-messages-{body_id}"))
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(space::S2))
        .children(entries)
        .children(history.map(|history| {
            div()
                .id("comment-since-status")
                .debug_selector(|| "comment-since-status".into())
                .self_start()
                .child(Badge::new(t(history.status.message_key())))
        }));
    let body = if inline && !measure {
        body.flex_1()
    } else {
        body
    };
    let selector = format!("comment-resolve-{id}");
    let panel = panel.p(px(space::S3)).flex().flex_col();
    let panel = if measure {
        panel
    } else if inline {
        panel.h_full()
    } else {
        panel.max_h(px(if posted.active() {
            POSTED_PANEL_MAX_HEIGHT
        } else {
            PANEL_MAX_HEIGHT
        }))
    };
    panel
        .when(!inline, |panel| {
            panel
                .text_size(px(text::SM))
                .line_height(px(lievre_gpui::core::line::body(text::SM)))
        })
        .children(
            thread
                .resolved
                .then(|| toggle("collapse", t("comments.resolved").into()).self_start()),
        )
        .child(body)
        .child(
            div()
                .flex()
                .gap(px(space::S2))
                .flex_none()
                .children(action.map(|action| {
                    div()
                        .id("comment-resolve-control")
                        .debug_selector(move || selector.clone())
                        .flex_none()
                        .self_start()
                        .child(action)
                }))
                .children(reply.map(|reply| {
                    div()
                        .id("comment-reply-control")
                        .debug_selector(|| "comment-reply-control".into())
                        .child(reply)
                })),
        )
        .into_any_element()
}
