use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use gpui::{
    AnyElement, App, AppContext, AvailableSpace, Context, Entity, EntityId, Focusable, Global,
    InteractiveElement, IntoElement, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px, size,
};
use hunk_review_core::comments::{CommentAnchor, Rootless, Side, Thread, Threads};
use hunk_review_core::drafts::{Draft, Drafts, DraftsLocked};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::timeline::{CommitState, TimelineEntry};
use lievre_gpui::tokens::{space, text};
use lievre_gpui::ui::button::{Badge, Button, Size};
use lievre_gpui::ui::code_view::ROW;
use lievre_gpui::ui::diff::{Block, BlockSide};
use lievre_gpui::ui::textarea::{Textarea, TextareaEvent};
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::edit::same_body;
use super::range::{self, SelectedRow};
use super::{DiffView, FileState, Review, State, TabId};
use crate::jump::BannerSpec;

type DiscardAction = Box<dyn FnOnce(&mut Review, &mut Context<Review>)>;

pub(super) struct Discard {
    key: String,
    action: DiscardAction,
    transition: WriteTransition,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteTransition {
    Navigate,
    PostedChange,
    CloseWindow,
    CancelInput,
}

#[derive(Default)]
pub(super) struct Writing {
    pub drafts: Option<Drafts>,
    pub(super) check_loaded_drafts: bool,
    confirmation_read_queued: bool,
    confirmation_timer: Option<(SystemTime, Task<()>)>,
    confirmation_timer_after: Option<SystemTime>,
    pub(super) draft_lock_retry: Option<Task<()>>,
    reconciled_dirty: bool,
    draft_reconcile_observer_registered: bool,
    last_confirmation_threads: Weak<Threads>,
    comment_read_started: Option<(u64, SystemTime)>,
    send_read_after: Option<u64>,
    read_only_release_registered: bool,
    pub compose: Option<Composer>,
    pub(super) discard: Option<Discard>,
    pub pending_focus: Option<(Entity<Textarea>, String)>,
    pub send: Option<super::submission::Confirmation>,
    pub send_task: Option<Task<()>>,
    pub notice: Option<(&'static str, Option<String>)>,
    pub(super) unconfirmed_save_failed: bool,
    /// Why the last key press or click did nothing. Shown beside `notice`, never over
    /// it, and only while the reason still holds (see `send_notice`).
    pub hint: Option<&'static str>,
}

#[derive(Default)]
struct ReadOnlyDraftWindows(HashSet<EntityId>);
impl Global for ReadOnlyDraftWindows {}

pub(super) fn reply_drafts_enabled(review: EntityId, cx: &App) -> bool {
    cx.try_global::<ReadOnlyDraftWindows>()
        .is_none_or(|state| !state.0.contains(&review))
}

#[derive(Clone)]
pub(super) enum Destination {
    Line {
        commit: String,
        anchor: CommentAnchor,
    },
    Reply {
        root: u64,
        thread: String,
    },
    Posted(u64),
}

pub(super) struct Composer {
    pub(super) destination: Destination,
    edit: Option<String>,
    pub(super) original: String,
    pub input: Entity<Textarea>,
    _events: Subscription,
}

#[derive(Clone, Copy)]
enum ReplyDestinationIssue {
    ThreadRemoved,
    CommentDeleted,
    Unconfirmed,
}

impl ReplyDestinationIssue {
    fn message(self) -> &'static str {
        match self {
            Self::ThreadRemoved => "comments.thread_removed",
            Self::CommentDeleted => "comments.refresh_deleted",
            Self::Unconfirmed => "comments.reply_target_unconfirmed",
        }
    }

    fn is_missing(self) -> bool {
        !matches!(self, Self::Unconfirmed)
    }
}

impl Composer {
    fn dirty(&self, cx: &App) -> bool {
        let body = self.input.read(cx).text();
        match self.destination {
            Destination::Posted(_) => !same_body(body, &self.original),
            _ => body != self.original,
        }
    }
}

fn panel(cx: &App) -> gpui::Div {
    let p = cx.palette();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(space::S2))
        .p(px(space::S3))
        .text_size(px(text::SM))
        .border_t_1()
        .border_color(hsla(p.border))
        .bg(hsla(p.surface))
}

fn block_side(view: &DiffView, side: Side) -> BlockSide {
    match (view, side) {
        (DiffView::Unified(..), _) => BlockSide::Both,
        (DiffView::Split(..), Side::Left) => BlockSide::Left,
        (DiffView::Split(..), Side::Right) => BlockSide::Right,
    }
}

pub(super) fn draft_body(draft: &Draft) -> &str {
    match draft {
        Draft::Comment { body, .. } | Draft::Reply { body, .. } => body,
    }
}

pub(super) fn thread_root(thread: &Thread) -> Option<u64> {
    if thread.rootless != Rootless::Rooted {
        return None;
    }
    thread
        .comments
        .iter()
        .filter(|comment| !comment.pending && !comment.is_reply)
        .find_map(|comment| comment.database_id)
}

impl Review {
    pub(super) fn reply_root(&self, thread: &Thread) -> Option<u64> {
        if thread.rootless == Rootless::Unknown {
            let root = *self.comments.known_reply_roots.get(&thread.id)?;
            return thread
                .comments
                .iter()
                .any(|comment| {
                    comment.database_id == Some(root) && !comment.is_reply && !comment.pending
                })
                .then_some(root);
        }
        thread_root(thread)
    }

    pub(in crate::review) fn writing_is_open(&self) -> bool {
        self.comments.writing.compose.is_some() || self.comments.writing.send.is_some()
    }

    pub(super) fn composer_draft_missing(&self) -> bool {
        self.comments
            .writing
            .compose
            .as_ref()
            .and_then(|composer| composer.edit.as_deref())
            .is_some_and(|id| !self.drafts().any(|draft| draft.id() == id))
    }

    pub(in crate::review) fn load_drafts(&mut self) {
        let writing = &mut self.comments.writing;
        if let Some(drafts) = &mut writing.drafts {
            drafts.check_writer_lock();
            if drafts.owns_lock() {
                writing.check_loaded_drafts = drafts.has_unconfirmed();
                writing.confirmation_read_queued |= has_overdue_confirmation(drafts);
                return;
            }
        }
        match Drafts::load(&self.session.dirs, &self.pr) {
            Ok(mut drafts) => {
                if let Some(previous) = &writing.drafts {
                    drafts.update_writer_from(previous);
                }
                writing.check_loaded_drafts = drafts.has_unconfirmed();
                writing.confirmation_read_queued |= has_overdue_confirmation(&drafts);
                writing.reconciled_dirty = false;
                writing.drafts = Some(drafts);
            }
            Err(error) => {
                super::warn_comments(&self.session, "comments.draft_error_detail", &error);
                writing.notice = Some(("comments.draft_error", None));
            }
        }
    }

