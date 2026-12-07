//! The window: the PR's files on the left (lievre's FileList), the open files as tabs (Tabs),
//! and the selected file's whole diff on the right, in one or two columns.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Pixels, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    UniformListScrollHandle, Window, canvas, div, px,
};
use hunk_review_core::catchup::HunkState;
use hunk_review_core::hunk::{Block, HunkSpan, Layout, Text};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::interdiff::CompareFrom;
use hunk_review_core::marks::{MarkTarget, Marks, Progress};
use hunk_review_core::pr::PrRef;
use hunk_review_core::repo::MissingAlternate;
use hunk_review_core::session::{self, Context as Session, FileView, Opened};
use hunk_review_core::timeline::Timeline;
use lievre_gpui::core::code::Position;
use lievre_gpui::core::diff::{FileDiff, Hunk, Kind, Row, SplitRow};
use lievre_gpui::core::syntax::{Language, Span, Syntax};
use lievre_gpui::tokens::{radius, space, text, weight};
use lievre_gpui::ui::button::{Button, Size};
use lievre_gpui::ui::code_view::ROW;
use lievre_gpui::ui::diff::{Block as DiffBlock, BlockSide, DIVIDER, GUTTER};
use lievre_gpui::ui::file_list::{FileList, FileListGroup, FileListItem, FileListRow};
use lievre_gpui::ui::segmented::SegmentedControl;
use lievre_gpui::ui::split::{Side, SplitDiff, SplitDiffEvent};
use lievre_gpui::ui::tabs::{Tab, Tabs};
use lievre_gpui::ui::text::{Heading, HeadingSize};
use lievre_gpui::ui::unified::{UnifiedDiff, UnifiedDiffEvent};
use lievre_gpui::ui::{ActiveTheme, hsla, mono, sans};

use crate::diff_mode::{self, DiffMode};
use crate::history::{JumpHistory, TabId};
use crate::jump::{self, BannerSpec};
use crate::lsp_worker::{self, CheckoutTrust, Worker};
#[cfg(feature = "capture")]
use crate::review_progress::total_label;
use crate::review_progress::{FileProgress, Hunks, mark_target, pending_order, restore_tabs};
use crate::scroll_anchor::ScrollAnchor;

mod comments;
mod comparison;
mod definition;
mod hover;
mod keys;
mod timeline_view;
mod versions;
use definition::{OutsideTab, PrJump, PrScroll, QueuedLsp, invalidate_on_tab_change};
use hover::{KeyHover, PointerHover, diff_hover_position};
use keys::{Cursor, Key, Navigation};
use versions::{CatchupTask, TimelineTarget};

fn warn(key: &str, error: &anyhow::Error) {
    eprintln!("{}", t_args(key, &[("error", &format_args!("{error:#}"))]));
}

#[derive(Clone)]
pub enum DiffView {
    Unified(Entity<UnifiedDiff>, Rc<RefCell<DiffBlocks>>),
    Split(Entity<SplitDiff>, Rc<RefCell<DiffBlocks>>),
}

#[derive(Default)]
pub struct DiffBlocks {
    thread_rows: Vec<(gpui::ElementId, usize, BlockSide)>,
    has_posted_controls: bool,
    split_headers: Option<(SharedString, SharedString)>,
    comment_gutter: Option<bool>,
    revision: Option<u64>,
    width: Option<Pixels>,
    installed_width: Option<Pixels>,
    slots: Vec<BlockSlot>,
    last_width: Rc<Cell<Option<Pixels>>>,
    observed_width: Option<Pixels>,
    resize_task: Option<Task<()>>,
    anchor_refresh_scroll: bool,
}

#[derive(Default)]
struct CommentWidths {
    unified: Rc<Cell<Option<Pixels>>>,
    split: Rc<Cell<Option<Pixels>>>,
    section: Rc<Cell<Option<Pixels>>>,
}

#[derive(PartialEq, Eq)]
struct BlockSlot {
    id: gpui::ElementId,
    line: usize,
    start: usize,
    end: usize,
}

fn comment_measurement_width(width: Pixels) -> Pixels {
    const STEP: f32 = 16.0;
    // A narrower measurement avoids clipping. Extra wrapped lines can leave more space
    // at the drawn width than rounding the height to one row would add on its own.
    px((f32::from(width) / STEP).floor().max(1.0) * STEP)
}

impl DiffBlocks {
    fn clear_width_observation(&mut self) {
        self.observed_width = None;
        self.resize_task = None;
        self.anchor_refresh_scroll = false;
    }

    fn display_row(&self, line: usize) -> usize {
        let before = self.slots.partition_point(|slot| slot.line < line);
        self.slots[..before]
            .last()
            .map_or(line, |slot| line + (slot.end - slot.line - 1))
    }

    fn line_at(&self, display: usize) -> (usize, bool) {
        let before = self.slots.partition_point(|slot| slot.end <= display);
        if let Some(slot) = self.slots.get(before).filter(|slot| slot.start <= display) {
            return (slot.line, true);
        }
        let spacer_rows = self.slots[..before]
            .last()
            .map_or(0, |slot| slot.end - slot.line - 1);
        (display - spacer_rows, false)
    }
}

impl DiffView {
    fn element(&self, hunks: bool, cx: &Context<Review>) -> AnyElement {
        let element = match self {
            Self::Unified(view, ..) => view.clone().into_any_element(),
            Self::Split(view, ..) => view.clone().into_any_element(),
        };
        let diff = self.clone();
        let review = cx.weak_entity();
        let measure = canvas(
            move |_, _, cx| {
                // The list has prepainted. Its viewport excludes the diff frame's border.
                let viewport = diff.scroll(cx).0.borrow().base_handle.bounds().size.width;
                if viewport <= px(0.0) {
                    diff.blocks().borrow_mut().clear_width_observation();
                    return;
                }
                let width = viewport - px(if hunks { GUTTER } else { 0.0 });
                let width = match diff {
                    Self::Unified(..) => width,
                    Self::Split(..) => (width - px(DIVIDER)) / 2.0,
                };
                diff.update_comment_width(width.max(px(0.0)), &review, cx);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        div()
            .relative()
            .size_full()
            .child(element)
            .child(measure)
            .into_any_element()
    }

    fn update_comment_width(
        &self,
        observed: Pixels,
        review: &gpui::WeakEntity<Review>,
        cx: &mut App,
    ) {
        const RESIZE_DELAY: Duration = Duration::from_millis(150);
        let mut blocks = self.blocks().borrow_mut();
        let shared_changed = blocks.observed_width.is_some_and(|previous| {
            blocks.last_width.get() != Some(comment_measurement_width(previous))
        });
        if blocks.observed_width == Some(observed) && !shared_changed {
            return;
        }
        let first = blocks.observed_width.replace(observed).is_none();
        blocks.resize_task = None;
        let width = comment_measurement_width(observed);
        blocks.last_width.set(Some(width));
        if blocks.width == Some(width) {
            return;
        }
        if first || shared_changed || blocks.slots.is_empty() {
            blocks.width = Some(width);
            if !blocks.slots.is_empty() {
                let review = review.clone();
                cx.defer(move |cx| {
                    let _ = review.update(cx, |_, cx| cx.notify());
                });
            }
            return;
        }

        // Observe raw changes even within a bucket so the delay starts at the last resize.
        let state = Rc::downgrade(self.blocks());
        let review = review.clone();
        let timer = cx.background_executor().timer(RESIZE_DELAY);
        blocks.resize_task = Some(cx.spawn(async move |cx| {
            timer.await;
            let Some(state) = state.upgrade() else {
                return;
            };
            let mut blocks = state.borrow_mut();
            if blocks.observed_width != Some(observed) {
                return;
            }
            blocks.width = Some(width);
            let has_blocks = !blocks.slots.is_empty();
            drop(blocks);
            if has_blocks {
                let _ = review.update(cx, |_, cx| cx.notify());
            }
        }));
    }

    fn set_viewed(&self, viewed: Vec<bool>, cx: &mut App) {
        match self {
            Self::Unified(view, ..) => view.update(cx, |view, cx| view.set_viewed(viewed, cx)),
            Self::Split(view, ..) => view.update(cx, |view, cx| view.set_viewed(viewed, cx)),
        }
    }

    fn scroll<'a>(&self, cx: &'a App) -> &'a UniformListScrollHandle {
        match self {
            Self::Unified(view, ..) => &view.read(cx).scroll,
            Self::Split(view, ..) => &view.read(cx).scroll,
        }
    }

    fn drawn_row(&self, row: usize, cx: &App) -> Option<usize> {
        Some(
            self.blocks()
                .borrow()
                .display_row(self.paired_row(row, cx)?),
        )
    }

    fn paired_row(&self, row: usize, cx: &App) -> Option<usize> {
        match self {
            Self::Unified(view, ..) => (row < view.read(cx).row_count()).then_some(row),
            Self::Split(view, ..) => view
                .read(cx)
                .rows()
                .iter()
                .position(|pair| pair.left == Some(row) || pair.right == Some(row)),
        }
    }

    fn blocks(&self) -> &Rc<RefCell<DiffBlocks>> {
        match self {
            Self::Unified(_, blocks) | Self::Split(_, blocks) => blocks,
        }
    }

    fn blocks_are_current(&self, revision: u64) -> bool {
        let blocks = self.blocks().borrow();
        blocks.revision == Some(revision) && blocks.installed_width == blocks.width
    }

