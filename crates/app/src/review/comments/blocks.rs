use std::ops::Range;
use std::rc::Rc;

use gpui::{App, Context, ElementId, Pixels, SharedString, WeakEntity, px};
use hunk_review_core::comments::Thread;
use lievre_gpui::core::line;
use lievre_gpui::tokens::{space, text};
use lievre_gpui::ui::code_view::ROW;
use lievre_gpui::ui::diff::{Block, BlockSide};

use super::section::{History, thread_panel};
use super::{ColumnSide, DiffView, Review, State, TabId, Target};
use crate::review::FileState;

const ACTION_HEIGHT: f32 = 32.0;
const SUMMARY_HEIGHT: f32 = ACTION_HEIGHT + 1.0;
pub(super) const PANEL_MAX_HEIGHT: f32 = 184.0;

pub(super) fn thread_reveal_top(
    first: Option<usize>,
    after: Option<usize>,
    block_end: usize,
    height: Pixels,
) -> Option<usize> {
    first
        .filter(|first| px(block_end.saturating_sub(*first) as f32 * ROW) <= height)
        .or(after)
        .or(first)
}

#[derive(Clone)]
pub(super) struct ThreadControls {
    pub review: WeakEntity<Review>,
    pub pending: bool,
    pub collapsed: bool,
    pub inline: bool,
}

fn block_id(thread: &Thread) -> ElementId {
    SharedString::from(thread.id.clone()).into()
}

fn block_height(thread: &Thread, history: Option<&History>, controls: &ThreadControls) -> f32 {
    if controls.collapsed {
        return SUMMARY_HEIGHT;
    }
    let line_height = line::body(text::SM);
    let messages: f32 = thread
        .comments
        .iter()
        .map(|comment| {
            // Use a compact column estimate. Wrapped text and long threads can scroll
            // within the body, with the action still visible below it.
            let lines = comment
                .body
                .split('\n')
                .map(|line| line.chars().count().div_ceil(40).max(1))
                .sum::<usize>();
            (lines + 1) as f32 * line_height + space::S1 + space::S2
        })
        .sum();
    let history = history.map_or(0, History::line_count);
    let header = if thread.resolved { ACTION_HEIGHT } else { 0.0 };
    let action = if thread.can_toggle_resolution() {
        ACTION_HEIGHT
    } else {
        0.0
    };
    (1.0 + 2.0 * space::S3
        + header
        + action
        + messages
        + history as f32 * (line_height + space::S2))
        .min(2.0 * PANEL_MAX_HEIGHT)
}

impl Review {
    pub(super) fn thread_controls(
        &self,
        thread: &Thread,
        inline: bool,
        cx: &Context<Self>,
    ) -> ThreadControls {
        ThreadControls {
            review: cx.weak_entity(),
            pending: self.comments.resolving.contains_key(&thread.id),
            collapsed: thread.resolved && !self.comments.expanded_resolved.contains(&thread.id),
            inline,
        }
    }

    pub(super) fn make_thread_block(
        &self,
        after: usize,
        side: BlockSide,
        thread: &Thread,
        history: Option<&History>,
        cx: &Context<Self>,
    ) -> Block {
        let controls = self.thread_controls(thread, true, cx);
        let height = block_height(thread, history, &controls);
        let id = block_id(thread);
        let thread = thread.clone();
        let history = history.cloned();
        Block {
            after,
            id,
            height,
            side,
            render: Rc::new(move |_, cx| {
                thread_panel(&thread, history.as_ref(), controls.clone(), cx)
            }),
        }
    }

    pub(super) fn block_anchor_row(
        &self,
        view: &DiffView,
        target: Target,
        line: u32,
        cx: &App,
    ) -> Option<usize> {
        match target.side {
            ColumnSide::Old => self.anchor_row(view, target, line, cx),
            ColumnSide::New => view.diff(cx).row_of_new(line),
            ColumnSide::Historical => self.comment_historical_row(target.file, line),
        }
    }

    pub(super) fn file_comment_blocks(
        &self,
        file: usize,
        view: &DiffView,
        cx: &Context<Self>,
    ) -> Vec<Block> {
        self.threads()
            .iter()
            .zip(&self.comment_targets(cx).threads)
            .filter_map(|(thread, location)| {
                let destination = location.destination?;
                let target = destination.target;
                if target.file != file {
                    return None;
                }
                let after = destination.after?;
                let side = match (view, target.side) {
                    (DiffView::Unified(..), _) => BlockSide::Both,
                    (DiffView::Split(..), ColumnSide::New) => BlockSide::Right,
                    (DiffView::Split(..), ColumnSide::Old | ColumnSide::Historical) => {
                        BlockSide::Left
                    }
                };
                Some(self.make_thread_block(after, side, thread, None, cx))
            })
            .collect()
    }

    pub(in crate::review) fn sync_comment_blocks(&mut self, cx: &mut Context<Self>) {
        self.sync_section_block(cx);
        if self.comments.placed.is_none() || self.comment_placement_is_loading() {
            // Keep the last installed rows and their scroll geometry until placement is ready.
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let Some(TabId::Pr(file)) = ready.active_tab() else {
            return;
        };
        let Some(FileState::Shown { view, .. }) = ready.files.get(&file) else {
            return;
        };
        let revision = self.comments.block_revision;
        if view.blocks().borrow().revision != Some(revision) {
            view.set_blocks(revision, self.file_comment_blocks(file, view, cx), cx);
        }
    }

    pub(super) fn thread_block_rows(
        &self,
        view: &DiffView,
        thread: &Thread,
    ) -> Option<Range<usize>> {
        if view.blocks().borrow().revision != Some(self.comments.block_revision) {
            return None;
        }
        self.installed_thread_block_rows(view, thread)
    }

    pub(super) fn installed_thread_block_rows(
        &self,
        view: &DiffView,
        thread: &Thread,
    ) -> Option<Range<usize>> {
        let id = block_id(thread);
        view.blocks()
            .borrow()
            .slots
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| slot.start..slot.end)
    }
}
