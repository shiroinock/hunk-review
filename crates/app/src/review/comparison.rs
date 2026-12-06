use std::ops::Range;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AvailableSpace, Context, InteractiveElement, IntoElement, ParentElement,
    ScrollStrategy, SharedString, Styled, Task, canvas, div, point, px, size,
};
use hunk_review_core::hunk::{Block, Layout};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::interdiff::{CompareFrom, Note, PreviousDiff};
use hunk_review_core::proc::redact;
use hunk_review_core::space::{self as review_space, NotMarkedReason, SpaceTarget};
use lievre_gpui::core::diff::{FileDiff, Kind, Row};
use lievre_gpui::tokens::{space, text, weight};
use lievre_gpui::ui::button::Size;
use lievre_gpui::ui::code_view::NUMBER_GAP;
use lievre_gpui::ui::diff::{GUTTER, ROW};
use lievre_gpui::ui::segmented::SegmentedControl;
use lievre_gpui::ui::{ActiveTheme, hsla, mono};

use super::versions::short_sha;
use super::{DiffView, FileState, Ready, Review, State, SyntaxSpans, TabId};

/// Height of the Compare from bar, kept when the bar is empty.
const COMPARE_BAR_HEIGHT: f32 = 40.0;

struct CompareOptions {
    items: [(&'static str, Option<CompareFrom>); 3],
    selected: usize,
}

impl CompareOptions {
    fn new(pinned: Option<&str>, current: &CompareFrom) -> Self {
        Self {
            items: [
                ("review.compare_last", Some(CompareFrom::Last)),
                (
                    "review.compare_pinned",
                    pinned.map(|sha| CompareFrom::Pinned(sha.to_owned())),
                ),
                ("review.compare_main", Some(CompareFrom::Main)),
            ],
            selected: match current {
                CompareFrom::Last => 0,
                CompareFrom::Pinned(_) => 1,
                CompareFrom::Main => 2,
            },
        }
    }

    fn disabled_items(&self) -> impl Iterator<Item = usize> + '_ {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, (_, mode))| mode.is_none().then_some(index))
    }
}

fn compare_headers(mode: &CompareFrom, from: &str, to: &str) -> (SharedString, SharedString) {
    let left = match mode {
        CompareFrom::Last => "review.compare_header_last",
        CompareFrom::Pinned(_) => "review.compare_header_pinned",
        CompareFrom::Main => "review.compare_header_main",
    };
    (
        t_args(left, &[("sha", &short_sha(from))]).into(),
        t_args("review.compare_header_viewing", &[("sha", &short_sha(to))]).into(),
    )
}

pub struct NormalDiff {
    pub(super) diff: FileDiff,
    pub(super) layout: Layout,
    pub(super) spans: Option<SyntaxSpans>,
}

#[derive(Clone, PartialEq, Eq)]
struct Selection {
    generation: u64,
    view_generation: u64,
    file: usize,
    hunk: usize,
}

#[derive(Clone, PartialEq, Eq)]
enum Source {
    Last(String),
    Pinned(String),
    Unavailable,
}

#[derive(Clone, PartialEq, Eq)]
struct Request {
    at: Selection,
    source: Source,
}

struct Notice {
    at: Selection,
    reason: NotMarkedReason,
    _task: Option<Task<()>>,
}

#[derive(Clone)]
struct HistoricalNumbers {
    start: usize,
    replaced_len: usize,
    old: Vec<Option<u32>>,
}

#[derive(Default)]
pub(super) struct Comparison {
    request: Option<Request>,
    pending: Option<Task<()>>,
    mark_when_ready: bool,
    previous: Option<Arc<PreviousDiff>>,
    painted: Option<(Selection, HistoricalNumbers)>,
    unavailable: bool,
    notice: Option<Notice>,
    // Last viewed can become Viewed as soon as marks are saved. Keep the group for
    // a second Space at the same selection so it removes all the marks together.
    repeat: Option<(Selection, Vec<usize>)>,
    #[cfg(test)]
    pub(super) fixture: ComparisonFixture,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct ComparisonFixture {
    pub(super) pinned: Option<(String, Option<Arc<PreviousDiff>>)>,
    pub(super) entries: Option<Vec<hunk_review_core::timeline::TimelineEntry>>,
    pub(super) explanation: Option<NotMarkedReason>,
}

impl Review {
    pub(super) fn comparison_is_loading(&self) -> bool {
        self.comparison.pending.is_some()
    }

    pub(super) fn selected_comparison_hunk(&self, cx: &App) -> Option<usize> {
        self.comparison_selection(cx)
            .map(|selection| selection.hunk)
    }

    /// The PR file and hunk the diff is on, for the Hunks at T list.
    /// The hunk the caret is in, or the one before it between hunks; none above the first hunk
    /// (the same hunk comments use). While a comment input is open the comparison is held, so
    /// only its hunk (if any) is the current one.
    pub(super) fn selected_hunk_position(&self, cx: &App) -> Option<(usize, usize)> {
        if self.writing_is_open() {
            return self
                .comparison
                .request
                .as_ref()
                .filter(|request| {
                    request.at.generation == self.generation
                        && request.at.view_generation == self.view_generation
                })
                .map(|request| (request.at.file, request.at.hunk));
        }
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let Some(TabId::Pr(file)) = ready.active_tab() else {
            return None;
        };
        self.comment_current_hunk(ready, file, cx)
            .map(|hunk| (file, hunk))
    }

