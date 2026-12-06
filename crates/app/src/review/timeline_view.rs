//! The PR timeline at the top left (Your idea 5): commits on the left, an axis with a marker
//! per row, and what you viewed and the comment threads on the right. Oldest at the top.
use std::collections::HashSet;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use hunk_review_core::comments::TimelineRow;
use hunk_review_core::i18n::{t, t_plural};
use hunk_review_core::timeline::{CommitState, TimelineEntry};
use lievre_gpui::tokens::{Palette, radius, space, text};
use lievre_gpui::ui::button::Badge;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::versions::short_sha;
use super::{Review, State};

/// Width of the commit column, right aligned against the axis.
const COMMIT_WIDTH: f32 = 152.0;
/// Width of the axis column. The line runs through its middle.
const AXIS_WIDTH: f32 = 72.0;
const LINE_WIDTH: f32 = 2.0;
/// The least height the timeline keeps when the left column is short.
const TIMELINE_MIN_HEIGHT: f32 = 120.0;

/// One row of the three column grid. The axis line is drawn first so the marker paints over it.
fn grid_row(
    left: impl IntoElement,
    marker: impl IntoElement,
    right: impl IntoElement,
    line: Hsla,
) -> Div {
    div()
        .flex()
        .min_h(px(36.0))
        .text_size(px(text::SM))
        .child(
            div()
                .w(px(COMMIT_WIDTH))
                .flex_none()
                .min_w_0()
                .pr(px(space::S2))
                .py(px(space::S1))
                .flex()
                .flex_col()
                .items_end()
                .text_right()
                .child(left),
        )
        .child(
            div()
                .w(px(AXIS_WIDTH))
                .flex_none()
                .relative()
                .flex()
                .justify_center()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px((AXIS_WIDTH - LINE_WIDTH) / 2.0))
                        .w(px(LINE_WIDTH))
                        .bg(line),
                )
                .child(marker),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(space::S2))
                .py(px(space::S1))
                .child(right),
        )
}

fn dot(p: &Palette, after: bool) -> Div {
    div()
        .mt(px(10.0))
        .size(px(12.0))
        .flex_none()
        .rounded_full()
        .border_2()
        .border_color(hsla(if after { p.muted } else { p.accent }))
        .bg(hsla(p.bg))
}

fn gone_dot(p: &Palette) -> Div {
    div()
        .mt(px(10.0))
        .size(px(12.0))
        .flex_none()
        .rounded_full()
        .border_2()
        .border_dashed()
        .border_color(hsla(p.muted))
        .bg(hsla(p.surface))
}

/// The eye icon drawn from two shapes: an almond outline and the pupil.
fn eye(p: &Palette) -> Div {
    div()
        .flex_none()
        .w(px(20.0))
        .h(px(16.0))
        .rounded(px(radius::SM))
        .bg(hsla(p.accent_soft))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(13.0))
                .h(px(9.0))
                .rounded_full()
                .border_1()
                .border_color(hsla(p.accent))
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(px(4.0)).rounded_full().bg(hsla(p.accent))),
        )
}

fn sha_label(sha: &str, color: Hsla, bold: bool) -> Div {
    div()
        .flex_none()
        .text_color(color)
        .when(bold, |label| label.font_weight(FontWeight::MEDIUM))
        .child(short_sha(sha).to_owned())
}

/// Whether each row is at or before the shown version T on the line (its line is the accent
/// colour). With T a PR commit, the PR commits up to T. With T a Gone version, T and the
/// commits (PR or Gone) among its ancestors. The base is always reached; with no T, every row is.
fn reached_rows(
    entries: &[TimelineEntry],
    viewing: Option<usize>,
    gone_ancestors: Option<&HashSet<&str>>,
) -> Vec<bool> {
    let Some(viewing) = viewing else {
        return vec![true; entries.len()];
    };
    let viewing_gone = matches!(&entries[viewing], TimelineEntry::Commit(commit)
        if commit.state == CommitState::Gone);
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| match entry {
            TimelineEntry::Base { .. } => true,
            _ if index == viewing => true,
            TimelineEntry::Commit(commit) if viewing_gone => {
                gone_ancestors.is_some_and(|ancestors| ancestors.contains(commit.sha.as_str()))
            }
            TimelineEntry::Commit(commit) if commit.state == CommitState::Gone => false,
            TimelineEntry::Commit(_) => index < viewing,
        })
        .collect()
}