    fn set_blocks(&self, revision: u64, blocks: Vec<DiffBlock>, cx: &mut App) {
        let mut slots: Vec<_> = blocks
            .iter()
            .filter_map(|block| Some((self.paired_row(block.after, cx)?, block)))
            .collect();
        slots.sort_by_key(|(line, _)| *line);
        let mut extra = 0;
        let slots: Vec<_> = slots
            .into_iter()
            .map(|(line, block)| {
                let start = line + 1 + extra;
                // Use the same pixel-to-uniform-row rounding as lievre.
                extra += (block.height / ROW - 1e-3).ceil().max(1.0) as usize;
                BlockSlot {
                    id: block.id.clone(),
                    line,
                    start,
                    end: line + 1 + extra,
                }
            })
            .collect();
        let scroll = self.scroll(cx);
        let queued = scroll.0.borrow().deferred_scroll_to_item;
        let mut layout = self.blocks().borrow_mut();
        let changed = layout.slots != slots;
        if !changed && layout.revision == Some(revision) {
            layout.installed_width = layout.width;
            return;
        }
        let old_top = queued.map_or_else(|| top_row(scroll), |item| item.item_index);
        let (line, inside_block) = layout.line_at(old_top);
        let anchoring = layout.anchor_refresh_scroll && queued.is_none();
        let new_top = if inside_block {
            let index = layout.slots.partition_point(|slot| slot.end <= old_top);
            let old = &layout.slots[index];
            slots
                .iter()
                .find(|slot| slot.id == old.id && (!anchoring || slot.line == old.line))
                .map(|slot| (slot.start + old_top - old.start).min(slot.end - 1))
        } else {
            None
        };
        let refresh_scroll = (anchoring && new_top.is_none()).then(|| {
            let next_line = line + usize::from(inside_block);
            let diff = self.diff(cx);
            let row = match self {
                Self::Unified(..) => next_line.min(diff.rows.len().saturating_sub(1)),
                Self::Split(view, ..) => split_top_to_diff_row(view.read(cx).rows(), next_line),
            };
            let anchor = ScrollAnchor::new(&diff.rows, row);
            let old_line = self.paired_row(row, cx).unwrap_or(line);
            let new_line = self
                .paired_row(anchor.restore_position(&diff.rows), cx)
                .unwrap_or(old_line);
            (layout.display_row(old_line), new_line)
        });
        layout.revision = Some(revision);
        layout.installed_width = layout.width;
        layout.slots = slots;
        if changed {
            let new_top = new_top.unwrap_or_else(|| layout.display_row(line));
            if let Some(item) = queued {
                scroll.scroll_to_item_strict_with_offset(new_top, item.strategy, item.offset);
            } else {
                let handle = scroll.0.borrow().base_handle.clone();
                let mut offset = handle.offset();
                let (old_row, new_row) = refresh_scroll
                    .map_or((old_top, new_top), |(old_row, line)| {
                        (old_row, layout.display_row(line))
                    });
                offset.y -= px((new_row as f32 - old_row as f32) * ROW);
                handle.set_offset(offset);
            }
        }
        drop(layout);
        match self {
            Self::Unified(view, ..) => view.update(cx, |view, cx| view.set_blocks(blocks, cx)),
            Self::Split(view, ..) => view.update(cx, |view, cx| view.set_blocks(blocks, cx)),
        }
    }

    fn hunk_display_row(&self, hunk: usize, cx: &App) -> usize {
        let diff = self.diff(cx);
        let Some(span) = diff.hunks.get(hunk) else {
            return 0;
        };
        if let Self::Split(view, ..) = self {
            let band = view.read(cx).band(hunk);
            if !band.is_empty() {
                return self.blocks().borrow().display_row(band.start);
            }
        }
        // A comparison can replace a PR change with context only.
        let row = span.rows.start.min(diff.rows.len().saturating_sub(1));
        self.drawn_row(row, cx).unwrap_or(0)
    }

    fn normal_top(&self, normal: &FileDiff, top: usize, cx: &App) -> usize {
        let displayed = self.diff(cx);
        let top = top.min(displayed.rows.len());
        let has_pr_line = |row: &Row| row.new.is_some() || row.old.is_some();
        let after = displayed.rows[top..].iter().position(has_pr_line);
        let before = displayed.rows[..top].iter().rev().position(has_pr_line);
        let row = match (after, before) {
            (Some(after), Some(before)) if before < after => &displayed.rows[top - before - 1],
            (Some(after), _) => &displayed.rows[top + after],
            (_, Some(before)) => &displayed.rows[top - before - 1],
            (None, None) => return 0,
        };
        // Historical left cells have no PR old line. A paired right cell still
        // identifies a real head line, whose surrounding text comes from Main.
        row.new
            .and_then(|line| normal.row_of_new(line))
            .or_else(|| row.old.and_then(|line| normal.row_of_old(line)))
            .unwrap_or(0)
    }

    fn diff<'a>(&self, cx: &'a App) -> &'a FileDiff {
        match self {
            Self::Unified(view, ..) => view.read(cx).diff(),
            Self::Split(view, ..) => view.read(cx).diff(),
        }
    }

    fn top_diff_row(&self, cx: &App) -> usize {
        let top = self.blocks().borrow().line_at(top_row(self.scroll(cx))).0;
        match self {
            Self::Unified(..) => top,
            Self::Split(view, ..) => {
                let view = view.read(cx);
                split_top_to_diff_row(view.rows(), top)
            }
        }
    }

    fn scroll_to(&self, scroll: PrScroll, cx: &mut App) {
        match self {
            Self::Unified(view, ..) => view.update(cx, |view, cx| {
                if let Some(row) = scroll.row(view.diff()) {
                    view.scroll_to_line(row, cx);
                }
            }),
            Self::Split(view, ..) => view.update(cx, |view, cx| {
                if let Some(row) = scroll.row(view.diff()) {
                    view.scroll_to_line(row, cx);
                }
            }),
        }
    }

    #[cfg(feature = "capture")]
    pub fn row_count(&self, cx: &App) -> usize {
        match self {
            Self::Unified(view, ..) => view.read(cx).row_count(),
            Self::Split(view, ..) => view.read(cx).row_count(),
        }
    }

    #[cfg(feature = "capture")]
    pub fn scroll_to_end(&self, cx: &mut App) {
        match self {
            Self::Unified(view, ..) => {
                view.update(cx, |view, cx| view.scroll_to_line(usize::MAX, cx))
            }
            Self::Split(view, ..) => view.update(cx, |view, cx| {
                // The last diff row may be paired above the bottom of the longer column.
                let last = split_top_to_diff_row(view.rows(), view.row_count().saturating_sub(1));
                view.scroll_to_line(last, cx);
            }),
        }
    }
}

fn top_row(handle: &UniformListScrollHandle) -> usize {
    let scroll = handle.0.borrow();
    scroll.deferred_scroll_to_item.map_or_else(
        || (-f32::from(scroll.base_handle.offset().y) / ROW) as usize,
        |item| item.item_index,
    )
}

fn split_top_to_diff_row(rows: &[SplitRow], top: usize) -> usize {
    let top = top.min(rows.len().saturating_sub(1));
    rows[top..]
        .iter()
        .find_map(|row| row.left.or(row.right))
        .or_else(|| {
            rows[..top]
                .iter()
                .rev()
                .find_map(|row| row.left.or(row.right))
        })
        .unwrap_or(0)
}

fn unified_viewed(event: &UnifiedDiffEvent) -> Option<(usize, bool)> {
    match *event {
        UnifiedDiffEvent::Viewed { hunk, viewed } => Some((hunk, viewed)),
        _ => None,
    }
}

fn split_viewed(event: &SplitDiffEvent) -> Option<(usize, bool)> {
    match *event {
        SplitDiffEvent::Viewed { hunk, viewed } => Some((hunk, viewed)),
        _ => None,
    }
}

fn viewed_flags(path: &str, spans: &[HunkSpan], marks: Option<&Marks>) -> Vec<bool> {
    spans
        .iter()
        .map(|span| marks.is_some_and(|marks| marks.is_viewed(&MarkTarget::new(path, span))))
        .collect()
}

/// One file's body.
pub enum FileState {
    Loading,
    Failed(SharedString),
    Binary,
    Shown {
        view: DiffView,
        normal: Option<Arc<comparison::NormalDiff>>,
        _subscription: Subscription,
    },
}

enum FileCatchup {
    Hunks(Vec<HunkState>),
    CannotClassify,
}

impl FileCatchup {
    fn hunk(&self, index: usize) -> Option<&HunkState> {
        match self {
            Self::Hunks(hunks) => hunks.get(index),
            Self::CannotClassify => None,
        }
    }
}

pub struct Ready {
    pub opened: Arc<Opened>,
    /// The open tabs, as indices into `opened.files`.
    pub tabs: Vec<usize>,
    /// The file shown (an index into `opened.files`).
    pub selected: Option<usize>,
    pub files: HashMap<usize, FileState>,
    outside: Vec<OutsideTab>,
    selected_outside: Option<PathBuf>,
    jump_scroll: HashMap<usize, PrJump>,
    navigation: HashMap<usize, Navigation>,
    scroll_anchors: HashMap<Vec<u8>, Arc<ScrollAnchor>>,
    progress: Vec<FileProgress>,
    scanning: bool,
    marks: Option<Marks>,
    marks_error: Option<&'static str>,
    catchup: HashMap<usize, FileCatchup>,
    catchup_pending: BTreeSet<usize>,
}