    pub(super) fn comment_comparison(&self) -> Option<(usize, &str)> {
        let (at, _) = self.comparison.painted.as_ref()?;
        let previous = self.comparison.previous.as_ref()?;
        (at.generation == self.generation && at.view_generation == self.view_generation)
            .then_some((at.file, previous.head.as_str()))
    }

    pub(super) fn comment_comparison_hunk(&self, file: usize) -> Option<usize> {
        let (compared, _) = self.comment_comparison()?;
        let (selection, _) = self.comparison.painted.as_ref()?;
        (compared == file).then_some(selection.hunk)
    }

    pub(super) fn comment_historical_row(&self, file: usize, line: u32) -> Option<usize> {
        let (at, numbers) = self.comparison.painted.as_ref()?;
        if self.comment_comparison()?.0 != file || at.file != file {
            return None;
        }
        numbers
            .old
            .iter()
            .position(|number| *number == Some(line))
            .map(|row| numbers.start + row)
    }

    pub(super) fn comment_base_row(&self, file: usize, row: usize) -> usize {
        match self.comparison.painted.as_ref() {
            Some((_, numbers))
                if self
                    .comment_comparison()
                    .is_some_and(|(active, _)| active == file) =>
            {
                let end = numbers.start + numbers.replaced_len;
                if row < numbers.start {
                    row
                } else if row >= end {
                    row - numbers.replaced_len + numbers.old.len()
                } else {
                    numbers.start
                }
            }
            _ => row,
        }
    }

    pub(super) fn compare_control(&self, cx: &Context<Self>) -> impl IntoElement {
        let options = CompareOptions::new(self.pinned.as_deref(), &self.compare_from);
        let control = SegmentedControl::new(
            "compare-from",
            t("review.compare_from"),
            options.items.iter().map(|(key, _)| t(key)),
            options.selected,
        )
        .size(Size::Sm)
        .disabled_items(options.disabled_items());
        let view = cx.entity();
        div()
            .flex()
            .items_center()
            .gap(px(space::S2))
            .text_size(px(text::SM))
            .child(t("review.compare_from"))
            .child(control.on_select(move |i, _, cx| {
                if let Some((_, Some(mode))) = options.items.get(i) {
                    view.update(cx, |this, cx| this.set_compare_from(mode.clone(), cx));
                }
            }))
    }

    fn compare_file(&self, ready: &Ready) -> Option<usize> {
        match ready.active_tab() {
            Some(TabId::Pr(file)) if !self.in_comment_section() => Some(file),
            _ => None,
        }
    }

    /// The two versions the diff of `file` is drawn from, and whether `from` is the one that
    /// `Compare from` names (not the merge-base it falls back to). The bar also names a version
    /// that is still loading (`loading`); the column header only one that is drawn.
    fn compare_versions<'a>(
        &'a self,
        ready: &'a Ready,
        file: usize,
        loading: bool,
    ) -> (&'a str, &'a str, bool) {
        // The diff is built from the merge-base of the shown version, not the timeline's.
        // Last viewed and Pinned name their version only while it is drawn for this file or
        // being loaded for it; otherwise the diff is the PR diff from the merge-base.
        let drawn = self
            .comment_comparison()
            .filter(|(compared, _)| *compared == file)
            .map(|(_, head)| head)
            .or_else(|| {
                let request = self.comparison.request.as_ref().filter(|_| loading)?;
                if request.at.file != file
                    || request.at.generation != self.generation
                    || request.at.view_generation != self.view_generation
                    || self.comparison.pending.is_none()
                {
                    return None;
                }
                match &request.source {
                    Source::Last(sha) | Source::Pinned(sha) => Some(sha.as_str()),
                    Source::Unavailable => None,
                }
            });
        let named = match &self.compare_from {
            CompareFrom::Main => None,
            CompareFrom::Pinned(_) | CompareFrom::Last => drawn,
        };
        let from = named.unwrap_or(ready.opened.merge_base.as_str());
        (from, ready.opened.shown_head(), named.is_some())
    }

    /// The height of the body that the diff list can use: a split's header row above its list
    /// is not part of the list, so the offsets that keep a revealed row off the edge ignore it.
    pub(super) fn list_body_height(&self, view: &DiffView) -> gpui::Pixels {
        let header = match view {
            DiffView::Split(..) => px(ROW),
            DiffView::Unified(..) => px(0.0),
        };
        (self.body_height.get() - header).max(px(0.0))
    }

