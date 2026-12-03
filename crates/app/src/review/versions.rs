use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use hunk_review_core::catchup::{self, HunkState};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::proc::redact;
use hunk_review_core::session::{FileView, Opened};
use hunk_review_core::timeline::{CommitState, Timeline, TimelineEntry};
use lievre_gpui::tokens::{radius, space, text};
use lievre_gpui::ui::button::Badge;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::keys::Direction;
use super::{FileState, Ready, Review, State};
use crate::lsp_worker::Request;
use crate::review_progress::{FileProgress, pending_order, restore_tabs};

pub(super) fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn warn(key: &str, error: &anyhow::Error) {
    eprintln!(
        "{}",
        redact(&t_args(key, &[("error", &format_args!("{error:#}"))]))
    );
}

impl Ready {
    pub(super) fn refresh_mark_views(&mut self, cx: &mut App) {
        for i in 0..self.progress.len() {
            self.refresh_progress(i);
        }
        for (&i, state) in &self.files {
            if let FileState::Shown { view, .. } = state {
                view.set_viewed(self.viewed(i), cx);
            }
        }
    }
}

impl Review {
    pub(super) fn build_timeline(&mut self, cx: &mut Context<Self>) {
        drop(self.timeline_task.take());
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        let marks = ready.marks.clone();
        let session = self.session.clone();
        let task = cx.background_executor().spawn(async move {
            Timeline::build(
                &session.runner,
                &session.git,
                &opened.repo,
                &opened.info.base_ref_oid,
                &opened.info.head_ref_oid,
                marks.as_ref(),
            )
        });
        self.timeline_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(timeline) => {
                    this.timeline = Some(timeline);
                    this.classify_hunks(cx);
                    cx.notify();
                }
                Err(error) => warn("review.timeline_error", &error),
            });
        }));
    }

    pub(super) fn classify_hunks(&mut self, cx: &mut Context<Self>) {
        drop(self.catchup_task.take());
        let (State::Ready(ready), Some(timeline)) = (&mut self.state, &self.timeline) else {
            return;
        };
        let Some(marks) = ready.marks.clone() else {
            return;
        };
        if !ready
            .opened
            .files
            .iter()
            .any(|file| marks.has_path(&file.path()))
        {
            ready.catchup.clear();
            return;
        }
        let timeline = timeline.clone();
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let task = cx.background_executor().spawn(async move {
            let url = opened.pr.https_url();
            let review = opened.interdiff(&session, &url);
            let mut states = HashMap::new();
            for (index, file) in opened.files.iter().enumerate() {
                if file.binary || !marks.has_path(&file.path()) {
                    continue;
                }
                let result = opened
                    .load_file(&session, file)
                    .and_then(|view| match view {
                        FileView::Binary => Ok(Vec::new()),
                        FileView::Text { layout, .. } => opened.with_attempted(|attempted| {
                            catchup::classify(&review, file, &layout, &marks, &timeline, attempted)
                        }),
                    });
                match result {
                    Ok(hunks) => {
                        states.insert(index, hunks);
                    }
                    Err(error) => warn("review.catchup_error", &error),
                }
            }
            states
        });
        self.catchup_task = Some(cx.spawn(async move |this, cx| {
            let states = task.await;
            let _ = this.update(cx, |this, cx| {
                if let State::Ready(ready) = &mut this.state {
                    ready.catchup = states;
                    ready.refresh_mark_views(cx);
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn cancel_version(&mut self) {
        self.pending_version = None;
        drop(self.version_task.take());
    }

    pub(super) fn view_version(&mut self, sha: &str, cx: &mut Context<Self>) {
        if self.reloading || self.pending_version.as_deref() == Some(sha) {
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        self.cancel_version();
        self.version_error = None;
        if sha == opened.shown_head() {
            cx.notify();
            return;
        }
        if let Some(head) = &self.head
            && head.shown_head() == sha
        {
            self.show_version(head.clone(), cx);
            return;
        }
        let session = self.session.clone();
        let sha = sha.to_owned();
        self.pending_version = Some(sha.clone());
        let requested = sha.clone();
        let task = cx
            .background_executor()
            .spawn(async move { opened.at_version(&session, &requested) });
        self.version_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.pending_version = None;
                match result {
                    Ok(opened) => {
                        let recovered = this.timeline.as_ref().is_some_and(|timeline| {
                            timeline.entries.iter().any(|entry| {
                                matches!(entry,
                                TimelineEntry::Commit(commit)
                                    if commit.sha == opened.shown_head() && !commit.available)
                            })
                        });
                        this.show_version(Arc::new(opened), cx);
                        if recovered {
                            this.build_timeline(cx);
                        }
                    }
                    Err(error) => {
                        warn("review.version_error", &error);
                        this.version_error = Some(sha);
                        cx.notify();
                    }
                }
            });
        }));
    }

    pub(super) fn show_version(&mut self, opened: Arc<Opened>, cx: &mut Context<Self>) {
        self.clear_all_hover(cx);
        self.clear_note(cx);
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if ready.opened.is_head()
            && let Some(worker) = &self.worker
        {
            for tab in &ready.outside {
                worker.send(Request::DidClose(tab.path.clone()));
            }
        }
        let (tabs, selected) = restore_tabs(
            &ready.opened.files,
            &opened.files,
            &ready.tabs,
            ready.selected,
        );
        let marks = ready.marks.take();
        let progress: Vec<_> = opened
            .files
            .iter()
            .map(|file| FileProgress::new(file, marks.as_ref()))
            .collect();
        let order = pending_order(&progress);
        self.generation += 1;
        self.view_generation += 1;
        self.request_id.fetch_add(1, Ordering::AcqRel);
        self.pending_definition = None;
        self.queued_lsp.clear();
        self.history = Default::default();
        self.cursors.clear();
        self.pressed_caret = None;
        self.deferred_navigation = None;
        self.confirm_trust = false;
        self.viewing = (!opened.is_head()).then(|| opened.shown_head().to_owned());
        self.state = State::Ready(Box::new(Ready {
            opened: opened.clone(),
            tabs,
            selected,
            files: HashMap::new(),
            outside: Vec::new(),
            selected_outside: None,
            jump_scroll: HashMap::new(),
            navigation: HashMap::new(),
            scroll_anchors: HashMap::new(),
            progress,
            scanning: !order.is_empty(),
            marks,
            marks_error: ready.marks_error,
            catchup: HashMap::new(),
        }));
        if let Some(selected) = selected {
            self.open_file(selected, cx);
        }
        if !order.is_empty() {
            self.scan_progress(opened, order, cx);
        }
        self.classify_hunks(cx);
        cx.notify();
    }

    pub(super) fn step_version(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let (State::Ready(ready), Some(timeline)) = (&self.state, &self.timeline) else {
            return;
        };
        let head = ready.opened.info.head_ref_oid.as_str();
        let shown = self
            .pending_version
            .as_deref()
            .or(self.version_error.as_deref())
            .unwrap_or(ready.opened.shown_head());
        // Gone versions follow the historical PR commits. Head is the forward endpoint.
        let versions: Vec<_> = timeline
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TimelineEntry::Commit(commit) if commit.sha != head => Some(commit.sha.as_str()),
                _ => None,
            })
            .chain(std::iter::once(head))
            .collect();
        let Some(index) = versions.iter().position(|sha| *sha == shown) else {
            return;
        };
        let next = match direction {
            Direction::Previous => index.checked_sub(1),
            Direction::Next => index.checked_add(1),
        };
        if let Some(sha) = next
            .and_then(|next| versions.get(next))
            .map(|&sha| sha.to_owned())
        {
            self.view_version(&sha, cx);
        }
    }

    pub(super) fn historical_lsp_label(&self) -> Option<String> {
        Some(t_args(
            "review.lsp_off_at",
            &[("sha", &short_sha(self.viewing.as_deref()?))],
        ))
    }

    pub(super) fn timeline_panel(&self, ready: &Ready, cx: &Context<Self>) -> Option<AnyElement> {
        let timeline = self.timeline.as_ref()?;
        let palette = *cx.palette();
        let generation = self.generation;
        let toggle = div()
            .id("timeline-toggle")
            .role(gpui::Role::Button)
            .cursor_pointer()
            .px(px(space::S4))
            .py(px(space::S2))
            .child(t(if self.timeline_folded {
                "review.timeline_closed"
            } else {
                "review.timeline_open"
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                this.timeline_folded = !this.timeline_folded;
                cx.notify();
            }));
        let rows = (!self.timeline_folded).then(|| {
            div()
                .id("timeline-rows")
                .max_h(px(170.0))
                .overflow_y_scroll()
                .children(timeline.entries.iter().enumerate().map(|(index, entry)| {
                    let row = div()
                        .flex()
                        .items_center()
                        .gap(px(space::S2))
                        .px(px(space::S4))
                        .py(px(space::S1))
                        .text_size(px(text::SM));
                    let TimelineEntry::Commit(commit) = entry else {
                        let TimelineEntry::Base { merge_base } = entry else {
                            unreachable!()
                        };
                        return row
                            .id("timeline-base")
                            .debug_selector(|| "timeline-base".into())
                            .child(t_args(
                                "review.timeline_base",
                                &[("sha", &short_sha(merge_base))],
                            ))
                            .into_any_element();
                    };
                    let sha = commit.sha.clone();
                    let gone = commit.state == CommitState::Gone;
                    let viewing = self.viewing.as_deref() == Some(commit.sha.as_str());
                    let count = ready
                        .marks
                        .as_ref()
                        .map_or(commit.viewed, |marks| marks.count_at(&sha));
                    let label = format!("{} {}", short_sha(&sha), commit.subject);
                    let selector = format!("timeline-version-{index}");
                    row.id(("timeline-version", index))
                        .debug_selector(move || selector.clone())
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .hover(move |row| row.bg(hsla(palette.frame_hover)))
                        .children(gone.then(|| {
                            div()
                                .size(px(9.0))
                                .flex_none()
                                .rounded_full()
                                .border_1()
                                .border_dashed()
                                .border_color(hsla(palette.muted))
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().child(label))
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(space::S1))
                                        .children(gone.then(|| {
                                            Badge::new(t(if commit.available {
                                                "review.version_kept"
                                            } else {
                                                "review.timeline_unavailable"
                                            }))
                                        }))
                                        .children(commit.rebased_onto_main.then(|| {
                                            div()
                                                .flex_none()
                                                .px(px(space::S2))
                                                .rounded(px(radius::SM))
                                                .bg(hsla(palette.warning_soft))
                                                .text_color(hsla(palette.warning))
                                                .text_size(px(text::XS))
                                                .child(t("review.version_rebased"))
                                        }))
                                        .children(viewing.then(|| {
                                            div()
                                                .id("timeline-viewing")
                                                .debug_selector(|| "timeline-viewing".into())
                                                .child(Badge::new(t("review.version_viewing")))
                                        })),
                                ),
                        )
                        .children((count > 0).then(|| {
                            div()
                                .flex_none()
                                .child(t_args("review.timeline_viewed", &[("count", &count)]))
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.generation == generation {
                                this.view_version(&sha, cx);
                            }
                        }))
                        .into_any_element()
                }))
        });
        Some(
            div()
                .flex_none()
                .border_b_1()
                .border_color(hsla(palette.border))
                .child(toggle)
                .children(rows)
                .into_any_element(),
        )
    }

    pub(super) fn hunks_panel(&self, ready: &Ready, cx: &Context<Self>) -> Option<AnyElement> {
        self.timeline.as_ref()?;
        let marks = ready.marks.as_ref()?;
        let palette = *cx.palette();
        let generation = self.generation;
        let mut changed = Vec::new();
        let mut never = Vec::new();
        let mut notes = Vec::new();
        let mut viewed = 0;
        for (file, change) in ready.opened.files.iter().enumerate() {
            let path = change.path();
            let Some(spans) = ready.progress[file].hunks.spans() else {
                continue;
            };
            let states = ready.catchup.get(&file);
            if states.is_none() && marks.has_path(&path) {
                continue;
            }
            for (hunk, span) in spans.iter().enumerate() {
                let state = states
                    .and_then(|states| states.get(hunk))
                    .unwrap_or(&HunkState::Never);
                let (rows, badge, detail) = match state {
                    HunkState::Viewed { .. } => {
                        viewed += 1;
                        continue;
                    }
                    HunkState::Changed { from, gone, .. } => (
                        &mut changed,
                        "review.hunk_changed",
                        Some(t_args(
                            if *gone {
                                "review.hunk_last_gone"
                            } else {
                                "review.hunk_last"
                            },
                            &[("sha", &short_sha(from))],
                        )),
                    ),
                    HunkState::Never => (&mut never, "review.hunk_never", None),
                    HunkState::Note(note) => (
                        &mut notes,
                        "review.hunk_note",
                        Some(t(note.message_key()).into()),
                    ),
                };
                rows.push(
                    div()
                        .id(gpui::SharedString::from(format!(
                            "catchup-hunk-{file}-{hunk}"
                        )))
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(space::S2))
                        .px(px(space::S4))
                        .py(px(space::S1))
                        .hover(move |row| row.bg(hsla(palette.frame_hover)))
                        .child(div().w(px(72.0)).flex_none().child(Badge::new(t(badge))))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .child(format!("{}:{}", path, span.new_start)),
                                )
                                .children(detail.map(|detail| {
                                    div().text_color(hsla(palette.muted)).child(detail)
                                })),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.generation == generation {
                                this.reveal_hunk(file, hunk, cx);
                            }
                        })),
                );
            }
        }
        let group = |selector: &'static str, key, rows: Vec<_>| {
            (!rows.is_empty()).then(|| {
                div()
                    .child(
                        div()
                            .id(selector)
                            .debug_selector(move || selector.into())
                            .px(px(space::S4))
                            .py(px(space::S1))
                            .text_color(hsla(palette.muted))
                            .child(t_args(key, &[("count", &rows.len())])),
                    )
                    .children(rows)
            })
        };
        Some(
            div()
                .flex_none()
                .border_b_1()
                .border_color(hsla(palette.border))
                .text_size(px(text::SM))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(space::S4))
                        .py(px(space::S2))
                        .child(t_args(
                            "review.hunks_at",
                            &[("sha", &short_sha(ready.opened.shown_head()))],
                        ))
                        .child(Badge::new(t_args(
                            "review.hunks_viewed",
                            &[("count", &viewed)],
                        ))),
                )
                .child(
                    div()
                        .id(("catchup-rows", generation as usize))
                        .max_h(px(145.0))
                        .overflow_y_scroll()
                        .children(group("catchup-changed", "review.hunks_changed", changed))
                        .children(group("catchup-never", "review.hunks_never", never))
                        .children(group("catchup-notes", "review.hunks_notes", notes)),
                )
                .into_any_element(),
        )
    }
}