    pub(super) fn drafts_writable(&self) -> bool {
        self.comments
            .writing
            .drafts
            .as_ref()
            .is_some_and(Drafts::writable)
    }

    pub(super) fn begin_drafts_write(&mut self, cx: &mut Context<Self>) -> bool {
        self.begin_drafts_write_or_retry(cx, |_, _| {})
    }

    pub(super) fn begin_drafts_write_or_retry(
        &mut self,
        cx: &mut Context<Self>,
        retry: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) -> bool {
        if self.draft_lock_retry_blocks_write(cx) {
            return false;
        }
        let writing = &mut self.comments.writing;
        let Some(drafts) = writing.drafts.as_mut() else {
            return false;
        };
        let was_read_only = !drafts.writable();
        let was_waiting = drafts.review_is_unconfirmed();
        let result = drafts.begin_write_now();
        if result.is_ok() && !drafts.owns_lock() {
            writing.hint = None;
            let mut drafts = drafts.clone();
            let generation = self.generation;
            let task = cx.background_executor().spawn(async move {
                let result = drafts.begin_write();
                (drafts, result)
            });
            writing.draft_lock_retry = Some(cx.spawn(async move |this, cx| {
                let (drafts, result) = task.await;
                let _ = this.update(cx, |this, cx| {
                    let writing = &mut this.comments.writing;
                    writing.draft_lock_retry = None;
                    if this.generation != generation {
                        let Some(current) = &mut writing.drafts else {
                            return;
                        };
                        if current.pr() != drafts.pr() || (result.is_ok() && !drafts.owns_lock()) {
                            this.write_changed(cx);
                            return;
                        }
                        let reloaded = result.is_ok() && !current.same_snapshot(&drafts);
                        if reloaded {
                            writing.drafts = Some(drafts);
                        } else {
                            current.update_writer_from(&drafts);
                        }
                        this.finish_drafts_write(
                            result.map(|was_reloaded| was_reloaded || reloaded),
                            was_read_only,
                            was_waiting,
                            cx,
                        );
                        return;
                    }
                    if matches!(result, Ok(true)) {
                        writing.drafts = Some(drafts);
                    } else if let Some(current) = &mut writing.drafts {
                        current.update_writer_from(&drafts);
                    }
                    if this.finish_drafts_write(result, was_read_only, was_waiting, cx) {
                        retry(this, cx);
                    }
                });
            }));
            self.write_changed(cx);
            return false;
        }
        self.finish_drafts_write(result, was_read_only, was_waiting, cx)
    }

    fn finish_drafts_write(
        &mut self,
        result: anyhow::Result<bool>,
        was_read_only: bool,
        was_waiting: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let writing = &mut self.comments.writing;
        let drafts = writing.drafts.as_ref().unwrap();
        let reloaded = match result {
            Ok(reloaded) => reloaded,
            Err(error) => {
                super::warn_comments(&self.session, "comments.draft_error_detail", &error);
                writing.notice = Some(("comments.draft_error", None));
                self.write_changed(cx);
                return false;
            }
        };
        if was_read_only && writing.notice == Some(("comments.draft_error", None)) {
            writing.notice = None;
        }
        if !drafts.owns_lock() {
            self.write_changed(cx);
            return false;
        }
        let restored = reloaded && was_waiting && !drafts.review_is_unconfirmed();
        if reloaded {
            writing.reconciled_dirty = false;
            writing.check_loaded_drafts = drafts.has_unconfirmed();
            writing.send_read_after = Some(self.comments.read_generation);
        }
        self.write_changed(cx);
        if reloaded && !self.reloading && self.pending_version.is_none() {
            self.read_comments_for_drafts(cx);
        }
        if restored {
            self.restore_reconciled_review(cx);
        }
        self.reconcile_drafts(cx);
        !self.comments.writing.reconciled_dirty
            || self.persist_drafts(self.comments.writing.drafts.clone().unwrap(), Ok(()), cx)
    }

    fn comment_read_started(&self) -> Option<SystemTime> {
        if self.comments.read_task.is_some()
            || self.comments.read_failed
            || self.comments.resolve_read_pending
            || !self.comments.resolving.is_empty()
        {
            return None;
        }
        self.comments
            .threads
            .as_ref()
            .filter(|threads| threads.complete && !threads.pending_review)?;
        // Installed reads record their start. Without a timestamp for this
        // generation, allow matching without aging unconfirmed drafts.
        Some(
            self.comments
                .writing
                .comment_read_started
                .filter(|(generation, _)| *generation == self.comments.read_generation)
                .map_or(SystemTime::UNIX_EPOCH, |(_, started)| started),
        )
    }

    pub(super) fn read_comments_for_drafts(&mut self, cx: &mut Context<Self>) {
        let started = SystemTime::now();
        let previous = self.comments.read_generation;
        self.read_comments(cx);
        if self.comments.read_generation != previous && self.comments.read_task.is_some() {
            self.comments.writing.comment_read_started =
                Some((self.comments.read_generation, started));
        }
    }

    pub(super) fn record_installed_comment_read(&mut self, started: SystemTime) {
        self.comments.writing.comment_read_started = Some((self.comments.read_generation, started));
    }

    pub(super) fn waiting_for_send_baseline(&self) -> bool {
        self.comments.writing.send_read_after.is_some()
    }

    fn refresh_send_baseline(&mut self, cx: &mut Context<Self>) {
        let Some(after) = self.comments.writing.send_read_after else {
            return;
        };
        let generation = self.comments.read_generation;
        let fresh_read = self
            .comments
            .writing
            .comment_read_started
            .is_some_and(|(read, _)| read == generation && read > after);
        if fresh_read {
            if self.comments.read_task.is_none() && !self.comments.read_failed {
                self.comments.writing.send_read_after = None;
                cx.notify();
            }
        } else if !self.reloading
            && self.pending_version.is_none()
            && self.comments.read_task.is_none()
            && !self.comments.resolve_read_pending
            && self.comments.resolving.is_empty()
        {
            self.read_comments_for_drafts(cx);
        }
    }

    pub(super) fn refresh_unconfirmed_drafts(&mut self, cx: &mut Context<Self>) {
        let started = self
            .comment_read_started()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if self
            .comments
            .writing
            .drafts
            .as_ref()
            .is_some_and(|drafts| drafts.needs_confirmation_read(started))
        {
            self.comments.writing.check_loaded_drafts = true;
            if self.comments.read_task.is_none() {
                self.read_comments_for_drafts(cx);
            } else if !self
                .comments
                .writing
                .comment_read_started
                .is_some_and(|(generation, _)| generation == self.comments.read_generation)
            {
                self.comments.writing.confirmation_read_queued = true;
            }
        }
    }