    pub(super) fn sync_compare_headers(&self, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let Some(file) = self.compare_file(ready) else {
            return;
        };
        let Some(FileState::Shown {
            view: DiffView::Split(view, blocks),
            ..
        }) = ready.files.get(&file)
        else {
            return;
        };
        let (from, to, named) = self.compare_versions(ready, file, false);
        // The left column is the merge-base where no comparison is drawn, so it says `main`.
        let mode = if named {
            &self.compare_from
        } else {
            &CompareFrom::Main
        };
        let headers = compare_headers(mode, from, to);
        if blocks.borrow().split_headers.as_ref() == Some(&headers) {
            return;
        }
        blocks.borrow_mut().split_headers = Some(headers.clone());
        // PR splits always have the header from their first layout. Lievre puts it
        // outside the scrolling list, so a queued hunk reveal still targets the same row.
        view.update(cx, |view, cx| view.set_headers(Some(headers), cx));
    }

    /// The bar under the Viewing line: `Compare from`, the two versions being compared, and
    /// how to pin. It keeps its height on other tabs and in the comment section, so the header
    /// does not grow in the frame that scrolls to a hunk.
    pub(super) fn compare_bar(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let bar = div()
            .id("compare-bar")
            .flex_none()
            .h(px(COMPARE_BAR_HEIGHT))
            .flex()
            .overflow_hidden()
            .items_center()
            .gap(px(space::S3))
            .px(px(space::S3))
            .rounded(px(lievre_gpui::tokens::radius::SM))
            .text_size(px(text::SM));
        let Some(file) = self.compare_file(ready) else {
            return bar.into_any_element();
        };
        let p = cx.palette();
        let (from, to, _) = self.compare_versions(ready, file, true);
        bar.debug_selector(|| "compare-bar".into())
            .bg(hsla(p.info_soft))
            .child(self.compare_control(cx))
            .child(
                div()
                    .id("compare-range")
                    .debug_selector(|| "compare-range".into())
                    .min_w_0()
                    .truncate()
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .child(t_args(
                        "review.compare_range",
                        &[("from", &short_sha(from)), ("to", &short_sha(to))],
                    )),
            )
            .children(
                (self.pinned.is_none() && self.timeline_entries().is_some()).then(|| {
                    div()
                        .ml_auto()
                        .min_w_0()
                        .truncate()
                        .text_size(px(text::XS))
                        .text_color(hsla(p.muted))
                        .child(t("review.compare_pin_hint"))
                }),
            )
            .into_any_element()
    }

    fn set_compare_from(&mut self, mode: CompareFrom, cx: &mut Context<Self>) {
        if matches!(&mode, CompareFrom::Pinned(sha) if self.pinned.as_ref() != Some(sha)) {
            return;
        }
        if mode == self.compare_from {
            return;
        }
        let requested = mode.clone();
        if !self.guard_write(
            format!("compare-{mode:?}"),
            move |this, cx| this.set_compare_from(requested, cx),
            cx,
        ) {
            return;
        }
        self.apply_compare_from(mode, cx);
    }

    fn apply_compare_from(&mut self, mode: CompareFrom, cx: &mut Context<Self>) {
        self.compare_from = mode;
        self.retry_historical_comments();
        self.clear_comparison_feedback(cx);
        self.update_comparison(cx);
        cx.notify();
    }

    pub(super) fn cycle_compare_from(&mut self, cx: &mut Context<Self>) {
        let mode = match &self.compare_from {
            CompareFrom::Last => self
                .pinned
                .clone()
                .map_or(CompareFrom::Main, CompareFrom::Pinned),
            CompareFrom::Pinned(_) => CompareFrom::Main,
            CompareFrom::Main => CompareFrom::Last,
        };
        self.set_compare_from(mode, cx);
    }