impl Ready {
    fn take_scroll_anchors(
        &mut self,
        opened: &Opened,
        tabs: &[usize],
        cx: &Context<Review>,
    ) -> HashMap<Vec<u8>, Arc<ScrollAnchor>> {
        // Keep unapplied anchors if a tab was not rebuilt before the next reload.
        let mut anchors = std::mem::take(&mut self.scroll_anchors);
        for &index in &self.tabs {
            if let Some(FileState::Shown { view, normal, .. }) = self.files.get(&index) {
                let path = self.opened.files[index].raw.path().to_vec();
                let top = view.top_diff_row(cx);
                let (diff, top) = normal.as_ref().map_or_else(
                    || (view.diff(cx), top),
                    |normal| (&normal.diff, view.normal_top(&normal.diff, top, cx)),
                );
                anchors.insert(path, Arc::new(ScrollAnchor::new(&diff.rows, top)));
            }
        }
        tabs.iter()
            .filter_map(|&index| anchors.remove_entry(opened.files[index].raw.path()))
            .collect()
    }

    fn remap_cursors(
        &self,
        opened: &Opened,
        tabs: &[usize],
        cursors: &mut HashMap<TabId, Cursor>,
        cx: &Context<Review>,
    ) {
        let by_path: HashMap<_, _> = tabs
            .iter()
            .map(|&index| (opened.files[index].raw.path(), index))
            .collect();
        *cursors = std::mem::take(cursors)
            .into_iter()
            .filter_map(|(tab, mut cursor)| {
                let TabId::Pr(old) = tab else { return None };
                let new = *by_path.get(self.opened.files.get(old)?.raw.path())?;
                if let Some(FileState::Shown { view, normal, .. }) = self.files.get(&old) {
                    let diff = normal
                        .as_ref()
                        .map_or_else(|| view.diff(cx), |normal| &normal.diff);
                    cursor.anchor = u32::try_from(cursor.position.line)
                        .ok()
                        .and_then(|line| line.checked_add(1))
                        .and_then(|line| diff.row_of_new(line))
                        .map(|row| Arc::new(ScrollAnchor::new(&diff.rows, row)));
                }
                Some((TabId::Pr(new), cursor))
            })
            .collect();
    }

    fn viewed(&self, index: usize) -> Vec<bool> {
        if !self.opened.is_head() {
            let path = self.opened.files[index].path();
            let states = self.catchup.get(&index);
            return self.progress[index]
                .hunks
                .spans()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .map(|(hunk, span)| {
                    let last = match states.and_then(|states| states.hunk(hunk)) {
                        Some(HunkState::Viewed { last }) => last.as_deref(),
                        _ => None,
                    };
                    self.marks.as_ref().is_some_and(|marks| {
                        marks
                            .viewed_heads(&MarkTarget::new(&path, span))
                            .iter()
                            .any(|(head, _)| {
                                *head == self.opened.shown_head() || Some(*head) == last
                            })
                    })
                })
                .collect();
        }
        viewed_flags(
            &self.opened.files[index].path(),
            self.progress[index].hunks.spans().unwrap_or_default(),
            self.marks.as_ref(),
        )
    }

    fn resolve_hunks(&mut self, index: usize, hunks: Hunks) {
        self.progress[index].hunks = hunks;
        self.refresh_progress(index);
    }

    fn refresh_progress(&mut self, index: usize) {
        self.progress[index].refresh(&self.opened.files[index].path(), self.marks.as_ref());
        if !self.opened.is_head() && self.progress[index].hunks.spans().is_some() {
            let viewed = self
                .viewed(index)
                .into_iter()
                .filter(|viewed| *viewed)
                .count();
            if let Some(count) = &mut self.progress[index].count {
                count.viewed = viewed;
            }
        }
    }

    fn tab_order(&self) -> Vec<TabId> {
        self.tabs
            .iter()
            .copied()
            .map(TabId::Pr)
            .chain(
                self.outside
                    .iter()
                    .map(|tab| TabId::Outside(tab.path.clone())),
            )
            .collect()
    }

    fn total(&self) -> Progress {
        self.progress.iter().filter_map(|file| file.count).fold(
            Progress::default(),
            |sum, count| Progress {
                viewed: sum.viewed + count.viewed,
                total: sum.total + count.total,
            },
        )
    }
}

pub enum State {
    Loading,
    Failed(SharedString),
    Ready(Box<Ready>),
}

pub struct Review {
    session: Arc<Session>,
    pr: PrRef,
    pub state: State,
    generation: u64,
    mode: DiffMode,
    /// A switch invalidates file loads and view events while the PR scan keeps running.
    view_generation: u64,
    reloading: bool,
    reload_error: Option<&'static str>,
    viewing: Option<String>,
    head: Option<Arc<Opened>>,
    timeline: Option<Timeline>,
    timeline_target: Option<TimelineTarget>,
    timeline_task: Option<Task<()>>,
    timeline_generation: u64,
    timeline_failed: bool,
    files_folded: bool,
    pending_version: Option<String>,
    version_task: Option<Task<()>>,
    /// Keep the failed position so the next version key can continue past it.
    version_error: Option<String>,
    catchup_task: Option<CatchupTask>,
    compare_from: CompareFrom,
    comparison: comparison::Comparison,
    comments: comments::ReviewComments,
    comment_widths: CommentWidths,
    visible_comment_diff: Option<Weak<RefCell<DiffBlocks>>>,
    pinned: Option<String>,
    cleanup_started: bool,
    worker: Option<Worker>,
    lsp_enabled: bool,
    queued_lsp: Vec<QueuedLsp>,
    request_id: Arc<AtomicU64>,
    pending_definition: Option<u64>,
    hover: PointerHover,
    key_hover: KeyHover,
    focus: Option<(gpui::FocusHandle, Subscription)>,
    body_height: Rc<Cell<gpui::Pixels>>,
    checkout_trust: Arc<CheckoutTrust>,
    cursors: HashMap<TabId, Cursor>,
    pressed_caret: Option<TabId>,
    deferred_navigation: Option<keys::Command>,
    history: JumpHistory,
    note: Option<BannerSpec>,
    confirm_trust: bool,
    trust_save_failed: bool,
    /// How long opening the PR took, and each file (read, laid out and colored), for --capture.
    pub timings: Vec<(String, Duration)>,
}

const LIST_WIDTH: f32 = 440.0;
/// The most height the file list takes at the bottom of the left column; it scrolls beyond.
const FILES_HEIGHT: f32 = 240.0;
/// The least height the timeline and Hunks at T keep before the file list shrinks.
const LEFT_COLUMN_MIN_HEIGHT: f32 = 120.0;

type SyntaxSpans = (Vec<Vec<Span>>, Vec<Vec<Span>>);

/// What the background work hands the window for one file.
enum Loaded {
    Binary,
    Diff {
        diff: FileDiff,
        layout: Layout,
        /// Syntax colors of base and of head, by line.
        spans: Option<SyntaxSpans>,
        top: Option<usize>,
        caret: Option<Position>,
    },
}

/// lievre's row model of the whole file: every row of the layout, with 1-based line numbers,
/// and git's hunks as they are (not grouped again).
pub fn file_diff(layout: &Layout, old: &Text, new: &Text) -> FileDiff {
    let rows: Vec<Row> = layout
        .rows()
        .into_iter()
        .map(|r| {
            let (kind, text) = match r.kind {
                hunk_review_core::hunk::LineKind::Context => {
                    (Kind::Context, new.line(r.new.unwrap() as usize))
                }
                hunk_review_core::hunk::LineKind::Del => {
                    (Kind::Del, old.line(r.old.unwrap() as usize))
                }
                hunk_review_core::hunk::LineKind::Add => {
                    (Kind::Add, new.line(r.new.unwrap() as usize))
                }
            };
            Row {
                kind,
                old: r.old.map(|n| n + 1),
                new: r.new.map(|n| n + 1),
                text,
                hunk: None,
            }
        })
        .collect();
    // The band of each hunk: from its first to its last changed row.
    let mut row = 0;
    let mut band: Vec<Option<std::ops::Range<usize>>> = vec![None; layout.hunks.len()];
    let mut hunk_of = vec![None; layout.blocks.len()];
    for (h, span) in layout.hunks.iter().enumerate() {
        for slot in &mut hunk_of[span.blocks.clone()] {
            *slot = Some(h);
        }
    }
    for (block, hunk) in layout.blocks.iter().zip(&hunk_of) {
        let len = match block {
            Block::Context { old, .. } => old.len(),
            Block::Change { old, new } => old.len() + new.len(),
        };
        if let (Block::Change { .. }, Some(h)) = (block, hunk) {
            let b = band[*h].get_or_insert(row..row + len);
            b.end = row + len;
        }
        row += len;
    }
    let mut rows = rows;
    let hunks = layout
        .hunks
        .iter()
        .zip(band)
        .enumerate()
        .map(|(h, (span, band))| {
            let band = band.unwrap_or(0..0);
            for r in &mut rows[band.clone()] {
                r.hunk = Some(h);
            }
            Hunk {
                rows: band,
                old_start: span.old_start,
                old_len: span.old_len,
                new_start: span.new_start,
                new_len: span.new_len,
            }
        })
        .collect();
    FileDiff { rows, hunks }
}

impl Review {
    fn new_diff_blocks(&self, mode: DiffMode, hunks: bool) -> Rc<RefCell<DiffBlocks>> {
        let last_width = match (mode, hunks) {
            (DiffMode::Unified, true) => self.comment_widths.unified.clone(),
            (DiffMode::Split, true) => self.comment_widths.split.clone(),
            (_, false) => self.comment_widths.section.clone(),
        };
        Rc::new(RefCell::new(DiffBlocks {
            width: last_width.get(),
            last_width,
            ..DiffBlocks::default()
        }))
    }

    pub fn new(
        session: Arc<Session>,
        pr: PrRef,
        lsp_enabled: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = Self::unloaded(session, pr, lsp_enabled);
        this.load(cx);
        this
    }

