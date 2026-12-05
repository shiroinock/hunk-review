use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::rc::Rc;

use gpui::{App, Context, ElementId, Pixels, ScrollStrategy, SharedString, WeakEntity, Window, px};
use hunk_review_core::comments::Thread;
use lievre_gpui::tokens::space;
use lievre_gpui::ui::ActiveTheme;
use lievre_gpui::ui::code_view::ROW;
use lievre_gpui::ui::diff::{Block, BlockSide};

use super::section::{History, thread_panel, thread_panel_height};
use super::{ColumnSide, DiffView, Review, State, TabId, Target};
use crate::review::FileState;

const ACTION_HEIGHT: f32 = 32.0;
const SUMMARY_HEIGHT: f32 = ACTION_HEIGHT + 1.0;
pub(super) const PANEL_MAX_HEIGHT: f32 = 184.0;
const CACHED_HEIGHTS_PER_PANEL: usize = 8;

#[derive(Default)]
pub(super) struct PanelHeightCache {
    threads: HashMap<String, [Option<CachedPanel>; 2]>,
}

struct CachedPanel {
    content: Rc<PanelContent>,
    heights: VecDeque<(PanelHeightKey, f32)>,
}

struct PanelContent {
    thread: Thread,
    history: Option<History>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct PanelTypography {
    body: f32,
    leading_body: f32,
    rem: Pixels,
    scale: f32,
}

impl PanelTypography {
    fn current(window: &Window, cx: &App) -> Self {
        let typography = &cx.theme().typography;
        Self {
            body: typography.body,
            leading_body: typography.leading_body,
            rem: window.rem_size(),
            scale: window.scale_factor(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct PanelHeightKey {
    width: Pixels,
    collapsed: bool,
    pending: bool,
    typography: PanelTypography,
}

impl PanelHeightCache {
    pub(super) fn retain_threads(&mut self, threads: &[Thread]) {
        let ids: HashSet<_> = threads.iter().map(|thread| thread.id.as_str()).collect();
        self.threads.retain(|id, _| ids.contains(id.as_str()));
    }

    fn height(
        &mut self,
        thread: &Thread,
        history: Option<&History>,
        key: PanelHeightKey,
        measure: impl FnOnce() -> f32,
    ) -> (Rc<PanelContent>, f32) {
        let variants = self.threads.entry(thread.id.clone()).or_default();
        let entry = &mut variants[usize::from(history.is_some())];
        if entry.as_ref().is_some_and(|panel| {
            panel.content.thread != *thread || panel.content.history.as_ref() != history
        }) {
            *entry = None;
        }
        let panel = entry.get_or_insert_with(|| CachedPanel {
            content: Rc::new(PanelContent {
                thread: thread.clone(),
                history: history.cloned(),
            }),
            heights: VecDeque::new(),
        });
        let hit = panel.heights.iter().position(|(cached, _)| *cached == key);
        let height = if let Some(index) = hit {
            panel.heights.remove(index).unwrap().1
        } else {
            measure()
        };
        panel.heights.push_front((key, height));
        panel.heights.truncate(CACHED_HEIGHTS_PER_PANEL);
        (panel.content.clone(), height)
    }
}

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

fn block_rows(view: &DiffView, id: &ElementId) -> Option<Range<usize>> {
    view.blocks()
        .borrow()
        .slots
        .iter()
        .find(|slot| &slot.id == id)
        .map(|slot| slot.start..slot.end)
}

fn show_block_end(view: &DiffView, end: usize, cx: &App) {
    let scroll = view.scroll(cx);
    let state = scroll.0.borrow();
    let height = state.base_handle.bounds().size.height;
    let top = state.deferred_scroll_to_item.map_or_else(
        || -state.base_handle.offset().y,
        |item| px(item.item_index as f32 * ROW),
    );
    drop(state);
    if height > px(0.0) && px(end as f32 * ROW) > top + height {
        let visible_rows = (f32::from(height) / ROW).floor() as usize;
        scroll.scroll_to_item_strict(end.saturating_sub(visible_rows.max(1)), ScrollStrategy::Top);
    }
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
        layout: (Option<&History>, Option<Pixels>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Block {
        let (history, width) = layout;
        let controls = self.thread_controls(thread, true, cx);
        let typography = PanelTypography::current(window, cx);
        // Until prepaint supplies a width, lay out at about 40 half-width characters.
        let width = width
            .unwrap_or_else(|| px(20.0 * typography.body + 2.0 * space::S3))
            .max(px(1.0));
        let key = PanelHeightKey {
            width,
            collapsed: controls.collapsed,
            pending: controls.pending,
            typography,
        };
        let mut cache = self.comments.panel_heights.borrow_mut();
        let (content, height) = cache.height(thread, history, key, || {
            if controls.collapsed {
                return SUMMARY_HEIGHT;
            }
            let measured =
                thread_panel_height(thread, history, controls.clone(), width, window, cx);
            ((f32::from(measured) / ROW).ceil() * ROW).min(2.0 * PANEL_MAX_HEIGHT)
        });
        let id = block_id(thread);
        Block {
            after,
            id,
            height,
            side,
            render: Rc::new(move |_, cx| {
                thread_panel(
                    &content.thread,
                    content.history.as_ref(),
                    controls.clone(),
                    cx,
                )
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Block> {
        let width = view.blocks().borrow().width;
        let targets = &self.comment_targets(cx).threads;
        self.threads()
            .iter()
            .zip(targets)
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
                Some(self.make_thread_block(after, side, thread, (None, width), window, cx))
            })
            .collect()
    }

    pub(in crate::review) fn sync_comment_blocks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typography = PanelTypography::current(window, cx);
        if self.comments.panel_typography != Some(typography) {
            self.comments.panel_typography = Some(typography);
            self.comments.block_revision += 1;
        }
        self.sync_section_block(window, cx);
        let active = if let State::Ready(ready) = &self.state
            && let Some(TabId::Pr(file)) = ready.active_tab()
            && let Some(FileState::Shown { view, .. }) = ready.files.get(&file)
        {
            Some((file, view))
        } else {
            None
        };
        if self.comments.realign.as_ref().is_some_and(|(file, id)| {
            active.is_none_or(|(selected, _)| selected != *file)
                || !self
                    .comments
                    .reveal
                    .as_ref()
                    .is_some_and(|reveal| !reveal.pending && &reveal.thread.id == id)
        }) {
            self.comments.realign = None;
        }
        if self.comments.placed.is_none() || self.comment_placement_is_loading() {
            // Keep the last installed rows and their scroll geometry until placement is ready.
            return;
        }
        let Some((file, view)) = active else {
            return;
        };
        let revision = self.comments.block_revision;
        if !view.blocks_are_current(revision) {
            // Consume the request even when the rebuild keeps the same height.
            let realign = self.comments.realign.take().and_then(|(_, thread_id)| {
                let id = SharedString::from(thread_id).into();
                let before = block_rows(view, &id)?;
                Some((id, before.len()))
            });
            view.set_blocks(
                revision,
                self.file_comment_blocks(file, view, window, cx),
                cx,
            );
            if let Some((id, old_height)) = realign
                && let Some(rows) = block_rows(view, &id)
                && rows.len() != old_height
            {
                show_block_end(view, rows.end, cx);
            }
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
        block_rows(view, &block_id(thread))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use hunk_review_core::comments::Comment;

    use super::*;

    #[test]
    fn panel_height_reuses_matching_keys_and_invalidates_edited_content() {
        let mut thread = Thread {
            id: "thread".into(),
            path: "file.txt".into(),
            anchor: None,
            commit: None,
            resolved: false,
            can_resolve: true,
            can_unresolve: true,
            comments: vec![Comment {
                database_id: Some(1),
                author: None,
                body: "old".into(),
                created_at: String::new(),
                original_commit: None,
                diff_hunk: String::new(),
                reply_to: None,
            }],
        };
        let key = PanelHeightKey {
            width: px(300.0),
            collapsed: false,
            pending: false,
            typography: PanelTypography {
                body: 16.0,
                leading_body: 1.75,
                rem: px(16.0),
                scale: 1.0,
            },
        };
        let mut cache = PanelHeightCache::default();
        let measurements = Cell::new(0);
        let measure = || {
            measurements.set(measurements.get() + 1);
            120.0
        };
        let (first, height) = cache.height(&thread, None, key, measure);
        assert_eq!(height, 120.0);
        cache.height(
            &thread,
            None,
            PanelHeightKey {
                width: px(320.0),
                ..key
            },
            measure,
        );
        let (cached, height) = cache.height(&thread, None, key, measure);
        assert_eq!(height, 120.0);
        assert_eq!(measurements.get(), 2);
        assert!(Rc::ptr_eq(&first, &cached));

        thread.comments[0].body = "new".into();
        let (changed, _) = cache.height(&thread, None, key, measure);
        assert_eq!(changed.thread.comments[0].body, "new");
        assert_eq!(measurements.get(), 3);
        cache.height(
            &thread,
            None,
            PanelHeightKey {
                pending: true,
                ..key
            },
            measure,
        );
        cache.height(
            &thread,
            None,
            PanelHeightKey {
                typography: PanelTypography {
                    body: 18.0,
                    ..key.typography
                },
                ..key
            },
            measure,
        );
        cache.height(
            &thread,
            None,
            PanelHeightKey {
                typography: PanelTypography {
                    leading_body: 1.8,
                    ..key.typography
                },
                ..key
            },
            measure,
        );
        assert_eq!(measurements.get(), 6);
    }
}