    pub(super) fn pin_version(&mut self, sha: &str, cx: &mut Context<Self>) {
        if !self.timeline_contains(sha) {
            return;
        }
        let requested = sha.to_owned();
        if matches!(self.compare_from, CompareFrom::Pinned(_))
            && !self.guard_write(
                format!("pin-version-{sha}"),
                move |this, cx| this.pin_version(&requested, cx),
                cx,
            )
        {
            return;
        }
        self.pinned = (self.pinned.as_deref() != Some(sha)).then(|| sha.to_owned());
        if matches!(self.compare_from, CompareFrom::Pinned(_)) {
            let mode = self
                .pinned
                .clone()
                .map_or(CompareFrom::Last, CompareFrom::Pinned);
            self.apply_compare_from(mode, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn reconcile_pinned(&mut self, cx: &mut Context<Self>) {
        if self
            .pinned
            .as_deref()
            .is_some_and(|sha| !self.timeline_contains(sha))
        {
            self.pinned = None;
            if matches!(self.compare_from, CompareFrom::Pinned(_)) {
                // A timeline refresh keeps editors open, even if an inline block is lost.
                self.apply_compare_from(CompareFrom::Last, cx);
            }
        }
    }

    fn comparison_selection(&self, cx: &App) -> Option<Selection> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let TabId::Pr(file) = ready.active_tab()? else {
            return None;
        };
        let FileState::Shown {
            normal: Some(normal),
            ..
        } = ready.files.get(&file)?
        else {
            return None;
        };
        let hunk = self.comparison_hunk(ready, file, cx);
        normal.layout.hunks.get(hunk)?;
        Some(Selection {
            generation: self.generation,
            view_generation: self.view_generation,
            file,
            hunk,
        })
    }

    fn requested_comparison(&self, at: Selection) -> Option<(Request, Option<Arc<PreviousDiff>>)> {
        use hunk_review_core::catchup::HunkState;
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let mut previous = None;
        let source = match &self.compare_from {
            CompareFrom::Main => return None,
            CompareFrom::Pinned(sha)
                if self.timeline_entries().is_none() || self.timeline_contains(sha) =>
            {
                Source::Pinned(sha.clone())
            }
            CompareFrom::Pinned(_) => return None,
            CompareFrom::Last => match ready.catchup.get(&at.file)?.hunk(at.hunk)? {
                HunkState::Changed { change, .. } => {
                    previous = Some(change.previous.clone());
                    Source::Last(change.previous.head.clone())
                }
                HunkState::Note(Note::PreviousVersionUnavailable) => Source::Unavailable,
                _ => return None,
            },
        };
        Some((Request { at, source }, previous))
    }

    pub(super) fn sync_comparison(&mut self, cx: &mut Context<Self>) {
        if !self.writing_is_open() {
            self.update_comparison(cx);
        }
    }

    fn update_comparison(&mut self, cx: &mut Context<Self>) {
        let at = self.comparison_selection(cx);
        if self
            .comparison
            .repeat
            .as_ref()
            .is_some_and(|(old, _)| Some(old) != at.as_ref())
        {
            self.comparison.repeat = None;
        }
        if self
            .comparison
            .notice
            .as_ref()
            .is_some_and(|notice| Some(&notice.at) != at.as_ref())
        {
            self.comparison.notice = None;
        }
        let (request, previous) = at
            .and_then(|at| self.requested_comparison(at))
            .map_or((None, None), |(request, previous)| {
                (Some(request), previous)
            });
        if self.comparison.request == request {
            return;
        }
        self.comparison.pending = None;
        self.comparison.mark_when_ready = false;
        self.comparison.previous = None;
        self.comparison.unavailable = false;
        self.comparison.request = request.clone();
        let painted = self.comparison.painted.take();
        if painted.is_some() {
            self.invalidate_comment_targets();
        }
        // Replace in one pass if the new result is already available for the same view.
        let same_view = previous.is_some()
            && painted
                .as_ref()
                .zip(request.as_ref())
                .is_some_and(|((old, _), new)| {
                    old.generation == new.at.generation
                        && old.view_generation == new.at.view_generation
                        && old.file == new.at.file
                });
        if let Some((old, _)) = painted.filter(|_| !same_view) {
            self.redraw_comparison(&old, None, cx);
        }
        let Some(request) = request else { return };
        match &request.source {
            Source::Last(_) => self.show_comparison(&request.at, previous, false, cx),
            Source::Unavailable => self.comparison.unavailable = true,
            Source::Pinned(sha) => self.load_pinned(request.clone(), sha.clone(), cx),
        }
    }

    fn load_pinned(&mut self, request: Request, sha: String, cx: &mut Context<Self>) {
        #[cfg(test)]
        if let Some((_, previous)) = self
            .comparison
            .fixture
            .pinned
            .as_ref()
            .filter(|(id, _)| id == &sha)
        {
            let previous = previous.clone();
            let unavailable = previous.is_none();
            self.show_comparison(&request.at, previous, unavailable, cx);
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let file = request.at.file;
        let task = cx.background_executor().spawn(async move {
            let url = opened.pr.https_url();
            let review = opened.interdiff(&session, &url);
            opened.with_attempted(|attempted| {
                review.compare_from_with_note(
                    &CompareFrom::Pinned(sha),
                    &opened.files[file],
                    &hunk_review_core::catchup::HunkState::Never,
                    attempted,
                )
            })
        });
        self.comparison.pending = Some(cx.spawn(async move |this, cx| {
            let (diff, unavailable) = match task.await {
                Ok((diff, note)) => (diff, note == Some(Note::PreviousVersionUnavailable)),
                Err(error) => {
                    eprintln!(
                        "{}",
                        redact(&t_args(
                            "interdiff.compare_failed",
                            &[("error", &format_args!("{error:#}"))],
                        )),
                    );
                    (None, true)
                }
            };
            let _ = this.update(cx, |this, cx| {
                if this.comparison.request.as_ref() != Some(&request)
                    || this.comparison_selection(cx).as_ref() != Some(&request.at)
                {
                    return;
                }
                this.comparison.pending = None;
                this.show_comparison(&request.at, diff, unavailable, cx);
                if std::mem::take(&mut this.comparison.mark_when_ready) {
                    let State::Ready(ready) = &this.state else {
                        return;
                    };
                    let viewed = ready.viewed(request.at.file);
                    if !this.mark_comparison(cx) {
                        let hunk = request.at.hunk;
                        this.save_mark(request.at.file, hunk, !viewed[hunk], cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn show_comparison(
        &mut self,
        at: &Selection,
        diff: Option<Arc<PreviousDiff>>,
        unavailable: bool,
        cx: &mut Context<Self>,
    ) {
        self.comparison.painted = diff.as_ref().and_then(|diff| {
            self.redraw_comparison(at, Some(diff), cx)
                .map(|rows| (at.clone(), rows))
        });
        self.comparison.previous = diff;
        self.comparison.unavailable = unavailable;
        if self.comparison.painted.is_some() {
            self.invalidate_comment_targets();
        }
    }

    fn redraw_comparison(
        &mut self,
        at: &Selection,
        previous: Option<&PreviousDiff>,
        cx: &mut Context<Self>,
    ) -> Option<HistoricalNumbers> {
        if at.generation != self.generation || at.view_generation != self.view_generation {
            return None;
        }
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let FileState::Shown {
            view,
            normal: Some(normal),
            ..
        } = ready.files.get(&at.file)?
        else {
            return None;
        };
        let view = view.clone();
        let top = view.top_diff_row(cx);
        let deferred = view.scroll(cx).0.borrow().deferred_scroll_to_item;
        // An asynchronous comparison can arrive before a queued reveal is drawn.
        let pending_hunk_reveal = deferred.is_some_and(|item| {
            item.scroll_strict
                && item.strategy == ScrollStrategy::Top
                && item.item_index == view.hunk_display_row(at.hunk, cx)
        });
        let normal_top = view.normal_top(&normal.diff, top, cx);
        let viewed = ready.viewed(at.file);
        let (diff, historical) = previous.map_or_else(
            || (normal.diff.clone(), None),
            |previous| splice_comparison(normal, at.hunk, previous),
        );
        let spans = normal.spans.clone();
        let top = if top == 0 && deferred.is_none() {
            0
        } else {
            normal.diff.rows.get(normal_top).map_or(0, |row| {
                row.new
                    .and_then(|line| diff.row_of_new(line))
                    .or_else(|| row.old.and_then(|line| diff.row_of_old(line)))
                    .or_else(|| row.hunk.map(|hunk| diff.hunks[hunk].rows.start))
                    .unwrap_or(normal_top)
            })
        };
        {
            let mut blocks = view.blocks().borrow_mut();
            *blocks = super::DiffBlocks {
                split_headers: blocks.split_headers.take(),
                ..Default::default()
            };
        }
        match &view {
            DiffView::Unified(view, ..) => view.update(cx, |view, cx| {
                view.set_diff(diff, cx);
                view.set_viewed(viewed, cx);
                if let Some((old, new)) = spans {
                    view.set_spans(old, new, cx);
                }
            }),
            DiffView::Split(view, ..) => view.update(cx, |view, cx| {
                view.set_diff(diff, cx);
                view.set_viewed(viewed, cx);
                if let Some((old, new)) = spans {
                    view.set_spans(old, new, cx);
                }
            }),
        }
        let row = if pending_hunk_reveal {
            view.hunk_display_row(at.hunk, cx)
        } else {
            let top = top.min(view.diff(cx).rows.len().saturating_sub(1));
            view.drawn_row(top, cx).unwrap_or(0)
        };
        let (strategy, offset) = deferred.map_or((ScrollStrategy::Top, 0), |item| {
            (item.strategy, item.offset)
        });
        view.scroll(cx)
            .scroll_to_item_strict_with_offset(row, strategy, offset);
        self.draw_cursor(&TabId::Pr(at.file), cx);
        historical
    }

    pub(super) fn clear_comparison_notice(&mut self, cx: &mut Context<Self>) {
        if self.comparison.notice.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn clear_comparison_feedback(&mut self, cx: &mut Context<Self>) {
        self.clear_comparison_notice(cx);
        self.comparison.repeat = None;
        self.comparison.mark_when_ready = false;
    }

    pub(super) fn mark_comparison(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_comparison(cx);
        let Some(at) = self.comparison_selection(cx) else {
            return false;
        };
        if self.comparison.pending.is_some() {
            self.comparison.mark_when_ready = true;
            return true;
        }
        let State::Ready(ready) = &self.state else {
            return false;
        };
        let Some(FileState::Shown {
            normal: Some(normal),
            ..
        }) = ready.files.get(&at.file)
        else {
            return false;
        };
        let targets = if let Some((_, targets)) = &self.comparison.repeat {
            targets.clone()
        } else {
            let Some(compare) = self.comparison.previous.clone() else {
                return false;
            };
            let caret = self
                .cursors
                .get(&TabId::Pr(at.file))
                .map(|cursor| cursor.position.line);
            let Some(selected) = selected_change(&normal.layout, at.hunk, &compare.layout, caret)
            else {
                return false;
            };
            match review_space::targets(&compare, selected, &normal.layout) {
                SpaceTarget::Mark(targets) => targets,
                SpaceTarget::NotMarked => {
                    self.explain_not_marked(at, &compare, selected, cx);
                    return true;
                }
            }
        };
        let path = ready.opened.files[at.file].path();
        let t = ready.opened.shown_head();
        let all_marked = ready.marks.as_ref().is_some_and(|marks| {
            targets.iter().all(|&hunk| {
                let target =
                    hunk_review_core::marks::MarkTarget::new(&path, &normal.layout.hunks[hunk]);
                marks
                    .viewed_heads(&target)
                    .iter()
                    .any(|(head, _)| *head == t)
            })
        });
        let file = at.file;
        self.comparison.repeat = Some((at, targets.clone()));
        self.save_marks(file, &targets, !all_marked, cx);
        true
    }

    fn explain_not_marked(
        &mut self,
        at: Selection,
        previous: &PreviousDiff,
        selected: usize,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let from = previous.head.clone();
        let span = &previous.layout.hunks[selected];
        let mut changes = previous.layout.blocks[span.blocks.clone()]
            .iter()
            .filter_map(|block| match block {
                Block::Change { old, .. } => Some(old),
                Block::Context { .. } => None,
            });
        let old_range = changes
            .next()
            .map(|first| first.start..changes.next_back().unwrap_or(first).end);
        let file = at.file;
        #[cfg(test)]
        if let Some(reason) = self.comparison.fixture.explanation.clone() {
            self.comparison.notice = Some(Notice {
                at,
                reason,
                _task: None,
            });
            cx.notify();
            return;
        }
        let selected_at = at.clone();
        let task = old_range.map(|old_range| {
            let task = cx.background_executor().spawn(async move {
                let url = opened.pr.https_url();
                let review = opened.interdiff(&session, &url);
                opened.with_attempted(|attempted| {
                    review_space::explain_not_marked(
                        &review,
                        opened.files[file].raw.path(),
                        &from,
                        old_range,
                        attempted,
                    )
                    .unwrap_or_default()
                })
            });
            cx.spawn(async move |this, cx| {
                let reason = task.await;
                let _ = this.update(cx, |this, cx| {
                    if this.comparison_selection(cx).as_ref() == Some(&selected_at)
                        && let Some(notice) = &mut this.comparison.notice
                        && notice.at == selected_at
                    {
                        notice.reason = reason;
                        cx.notify();
                    }
                });
            })
        });
        self.comparison.notice = Some(Notice {
            at,
            reason: NotMarkedReason::default(),
            _task: task,
        });
        cx.notify();
    }

    pub(super) fn comparison_body(&self, view: &DiffView, cx: &Context<Self>) -> AnyElement {
        let notice = self
            .comparison
            .notice
            .as_ref()
            .map(|notice| {
                let mut message = t("review.not_marked").to_owned();
                if let Some(commit) = &notice.reason.introduced {
                    message.push_str(" · ");
                    message.push_str(&t_args(
                        "review.not_marked_in",
                        &[("sha", &short_sha(&commit.sha))],
                    ));
                }
                if let Some(commit) = &notice.reason.removed {
                    message.push_str(" · ");
                    message.push_str(&t_args(
                        "review.not_marked_gone",
                        &[("sha", &short_sha(&commit.sha))],
                    ));
                }
                (notice.at.hunk, "compare-not-marked", message)
            })
            .or_else(|| {
                let request = self.comparison.request.as_ref()?;
                self.comparison.unavailable.then(|| {
                    (
                        request.at.hunk,
                        "compare-unavailable",
                        t("review.version_unavailable").to_owned(),
                    )
                })
            });
        let historical = self
            .comparison
            .painted
            .as_ref()
            .map(|(_, rows)| rows.clone());
        if notice.is_none() && historical.is_none() {
            return view.element(true, cx);
        }
        let p = *cx.palette();
        let diff_view = view.clone();
        // Lievre owns the scroll list. Paint just the historical number cells and the
        // transient notice using its scroll geometry, without changing list row indices.
        let overlays = canvas(
            move |_, window, cx| {
                let build = |window: &mut gpui::Window, cx: &mut gpui::App| -> Vec<AnyElement> {
                    let (scroll, width, pairs) = match &diff_view {
                        DiffView::Unified(view, ..) => {
                            let view = view.read(cx);
                            (&view.scroll, view.number_width(), None)
                        }
                        DiffView::Split(view, ..) => {
                            let view = view.read(cx);
                            (&view.scroll, view.number_width(), Some(view.rows()))
                        }
                    };
                    let (bounds, offset) = {
                        let scroll = scroll.0.borrow();
                        (scroll.base_handle.bounds(), scroll.base_handle.offset().y)
                    };
                    let top = (f32::from(-offset) / ROW).floor().max(0.0) as usize;
                    let visible = (f32::from(bounds.size.height) / ROW).ceil() as usize + 1;
                    let diff = diff_view.diff(cx);
                    let count = pairs.map_or(diff.rows.len(), <[_]>::len);
                    let y = |row| bounds.origin.y + offset + px(ROW * row as f32);
                    let mut numbers = Vec::new();
                    if let Some(numbers_by_row) = &historical {
                        let blocks = diff_view.blocks().borrow();
                        for i in top..top + visible {
                            let (line, block) = blocks.line_at(i);
                            if block || line >= count {
                                continue;
                            }
                            let row = match pairs {
                                Some(pairs) => pairs[line].left,
                                None => Some(line),
                            };
                            let Some(row) = row else {
                                continue;
                            };
                            let Some(number) = row
                                .checked_sub(numbers_by_row.start)
                                .and_then(|index| numbers_by_row.old.get(index))
                                .copied()
                                .flatten()
                            else {
                                continue;
                            };
                            let row = &diff.rows[row];
                            let bg = match row.kind {
                                Kind::Del => p.danger_soft,
                                _ => p.surface_raised,
                            };
                            numbers.push((i, number, bg));
                        }
                    }
                    let notice = notice.as_ref().and_then(|(hunk, id, message)| {
                        diff.hunks.get(*hunk)?;
                        let start = diff_view.hunk_display_row(*hunk, cx);
                        let blocks = diff_view.blocks().borrow();
                        let (line, _) = blocks.line_at(start);
                        Some((blocks.display_row(line + 1), *id, message))
                    });
                    let mut elements = Vec::new();
                    for (i, number, bg) in numbers {
                        let mut cell = div()
                            .id(("compare-old-number", i))
                            .debug_selector(move || format!("compare-old-number-{number}"))
                            .w(px(width))
                            .h(px(ROW))
                            .pr(px(NUMBER_GAP))
                            .flex()
                            .justify_end()
                            .font(mono(weight::REGULAR))
                            .text_size(px(text::MONO_MIN))
                            .line_height(px(lievre_gpui::core::line::body(text::MONO_MIN)))
                            .bg(hsla(bg))
                            .text_color(hsla(p.info))
                            .child(number.to_string())
                            .into_any_element();
                        cell.prepaint_as_root(
                            point(bounds.origin.x + px(GUTTER + NUMBER_GAP), y(i)),
                            size(
                                AvailableSpace::Definite(px(width)),
                                AvailableSpace::Definite(px(ROW)),
                            ),
                            window,
                            cx,
                        );
                        elements.push(cell);
                    }
                    if let Some((row, id, message)) = notice {
                        let left = px(GUTTER);
                        let width = (bounds.size.width - left).max(px(0.0));
                        let bottom = (bounds.size.height - px(ROW)).max(px(0.0));
                        let position = (y(row) - bounds.origin.y).clamp(px(0.0), bottom);
                        let blocks = diff_view.blocks().borrow();
                        let origin = bounds.origin.y + position;
                        let slot = blocks.slots.partition_point(|slot| y(slot.end) <= origin);
                        let overlaps = blocks
                            .slots
                            .get(slot)
                            .is_some_and(|slot| y(slot.start) < origin + px(ROW));
                        let position = if overlaps {
                            // Clamping at the viewport edge can move the notice back into a block.
                            (top..(top + visible).min(blocks.display_row(count)))
                                .filter(|&i| !blocks.line_at(i).1)
                                .filter(|&i| (px(0.0)..=bottom).contains(&(y(i) - bounds.origin.y)))
                                .min_by_key(|&i| i.abs_diff(row))
                                .map(|i| y(i) - bounds.origin.y)
                        } else {
                            Some(position)
                        };
                        let Some(position) = position else {
                            return elements;
                        };
                        let mut strip = div()
                            .id(id)
                            .debug_selector(move || id.into())
                            .w(width)
                            .h(px(ROW))
                            .px(px(space::S2))
                            .flex()
                            .items_center()
                            .bg(hsla(p.warning_soft))
                            .text_color(hsla(p.warning))
                            .text_size(px(text::SM))
                            .child(div().truncate().child(message.clone()))
                            .into_any_element();
                        strip.prepaint_as_root(
                            point(bounds.origin.x + left, bounds.origin.y + position),
                            size(
                                AvailableSpace::Definite(width),
                                AvailableSpace::Definite(px(ROW)),
                            ),
                            window,
                            cx,
                        );
                        elements.push(strip);
                    }
                    elements
                };
                // The list's bounds: the header row above the list is not part of them.
                let list = match &diff_view {
                    DiffView::Unified(view, ..) => {
                        view.read(cx).scroll.0.borrow().base_handle.bounds()
                    }
                    DiffView::Split(view, ..) => {
                        view.read(cx).scroll.0.borrow().base_handle.bounds()
                    }
                };
                (list, build(window, cx))
            },
            |_, (list, mut elements), window, cx| {
                // A cell of a row scrolled half out of view must not paint over the header.
                window.with_content_mask(Some(gpui::ContentMask { bounds: list }), |window| {
                    for element in &mut elements {
                        element.paint(window, cx);
                    }
                });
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
            .child(view.element(true, cx))
            .child(overlays)
            .into_any_element()
    }
}

// A caret on a comparison change selects that hunk, even where T equals base. Otherwise,
// use the first comparison hunk that actually touches the selected PR hunk's change band.
fn selected_change(
    current: &Layout,
    hunk: usize,
    previous: &Layout,
    caret: Option<usize>,
) -> Option<usize> {
    let band = change_band(current, hunk)?;
    let mut overlap = None;
    for (index, span) in previous.hunks.iter().enumerate() {
        for block in &previous.blocks[span.blocks.clone()] {
            let Block::Change { new, .. } = block else {
                continue;
            };
            if caret
                .and_then(|line| u32::try_from(line).ok())
                .is_some_and(|line| new.contains(&line) || new.is_empty() && new.start == line)
            {
                return Some(index);
            }
            if overlap.is_none() && reaches_band(block, &band) {
                overlap = Some(index);
            }
        }
    }
    overlap
}

fn touches(a: &Range<u32>, b: &Range<u32>) -> bool {
    if a.is_empty() || b.is_empty() {
        a.start <= b.end && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}

fn reaches_band(block: &Block, band: &Range<u32>) -> bool {
    let Block::Change { old, new } = block else {
        return false;
    };
    touches(new, band) || old.len() > new.len() && band.start <= new.end && new.end <= band.end
}

fn change_band(layout: &Layout, hunk: usize) -> Option<Range<u32>> {
    let mut changes = layout.blocks[layout.hunks.get(hunk)?.blocks.clone()]
        .iter()
        .filter_map(|block| match block {
            Block::Change { new, .. } => Some(new),
            Block::Context { .. } => None,
        });
    let first = changes.next()?;
    Some(first.start..changes.next_back().unwrap_or(first).end)
}

/// Replace the change band in-place. Git's three context lines already exist in the
/// full-file view, and the PR hunk indices still identify the original marks.
fn splice_comparison(
    normal: &NormalDiff,
    hunk: usize,
    previous: &PreviousDiff,
) -> (FileDiff, Option<HistoricalNumbers>) {
    let Some(band) = change_band(&normal.layout, hunk) else {
        return (normal.diff.clone(), None);
    };
    let mut diff = normal.diff.clone();
    let replaced = diff.hunks[hunk].rows.clone();
    let mut rows = Vec::new();
    for block in &previous.layout.blocks {
        match block {
            Block::Context { old, new } => {
                rows.extend(
                    (new.start.max(band.start)..new.end.min(band.end)).map(|line| Row {
                        kind: Kind::Context,
                        old: Some(old.start + (line - new.start) + 1),
                        new: Some(line + 1),
                        text: previous.new.line(line as usize),
                        hunk: Some(hunk),
                    }),
                );
            }
            Block::Change { old, new } if reaches_band(block, &band) => {
                let paired = old.len().min(new.len()) as u32;
                rows.extend(
                    (old.clone())
                        .filter(|line| {
                            let offset = *line - old.start;
                            if offset < paired {
                                band.contains(&(new.start + offset))
                            } else {
                                band.start <= new.end && new.end <= band.end
                            }
                        })
                        .map(|line| Row {
                            kind: Kind::Del,
                            old: Some(line + 1),
                            new: None,
                            text: previous.old.line(line as usize),
                            hunk: Some(hunk),
                        }),
                );
                rows.extend(
                    (new.start.max(band.start)..new.end.min(band.end)).map(|line| Row {
                        kind: Kind::Add,
                        old: None,
                        new: Some(line + 1),
                        text: previous.new.line(line as usize),
                        hunk: Some(hunk),
                    }),
                );
            }
            Block::Change { .. } => {}
        }
    }
    let historical = replaced.start..replaced.start + rows.len();
    // Lievre looks up left syntax colors by old line number. Keep historical
    // numbers in the overlay so these rows never index the PR base's colors.
    let numbers = HistoricalNumbers {
        start: historical.start,
        replaced_len: replaced.len(),
        old: rows.iter_mut().map(|row| row.old.take()).collect(),
    };
    let replaced_len = replaced.len();
    let relocate = |row| row - replaced_len + historical.len();
    diff.rows.splice(replaced, rows);
    diff.hunks[hunk].rows = historical.clone();
    for following in &mut diff.hunks[hunk + 1..] {
        following.rows = relocate(following.rows.start)..relocate(following.rows.end);
    }
    (diff, Some(numbers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_options_keep_pinned_in_the_middle() {
        let modes = [
            CompareFrom::Last,
            CompareFrom::Pinned("1234567".into()),
            CompareFrom::Main,
        ];
        let keys = [
            "review.compare_last",
            "review.compare_pinned",
            "review.compare_main",
        ];

        for (index, mode) in modes.iter().enumerate() {
            let options = CompareOptions::new(Some("1234567"), mode);
            assert_eq!(options.items.each_ref().map(|(key, _)| *key), keys);
            assert_eq!(options.selected, index);
            assert_eq!(options.items[index].1.as_ref(), Some(mode));
            assert_eq!(options.disabled_items().next(), None);
        }

        for index in [0, 2] {
            let options = CompareOptions::new(None, &modes[index]);
            assert_eq!(options.items.each_ref().map(|(key, _)| *key), keys);
            assert_eq!(options.selected, index);
            assert_eq!(options.items[index].1.as_ref(), Some(&modes[index]));
            assert_eq!(options.disabled_items().collect::<Vec<_>>(), [1]);
        }
    }

    #[test]
    fn compare_headers_show_short_shas_and_mode_labels() {
        let from = "1234567890";
        let to = "abcdef0123";
        // The process-wide locale may be either language, so the texts come from the catalog.
        for (mode, key) in [
            (CompareFrom::Last, "review.compare_header_last"),
            (
                CompareFrom::Pinned(from.into()),
                "review.compare_header_pinned",
            ),
            (CompareFrom::Main, "review.compare_header_main"),
        ] {
            let (left, right) = compare_headers(&mode, from, to);
            assert_eq!(left.as_ref(), t_args(key, &[("sha", &"1234567")]));
            assert!(
                left.contains("1234567") && !left.contains("{sha}"),
                "{left}"
            );
            assert_eq!(
                right.as_ref(),
                t_args("review.compare_header_viewing", &[("sha", &"abcdef0")])
            );
        }
    }
}