    fn unloaded(session: Arc<Session>, pr: PrRef, lsp_enabled: bool) -> Self {
        Self {
            mode: diff_mode::load(&session.dirs.state.join("diff-mode")),
            session,
            pr,
            state: State::Loading,
            generation: 0,
            view_generation: 0,
            reloading: false,
            reload_error: None,
            viewing: None,
            head: None,
            timeline: None,
            timeline_target: None,
            timeline_task: None,
            timeline_generation: 0,
            timeline_failed: false,
            files_folded: false,
            pending_version: None,
            version_task: None,
            version_error: None,
            catchup_task: None,
            compare_from: CompareFrom::Last,
            comparison: comparison::Comparison::default(),
            comments: comments::ReviewComments::default(),
            comment_widths: Default::default(),
            visible_comment_diff: None,
            pinned: None,
            cleanup_started: false,
            worker: None,
            lsp_enabled,
            queued_lsp: Vec::new(),
            request_id: Arc::new(AtomicU64::new(0)),
            pending_definition: None,
            hover: PointerHover::default(),
            key_hover: KeyHover::default(),
            focus: None,
            body_height: Rc::default(),
            checkout_trust: Arc::new(CheckoutTrust::default()),
            cursors: HashMap::new(),
            pressed_caret: None,
            deferred_navigation: None,
            history: JumpHistory::default(),
            note: None,
            confirm_trust: false,
            trust_save_failed: false,
            timings: Vec::new(),
        }
    }