impl Review {
    pub(super) fn timeline_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let entries = self.timeline_entries()?;
        let p = *cx.palette();
        let generation = self.generation;
        let ready = match &self.state {
            State::Ready(ready) => Some(ready),
            _ => None,
        };
        let shown = ready.map(|ready| ready.opened.shown_head().to_owned());
        let viewing_index = shown.as_deref().and_then(|shown| {
            entries.iter().position(|entry| match entry {
                TimelineEntry::Base { merge_base } => merge_base.eq_ignore_ascii_case(shown),
                TimelineEntry::Commit(commit) => commit.sha.eq_ignore_ascii_case(shown),
            })
        });
        // Pass the timeline's own sha: ancestors_of matches it exactly.
        let gone_ancestors = viewing_index
            .and_then(|viewing| match &entries[viewing] {
                TimelineEntry::Commit(commit) if commit.state == CommitState::Gone => {
                    Some(commit.sha.as_str())
                }
                _ => None,
            })
            .zip(self.timeline.as_ref())
            .map(|(sha, timeline)| timeline.ancestors_of(sha));
        let reached = reached_rows(entries, viewing_index, gone_ancestors.as_ref());
        let after = |index: usize| !reached[index];
        let line_color = |index: usize| hsla(if after(index) { p.border } else { p.accent });
        // The threads below T sit past T on the line.
        let below_color = |index: usize| {
            hsla(if after(index) || viewing_index == Some(index) {
                p.border
            } else {
                p.accent
            })
        };
        let marks = ready.and_then(|ready| ready.marks.as_ref());
        let header = div()
            .flex()
            .px(px(space::S4))
            .pt(px(space::S2))
            .pb(px(space::S1))
            .text_size(px(text::XS))
            .text_color(hsla(p.muted))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .w(px(COMMIT_WIDTH))
                    .flex_none()
                    .pr(px(space::S2))
                    .text_right()
                    .child(t("review.timeline_commits")),
            )
            .child(div().w(px(AXIS_WIDTH)).flex_none())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pl(px(space::S2))
                    .truncate()
                    .child(t("review.timeline_activity")),
            );
        let comment_rows = |row: &TimelineRow, line: Hsla, cx: &Context<Self>| {
            self.timeline_comment_items(row, cx)
                .into_iter()
                .map(move |(bubble, buried)| {
                    let marker = div()
                        .mt(px(12.0))
                        .size(px(8.0))
                        .flex_none()
                        .rounded(px(2.0))
                        .when(buried, |marker| {
                            marker
                                .bg(hsla(p.bg))
                                .border_1()
                                .border_dashed()
                                .border_color(hsla(p.muted))
                        })
                        .when(!buried, |marker| marker.bg(hsla(p.muted)));
                    grid_row(div(), marker, bubble, line).into_any_element()
                })
                .collect::<Vec<_>>()
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let line = line_color(index);
            let below = below_color(index);
            let after = after(index);
            let viewing = viewing_index == Some(index);
            let viewing_pill = || {
                div()
                    .id("timeline-viewing")
                    .debug_selector(|| "timeline-viewing".into())
                    .mt(px(6.0))
                    .px(px(6.0))
                    .h(px(22.0))
                    .flex_none()
                    .rounded_full()
                    .bg(hsla(p.accent))
                    .text_color(hsla(p.on_accent))
                    .text_size(px(text::XS))
                    .font_weight(FontWeight::BOLD)
                    .flex()
                    .items_center()
                    .child(t("review.version_viewing"))
                    .into_any_element()
            };
            let TimelineEntry::Commit(commit) = entry else {
                let TimelineEntry::Base { merge_base } = entry else {
                    unreachable!()
                };
                let comment_row = TimelineRow::Commit(merge_base.clone());
                let marker = if viewing {
                    viewing_pill()
                } else {
                    div()
                        .mt(px(8.0))
                        .w(px(20.0))
                        .h(px(16.0))
                        .flex_none()
                        .rounded(px(radius::SM))
                        .bg(hsla(p.text))
                        .text_color(hsla(p.bg))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(t("review.timeline_base_mark"))
                        .into_any_element()
                };
                let left = div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .child(
                        div()
                            .flex()
                            .gap(px(space::S1))
                            .child(sha_label(merge_base, hsla(p.text), false))
                            .child(
                                div()
                                    .text_color(hsla(p.muted))
                                    .child(t("review.timeline_base")),
                            ),
                    )
                    .children(
                        (self.pinned.as_ref() == Some(merge_base))
                            .then(|| Badge::new(t("review.version_pinned"))),
                    );
                let right = div()
                    .flex()
                    .items_center()
                    .gap(px(space::S2))
                    .children(self.timeline_comment_count(&comment_row, cx));
                rows.push(
                    grid_row(left, marker, right, line)
                        .id("timeline-base")
                        .debug_selector(|| "timeline-base".into())
                        .on_click(cx.listener({
                            let sha = merge_base.clone();
                            move |this, event: &gpui::ClickEvent, _, cx| {
                                if this.generation == generation && event.modifiers().shift {
                                    this.pin_version(&sha, cx);
                                }
                            }
                        }))
                        .into_any_element(),
                );
                rows.extend(comment_rows(&comment_row, below, cx));
                continue;
            };
            let sha = commit.sha.clone();
            let gone = commit.state == CommitState::Gone;
            let count = marks.map_or(commit.viewed, |marks| marks.count_at(&commit.sha));
            let selector = format!("timeline-version-{index}");
            let comment_row = TimelineRow::Commit(sha.clone());
            let available = commit.available || self.comment_version_available(&sha) == Some(true);
            let pinned = self.pinned.as_ref() == Some(&commit.sha);
            let marker = if viewing {
                viewing_pill()
            } else if gone {
                gone_dot(&p).into_any_element()
            } else {
                dot(&p, after).into_any_element()
            };
            let left = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .gap(px(space::S1))
                        .child(sha_label(
                            &sha,
                            hsla(if viewing {
                                p.accent
                            } else if gone {
                                p.muted
                            } else {
                                p.text
                            }),
                            viewing,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .when(gone, |subject| subject.text_color(hsla(p.muted)))
                                .child(commit.subject.clone()),
                        ),
                )
                .children(commit.rebased_onto_main.then(|| {
                    div()
                        .text_size(px(text::XS))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(p.warning))
                        .child(t("review.version_rebased"))
                }))
                .children(pinned.then(|| {
                    div()
                        .id("timeline-pinned")
                        .debug_selector(|| "timeline-pinned".into())
                        .child(Badge::new(t("review.version_pinned")))
                }));
            let right = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(space::S2))
                .children((count > 0).then(|| {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::S1))
                        .child(eye(&p))
                        .child(div().font_weight(FontWeight::BOLD).child(t_plural(
                            "review.timeline_viewed",
                            count as u64,
                            &[],
                        )))
                }))
                .children(gone.then(|| {
                    div()
                        .id(("timeline-version-status", index))
                        .debug_selector(move || {
                            let state = if available { "kept" } else { "unavailable" };
                            format!("timeline-version-{state}-{index}")
                        })
                        .child(Badge::new(t(if available {
                            "review.version_kept"
                        } else {
                            "review.timeline_unavailable"
                        })))
                }))
                .children(self.timeline_comment_count(&comment_row, cx));
            rows.push(
                grid_row(left, marker, right, line)
                    .id(("timeline-version", index))
                    .debug_selector(move || selector.clone())
                    .role(gpui::Role::Button)
                    .cursor_pointer()
                    .hover(move |row| row.bg(hsla(p.frame_hover)))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                        if this.generation == generation {
                            if event.modifiers().shift {
                                this.pin_version(&sha, cx);
                            } else {
                                this.view_version(&sha, cx);
                            }
                        }
                    }))
                    .into_any_element(),
            );
            rows.extend(comment_rows(&comment_row, below, cx));
        }
        let after_all = hsla(p.border);
        for (index, row) in self.extra_timeline_rows().into_iter().enumerate() {
            let (left, kept) = match &row {
                TimelineRow::Kept(sha) => (sha_label(sha, hsla(p.muted), false), true),
                _ => (div(), false),
            };
            let right = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(space::S2))
                .children((!kept).then(|| {
                    div()
                        .text_color(hsla(p.muted))
                        .child(t("comments.version_unavailable"))
                }))
                .children(kept.then(|| Badge::new(t("review.version_kept"))))
                .children(self.timeline_comment_count(&row, cx));
            rows.push(
                grid_row(left, gone_dot(&p), right, after_all)
                    .id(("comment-version", index))
                    .debug_selector(move || format!("comment-version-{index}"))
                    .into_any_element(),
            );
            rows.extend(comment_rows(&row, after_all, cx));
        }
        Some(
            // In a short window the timeline gives up height (down to a few rows) before
            // Hunks at T does.
            div()
                .flex()
                .flex_col()
                .min_h(px(TIMELINE_MIN_HEIGHT))
                .border_b_1()
                .border_color(hsla(p.border))
                .child(header)
                .child(
                    div()
                        .id("timeline-rows")
                        .min_h_0()
                        .max_h(px(320.0))
                        .overflow_y_scroll()
                        .px(px(space::S4))
                        .py(px(space::S1))
                        .children(rows),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hunk_review_core::timeline::Commit;

    fn commit(sha: &str, state: CommitState) -> TimelineEntry {
        TimelineEntry::Commit(Commit {
            sha: sha.into(),
            subject: String::new(),
            state,
            viewed: 0,
            available: true,
            rebased_onto_main: false,
        })
    }

    #[test]
    fn rows_before_t_follow_the_line_not_the_display_order() {
        let entries = [
            TimelineEntry::Base {
                merge_base: "base".into(),
            },
            commit("c1", CommitState::Current),
            commit("head", CommitState::Current),
            commit("g1", CommitState::Gone),
            commit("g2", CommitState::Gone),
        ];
        assert_eq!(reached_rows(&entries, None, None), [true; 5]);
        // At head the Gone rows drawn below head are off the line.
        assert_eq!(
            reached_rows(&entries, Some(2), None),
            [true, true, true, false, false]
        );
        assert_eq!(
            reached_rows(&entries, Some(1), None),
            [true, true, false, false, false]
        );
        // At a Gone version only its ancestors (PR or Gone) are reached.
        let ancestors = HashSet::from(["g1", "c1"]);
        assert_eq!(
            reached_rows(&entries, Some(3), Some(&ancestors)),
            [true, true, false, true, false]
        );
        // An earlier Gone version among the ancestors is reached too.
        let ancestors = HashSet::from(["g2", "g1", "c1"]);
        assert_eq!(
            reached_rows(&entries, Some(4), Some(&ancestors)),
            [true, true, false, true, true]
        );
        assert_eq!(
            reached_rows(&entries, Some(3), None),
            [true, false, false, true, false]
        );
    }
}