    fn schedule_confirmation_read(&mut self, cx: &mut Context<Self>) {
        let writing = &mut self.comments.writing;
        let after = *writing
            .confirmation_timer_after
            .get_or_insert_with(SystemTime::now);
        let deadline = writing
            .drafts
            .as_ref()
            .and_then(|drafts| drafts.next_confirmation_deadline(after));
        if writing
            .confirmation_timer
            .as_ref()
            .map(|(deadline, _)| *deadline)
            == deadline
        {
            return;
        }
        writing.confirmation_timer = deadline.map(|deadline| {
            let delay = deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            let timer = cx.background_executor().timer(delay);
            let task = cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |this, cx| {
                    let writing = &mut this.comments.writing;
                    writing.confirmation_timer = None;
                    writing.confirmation_timer_after = Some(deadline);
                    if writing.drafts.as_ref().is_some_and(Drafts::has_unconfirmed) {
                        writing.confirmation_read_queued = true;
                        writing.check_loaded_drafts = true;
                        this.reconcile_drafts(cx);
                    }
                    cx.notify();
                });
            });
            (deadline, task)
        });
    }

    fn reconcile_drafts(&mut self, cx: &mut Context<Self>) {
        if self.comments.writing.send_task.is_some()
            || self.comments.posted.busy()
            || self.waiting_for_send_baseline()
        {
            return;
        }
        if self.comments.writing.confirmation_read_queued
            && self.comments.read_task.is_none()
            && !self.comments.resolve_read_pending
            && self.comments.resolving.is_empty()
        {
            self.comments.writing.confirmation_read_queued = false;
            if self
                .comments
                .writing
                .drafts
                .as_ref()
                .is_some_and(Drafts::has_unconfirmed)
            {
                self.read_comments_for_drafts(cx);
            }
        }
        let Some(read_at) = self.comment_read_started() else {
            return;
        };
        let threads = self.comments.threads.as_ref().unwrap();
        self.comments.writing.check_loaded_drafts = false;
        self.comments.writing.last_confirmation_threads = Arc::downgrade(threads);
        if let Some(drafts) = self.comments.writing.drafts.as_mut()
            && (drafts.has_unconfirmed() || drafts.has_confirmation_to_revisit())
        {
            let was_waiting = drafts.review_is_unconfirmed();
            let observed = self
                .comments
                .refresh
                .raw_threads
                .as_ref()
                .unwrap_or(threads);
            if drafts.reconcile_at(observed, read_at) {
                self.comments.writing.reconciled_dirty = true;
                if was_waiting && !drafts.review_is_unconfirmed() {
                    self.restore_reconciled_review(cx);
                }
                self.write_changed(cx);
            }
        }
    }

    fn should_reconcile_drafts(&self) -> bool {
        let writing = &self.comments.writing;
        writing.check_loaded_drafts
            || (writing
                .drafts
                .as_ref()
                .is_some_and(Drafts::has_confirmation_to_revisit)
                && self.comments.threads.as_ref().is_some_and(|threads| {
                    threads.complete
                        && !writing
                            .last_confirmation_threads
                            .upgrade()
                            .is_some_and(|previous| Arc::ptr_eq(&previous, threads))
                }))
    }

    /// Forget the last reason; called when work that makes writing wait starts.
    pub(in crate::review) fn clear_hint(&mut self) {
        self.comments.writing.hint = None;
    }

    pub(super) fn clear_comment_action_hint(&mut self) -> bool {
        if matches!(
            self.comments.writing.hint,
            Some(
                "comments.refresh_deleted"
                    | "comments.thread_removed"
                    | "comments.delete_changed"
                    | "comments.edit_changed"
            )
        ) {
            self.clear_hint();
            return true;
        }
        false
    }

    /// A send, a reload or a version switch is running, so writing waits.
    pub(in crate::review) fn writes_wait(&self) -> bool {
        self.comments.writing.send_task.is_some()
            || self.comments.posted.busy()
            || self.comments.writing.draft_lock_retry.is_some()
            || self.reloading
            || self.pending_version.is_some()
    }

    pub(super) fn draft_lock_retry_blocks_write(&mut self, cx: &mut Context<Self>) -> bool {
        if self.comments.writing.draft_lock_retry.is_some() {
            self.transient_notice("comments.busy", cx);
            true
        } else {
            false
        }
    }

    /// Say why a key press or click did nothing, instead of ignoring it.
    pub(in crate::review) fn transient_notice(
        &mut self,
        key: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.comments.writing.hint = Some(key);
        self.write_changed(cx);
    }

    pub(super) fn write_changed(&mut self, cx: &mut Context<Self>) {
        self.invalidate_thread_controls();
        cx.notify();
    }

    pub(in crate::review) fn guard_write(
        &mut self,
        key: impl Into<String>,
        retry: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        self.guard_write_with(key, retry, WriteTransition::Navigate, cx)
    }

    pub(in crate::review) fn guard_posted_transition(
        &mut self,
        key: impl Into<String>,
        retry: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        self.guard_write_with(key, retry, WriteTransition::PostedChange, cx)
    }

    fn guard_write_with(
        &mut self,
        key: impl Into<String>,
        retry: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        transition: WriteTransition,
        cx: &mut Context<Self>,
    ) -> bool {
        let posted = self.posted_editor_id().is_some();
        if self.discard_waits(transition)
            || (self.comments.writing.send_task.is_some() && self.comments.writing.send.is_some())
        {
            self.transient_notice("comments.busy", cx);
            return false;
        }
        let key = key.into();
        let writing = &mut self.comments.writing;
        let dirty = writing
            .compose
            .as_ref()
            .is_some_and(|compose| compose.dirty(cx))
            || writing
                .send
                .as_ref()
                .is_some_and(|send| send.input.read(cx).text() != send.original);
        if dirty
            && (posted
                || !writing
                    .discard
                    .as_ref()
                    .is_some_and(|discard| discard.key == key))
        {
            writing.discard = Some(Discard {
                key,
                action: Box::new(retry),
                transition,
            });
            self.write_changed(cx);
            return false;
        }
        if writing.compose.take().is_some() || writing.send.is_some() {
            writing.send = None;
            writing.pending_focus = None;
            writing.discard = None;
            self.comments.posted.edit_error = None;
            self.clear_comment_action_hint();
            if transition != WriteTransition::CloseWindow {
                self.write_changed(cx);
            }
        }
        if transition == WriteTransition::CloseWindow {
            self.close_posted_delete();
            return true;
        }
        if !self.comments.posted.busy()
            && transition != WriteTransition::CancelInput
            && !(transition == WriteTransition::Navigate && self.retain_failed_delete())
        {
            self.cancel_posted_delete(cx);
        }
        true
    }

    pub(in crate::review) fn write_handles_keys(
        &self,
        key: &str,
        window: &Window,
        cx: &App,
    ) -> bool {
        let writing = &self.comments.writing;
        writing
            .compose
            .as_ref()
            .map(|compose| &compose.input)
            .or_else(|| writing.send.as_ref().map(|send| &send.input))
            .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
            || (matches!(key, "enter" | "space" | " ")
                && window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains(super::edit::ACTION_CONTEXT)))
    }

    pub(in crate::review) fn focus_write_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_posted_controls(window, cx);
        if let Some((input, initial)) = self.comments.writing.pending_focus.take() {
            if self.comments.writing.compose.is_some() {
                let view = if self.in_comment_section() {
                    self.section_diff_view().cloned()
                } else {
                    self.shown()
                };
                if let Some(view) = view {
                    let layout = view.blocks().borrow();
                    if let Some(slot) = layout
                        .slots
                        .iter()
                        .find(|slot| slot.id == "comment-composer".into())
                    {
                        let scroll = view.scroll(cx);
                        let state = scroll.0.borrow();
                        let visible_top = -f32::from(state.base_handle.offset().y) / ROW;
                        let visible_bottom =
                            visible_top + f32::from(state.base_handle.bounds().size.height) / ROW;
                        if slot.start as f32 >= visible_bottom || (slot.start as f32) < visible_top
                        {
                            drop(state);
                            scroll.scroll_to_item_strict(slot.start, gpui::ScrollStrategy::Top);
                        }
                    }
                }
            }
            let review = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                input.update(cx, |input, cx| input.set_text(initial, window, cx));
                window.focus(&input.read(cx).focus_handle(cx), cx);
                let _ = review.update(cx, |review, cx| {
                    if let Some(send) = &mut review.comments.writing.send
                        && send.input == input
                        && send.restoring_summary
                    {
                        send.restoring_summary = false;
                        cx.notify();
                    }
                });
            });
        }
    }

    pub(in crate::review) fn write_close(&mut self, cx: &mut Context<Self>) -> bool {
        self.guard_write_with("close-window", |_, _| {}, WriteTransition::CloseWindow, cx)
    }

    fn discard_waits(&self, transition: WriteTransition) -> bool {
        let posted = &self.comments.posted;
        match transition {
            WriteTransition::Navigate | WriteTransition::CancelInput => posted.sending_edit(),
            WriteTransition::PostedChange => posted.busy(),
            WriteTransition::CloseWindow => posted.sending(),
        }
    }

    pub(super) fn discard_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(discard) = &self.comments.writing.discard else {
            return;
        };
        if self.discard_waits(discard.transition) {
            self.transient_notice("comments.busy", cx);
            return;
        }
        let discard = self.comments.writing.discard.take().unwrap();
        self.comments.writing.compose = None;
        self.comments.writing.send = None;
        self.comments.writing.pending_focus = None;
        self.comments.posted.edit_error = None;
        self.clear_comment_action_hint();
        if discard.transition == WriteTransition::CloseWindow {
            self.close_posted_delete();
            window.remove_window();
        } else {
            self.write_changed(cx);
            (discard.action)(self, cx);
        }
    }

    pub(in crate::review) fn discard_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let discard = self.comments.writing.discard.as_ref()?;
        let posted = self.posted_editor_id().is_some();
        Some(
            panel(cx)
                .id("discard-panel")
                .debug_selector(|| "discard-panel".into())
                .child(t(if posted {
                    "comments.discard_changes"
                } else {
                    "comments.discard_question"
                }))
                .child(
                    div()
                        .flex()
                        .gap(px(space::S2))
                        .child(
                            Button::new("discard", t("comments.discard"))
                                .size(Size::Sm)
                                .disabled(self.discard_waits(discard.transition))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.discard_changes(window, cx)
                                })),
                        )
                        .child(
                            Button::new(
                                "keep-writing",
                                t(if posted {
                                    "comments.keep_editing"
                                } else {
                                    "comments.cancel"
                                }),
                            )
                            .size(Size::Sm)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.keep_writing(window, cx)),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(in crate::review) fn keep_writing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let writing = &mut self.comments.writing;
        writing.discard = None;
        if let Some(input) = writing
            .compose
            .as_ref()
            .map(|compose| &compose.input)
            .or_else(|| writing.send.as_ref().map(|send| &send.input))
        {
            window.focus(&input.read(cx).focus_handle(cx), cx);
        }
        self.write_changed(cx);
    }

    pub(super) fn cancel_compose(&mut self, cx: &mut Context<Self>) {
        if self.comments.posted.sending_edit() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        if self.posted_editor_id().is_some() && self.comments.writing.discard.take().is_some() {
            self.comments.posted.focus_editor = true;
            self.write_changed(cx);
            return;
        }
        if self.cancel_discard("cancel-compose", cx) {
            return;
        }
        self.guard_cancel_input("cancel-compose", cx);
    }

    pub(super) fn guard_cancel_input(&mut self, key: &'static str, cx: &mut Context<Self>) {
        self.guard_write_with(key, |_, _| {}, WriteTransition::CancelInput, cx);
    }

    pub(super) fn cancel_discard(&mut self, repeated: &str, cx: &mut Context<Self>) -> bool {
        let writing = &mut self.comments.writing;
        if writing
            .discard
            .as_ref()
            .is_some_and(|discard| discard.key != repeated)
        {
            writing.discard = None;
            cx.notify();
            return true;
        }
        false
    }

    pub(in crate::review) fn escape_writing(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.posted_editor_has_focus(window) {
            self.cancel_compose(cx);
            return true;
        }
        if self.cancel_visible_posted_delete(window, cx) {
            return true;
        }
        if self.comments.writing.compose.is_some() {
            self.cancel_compose(cx);
        } else if self.comments.writing.send.is_some() {
            self.cancel_send(cx);
        } else if self.clear_comment_action_hint() {
            cx.notify();
        } else {
            return false;
        }
        true
    }

    pub(super) fn open_posted_composer(&mut self, id: u64, body: String, cx: &mut Context<Self>) {
        self.install_composer(Destination::Posted(id), None, body, cx);
    }

    fn open_composer(
        &mut self,
        destination: Destination,
        edit: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if self.draft_lock_retry_blocks_write(cx) || !self.drafts_writable() {
            return;
        }
        if self.writes_wait() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        let key = match (&destination, &edit) {
            (_, Some((id, _))) => format!("edit-{id}"),
            (Destination::Line { anchor, .. }, None) => format!("line-{anchor:?}"),
            (Destination::Reply { thread, .. }, None) => format!("reply-{thread}"),
            (Destination::Posted(_), None) => {
                unreachable!("posted comments use open_posted_composer")
            }
        };
        let retry_destination = destination.clone();
        let retry_edit = edit.clone();
        if !self.guard_posted_transition(
            key,
            move |this, cx| {
                this.open_composer(retry_destination, retry_edit, cx);
            },
            cx,
        ) {
            return;
        }
        let retry_destination = destination.clone();
        let retry_edit = edit.clone();
        if !self.begin_drafts_write_or_retry(cx, move |this, cx| {
            this.open_composer(retry_destination, retry_edit, cx);
        }) {
            return;
        }
        let (edit, original) = edit.map_or((None, String::new()), |(id, body)| (Some(id), body));
        self.install_composer(destination, edit, original, cx);
    }

    fn install_composer(
        &mut self,
        destination: Destination,
        edit: Option<String>,
        original: String,
        cx: &mut Context<Self>,
    ) {
        self.clear_comment_action_hint();
        let input = cx.new(|cx| {
            Textarea::new(t("comments.comment"), cx)
                .min_lines(2)
                .max_lines(7)
        });
        let events = cx.subscribe(&input, |this, _, event, cx| match event {
            TextareaEvent::Changed => {
                this.comments.writing.discard = None;
                this.write_changed(cx);
            }
            TextareaEvent::Submit => this.save_composer(cx),
            TextareaEvent::Cancel => this.cancel_compose(cx),
        });
        self.comments.writing.pending_focus = Some((input.clone(), original.clone()));
        self.comments.writing.compose = Some(Composer {
            destination,
            edit,
            original,
            input,
            _events: events,
        });
        self.write_changed(cx);
    }

    pub(super) fn save_composer(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.posted_editor_id() {
            self.save_posted_comment(id, cx);
            return;
        }
        if self.writes_wait() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        if !self.drafts_writable() {
            self.transient_notice("comments.drafts_locked", cx);
            return;
        }
        let writing = &self.comments.writing;
        let (Some(compose), Some(mut drafts)) = (&writing.compose, writing.drafts.clone()) else {
            return;
        };
        if compose.edit.is_none()
            && let Some(reason) = self.unavailable_reply_destination(compose)
            && reason.is_missing()
        {
            self.transient_notice(reason.message(), cx);
            return;
        }
        let body = compose.input.read(cx).text();
        if body.trim().is_empty() || writing.discard.is_some() {
            return;
        }
        let result = if let Some(id) = &compose.edit {
            if drafts.unconfirmed(id).is_some() {
                self.transient_notice("comments.checking_sent", cx);
                return;
            }
            if !drafts.edit(id, body) {
                self.transient_notice("comments.draft_missing", cx);
                return;
            }
            Ok(())
        } else {
            match &compose.destination {
                Destination::Line { commit, anchor } => {
                    Draft::comment(commit.clone(), anchor.clone(), body.to_owned())
                }
                Destination::Reply { root, .. } => Draft::reply(*root, body.to_owned()),
                Destination::Posted(_) => unreachable!("posted comments are saved above"),
            }
            .and_then(|draft| drafts.add(draft))
        };
        if self.persist_drafts(drafts, result, cx) {
            self.comments.writing.compose = None;
            self.comments.writing.pending_focus = None;
            self.clear_comment_action_hint();
        }
    }

    pub(super) fn delete_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.draft_lock_retry_blocks_write(cx) || !self.drafts_writable() {
            return;
        }
        let writing = &self.comments.writing;
        if self.writes_wait() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        if writing
            .compose
            .as_ref()
            .is_some_and(|compose| compose.edit.as_deref() == Some(id))
        {
            return;
        }
        let retry_id = id.to_owned();
        if self.begin_drafts_write_or_retry(cx, move |this, cx| this.delete_draft(&retry_id, cx))
            && let Some(mut drafts) = self.comments.writing.drafts.clone()
            && drafts.remove(id)
        {
            self.persist_drafts(drafts, Ok(()), cx);
        }
    }

    pub(super) fn persist_drafts(
        &mut self,
        mut drafts: Drafts,
        change: anyhow::Result<()>,
        cx: &mut Context<Self>,
    ) -> bool {
        let saved = match change.and_then(|()| drafts.save()) {
            Ok(()) => {
                self.comments.writing.drafts = Some(drafts);
                self.comments.writing.reconciled_dirty = false;
                self.comments.writing.unconfirmed_save_failed = false;
                if matches!(
                    self.comments.writing.notice,
                    Some(("comments.draft_error", _))
                ) {
                    self.comments.writing.notice = None;
                }
                true
            }
            Err(error) => {
                if let Some(current) = &mut self.comments.writing.drafts {
                    current.update_writer_from(&drafts);
                }
                if error.is::<DraftsLocked>() {
                    if self.comments.writing.notice == Some(("comments.draft_error", None)) {
                        self.comments.writing.notice = None;
                    }
                } else {
                    super::warn_comments(&self.session, "comments.draft_error_detail", &error);
                    self.comments.writing.notice = Some(("comments.draft_error", None));
                }
                false
            }
        };
        self.write_changed(cx);
        saved
    }

    pub(super) fn gone(&self, sha: &str) -> bool {
        self.timeline_entries().is_some_and(|entries| {
            entries.iter().any(|entry| {
                matches!(entry, TimelineEntry::Commit(commit)
                if commit.sha == sha && commit.state == CommitState::Gone)
            })
        })
    }

    pub(in crate::review) fn sync_comment_gutter(&mut self, cx: &mut Context<Self>) {
        // Comment reads notify the review when they finish. Also check once
        // after mounting in case the first response arrived before rendering.
        if !self.comments.writing.draft_reconcile_observer_registered {
            self.comments.writing.draft_reconcile_observer_registered = true;
            cx.observe_self(|this, cx| {
                this.refresh_send_baseline(cx);
                if this.should_reconcile_drafts() {
                    this.reconcile_drafts(cx);
                }
                this.schedule_confirmation_read(cx);
            })
            .detach();
            let review = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = review.update(cx, |this, cx| {
                    this.refresh_send_baseline(cx);
                    if this.should_reconcile_drafts() {
                        this.reconcile_drafts(cx);
                    }
                    this.schedule_confirmation_read(cx);
                });
            });
        }
        let review = cx.entity_id();
        let writable = self.drafts_writable();
        // Both the block's measurement and the panel render use this window state.
        if reply_drafts_enabled(review, cx) != writable {
            let windows = &mut cx.default_global::<ReadOnlyDraftWindows>().0;
            if writable {
                windows.remove(&review);
            } else {
                windows.insert(review);
                if !self.comments.writing.read_only_release_registered {
                    self.comments.writing.read_only_release_registered = true;
                    cx.on_release(move |_, cx| {
                        cx.global_mut::<ReadOnlyDraftWindows>().0.remove(&review);
                    })
                    .detach();
                }
            }
            *self.comments.panel_heights.get_mut() = Default::default();
            self.comments.block_revision += 1;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        let Some(TabId::Pr(file)) = ready.active_tab() else {
            return;
        };
        let Some(FileState::Shown {
            view,
            normal: Some(normal),
            ..
        }) = ready.files.get(&file)
        else {
            return;
        };
        let shown = view.diff(cx);
        let compared = self.comment_comparison_hunk(file);
        let raw = &ready.opened.files[file].raw;
        let renamed = raw.has_old() && raw.old_path != raw.path();
        let enabled = writable
            && !self.gone(ready.opened.shown_head())
            && std::str::from_utf8(raw.path()).is_ok_and(|path| {
                (0..shown.hunks.len()).any(|hunk| {
                    range::gutter_rows(&normal.diff, shown, hunk, compared == Some(hunk))
                        .is_some_and(|rows| {
                            range::selection(path, &normal.diff, &rows, renamed, false).is_some()
                        })
                })
            });
        if view.blocks().borrow().comment_gutter == Some(enabled) {
            return;
        }
        view.blocks().borrow_mut().comment_gutter = Some(enabled);
        let label = if enabled { t("comments.comment") } else { "" };
        match view {
            DiffView::Unified(view, ..) => {
                view.update(cx, |view, cx| view.set_comment_label(label, cx))
            }
            DiffView::Split(view, ..) => {
                view.update(cx, |view, cx| view.set_comment_label(label, cx))
            }
        }
    }

    pub(in crate::review) fn start_line_comment(
        &mut self,
        gutter: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.draft_lock_retry_blocks_write(cx) || !self.drafts_writable() {
            return;
        }
        let destination = if self.in_comment_section() {
            self.section_line_destination(cx)
        } else {
            self.line_destination(gutter, cx)
        };
        if let Some((commit, anchor)) = destination {
            self.open_composer(Destination::Line { commit, anchor }, None, cx);
        } else {
            self.note = Some(BannerSpec::note(t("comments.cant_comment")));
            cx.notify();
        }
    }

    fn line_destination(&self, gutter: Option<usize>, cx: &App) -> Option<(String, CommentAnchor)> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let Some(TabId::Pr(file)) = ready.active_tab() else {
            return None;
        };
        if self.in_comment_section() {
            return None;
        }
        let FileState::Shown {
            view,
            normal: Some(normal),
            ..
        } = ready.files.get(&file)?
        else {
            return None;
        };
        let shown = view.diff(cx);
        let commit = ready.opened.shown_head();
        let raw = &ready.opened.files.get(file)?.raw;
        let path = std::str::from_utf8(raw.path()).ok()?;
        let renamed = raw.has_old() && raw.old_path != raw.path();
        let comparison = self.comment_comparison_hunk(file);
        if let Some(hunk) = gutter {
            range::gutter_rows(&normal.diff, shown, hunk, comparison == Some(hunk))?;
        }
        let mut selected = Vec::new();
        let caret = self.cursors.get(&TabId::Pr(file)).and_then(|cursor| {
            shown.row_of_new(u32::try_from(cursor.position.line).ok()?.checked_add(1)?)
        });
        let mut push = |row: usize, side: Option<Side>| -> Option<()> {
            let row = shown.rows.get(row)?;
            let side = side.unwrap_or(if row.new.is_some() {
                Side::Right
            } else {
                Side::Left
            });
            selected.push(SelectedRow { row, side });
            Some(())
        };
        let mut add_selection = |lines: std::ops::RangeInclusive<usize>,
                                 to_row: &dyn Fn(usize) -> Option<usize>,
                                 side|
         -> Option<()> {
            let fits = gutter.is_none_or(|hunk| {
                shown.hunks.get(hunk).is_some_and(|hunk| {
                    lines.clone().any(|line| {
                        to_row(line)
                            .and_then(|row| shown.rows.get(row))
                            .is_some_and(|row| {
                                row.new
                                    .is_some_and(|line| range::contains(hunk, Side::Right, line))
                                    || row
                                        .old
                                        .is_some_and(|line| range::contains(hunk, Side::Left, line))
                            })
                    })
                })
            });
            if fits {
                for line in lines {
                    if let Some(row) = to_row(line) {
                        push(row, side)?;
                    }
                }
            }
            Some(())
        };
        let mut from_selection = false;
        // The diff paints the caret as a one-character selection.
        let caret_is_selection = self.caret_is_selection(cx);
        match view {
            DiffView::Unified(diff, ..) => {
                if let Some(selection) = diff
                    .read(cx)
                    .selection()
                    .filter(|s| !caret_is_selection && !s.is_empty())
                {
                    let (start, end) = selection.ordered();
                    add_selection(start.line..=end.line, &Some, None)?;
                    from_selection = true;
                }
            }
            DiffView::Split(diff, ..) => {
                let split = diff.read(cx);
                if let Some((side, selection)) = split
                    .selection()
                    .filter(|(_, s)| !caret_is_selection && !s.is_empty())
                {
                    let (start, end) = selection.ordered();
                    add_selection(
                        view.paired_row(start.line, cx)?..=view.paired_row(end.line, cx)?,
                        &|line| split.rows().get(line)?.row(side),
                        Some(if side == lievre_gpui::ui::split::Side::Left {
                            Side::Left
                        } else {
                            Side::Right
                        }),
                    )?;
                    from_selection = true;
                }
            }
        }
        if selected.is_empty() {
            let caret = caret.filter(|row| {
                !from_selection
                    && gutter.is_none_or(|hunk| {
                        shown.hunks.get(hunk).is_some_and(|hunk| {
                            shown.rows[*row]
                                .new
                                .is_some_and(|line| range::contains(hunk, Side::Right, line))
                        })
                    })
            });
            let base_hunk = caret
                .and_then(|row| shown.rows.get(row)?.new)
                .and_then(|line| {
                    normal
                        .diff
                        .hunks
                        .iter()
                        .position(|hunk| range::contains(hunk, Side::Right, line))
                });
            let deletion = base_hunk.filter(|&hunk| {
                normal.diff.rows[normal.diff.hunks[hunk].rows.clone()]
                    .iter()
                    .all(|row| row.kind != lievre_gpui::core::diff::Kind::Add)
            });
            if let Some(row) = caret.filter(|_| base_hunk.is_some() && deletion.is_none()) {
                selected.push(SelectedRow {
                    row: shown.rows.get(row)?,
                    side: Side::Right,
                });
            } else {
                let hunk = gutter
                    .or(deletion)
                    .or_else(|| self.comment_current_hunk(ready, file, cx))?;
                selected = range::gutter_rows(&normal.diff, shown, hunk, comparison == Some(hunk))?;
            }
        }
        let anchor = range::selection(path, &normal.diff, &selected, renamed, self.gone(commit))?;
        Some((commit.to_owned(), anchor))
    }

    pub(super) fn start_reply(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.draft_lock_retry_blocks_write(cx) {
            return;
        }
        if let Some(root) = self
            .threads()
            .iter()
            .find(|thread| thread.id == id && thread.can_reply && !thread.root_pending())
            .and_then(|thread| self.reply_root(thread))
        {
            self.open_composer(
                Destination::Reply {
                    root,
                    thread: id.to_owned(),
                },
                None,
                cx,
            );
        }
    }

    pub(super) fn edit_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.draft_lock_retry_blocks_write(cx) || !self.drafts_writable() {
            return;
        }
        if self.writes_wait() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        let retry_id = id.to_owned();
        if !self.begin_drafts_write_or_retry(cx, move |this, cx| this.edit_draft(&retry_id, cx)) {
            return;
        }
        if self
            .comments
            .writing
            .drafts
            .as_ref()
            .unwrap()
            .unconfirmed(id)
            .is_some()
        {
            self.transient_notice("comments.checking_sent", cx);
            return;
        }
        let Some(draft) = self.drafts().find(|draft| draft.id() == id) else {
            return;
        };
        let destination = match draft {
            Draft::Comment { commit, anchor, .. } if !self.gone(commit) => Destination::Line {
                commit: commit.clone(),
                anchor: anchor.clone(),
            },
            Draft::Reply { reply_to, .. } => {
                let Some(thread) = self
                    .threads()
                    .iter()
                    .find(|thread| self.reply_root(thread) == Some(*reply_to))
                else {
                    return;
                };
                Destination::Reply {
                    root: *reply_to,
                    thread: thread.id.clone(),
                }
            }
            _ => return,
        };
        let edit = (id.to_owned(), draft_body(draft).to_owned());
        self.open_composer(destination, Some(edit), cx);
    }

    pub(super) fn drafts(&self) -> impl Iterator<Item = &Draft> {
        self.comments.writing.drafts.iter().flat_map(Drafts::iter)
    }

    fn inline_drafts(&self) -> impl Iterator<Item = &Draft> {
        let editing = self
            .comments
            .writing
            .compose
            .as_ref()
            .and_then(|compose| compose.edit.as_deref());
        self.drafts()
            .filter(move |draft| Some(draft.id()) != editing)
    }

    pub(super) fn draft_element(
        &self,
        draft: &Draft,
        editable: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id: SharedString = draft.id().to_owned().into();
        let edit_id = id.clone();
        let delete_id = id.clone();
        let busy = self.writes_wait() || !self.drafts_writable();
        let unconfirmed = self
            .comments
            .writing
            .drafts
            .as_ref()
            .is_some_and(|drafts| drafts.unconfirmed(draft.id()).is_some());
        let gone = matches!(draft, Draft::Comment { commit, .. } if self.gone(commit));
        panel(cx)
            .id(id)
            .debug_selector(|| "draft-panel".into())
            .child(Badge::new(t(if gone {
                "comments.gone"
            } else {
                "comments.draft"
            })))
            .child(
                div()
                    .id("draft-body")
                    .max_h(px(192.0))
                    .overflow_y_scroll()
                    .child(lievre_gpui::ui::markdown::MarkdownText::new(draft_body(
                        draft,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .gap(px(space::S2))
                    .children((editable && !gone && !unconfirmed).then(|| {
                        Button::new("edit-draft", t("comments.edit"))
                            .size(Size::Sm)
                            .disabled(busy)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.edit_draft(&edit_id, cx)),
                            )
                    }))
                    .child(
                        Button::new("delete-draft", t("comments.delete"))
                            .size(Size::Sm)
                            .disabled(busy)
                            .on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.delete_draft(&delete_id, cx)
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn unavailable_reply_destination(&self, compose: &Composer) -> Option<ReplyDestinationIssue> {
        let Destination::Reply { thread, root } = &compose.destination else {
            return None;
        };
        match self.threads().iter().find(|entry| entry.id == *thread) {
            None => Some(ReplyDestinationIssue::ThreadRemoved),
            Some(entry)
                if entry.rootless == Rootless::Rooted && thread_root(entry) != Some(*root) =>
            {
                Some(ReplyDestinationIssue::CommentDeleted)
            }
            Some(entry)
                if entry.rootless == Rootless::Rootless
                    && !entry.truncated
                    && self
                        .comments
                        .threads
                        .as_ref()
                        .is_some_and(|threads| threads.complete) =>
            {
                Some(ReplyDestinationIssue::CommentDeleted)
            }
            Some(entry)
                if entry.rootless == Rootless::Unknown && self.reply_root(entry) != Some(*root) =>
            {
                Some(ReplyDestinationIssue::Unconfirmed)
            }
            _ => None,
        }
    }

    pub(super) fn composing_reply_to(&self, thread: &Thread) -> bool {
        self.comments
            .writing
            .compose
            .as_ref()
            .is_some_and(|compose| {
                matches!(&compose.destination, Destination::Reply { thread: id, root }
                if *id == thread.id && self.reply_root(thread) == Some(*root))
            })
    }

    fn composer_element(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.posted_editor_id().is_some() {
            return None;
        }
        let compose = self.comments.writing.compose.as_ref()?;
        let unavailable = self.unavailable_reply_destination(compose);
        Some(
            panel(cx)
                .id("comment-composer")
                .debug_selector(|| "comment-composer".into())
                .children(unavailable.map(|reason| {
                    div()
                        .debug_selector(|| "reply-destination-issue".into())
                        .text_color(hsla(cx.palette().warning))
                        .child(t(reason.message()))
                }))
                .child(compose.input.clone())
                .child(
                    div()
                        .flex()
                        .gap(px(space::S2))
                        .child(
                            Button::new("add-draft", t("comments.add_draft"))
                                .size(Size::Sm)
                                .disabled(
                                    self.writes_wait()
                                        || (unavailable
                                            .is_some_and(ReplyDestinationIssue::is_missing)
                                            && compose.edit.is_none())
                                        || !self.drafts_writable()
                                        || compose.input.read(cx).text().trim().is_empty(),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.save_composer(cx))),
                        )
                        .child(
                            Button::new("cancel-compose", t("comments.cancel"))
                                .size(Size::Sm)
                                .disabled(self.comments.posted.sending_edit())
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_compose(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn writing_block(
        &self,
        id: SharedString,
        position: (usize, BlockSide),
        width: Pixels,
        render: impl Fn(&Review, &Context<Self>) -> Option<AnyElement> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Block> {
        let contents = render(self, cx)?;
        let measured = div()
            .w(width)
            .child(contents)
            .into_any_element()
            .layout_as_root(
                size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
                window,
                cx,
            )
            .height;
        let review = cx.weak_entity();
        let (after, side) = position;
        Some(Block {
            id: id.into(),
            after,
            side,
            height: (f32::from(measured) / ROW).ceil() * ROW,
            render: Rc::new(move |_, cx| {
                review
                    .update(cx, |this, cx| render(this, cx))
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| div().into_any_element())
            }),
        })
    }

    pub(super) fn writing_blocks(
        &self,
        file: usize,
        view: &DiffView,
        blocks: &mut Vec<Block>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let width = view
            .blocks()
            .borrow()
            .width
            .unwrap_or_else(|| super::section::estimated_panel_width(cx));
        let path = ready.opened.files[file].raw.path();
        let sha = ready.opened.shown_head();
        let line = |anchor: &CommentAnchor, cx: &App| {
            if anchor.path.as_bytes() != path {
                return None;
            }
            let row = match anchor.side {
                Side::Left => view.diff(cx).row_of_old(anchor.end),
                Side::Right => view.diff(cx).row_of_new(anchor.end),
            }?;
            Some((row, block_side(view, anchor.side)))
        };
        let replies: Vec<_> = self
            .threads()
            .iter()
            .filter_map(|thread| {
                let root = self.reply_root(thread)?;
                let id: gpui::ElementId = SharedString::from(thread.id.clone()).into();
                let block = blocks.iter().find(|block| block.id == id)?;
                Some((root, block.after, block.side))
            })
            .collect();
        let reply = |root| {
            replies
                .iter()
                .find(|(id, _, _)| *id == root)
                .map(|&(_, row, side)| (row, side))
        };
        for draft in self.inline_drafts() {
            let point = match draft {
                Draft::Comment { commit, anchor, .. } if commit == sha => line(anchor, cx),
                Draft::Reply { reply_to, .. } => reply(*reply_to),
                _ => None,
            };
            if let Some(point) = point {
                let id = draft.id().to_owned();
                blocks.extend(self.writing_block(
                    id.clone().into(),
                    point,
                    width,
                    move |this, cx| {
                        this.drafts()
                            .find(|draft| draft.id() == id)
                            .map(|draft| this.draft_element(draft, true, cx))
                    },
                    window,
                    cx,
                ));
            }
        }
        if let Some(compose) = &self.comments.writing.compose {
            let point = match &compose.destination {
                Destination::Line { commit, anchor } if commit == sha => line(anchor, cx),
                Destination::Reply { root, .. } => reply(*root),
                _ => None,
            };
            if let Some(point) = point {
                blocks.extend(self.writing_block(
                    "comment-composer".into(),
                    point,
                    width,
                    Self::composer_element,
                    window,
                    cx,
                ));
            }
        }
    }

    pub(super) fn section_writing_blocks(
        &self,
        target: (&Thread, &[u8]),
        view: &DiffView,
        blocks: &mut Vec<Block>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (thread, path) = target;
        let State::Ready(ready) = &self.state else {
            return;
        };
        let shown = ready.opened.shown_head();
        let reply_point = self
            .reply_root(thread)
            .zip(blocks.first())
            .map(|(root, block)| (root, (block.after, block.side)));
        let reply = |root| {
            reply_point
                .filter(|(id, _)| *id == root)
                .map(|(_, point)| point)
        };
        let line = |commit: &str, anchor: &CommentAnchor, cx: &App| {
            (commit == shown && anchor.side == Side::Right && anchor.path.as_bytes() == path)
                .then(|| {
                    view.diff(cx)
                        .row_of_new(anchor.end)
                        .map(|row| (row, BlockSide::Right))
                })
                .flatten()
        };
        let width = view
            .blocks()
            .borrow()
            .width
            .unwrap_or_else(|| super::section::estimated_panel_width(cx));
        for draft in self.inline_drafts() {
            let point = match draft {
                Draft::Comment { commit, anchor, .. } => line(commit, anchor, cx),
                Draft::Reply { reply_to, .. } => reply(*reply_to),
            };
            if let Some(point) = point {
                let id = draft.id().to_owned();
                blocks.extend(self.writing_block(
                    id.clone().into(),
                    point,
                    width,
                    move |this, cx| {
                        this.drafts()
                            .find(|draft| draft.id() == id)
                            .map(|draft| this.draft_element(draft, true, cx))
                    },
                    window,
                    cx,
                ));
            }
        }
        if let Some(compose) = &self.comments.writing.compose
            && let Some(point) = match &compose.destination {
                Destination::Line { commit, anchor } => line(commit, anchor, cx),
                Destination::Reply { root, .. } => reply(*root),
                Destination::Posted(_) => None,
            }
        {
            blocks.extend(self.writing_block(
                "comment-composer".into(),
                point,
                width,
                Self::composer_element,
                window,
                cx,
            ));
        }
    }

    pub(super) fn fallback_thread_drafts(
        &self,
        thread: &Thread,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(root) = self.reply_root(thread) else {
            return Vec::new();
        };
        self.inline_drafts()
            .filter(|draft| matches!(draft, Draft::Reply { reply_to, .. } if *reply_to == root))
            .map(|draft| self.draft_element(draft, true, cx))
            .collect()
    }

    pub(in crate::review) fn fallback_composer(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let composer = self.unplaced_composer(cx)?;
        Some(
            div()
                .id("fixed-comment-composer")
                .debug_selector(|| "fixed-comment-composer".into())
                .flex_none()
                .child(composer)
                .into_any_element(),
        )
    }

    fn unplaced_composer(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let compose = self.comments.writing.compose.as_ref()?;
        if self.posted_editor_id().is_some() {
            return self.deleted_posted_editor(cx);
        }
        if self.unavailable_reply_destination(compose).is_some() {
            return self.composer_element(cx);
        }
        let view = if self.in_comment_section() {
            self.section_diff_view().cloned()
        } else {
            self.shown()
        };
        let installed = view.is_some_and(|view| {
            view.blocks()
                .borrow()
                .slots
                .iter()
                .any(|slot| slot.id == "comment-composer".into())
        });
        (!installed).then(|| self.composer_element(cx)).flatten()
    }

    pub(super) fn draft_list_entry(&self, draft: &Draft, cx: &Context<Self>) -> AnyElement {
        let p = cx.palette();
        div()
            .flex()
            .items_center()
            .gap(px(space::S2))
            .min_w_0()
            .child(Badge::new(t("comments.draft")))
            .child(
                div().truncate().text_color(hsla(p.muted)).child(
                    draft_body(draft)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                ),
            )
            .into_any_element()
    }

    pub(in crate::review) fn draft_count(&self) -> String {
        t_args("comments.draft_count", &[("count", &self.drafts().count())])
    }

    #[cfg(feature = "capture")]
    pub(crate) fn capture_compose(&mut self, hunk: usize, cx: &mut Context<Self>) -> bool {
        self.back_from_comment(cx);
        self.start_line_comment(Some(hunk), cx);
        if let Some(view) = self.shown() {
            view.scroll(cx)
                .scroll_to_item_strict(view.hunk_display_row(hunk, cx), gpui::ScrollStrategy::Top);
        }
        self.comments.writing.compose.is_some()
    }

    #[cfg(feature = "capture")]
    pub(crate) fn capture_cancel_compose(&mut self, cx: &mut Context<Self>) {
        self.cancel_compose(cx);
    }
}

fn has_overdue_confirmation(drafts: &Drafts) -> bool {
    drafts.has_overdue_confirmation(SystemTime::now())
}