    fn load(&self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let pr = self.pr.clone();
        let worker = self.worker.as_ref().map(Worker::reload_handle);
        let prepare_only = worker.is_some();
        let previous = match &self.state {
            State::Ready(ready) => Some(ready.opened.clone()),
            _ => None,
        };
        let start = Instant::now();
        let checkout_session = session.clone();
        let version_session = session.clone();
        let viewing = self.viewing.clone();
        let checkout_trust = self.checkout_trust.clone();
        let task = cx.background_executor().spawn(async move {
            match previous {
                Some(previous) => {
                    let next = previous.reload_prepare(&session)?;
                    if !prepare_only {
                        session::open_checkout(&session, &next)?;
                    }
                    Ok(next)
                }
                None => session::open(&session, &pr),
            }
        });
        cx.spawn(async move |this, cx| {
            let (result, restart_worker) = match (task.await, worker) {
                (Ok(next), Some(worker)) => match worker.reload(&next).await {
                    Some(result) => (result, false),
                    None => {
                        if this.update(cx, |_, _| ()).is_err() {
                            return;
                        }
                        cx.background_executor()
                            .spawn(async move {
                                (
                                    worker
                                        .recover_checkout(&checkout_session, &next, &checkout_trust)
                                        .map(|()| next),
                                    true,
                                )
                            })
                            .await
                    }
                },
                (result, _) => (result, false),
            };
            let result = match (result, viewing) {
                (Ok(head), Some(sha)) if sha != head.shown_head() => {
                    cx.background_executor()
                        .spawn(async move {
                            let head = Arc::new(head);
                            let (opened, unavailable) =
                                match head.at_version(&version_session, &sha) {
                                    Ok(opened) => (Arc::new(opened), None),
                                    Err(error) => {
                                        warn("review.version_error", &error);
                                        (head.clone(), Some(sha))
                                    }
                                };
                            Ok((head, opened, unavailable))
                        })
                        .await
                }
                (result, _) => result.map(|head| {
                    let head = Arc::new(head);
                    (head.clone(), head, None)
                }),
            };
            this.update(cx, |this, cx| {
                this.timings
                    .push((t("review.open_pr").into(), start.elapsed()));
                this.reloading = false;
                this.invalidate_thread_controls();
                if restart_worker {
                    this.worker = None;
                }
                let reloaded = result.is_ok();
                match result {
                    Ok((head, opened, unavailable)) => {
                        this.apply_loaded_review(head, opened, unavailable, cx);
                    }
                    Err(e) if matches!(this.state, State::Ready(_)) => {
                        warn("review.reload_error", &e);
                        this.reload_error = Some(if e.is::<MissingAlternate>() {
                            t(MissingAlternate::MESSAGE_KEY)
                        } else {
                            t("review.reload_failed")
                        });
                        if restart_worker {
                            this.start_lsp(cx);
                        }
                        if let State::Ready(ready) = &this.state {
                            match (ready.active_tab(), &this.worker) {
                                (Some(TabId::Pr(index)), _) => this.did_open_pr(index),
                                (Some(TabId::Outside(path)), Some(worker)) => {
                                    worker.send(lsp_worker::Request::DidOpen(path));
                                }
                                _ => {}
                            }
                        }
                        this.start_catchup(cx);
                        this.retry_comment_placement();
                        this.retry_historical_comments();
                    }
                    Err(e) => this.state = State::Failed(format!("{e:#}").into()),
                }
                this.flush_queued_lsp(reloaded, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_loaded_review(
        &mut self,
        head: Arc<Opened>,
        opened: Arc<Opened>,
        unavailable: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.load_drafts();
        let version_changed = matches!(&self.state, State::Ready(ready)
            if ready.opened.shown_head() != opened.shown_head()
                || ready.opened.merge_base != opened.merge_base
                || ready.opened.info.base_ref_oid != opened.info.base_ref_oid);
        if !self.cleanup_started {
            self.cleanup_started = true;
            hunk_review_core::cleanup::start(self.session.clone());
        }
        self.checkout_trust.clear();
        self.history.reload();
        self.pressed_caret = None;
        self.confirm_trust = false;
        self.note = None;
        let (tabs, selected, scroll_anchors) = match &mut self.state {
            State::Ready(ready) => {
                let by_path: HashMap<_, _> = opened
                    .files
                    .iter()
                    .enumerate()
                    .map(|(i, file)| (file.raw.path(), i))
                    .collect();
                self.history
                    .remap_pr(|i| by_path.get(ready.opened.files.get(i)?.raw.path()).copied());
                if let Some(worker) = &self.worker {
                    for tab in &ready.outside {
                        worker.send(lsp_worker::Request::DidClose(tab.path.clone()));
                    }
                }
                let (tabs, selected) = restore_tabs(
                    &ready.opened.files,
                    &opened.files,
                    &ready.tabs,
                    ready.selected,
                );
                let scroll_anchors = ready.take_scroll_anchors(&opened, &tabs, cx);
                ready.remap_cursors(&opened, &tabs, &mut self.cursors, cx);
                (tabs, selected, scroll_anchors)
            }
            _ => {
                let (tabs, selected) = restore_tabs(&[], &opened.files, &[], None);
                (tabs, selected, HashMap::new())
            }
        };
        // Read at the swap, after any clicks on the still-visible previous head.
        let marks = match Marks::load(&self.session.dirs, &self.pr) {
            Ok(marks) => Some(marks),
            Err(e) => {
                warn("review.marks_load_error", &e);
                None
            }
        };
        let marks_error = marks.is_none().then(|| t("review.marks_load_failed"));
        let progress: Vec<_> = opened
            .files
            .iter()
            .map(|change| FileProgress::new(change, marks.as_ref()))
            .collect();
        let order = pending_order(&progress);
        self.generation += 1;
        self.viewing = (!opened.is_head()).then(|| opened.shown_head().to_owned());
        self.head = Some(head);
        self.version_error = unavailable;
        self.state = State::Ready(Box::new(Ready {
            opened: opened.clone(),
            tabs,
            selected,
            files: HashMap::new(),
            outside: Vec::new(),
            selected_outside: None,
            jump_scroll: HashMap::new(),
            navigation: HashMap::new(),
            scroll_anchors,
            progress,
            scanning: !order.is_empty(),
            marks,
            marks_error,
            catchup: HashMap::new(),
            catchup_pending: BTreeSet::new(),
        }));
        self.reset_comment_refresh();
        self.invalidate_comment_targets();
        if version_changed {
            self.leave_comment_view(cx);
            self.invalidate_comment_placement();
        }
        self.retry_comment_placement();
        self.retry_historical_comments();
        self.read_comments(cx);
        self.build_timeline(cx);
        self.classify_hunks(None, cx);
        self.start_lsp(cx);
        if let Some(selected) = selected {
            self.load_file_tab(selected, cx);
        }
        if !order.is_empty() {
            self.scan_progress(opened, order, cx);
        }
    }

    fn scan_progress(&self, opened: Arc<Opened>, order: Vec<usize>, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            for index in order {
                let pending = this.update(cx, |this, _| match &this.state {
                    State::Ready(ready) if this.generation == generation => {
                        Some(ready.progress[index].hunks.is_pending())
                    }
                    _ => None,
                });
                match pending {
                    Ok(Some(true)) => (),
                    Ok(Some(false)) => continue,
                    _ => return,
                }
                let session = session.clone();
                let source = opened.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { source.load_file(&session, &source.files[index]) })
                    .await;
                let hunks = match result {
                    Ok(FileView::Text { layout, .. }) => Hunks::Known(layout.hunks),
                    Ok(FileView::Binary) => Hunks::Binary,
                    Err(e) => {
                        eprintln!(
                            "{}",
                            t_args(
                                "review.progress_error",
                                &[
                                    ("path", &opened.files[index].path()),
                                    ("error", &format_args!("{e:#}")),
                                ],
                            )
                        );
                        continue;
                    }
                };
                this.update(cx, |this, cx| {
                    if let State::Ready(ready) = &mut this.state
                        && this.generation == generation
                        && ready.progress[index].hunks.is_pending()
                    {
                        ready.resolve_hunks(index, hunks);
                        cx.notify();
                    }
                })
                .ok();
            }
            this.update(cx, |this, cx| {
                if let State::Ready(ready) = &mut this.state
                    && this.generation == generation
                {
                    ready.scanning = false;
                    this.resume_navigation(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.guard_posted_transition("reload", Self::reload, cx) {
            return;
        }
        if !self.reloading {
            drop(self.catchup_task.take());
            self.reloading = true;
            self.cancel_auto_comment_read();
            self.invalidate_thread_controls();
            self.clear_hint();
            self.cancel_version();
            self.version_error = None;
            self.reload_error = None;
            self.request_id.fetch_add(1, Ordering::AcqRel);
            self.deferred_navigation = None;
            self.clear_note(cx);
            self.clear_all_hover(cx);
            self.load(cx);
            cx.notify();
        }
    }

    fn set_mode(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        if !self.guard_write(
            format!("diff-mode-{mode:?}"),
            move |this, cx| this.set_mode(mode, cx),
            cx,
        ) {
            return;
        }
        self.clear_all_hover(cx);
        self.mode = mode;
        self.view_generation += 1;
        self.invalidate_comment_targets();
        let path = self.session.dirs.state.join("diff-mode");
        if let Err(e) = diff_mode::save(&path, mode) {
            eprintln!(
                "{}",
                t_args(
                    "review.mode_save_error",
                    &[("path", &path.display()), ("error", &e)],
                )
            );
        }
        if let State::Ready(ready) = &mut self.state {
            let opened = ready.opened.clone();
            let tabs = ready.tabs.clone();
            ready.scroll_anchors = ready.take_scroll_anchors(&opened, &tabs, cx);
            ready.files.clear();
            if ready.selected_outside.is_none()
                && let Some(selected) = ready.selected
            {
                self.open_file(selected, cx);
            }
        }
        cx.notify();
    }

    /// Opens file `index` in a tab (if it is not open yet) and shows it.
    pub fn open_file(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.guard_write(
            format!("open-file-{index}"),
            move |this, cx| this.open_file(index, cx),
            cx,
        ) {
            return;
        }
        if matches!(&self.state, State::Ready(ready)
            if index < ready.opened.files.len() && ready.active_tab() != Some(TabId::Pr(index)))
        {
            self.leave_comment_view(cx);
        }
        self.load_file_tab(index, cx);
    }

    fn load_file_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.clear_comparison_feedback(cx);
        self.clear_note(cx);
        self.clear_all_hover(cx);
        self.deferred_navigation = None;
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if index >= ready.opened.files.len() {
            return;
        }
        invalidate_on_tab_change(&self.request_id, ready.active_tab(), Some(TabId::Pr(index)));
        if !ready.tabs.contains(&index) {
            ready.tabs.push(index);
        }
        ready.selected = Some(index);
        ready.selected_outside = None;
        cx.notify();
        if ready.files.contains_key(&index) {
            self.prepare_pr_cursor(index, None, cx);
            self.did_open_pr(index);
            return;
        }
        ready.files.insert(index, FileState::Loading);
        let anchor = ready
            .scroll_anchors
            .get(ready.opened.files[index].raw.path())
            .cloned();
        let caret_anchor = self
            .cursors
            .get(&TabId::Pr(index))
            .and_then(|cursor| Some((cursor.anchor.clone()?, cursor.position.column)));
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let generation = self.generation;
        let view_generation = self.view_generation;
        let start = Instant::now();
        // Reading, laying out and coloring both versions in full all happen off the UI thread.
        let task = cx.background_executor().spawn(async move {
            let change = &opened.files[index];
            let view = opened.load_file(&session, change)?;
            Ok::<_, anyhow::Error>(match view {
                FileView::Binary => Loaded::Binary,
                FileView::Text {
                    old,
                    new,
                    layout,
                    long_lines,
                } => {
                    let diff = file_diff(&layout, &old, &new);
                    let top = anchor.map(|anchor| anchor.restore(&diff.rows));
                    let caret = caret_anchor
                        .and_then(|(anchor, byte)| keys::restore_pr_caret(&diff, &anchor, byte));
                    let spans = (!long_lines)
                        .then(|| Language::from_path(&change.path()))
                        .flatten()
                        .map(|language| {
                            let syntax = Syntax::new(language);
                            (
                                syntax.highlight(&String::from_utf8_lossy(&old.bytes)),
                                syntax.highlight(&String::from_utf8_lossy(&new.bytes)),
                            )
                        });
                    Loaded::Diff {
                        diff,
                        layout,
                        spans,
                        top,
                        caret,
                    }
                }
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation || this.view_generation != view_generation {
                    return;
                }
                let blocks = this.new_diff_blocks(this.mode, true);
                let State::Ready(ready) = &mut this.state else {
                    return;
                };
                let jump_scroll = ready.jump_scroll.remove(&index);
                let state = match result {
                    Err(e) => FileState::Failed(format!("{e:#}").into()),
                    Ok(Loaded::Binary) => {
                        ready.resolve_hunks(index, Hunks::Binary);
                        FileState::Binary
                    }
                    Ok(Loaded::Diff {
                        diff,
                        layout,
                        spans,
                        top,
                        caret,
                    }) => {
                        ready.resolve_hunks(index, Hunks::Known(layout.hunks.clone()));
                        let normal = Arc::new(comparison::NormalDiff {
                            diff: diff.clone(),
                            layout,
                            spans: spans.clone(),
                        });
                        ready
                            .scroll_anchors
                            .remove(ready.opened.files[index].raw.path());
                        if let Some(caret) = caret {
                            this.cursors.insert(TabId::Pr(index), Cursor::new(caret));
                        }
                        let viewed = ready.viewed(index);
                        let top = jump_scroll.and_then(|jump| jump.scroll.row(&diff)).or(top);
                        let save_viewed =
                            move |this: &mut Self,
                                  mark: Option<(usize, bool)>,
                                  cx: &mut Context<Self>| {
                                if let Some((hunk, viewed)) = mark
                                    && this.generation == generation
                                    && this.view_generation == view_generation
                                {
                                    this.save_mark(index, hunk, viewed, cx);
                                }
                            };
                        let (view, subscription) = match this.mode {
                            DiffMode::Unified => {
                                let view = cx.new(|cx| {
                                    let mut view = UnifiedDiff::new(diff, cx);
                                    view.show_hunks(true, cx);
                                    view.set_viewed(viewed, cx);
                                    if let Some((base, head)) = spans {
                                        view.set_spans(base, head, cx);
                                    }
                                    if let Some(top) = top {
                                        view.scroll_to_line(top, cx);
                                    }
                                    view
                                });
                                let subscription =
                                    cx.subscribe(&view, move |this, _, event, cx| {
                                        if this.generation != generation
                                            || this.view_generation != view_generation
                                        {
                                            return;
                                        }
                                        if let UnifiedDiffEvent::Comment { hunk } = event {
                                            this.start_line_comment(Some(*hunk), cx);
                                        } else if let UnifiedDiffEvent::Pressed {
                                            position,
                                            new,
                                            modifiers,
                                            ..
                                        } = event
                                        {
                                            let caret = jump::head_line(false, *new).map(|line| {
                                                Position::new(line as usize, position.column)
                                            });
                                            this.pr_caret_pressed(
                                                TabId::Pr(index),
                                                *position,
                                                caret,
                                                jump::jumps_on_press(
                                                    modifiers.secondary(cx),
                                                    false,
                                                    *new,
                                                ),
                                                cx,
                                            );
                                        } else if let UnifiedDiffEvent::Hovered {
                                            position,
                                            new,
                                            point,
                                            ..
                                        } = event
                                        {
                                            this.hover_at(
                                                &TabId::Pr(index),
                                                diff_hover_position(false, *new, position.column),
                                                *point,
                                                cx,
                                            );
                                        } else if matches!(event, UnifiedDiffEvent::HoverEnded) {
                                            this.hover_ended(&TabId::Pr(index), cx);
                                        } else {
                                            save_viewed(this, unified_viewed(event), cx);
                                        }
                                    });
                                (DiffView::Unified(view, blocks), subscription)
                            }
                            DiffMode::Split => {
                                let view = cx.new(|cx| {
                                    let mut view = SplitDiff::new(diff, cx);
                                    view.show_hunks(true, cx);
                                    // Reserves the header row from the first layout, so the text that
                                    // `sync_compare_headers` sets later never changes the list's height.
                                    view.set_headers(Some(Default::default()), cx);
                                    view.set_viewed(viewed, cx);
                                    if let Some((base, head)) = spans {
                                        view.set_spans(base, head, cx);
                                    }
                                    if let Some(top) = top {
                                        view.scroll_to_line(top, cx);
                                    }
                                    view
                                });
                                let subscription =
                                    cx.subscribe(&view, move |this, _, event, cx| {
                                        if this.generation != generation
                                            || this.view_generation != view_generation
                                        {
                                            return;
                                        }
                                        if let SplitDiffEvent::Comment { hunk } = event {
                                            this.start_line_comment(Some(*hunk), cx);
                                        } else if let SplitDiffEvent::Pressed {
                                            side,
                                            position,
                                            new,
                                            modifiers,
                                            ..
                                        } = event
                                        {
                                            let left = *side == Side::Left;
                                            let caret = jump::head_line(left, *new).map(|line| {
                                                Position::new(line as usize, position.column)
                                            });
                                            this.pr_caret_pressed(
                                                TabId::Pr(index),
                                                *position,
                                                caret,
                                                jump::jumps_on_press(
                                                    modifiers.secondary(cx),
                                                    left,
                                                    *new,
                                                ),
                                                cx,
                                            );
                                        } else if let SplitDiffEvent::Hovered {
                                            side,
                                            position,
                                            new,
                                            point,
                                            ..
                                        } = event
                                        {
                                            this.hover_at(
                                                &TabId::Pr(index),
                                                diff_hover_position(
                                                    *side == Side::Left,
                                                    *new,
                                                    position.column,
                                                ),
                                                *point,
                                                cx,
                                            );
                                        } else if matches!(event, SplitDiffEvent::HoverEnded) {
                                            this.hover_ended(&TabId::Pr(index), cx);
                                        } else {
                                            save_viewed(this, split_viewed(event), cx);
                                        }
                                    });
                                (DiffView::Split(view, blocks), subscription)
                            }
                        };
                        FileState::Shown {
                            view,
                            normal: Some(normal),
                            _subscription: subscription,
                        }
                    }
                };
                let path = ready.opened.files[index].path();
                ready.files.insert(index, state);
                let active = ready.active_tab() == Some(TabId::Pr(index));
                this.invalidate_comment_targets();
                this.prepare_pr_cursor(index, jump_scroll, cx);
                if active {
                    this.did_open_pr(index);
                    this.resume_navigation(cx);
                }
                this.timings.push((path, start.elapsed()));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn save_mark(
        &mut self,
        index: usize,
        hunk: usize,
        viewed: bool,
        cx: &mut Context<Self>,
    ) {
        self.save_marks(index, &[hunk], viewed, cx);
    }

    fn save_marks(&mut self, index: usize, hunks: &[usize], viewed: bool, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        let Some(spans) = ready.progress[index].hunks.spans() else {
            return;
        };
        let path = ready.opened.files[index].path();
        let targets: Vec<_> = hunks
            .iter()
            .filter_map(|&hunk| mark_target(&path, spans, hunk))
            .collect();
        if targets.is_empty() {
            return;
        }
        if let Some(marks) = &mut ready.marks {
            // Persist in event order, before another click or window close can be handled.
            ready.marks_error = match targets.into_iter().try_for_each(|target| {
                marks.set(
                    &self.session.runner,
                    &self.session.git,
                    target,
                    viewed,
                    ready.opened.shown_head(),
                    &ready.opened.merge_base,
                )
            }) {
                Ok(()) => None,
                Err(e) => {
                    warn("review.marks_save_error", &e);
                    if let Err(e) = marks.reload() {
                        warn("review.marks_load_error", &e);
                    }
                    Some(t("review.marks_save_failed"))
                }
            };
        }
        // The merged snapshot may also have edits saved by the other window.
        ready.refresh_mark_views(cx);
        let path = ready.opened.files[index].raw.path().to_vec();
        self.build_timeline(cx);
        self.classify_hunks(Some(&path), cx);
        cx.notify();
    }

    /// Whether the selected file and PR progress have finished loading (for --capture).
    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    pub fn settled(&self) -> bool {
        match &self.state {
            State::Loading => false,
            State::Failed(_) => true,
            State::Ready(ready) => {
                !ready.scanning
                    && ready.selected.is_none_or(|i| {
                        !matches!(ready.files.get(&i), Some(FileState::Loading) | None)
                    })
            }
        }
    }

    #[cfg(feature = "capture")]
    pub fn capture_hunk_counts(&self) -> Vec<Option<usize>> {
        let State::Ready(ready) = &self.state else {
            return Vec::new();
        };
        ready
            .progress
            .iter()
            .enumerate()
            .map(|(i, file)| match ready.files.get(&i) {
                Some(FileState::Failed(_)) => None,
                _ => file.hunks.spans().map(<[HunkSpan]>::len),
            })
            .collect()
    }

    /// The selected file's diff, when it is shown.
    pub fn shown(&self) -> Option<DiffView> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        match ready.files.get(&ready.selected?)? {
            FileState::Shown { view, .. } => Some(view.clone()),
            _ => None,
        }
    }

    #[cfg(feature = "capture")]
    pub fn marks_error(&self) -> Option<&'static str> {
        match &self.state {
            State::Ready(ready) => ready.marks_error,
            _ => None,
        }
    }

    #[cfg(feature = "capture")]
    pub fn print_progress(&self) {
        if let State::Ready(ready) = &self.state {
            for (i, file) in ready.opened.files.iter().enumerate() {
                if let Some(p) = ready.progress[i].count {
                    println!("marks {} {}/{}", file.path(), p.viewed, p.total);
                }
            }
            println!("{}", total_label(ready.total()));
        }
    }

    fn header(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let p = cx.palette();
        let info = &ready.opened.info;
        let view = cx.entity();
        let mode_view = view.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(space::S1))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::S3))
                    .child(
                        div().flex_1().min_w_0().child(
                            Heading::new(format!("#{} {}", info.number, info.title))
                                .level(1)
                                .size(HeadingSize::Subsection),
                        ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(space::S2))
                            .child(div().text_size(px(text::SM)).child(self.draft_count()))
                            .child(self.send_button(cx))
                            .children((!self.in_comment_section()).then(|| {
                                SegmentedControl::new(
                                    "diff-mode",
                                    t("review.diff_mode"),
                                    [t("review.unified"), t("review.split")],
                                    self.mode.selected(),
                                )
                                .size(Size::Sm)
                                .on_select(move |index, _, cx| {
                                    if let Some(&mode) = DiffMode::OPTIONS.get(index) {
                                        mode_view.update(cx, |this, cx| this.set_mode(mode, cx));
                                    }
                                })
                            }))
                            .child(
                                Button::new("reload", t("review.reload"))
                                    .disabled(self.reloading)
                                    .on_click(move |_, _, cx| {
                                        view.update(cx, |this, cx| this.reload(cx))
                                    }),
                            ),
                    ),
            )
            .children(
                [
                    self.reload_error,
                    self.version_error
                        .as_ref()
                        .map(|_| t("review.version_unavailable")),
                    self.timeline_failed.then(|| t("review.timeline_failed")),
                    ready.marks_error,
                ]
                .into_iter()
                .flatten()
                .map(|error| div().text_color(hsla(p.danger)).child(error)),
            )
            .child(
                div()
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .text_color(hsla(p.muted))
                    .child(format!(
                        "{}/{} · {} → {}",
                        self.pr.owner, self.pr.repo, info.head_ref_name, info.base_ref_name,
                    )),
            )
            .child(self.viewing_line(ready, cx))
            .child(self.compare_bar(ready, cx))
            .into_any_element()
    }

    /// `Viewing <sha>` under the title, with how many hunks are viewed at that version and
    /// how many threads are resolved.
    fn viewing_line(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let p = cx.palette();
        let total = ready.total();
        div()
            .id("viewing-line")
            .debug_selector(|| "viewing-line".into())
            .flex()
            .overflow_hidden()
            .items_center()
            .gap(px(space::S2))
            .text_size(px(text::SM))
            .text_color(hsla(p.muted))
            .child(t("review.version_viewing"))
            .child(
                div()
                    .px(px(space::S2))
                    .rounded(px(radius::SM))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .bg(hsla(p.accent_soft))
                    .text_color(hsla(p.text))
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .child(versions::short_sha(ready.opened.shown_head()).to_owned()),
            )
            .children(ready.opened.is_head().then(|| t("review.viewing_head")))
            .child(t_args(
                "review.viewed_here",
                &[("viewed", &total.viewed), ("total", &total.total)],
            ))
            .children(self.comment_progress())
            .into_any_element()
    }

    fn file_list(&self, ready: &Ready, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let view = cx.entity();
        let generation = self.generation;
        let files = &ready.opened.files;
        let mut rows: Vec<FileListRow> = vec![FileListGroup::new("PR").count(files.len()).into()];
        rows.extend(files.iter().enumerate().map(|(i, change)| {
            let path = change.path();
            let item = match path.rsplit_once('/') {
                Some((dir, name)) => FileListItem::new(name.to_string()).directory(dir.to_string()),
                None => FileListItem::new(path),
            };
            match ready.progress[i].label() {
                Some(label) => item.progress(label).into(),
                None => item.into(),
            }
        }));
        if !ready.outside.is_empty() {
            rows.push(
                FileListGroup::new(t("jump.outside_pr"))
                    .count(ready.outside.len())
                    .into(),
            );
            rows.extend(ready.outside.iter().map(|tab| {
                let path = tab.path.to_string_lossy();
                let name = ready.outside_tab_name(&tab.path);
                let qualified = name.contains('/');
                let mut item = FileListItem::new(name);
                if !qualified && let Some((dir, _)) = path.rsplit_once('/') {
                    item = item.directory(dir.to_owned());
                }
                FileListRow::from(item)
            }));
        }
        let order: Vec<_> = (0..files.len())
            .map(TabId::Pr)
            .chain(
                ready
                    .outside
                    .iter()
                    .map(|tab| TabId::Outside(tab.path.clone())),
            )
            .collect();
        let selected = ready
            .active_tab()
            .and_then(|active| order.iter().position(|t| *t == active));
        let hunks = self.hunks_panel(ready, cx);
        let file_rows = rows.len();
        div()
            .flex_none()
            .w(px(LIST_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .bg(hsla(p.surface))
            .border_r_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .px(px(space::S4))
                    .py(px(space::S4))
                    .font(sans(weight::BOLD))
                    .text_size(px(text::MD))
                    .child("hunk-review"),
            )
            // The timeline and Hunks at T scroll together; nothing inside them scrolls on its
            // own (a wheel over nested scrolls moves both). The file list sits below, outside
            // that scroll, so it keeps scrolling itself to the selected file.
            .child(
                div()
                    .id("left-column")
                    .flex_1()
                    .min_h(px(LEFT_COLUMN_MIN_HEIGHT))
                    .overflow_y_scroll()
                    .children(self.timeline_panel(cx))
                    .children(hunks),
            )
            .child(
                div()
                    .id("files-toggle")
                    .debug_selector(|| "files-toggle".into())
                    .flex_none()
                    .role(gpui::Role::Button)
                    .cursor_pointer()
                    .px(px(space::S4))
                    .py(px(space::S2))
                    .text_size(px(text::SM))
                    .text_color(hsla(p.muted))
                    .border_t_1()
                    .border_color(hsla(p.border))
                    .child(t_args(
                        if self.files_folded {
                            "review.files_closed"
                        } else {
                            "review.files_open"
                        },
                        &[("count", &(files.len() + ready.outside.len()))],
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.files_folded = !this.files_folded;
                        cx.notify();
                    })),
            )
            .children((!self.files_folded).then(|| {
                // In a short window the file list gives up height (down to two rows) before
                // the timeline and Hunks at T do.
                let row = cx.theme().density.control_height;
                let all = file_rows as f32 * row;
                div()
                    .flex_shrink(1.0)
                    .h(px(all.min(FILES_HEIGHT)))
                    .min_h(px((2.0 * row).min(all)))
                    .child(
                        FileList::new("pr-files", rows, selected).on_select(move |i, _, cx| {
                            view.update(cx, |this, cx| {
                                if this.generation == generation
                                    && let Some(tab) = order.get(i)
                                {
                                    this.select_tab(tab.clone(), cx);
                                }
                            })
                        }),
                    )
            }))
            .into_any_element()
    }

    fn tabs(&self, ready: &Ready, cx: &mut Context<Self>) -> AnyElement {
        let mut tabs: Vec<Tab> = ready
            .tabs
            .iter()
            .map(|&i| {
                let tab = Tab::new(file_name(&ready.opened.files[i].path()));
                match ready.progress[i].label() {
                    Some(label) => tab.progress(label),
                    None => tab,
                }
            })
            .collect();
        tabs.extend(ready.outside.iter().enumerate().map(|(i, tab)| {
            let item = Tab::new(ready.outside_tab_name(&tab.path)).badge(t("jump.outside_pr"));
            if i == 0 { item.group_start() } else { item }
        }));
        let order = ready.tab_order();
        let selected = ready
            .active_tab()
            .and_then(|active| order.iter().position(|t| *t == active))
            .unwrap_or(0);
        let view = cx.entity();
        let generation = self.generation;
        let tabs = Tabs::new("file-tabs", tabs, selected).on_select(move |t, _, cx| {
            if let Some(tab) = order.get(t) {
                view.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.select_tab(tab.clone(), cx);
                    }
                });
            }
        });
        div()
            .flex()
            .items_center()
            .gap(px(space::S2))
            .child(div().flex_1().min_w_0().child(tabs))
            .children(
                ready
                    .selected_outside
                    .as_ref()
                    .map(|path| self.outside_close_button(path.clone(), cx)),
            )
            .into_any_element()
    }

    fn body(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        if let Some(section) = self.comment_section(cx) {
            return section;
        }
        if let Some(tab) = ready.selected_outside() {
            return tab.view.clone().into_any_element();
        }
        let p = cx.palette();
        let note = |s: SharedString| {
            div()
                .p(px(space::S4))
                .font(mono(weight::REGULAR))
                .text_size(px(text::MONO_MIN))
                .text_color(hsla(p.muted))
                .child(s)
                .into_any_element()
        };
        let body = match ready.selected.and_then(|i| ready.files.get(&i)) {
            None if ready.opened.files.is_empty() => note(t("review.no_changes").into()),
            None | Some(FileState::Loading) => note("…".into()),
            Some(FileState::Binary) => note(t("review.binary").into()),
            Some(FileState::Failed(e)) => note(e.clone()),
            Some(FileState::Shown { view, .. }) => self.comparison_body(view, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(space::S2))
            .children(self.buried_pill(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.revealed_thread(cx))
            .into_any_element()
    }

    fn update_comment_diff_visibility(&mut self) {
        let visible = if self.in_comment_section() {
            self.section_diff_view()
        } else if let State::Ready(ready) = &self.state
            && let Some(TabId::Pr(file)) = ready.active_tab()
            && let Some(FileState::Shown { view, .. }) = ready.files.get(&file)
        {
            Some(view)
        } else {
            None
        };
        let visible = visible.map(|view| Rc::downgrade(view.blocks()));
        if self
            .visible_comment_diff
            .as_ref()
            .zip(visible.as_ref())
            .is_some_and(|(previous, current)| previous.ptr_eq(current))
        {
            return;
        }
        let previous = self.visible_comment_diff.as_ref().and_then(Weak::upgrade);
        if let Some(previous) = previous {
            previous.borrow_mut().clear_width_observation();
        }
        self.visible_comment_diff = visible;
    }
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

impl Render for Review {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.observe_comment_refresh(window, cx);
        self.schedule_comment_refresh(cx);
        self.sync_comparison(cx);
        self.sync_comment_gutter(cx);
        self.sync_comment_placement(cx);
        self.sync_comment_blocks(window, cx);
        self.finish_comment_reveal(cx);
        self.sync_compare_headers(cx);
        self.update_comment_diff_visibility();
        self.focus_write_input(window, cx);
        let (focus, _) = self.focus.get_or_insert_with(|| {
            let review = cx.weak_entity();
            window.on_window_should_close(cx, move |_, cx| {
                review
                    .update(cx, |this, cx| this.write_close(cx))
                    .unwrap_or(true)
            });
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            let fallback = focus.clone();
            let subscription = cx.on_focus_lost(window, move |_, window, cx| {
                window.focus(&fallback, cx);
            });
            (focus, subscription)
        });
        let focus = focus.clone();
        let p = *cx.palette();
        let root = div()
            .size_full()
            .track_focus(&focus)
            .flex()
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                this.pressed_caret = None;
                this.clear_comparison_feedback(cx);
                this.clear_note(cx);
                this.clear_all_hover(cx);
            }))
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, _, cx| {
                    this.hover_modifiers(event.modifiers.secondary(cx), cx);
                },
            ))
            .capture_action(
                cx.listener(|this, _: &lievre_gpui::ui::code_view::Copy, _, cx| {
                    this.clear_note(cx);
                    this.clear_all_hover(cx);
                    if this.caret_is_selection(cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            .capture_action(cx.listener(
                |this, _: &lievre_gpui::ui::code_view::SelectAll, _, cx| {
                    this.clear_note(cx);
                    this.clear_all_hover(cx);
                },
            ))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let stroke = &event.keystroke;
                if stroke.key == "tab"
                    && !stroke.modifiers.control
                    && !stroke.modifiers.platform
                    && !stroke.modifiers.alt
                    && !stroke.modifiers.function
                {
                    if stroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.write_handles_keys(&stroke.key, window, cx) {
                    return;
                }
                if matches!(stroke.key.as_str(), "escape" | "esc")
                    && this.escape_writing(window, cx)
                {
                    cx.stop_propagation();
                    return;
                }
                let state = this.key_state();
                if state.typing {
                    return;
                }
                let command =
                    keys::resolve(Key::from(stroke.key.as_str()), stroke.modifiers, state);
                if command == Some(keys::Command::ReloadComments) {
                    this.run_command(keys::Command::ReloadComments, cx);
                    cx.stop_propagation();
                    return;
                }
                this.clear_comparison_notice(cx);
                if !matches!(stroke.key.as_str(), "space" | " ") {
                    this.clear_comparison_feedback(cx);
                }
                this.clear_note(cx);
                this.clear_all_hover(cx);
                if let Some(command) = command {
                    this.run_command(command, cx);
                    cx.stop_propagation();
                }
            }))
            .bg(hsla(p.bg))
            .font(sans(weight::REGULAR))
            .text_size(px(text::MD))
            .text_color(hsla(p.text));
        let message = |s: SharedString| {
            div()
                .p(px(space::S6))
                .flex()
                .flex_col()
                .gap(px(space::S2))
                .child(
                    Heading::new(self.pr.short())
                        .level(1)
                        .size(HeadingSize::Section),
                )
                .child(
                    div()
                        .font(mono(weight::REGULAR))
                        .text_size(px(text::MONO_MIN))
                        .text_color(hsla(p.muted))
                        .child(s),
                )
        };
        match &self.state {
            State::Loading => root.child(message(t("review.loading").into())),
            State::Failed(e) => root.child(message(e.clone())),
            State::Ready(ready) => {
                let list = self.file_list(ready, cx);
                let header = self.header(ready, cx);
                let tabs = self.tabs(ready, cx);
                let body = self.body(ready, cx);
                let banner = self.note.clone().or_else(|| ready.outside_banner());
                let status = self.lsp_status(ready, cx);
                root.child(list)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(space::S3))
                                    .p(px(space::S4))
                                    .child(header)
                                    .children(self.comment_refresh_banners(cx))
                                    .children((!self.in_comment_section()).then_some(tabs))
                                    .children(self.comments_warning(cx))
                                    .children(self.resolve_warning(cx))
                                    .children(self.send_notice(cx))
                                    .children(self.discard_panel(cx))
                                    .children(self.send_panel(cx))
                                    .children(banner.map(|spec| self.banner_element(&spec, cx)))
                                    .child(
                                        div()
                                            .relative()
                                            .flex_1()
                                            .min_h_0()
                                            .child(body)
                                            .child(self.hover_input(cx)),
                                    )
                                    .children(
                                        (ready.selected_outside().is_none()
                                            || self.in_comment_section())
                                        .then(|| self.fallback_composer(cx))
                                        .flatten(),
                                    )
                                    .children(self.fallback_delete_confirmation(cx)),
                            )
                            .child(status),
                    )
                    .children(self.hover_element(cx))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use hunk_review_core::config::{Config, Dirs};
    use hunk_review_core::hunk::{Hunk as GitHunk, LineKind};
    use hunk_review_core::pr::{self, Gh, PrInfo};
    use hunk_review_core::proc::Runner;
    use hunk_review_core::repo::{Git, Repo};
    use std::path::Path;
    use std::process::Command;

    use crate::diff_mode::tests::TempDir;

    fn review_with_timeline(temp: &Path, cx: &mut TestAppContext) -> Entity<Review> {
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(temp)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["commit", "--allow-empty", "-m", "head"]);
        let head = git(&["rev-parse", "HEAD"]);
        let pr = pr::parse("Example.com/O/R#1", || unreachable!()).unwrap();
        let session = Arc::new(Session {
            dirs: Dirs {
                config: temp.join("config"),
                cache: temp.join("cache"),
                state: temp.join("state"),
            },
            config: Config::default(),
            runner: Runner::with(std::env::var_os("PATH").as_deref(), &[], temp.into(), None),
            git: Git {
                program: "git".into(),
            },
            gh: Gh {
                program: "gh".into(),
                wrapper: Vec::new(),
            },
        });
        let opened = Arc::new(
            Opened::detached(
                pr.clone(),
                PrInfo {
                    number: 1,
                    title: "Test".into(),
                    url: String::new(),
                    state: "OPEN".into(),
                    base_ref_name: "main".into(),
                    base_ref_oid: base.clone(),
                    head_ref_name: "topic".into(),
                    head_ref_oid: head,
                    is_cross_repository: false,
                },
                base,
                Vec::new(),
                Repo {
                    git_dir: temp.join(".git"),
                },
                temp.into(),
                &temp.join("lease"),
            )
            .unwrap(),
        );
        let marks = Marks::load(&session.dirs, &pr).unwrap();
        let review = cx.update(|cx| {
            cx.new(|cx| {
                let mut review = Review::unloaded(session, pr, false);
                review.head = Some(opened.clone());
                review.state = State::Ready(Box::new(Ready {
                    opened,
                    tabs: Vec::new(),
                    selected: None,
                    files: HashMap::new(),
                    outside: Vec::new(),
                    selected_outside: None,
                    jump_scroll: HashMap::new(),
                    navigation: HashMap::new(),
                    scroll_anchors: HashMap::new(),
                    progress: Vec::new(),
                    scanning: false,
                    marks: Some(marks),
                    marks_error: None,
                    catchup: HashMap::new(),
                    catchup_pending: BTreeSet::new(),
                }));
                review.build_timeline(cx);
                review
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(review.read(cx).timeline.as_ref().unwrap().entries.len(), 2);
        });
        review
    }

    #[gpui::test]
    fn reload_replaces_a_timeline_when_either_oid_changes(cx: &mut TestAppContext) {
        for change_head in [true, false] {
            let temp = TempDir::new();
            let review = review_with_timeline(&temp.0, cx);
            cx.update(|cx| {
                review.update(cx, |review, cx| {
                    let State::Ready(ready) = &mut review.state else {
                        unreachable!()
                    };
                    let opened = Arc::make_mut(&mut ready.opened);
                    if change_head {
                        opened.info.head_ref_oid = opened.info.base_ref_oid.clone();
                    } else {
                        opened.info.base_ref_oid = opened.info.head_ref_oid.clone();
                        opened.merge_base = opened.info.base_ref_oid.clone();
                    }
                    // The reload completion installs the new Opened before starting the build.
                    review.head = Some(ready.opened.clone());
                    review.build_timeline(cx);
                    assert!(review.timeline_task.is_some());
                    assert!(review.timeline.is_none());
                    assert!(review.timeline_target.is_none());
                    assert!(!review.timeline_failed);
                });
            });
            cx.run_until_parked();
            cx.update(|cx| {
                let review = review.read(cx);
                assert_eq!(review.timeline.as_ref().unwrap().entries.len(), 1);
                assert!(!review.timeline_failed);
            });
        }
    }

    #[gpui::test]
    fn failed_timeline_rebuild_keeps_the_timeline_for_the_same_oids(cx: &mut TestAppContext) {
        let temp = TempDir::new();
        let review = review_with_timeline(&temp.0, cx);
        cx.update(|cx| {
            review.update(cx, |review, cx| {
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                Arc::make_mut(&mut ready.opened).repo.git_dir = temp.0.join("missing");
                review.build_timeline(cx);
                assert!(!review.timeline_failed);
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            review.update(cx, |review, cx| {
                assert!(review.timeline_failed);
                assert_eq!(review.timeline.as_ref().unwrap().entries.len(), 2);
                assert!(review.timeline_target.is_some());
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                Arc::make_mut(&mut ready.opened).repo.git_dir = temp.0.join(".git");
                review.build_timeline(cx);
                assert!(review.timeline_failed);
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let review = review.read(cx);
            assert_eq!(review.timeline.as_ref().unwrap().entries.len(), 2);
            assert!(!review.timeline_failed);
        });
    }

    #[gpui::test]
    fn start_catchup_waits_for_a_timeline_for_the_current_oids(cx: &mut TestAppContext) {
        let temp = TempDir::new();
        let review = review_with_timeline(&temp.0, cx);
        cx.update(|cx| {
            review.update(cx, |review, cx| {
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                let opened = Arc::make_mut(&mut ready.opened);
                opened.info.head_ref_oid = opened.info.base_ref_oid.clone();
                ready.catchup_pending.insert(0);

                review.start_catchup(cx);
                assert!(review.catchup_task.is_none());
                review.timeline = None;
                review.start_catchup(cx);
                assert!(review.catchup_task.is_none());
            });
        });
    }

    #[test]
    fn split_top_maps_to_the_first_present_diff_row() {
        let row = |left, right| SplitRow {
            left,
            right,
            hunk: None,
        };
        let rows = [
            row(Some(3), Some(10)),
            row(None, None),
            row(None, Some(11)),
            row(Some(7), None),
        ];
        assert_eq!(split_top_to_diff_row(&rows, 0), 3);
        assert_eq!(split_top_to_diff_row(&rows, 1), 11);
        assert_eq!(split_top_to_diff_row(&rows, 2), 11);
        assert_eq!(split_top_to_diff_row(&rows, 3), 7);
        assert_eq!(split_top_to_diff_row(&rows, usize::MAX), 7);
        assert_eq!(split_top_to_diff_row(&[], 0), 0);
    }

    #[test]
    fn both_modes_share_mark_arguments_and_viewed_flags() {
        let tmp = TempDir::new();
        let dirs = Dirs {
            config: tmp.0.join("config"),
            cache: tmp.0.join("cache"),
            state: tmp.0.join("state"),
        };
        let pr = pr::parse("Example.com/O/R#1", || unreachable!()).unwrap();
        let runner = hunk_review_core::proc::Runner::new(&dirs).unwrap();
        let git = hunk_review_core::repo::Git {
            program: "git".into(),
        };
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        let path = "f.txt";
        let old = Text::new(b"before\n".to_vec());
        let new = Text::new(b"after\n".to_vec());
        let layout = Layout::whole(path.as_bytes(), &old, &new);
        let flags = |marks: &Marks| viewed_flags(path, &layout.hunks, Some(marks));

        assert_eq!(flags(&marks), [false]);
        for viewed in [true, false] {
            let unified = unified_viewed(&UnifiedDiffEvent::Viewed { hunk: 0, viewed });
            let split = split_viewed(&SplitDiffEvent::Viewed { hunk: 0, viewed });
            assert_eq!(unified, split);
            assert_eq!(unified, Some((0, viewed)));
            // The next view is initialized from these flags after the old view's mark is saved.
            let (hunk, viewed) = if viewed { unified } else { split }.unwrap();
            let target = mark_target(path, &layout.hunks, hunk).unwrap();
            marks
                .set(
                    &runner,
                    &git,
                    target,
                    viewed,
                    "1111111111111111111111111111111111111111",
                    "2222222222222222222222222222222222222222",
                )
                .unwrap();
            assert_eq!(flags(&marks), [viewed]);
        }
    }

    #[test]
    fn every_line_reaches_the_view() {
        let old = Text::new(b"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n".to_vec());
        let new = Text::new(b"a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\n".to_vec());
        let hunks = [
            GitHunk {
                old_start: 1,
                old_len: 4,
                new_start: 1,
                new_len: 4,
                lines: vec![
                    LineKind::Context,
                    LineKind::Del,
                    LineKind::Add,
                    LineKind::Context,
                    LineKind::Context,
                ],
            },
            GitHunk {
                old_start: 8,
                old_len: 3,
                new_start: 8,
                new_len: 4,
                lines: vec![
                    LineKind::Context,
                    LineKind::Context,
                    LineKind::Context,
                    LineKind::Add,
                ],
            },
        ];
        let layout = Layout::build(b"f", &old, &new, &hunks).unwrap();
        let diff = file_diff(&layout, &old, &new);
        assert_eq!(diff.rows.len(), 12);
        let texts: Vec<&str> = diff.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            ["a", "b", "B", "c", "d", "e", "f", "g", "h", "i", "j", "k"]
        );
        assert_eq!(diff.rows[1].old, Some(2));
        assert_eq!(diff.rows[2].new, Some(2));
        // git's hunks, not grouped again; the band is the changed rows.
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.hunks[0].rows, 1..3);
        assert_eq!(diff.hunks[1].rows, 11..12);
        assert_eq!(diff.hunks[1].new_start, 8);
        assert_eq!(diff.row_of_new(11), Some(11));
    }
}
