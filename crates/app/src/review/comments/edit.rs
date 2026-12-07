use std::collections::HashSet;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, StatefulInteractiveElement, Styled, Task, WeakEntity, Window, div,
    px,
};
use hunk_review_core::comments::{
    Comment, GhSink, ReviewSink, Rootless, SendError, Thread, Threads,
};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::pr::PrRef;
use hunk_review_core::proc::redact;
use lievre_gpui::tokens::{space, text};
use lievre_gpui::ui::button::{Button, Size, Variant};
use lievre_gpui::ui::textarea::Textarea;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::write::Destination;
use super::{DiffView, Review, State, TabId};

pub(super) const ACTION_CONTEXT: &str = "PostedCommentAction";
const EDITOR_CONTEXT: &str = "PostedCommentEditor";

#[derive(Default)]
pub(super) struct PostedComments {
    task: Option<(bool, Task<()>)>,
    verification: Option<(bool, Task<()>)>,
    confirmed_missing: HashSet<u64>,
    delete: Option<DeleteConfirmation>,
    focus_delete: bool,
    delete_failure_notice: Option<PostedFailure>,
    delete_panel_focus: Option<(String, FocusHandle)>,
    restore_delete_focus: bool,
    pub(super) focus_editor: bool,
    pub(super) edit_error: Option<PostedFailure>,
}

impl PostedComments {
    pub(super) fn sending(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn verifying(&self) -> bool {
        self.verification.is_some()
    }

    pub(super) fn busy(&self) -> bool {
        self.sending() || self.verifying()
    }

    pub(super) fn sending_edit(&self) -> bool {
        self.task.as_ref().is_some_and(|(editing, _)| *editing)
            || self
                .verification
                .as_ref()
                .is_some_and(|(editing, _)| *editing)
    }
}

#[derive(Clone)]
struct DeleteConfirmation {
    id: u64,
    thread: String,
    question: String,
    cancel: FocusHandle,
    window: AnyWindowHandle,
    tab: Option<TabId>,
    error: Option<PostedFailure>,
}

#[derive(Clone)]
pub(super) enum Mutation {
    Edit { id: u64, body: String },
    Delete { id: u64 },
}

impl Mutation {
    fn id(&self) -> u64 {
        match self {
            Self::Edit { id, .. } | Self::Delete { id, .. } => *id,
        }
    }

    fn verify_after(&self, error: &SendError) -> bool {
        match error {
            SendError::Rejected { status, .. } => {
                *status == 404 && matches!(self, Self::Delete { .. })
            }
            SendError::Unknown { .. } => true,
            SendError::Other(_) => false,
        }
    }

    fn send(&self, sink: &dyn ReviewSink, pr: &PrRef) -> Result<(), SendError> {
        match self {
            Self::Edit { id, body } => sink.edit(pr, *id, body),
            Self::Delete { id, .. } => sink.delete(pr, *id),
        }
    }
}

#[derive(Clone)]
struct Verification {
    mutation: Mutation,
    reason: String,
}

#[derive(Clone)]
pub(super) struct PostedFailure {
    detail: String,
    verification: Option<Verification>,
    confirmed_present: bool,
}

impl PostedFailure {
    fn title(&self, editing: bool) -> &'static str {
        match (editing, self.verification.is_some()) {
            (true, false) => "comments.edit_failed",
            (true, true) => "comments.edit_unconfirmed",
            (false, false) => "comments.delete_failed",
            (false, true) => "comments.delete_unconfirmed",
        }
    }
}

pub(super) fn posted_comment(threads: &[Thread], id: u64) -> Option<(&Thread, &Comment)> {
    threads.iter().find_map(|thread| {
        thread
            .comments
            .iter()
            .find(|comment| comment.database_id == Some(id))
            .map(|comment| (thread, comment))
    })
}

pub(super) fn same_body(a: &str, b: &str) -> bool {
    a == b || a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

fn delete_question(author: Option<&str>, viewer: &str) -> String {
    match author.filter(|author| !author.eq_ignore_ascii_case("ghost")) {
        Some(author) if author.eq_ignore_ascii_case(viewer) => t("comments.delete_question").into(),
        Some(author) => t_args("comments.delete_other_question", &[("login", &author)]),
        None => t("comments.delete_unknown_question").into(),
    }
}

impl Review {
    pub(super) fn has_posted_controls(&self) -> bool {
        self.posted_editor_id().is_some()
            || self.comments.posted.delete.is_some()
            || self.comments.posted.delete_panel_focus.is_some()
    }

    pub(super) fn posted_editor_id(&self) -> Option<u64> {
        match self.comments.writing.compose.as_ref()?.destination {
            Destination::Posted(id) => Some(id),
            _ => None,
        }
    }

    fn posted_changes_wait(&self) -> bool {
        self.comments.posted.busy()
            || self.comments.writing.send_task.is_some()
            || self.reloading
            || self.pending_version.is_some()
            || !self.comments.resolving.is_empty()
    }

    fn posted_change_blocked(&mut self, cx: &mut Context<Self>) -> bool {
        if self.posted_changes_wait() {
            self.transient_notice("comments.busy", cx);
            return true;
        }
        false
    }

    pub(super) fn start_posted_edit(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.posted_editor_id() == Some(id)
            || self.delete_target() == Some(id)
            || self.posted_change_blocked(cx)
        {
            return;
        }
        if !posted_comment(self.threads(), id)
            .is_some_and(|(_, comment)| comment.can_edit && !comment.pending)
        {
            return;
        }
        if self.guard_posted_transition(
            format!("edit-posted-{id}"),
            move |this, cx| this.start_posted_edit(id, cx),
            cx,
        ) {
            self.apply_checked_posted_target(id, cx);
            match posted_comment(self.threads(), id) {
                Some((_, comment)) if comment.can_edit && !comment.pending => {
                    self.open_posted_composer(id, comment.body.clone(), cx);
                }
                None => self.transient_notice("comments.refresh_deleted", cx),
                _ => {}
            }
        }
    }

    fn delete_target(&self) -> Option<u64> {
        self.comments
            .posted
            .delete
            .as_ref()
            .map(|confirm| confirm.id)
    }

    fn start_posted_delete(&mut self, id: u64, window: &Window, cx: &mut Context<Self>) {
        if self.posted_editor_id() == Some(id) || self.posted_change_blocked(cx) {
            return;
        }
        self.apply_checked_posted_target(id, cx);
        let Some((thread, comment)) = posted_comment(self.threads(), id) else {
            self.transient_notice("comments.refresh_deleted", cx);
            return;
        };
        if !comment.can_delete || comment.pending {
            return;
        }
        let viewer = self
            .comments
            .threads
            .as_ref()
            .map_or("", |threads| threads.viewer.as_str());
        let question = delete_question(comment.author.as_deref(), viewer);
        let thread = thread.id.clone();
        let tab = match &self.state {
            State::Ready(ready) => ready.active_tab(),
            _ => None,
        };
        self.clear_comment_action_hint();
        self.comments.posted.delete = Some(DeleteConfirmation {
            id,
            thread: thread.clone(),
            question,
            cancel: cx.focus_handle().tab_stop(true),
            window: window.window_handle(),
            tab,
            error: None,
        });
        self.comments.posted.delete_panel_focus = Some((thread, cx.focus_handle()));
        self.comments.posted.delete_failure_notice = None;
        self.comments.posted.focus_delete = true;
        self.write_changed(cx);
    }

    pub(super) fn focus_posted_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.comments.posted.focus_delete)
            && let Some(confirm) = &self.comments.posted.delete
        {
            let cancel = confirm.cancel.clone();
            let review = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                if cancel.is_rendered(window) {
                    window.focus(&cancel, cx);
                } else {
                    let _ =
                        review.update(cx, |review, cx| {
                            let posted = &mut review.comments.posted;
                            if let Some(confirm) = posted.delete.as_ref().filter(|confirm| {
                                confirm.cancel == cancel && confirm.error.is_some()
                            }) {
                                posted.delete_failure_notice.clone_from(&confirm.error);
                                cx.notify();
                            }
                        });
                }
            });
        }
        if std::mem::take(&mut self.comments.posted.restore_delete_focus)
            && let Some((_, panel)) = &self.comments.posted.delete_panel_focus
        {
            let panel = panel.clone();
            let restore = panel.is_rendered(window) && panel.contains_focused(window, cx);
            let review = cx.weak_entity();
            let root = self.focus.as_ref().map(|(focus, _)| focus.clone());
            let diff = self
                .section_diff_view()
                .cloned()
                .or_else(|| self.shown())
                .map(|view| match view {
                    DiffView::Unified(view, ..) => view.focus_handle(cx),
                    DiffView::Split(view, ..) => view.focus_handle(cx),
                });
            window.defer(cx, move |window, cx| {
                if restore {
                    if panel.is_rendered(window) {
                        window.focus(&panel, cx);
                        window.focus_next(cx);
                    }
                    if (panel.is_focused(window) || !panel.contains_focused(window, cx))
                        && let Some(focus) = diff.filter(|diff| diff.is_rendered(window)).or(root)
                    {
                        window.focus(&focus, cx);
                    }
                }
                let _ = review.update(cx, |review, cx| {
                    let posted = &mut review.comments.posted;
                    if posted.delete.is_none()
                        && posted
                            .delete_panel_focus
                            .as_ref()
                            .is_some_and(|(_, focus)| *focus == panel)
                    {
                        posted.delete_panel_focus = None;
                        review.write_changed(cx);
                    }
                });
            });
        }
        if std::mem::take(&mut self.comments.posted.focus_editor)
            && let Some(compose) = &self.comments.writing.compose
        {
            let focus = compose.input.read(cx).focus_handle(cx);
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }
    }

    pub(super) fn cancel_posted_delete(&mut self, cx: &mut Context<Self>) -> bool {
        if self.comments.posted.delete.is_none() {
            return false;
        }
        if self.comments.posted.busy() {
            self.transient_notice("comments.busy", cx);
        } else {
            self.close_posted_delete();
            self.write_changed(cx);
        }
        true
    }

    pub(super) fn cancel_visible_posted_delete(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        !self.comments.posted.busy()
            && self
                .comments
                .posted
                .delete
                .as_ref()
                .is_some_and(|confirm| confirm.cancel.is_rendered(window))
            && self.cancel_posted_delete(cx)
    }

    pub(super) fn close_posted_delete(&mut self) {
        if self.comments.posted.delete.take().is_some() {
            self.comments.posted.restore_delete_focus = true;
            self.comments.posted.delete_failure_notice = None;
            self.clear_comment_action_hint();
        }
        self.comments.posted.focus_delete = false;
    }

    pub(super) fn posted_editor_has_focus(&self, window: &Window) -> bool {
        self.posted_editor_id().is_some()
            && window
                .context_stack()
                .iter()
                .any(|context| context.contains(EDITOR_CONTEXT))
    }

    fn show_posted_delete_failure(&mut self, error: PostedFailure, cx: &mut Context<Self>) {
        let tab = match &self.state {
            State::Ready(ready) => ready.active_tab(),
            _ => None,
        };
        let posted = &mut self.comments.posted;
        let Some(confirm) = &mut posted.delete else {
            return;
        };
        confirm.error = Some(error.clone());
        let visible = confirm.tab == tab
            && posted
                .delete_panel_focus
                .as_ref()
                .is_some_and(|(_, panel)| {
                    confirm
                        .window
                        .update(cx, |_, window, _| panel.is_rendered(window))
                        .unwrap_or(false)
                });
        if visible {
            posted.focus_delete = true;
        } else {
            posted.delete_failure_notice = Some(error);
        }
    }

    pub(super) fn retain_failed_delete(&self) -> bool {
        let posted = &self.comments.posted;
        posted.delete_failure_notice.is_some()
            && posted
                .delete
                .as_ref()
                .is_some_and(|confirm| confirm.error.is_some())
    }

    pub(super) fn delete_failure_notice(&self, cx: &App) -> Option<AnyElement> {
        if self.failed_delete_without_row().is_some() {
            return None;
        }
        self.comments
            .posted
            .delete_failure_notice
            .as_ref()
            .map(|error| {
                failure(
                    "posted-delete-notice",
                    t(error.title(false)),
                    &error.detail,
                    cx,
                )
                .into_any_element()
            })
    }

    fn failed_delete_without_row(&self) -> Option<&DeleteConfirmation> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        self.comments.posted.delete.as_ref().filter(|confirm| {
            confirm.error.is_some()
                && confirm.tab == ready.active_tab()
                && posted_comment(self.threads(), confirm.id).is_none()
        })
    }

    pub(in crate::review) fn fallback_delete_confirmation(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let confirm = self.failed_delete_without_row()?;
        Some(PostedControls::delete_confirmation(
            confirm,
            self.posted_changes_wait(),
            false,
            None,
            &cx.weak_entity(),
            cx,
        ))
    }

    pub(super) fn save_posted_comment(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.posted_change_blocked(cx) || self.comments.writing.discard.is_some() {
            return;
        }
        self.apply_checked_posted_target(id, cx);
        let Some((_, comment)) = posted_comment(self.threads(), id) else {
            self.transient_notice("comments.refresh_deleted", cx);
            return;
        };
        if !comment.can_edit || comment.pending {
            return;
        }
        let Some(compose) = &self.comments.writing.compose else {
            return;
        };
        if !same_body(&comment.body, &compose.original) {
            self.transient_notice("comments.edit_changed", cx);
            return;
        }
        if self
            .comments
            .posted
            .edit_error
            .as_ref()
            .is_some_and(|error| error.verification.is_some())
        {
            return;
        }
        let body = compose.input.read(cx).text();
        if !can_save(body, &compose.original) {
            return;
        }
        let body = body.to_owned();
        self.comments.posted.edit_error = None;
        self.send_posted_mutation(Mutation::Edit { id, body }, cx);
    }

    pub(super) fn confirm_posted_delete(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.delete_target() != Some(id) || self.posted_change_blocked(cx) {
            return;
        }
        self.apply_checked_posted_target(id, cx);
        let Some((_, comment)) = posted_comment(self.threads(), id) else {
            self.transient_notice("comments.refresh_deleted", cx);
            return;
        };
        if self.delete_target() != Some(id) {
            self.transient_notice("comments.delete_changed", cx);
            return;
        }
        if !comment.can_delete || comment.pending {
            return;
        }
        if let Some(confirm) = self
            .comments
            .posted
            .delete
            .as_mut()
            .filter(|confirm| confirm.id == id)
        {
            if confirm
                .error
                .as_ref()
                .is_some_and(|error| error.verification.is_some())
            {
                return;
            }
            confirm.error = None;
            self.comments.posted.delete_failure_notice = None;
            self.send_posted_mutation(Mutation::Delete { id }, cx);
        }
    }

    fn send_posted_mutation(&mut self, mutation: Mutation, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let pr = ready.opened.pr.clone();
        let session = self.session.clone();
        self.cancel_comment_read();
        self.cancel_auto_comment_read();
        self.clear_hint();
        let editing = matches!(mutation, Mutation::Edit { .. });
        let task = cx.background_executor().spawn(async move {
            let sink = GhSink {
                runner: &session.runner,
                gh: &session.gh,
            };
            let result = mutation.send(&sink, &pr);
            (mutation, result)
        });
        self.comments.posted.task = Some((
            editing,
            cx.spawn(async move |review, cx| {
                let (mutation, result) = task.await;
                let _ = review.update(cx, |review, cx| {
                    review.finish_posted_mutation(mutation, result, cx)
                });
            }),
        ));
        self.write_changed(cx);
    }

    pub(super) fn finish_posted_mutation(
        &mut self,
        mutation: Mutation,
        result: Result<(), SendError>,
        cx: &mut Context<Self>,
    ) {
        self.comments.posted.task = None;
        match result {
            Ok(()) => self.apply_posted_mutation(mutation, cx),
            Err(error) => {
                let reason = redact(&error.to_string());
                if mutation.verify_after(&error) {
                    self.verify_posted_mutation(Verification { mutation, reason }, cx);
                    return;
                }
                self.show_posted_failure(
                    &mutation,
                    PostedFailure {
                        detail: reason,
                        verification: None,
                        confirmed_present: false,
                    },
                    cx,
                );
            }
        }
        self.read_comments_for_drafts(cx);
        self.write_changed(cx);
    }

    fn apply_posted_mutation(&mut self, mutation: Mutation, cx: &mut Context<Self>) {
        match mutation {
            Mutation::Edit { id, body } => {
                self.note_comment_write();
                self.finish_posted_editor(&body, cx);
                if let Some(threads) = &self.comments.threads {
                    let mut threads = (**threads).clone();
                    for comment in threads
                        .threads
                        .iter_mut()
                        .flat_map(|thread| &mut thread.comments)
                    {
                        if comment.database_id == Some(id) {
                            comment.body = body;
                            comment.edited = true;
                            break;
                        }
                    }
                    self.update_comment_threads(threads, cx);
                }
            }
            Mutation::Delete { id, .. } => {
                self.note_comment_write();
                self.close_posted_delete();
                self.remove_confirmed_missing(id, cx);
            }
        }
    }

    fn remove_confirmed_missing(&mut self, id: u64, cx: &mut Context<Self>) {
        self.comments.posted.confirmed_missing.insert(id);
        if let Some(threads) = &self.comments.threads {
            let mut threads = (**threads).clone();
            self.exclude_confirmed_missing(&mut threads);
            self.update_comment_threads(threads, cx);
        }
    }

    pub(super) fn exclude_confirmed_missing(&self, threads: &mut Threads) {
        for &id in &self.comments.posted.confirmed_missing {
            if let Some((thread, _)) = posted_comment(&threads.threads, id) {
                let thread = thread.id.clone();
                remove_posted_comment(threads, &thread, id);
            }
        }
    }

    fn show_posted_failure(
        &mut self,
        mutation: &Mutation,
        failure: PostedFailure,
        cx: &mut Context<Self>,
    ) {
        match mutation {
            Mutation::Edit { .. } => {
                self.comments.posted.edit_error = Some(failure);
                self.comments.posted.focus_editor = true;
            }
            Mutation::Delete { .. } => self.show_posted_delete_failure(failure, cx),
        }
    }

    fn retry_posted_verification(&mut self, editing: bool, cx: &mut Context<Self>) {
        if self.posted_change_blocked(cx) {
            return;
        }
        let failure = if editing {
            self.comments.posted.edit_error.as_ref()
        } else {
            self.comments
                .posted
                .delete
                .as_ref()
                .and_then(|confirm| confirm.error.as_ref())
        };
        if let Some(verification) = failure.and_then(|failure| failure.verification.clone()) {
            self.verify_posted_mutation(verification, cx);
        }
    }

    fn verify_posted_mutation(&mut self, verification: Verification, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let pr = ready.opened.pr.clone();
        let session = self.session.clone();
        let id = verification.mutation.id();
        let editing = matches!(verification.mutation, Mutation::Edit { .. });
        self.cancel_comment_read();
        self.cancel_auto_comment_read();
        let task = cx.background_executor().spawn(async move {
            GhSink {
                runner: &session.runner,
                gh: &session.gh,
            }
            .comment(&pr, id)
        });
        self.comments.posted.verification = Some((
            editing,
            cx.spawn(async move |review, cx| {
                let result = task.await;
                let _ = review.update(cx, |review, cx| {
                    review.finish_posted_verification(verification, result, cx)
                });
            }),
        ));
        self.write_changed(cx);
    }

    fn finish_posted_verification(
        &mut self,
        verification: Verification,
        result: anyhow::Result<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        self.comments.posted.verification = None;
        match result {
            Ok(None) => match verification.mutation {
                Mutation::Delete { .. } => self.apply_posted_mutation(verification.mutation, cx),
                Mutation::Edit { id, .. } => {
                    self.comments.posted.edit_error = None;
                    self.remove_confirmed_missing(id, cx);
                }
            },
            Ok(Some(body)) => {
                if matches!(&verification.mutation, Mutation::Edit { body: sent, .. } if same_body(sent, &body))
                {
                    self.apply_posted_mutation(verification.mutation, cx);
                } else {
                    self.show_posted_failure(
                        &verification.mutation,
                        PostedFailure {
                            detail: verification.reason,
                            verification: None,
                            confirmed_present: true,
                        },
                        cx,
                    );
                }
            }
            Err(error) => {
                let mutation = verification.mutation.clone();
                self.show_posted_failure(
                    &mutation,
                    PostedFailure {
                        detail: redact(&format!("{error:#}")),
                        verification: Some(verification),
                        confirmed_present: false,
                    },
                    cx,
                );
            }
        }
        self.read_comments_for_drafts(cx);
        self.write_changed(cx);
    }

    fn finish_posted_editor(&mut self, body: &str, cx: &App) {
        self.comments.posted.edit_error = None;
        if let Some(compose) = &mut self.comments.writing.compose
            && !same_body(compose.input.read(cx).text(), body)
        {
            // The input stays mounted during the request. Preserve anything typed meanwhile.
            compose.original = body.to_owned();
            return;
        }
        self.comments.writing.compose = None;
        self.comments.writing.pending_focus = None;
        self.comments.writing.discard = None;
        self.clear_comment_action_hint();
    }

    pub(super) fn reconcile_posted_controls(&mut self, threads: &Threads) {
        if let Some(confirm) = &self.comments.posted.delete
            && confirm
                .error
                .as_ref()
                .is_none_or(|error| error.verification.is_none())
        {
            let before = posted_comment(self.threads(), confirm.id);
            let after = posted_comment(&threads.threads, confirm.id);
            if match (before, after) {
                (_, None) => confirm.error.is_none(),
                (Some((_, before)), Some((_, after))) => {
                    !same_body(&before.body, &after.body)
                        || before.minimized != after.minimized
                        || before.minimized_reason != after.minimized_reason
                }
                _ => false,
            } {
                self.close_posted_delete();
            }
        }
        if let Some(id) = self.posted_editor_id()
            && posted_comment(self.threads(), id).is_some()
            && posted_comment(&threads.threads, id).is_none()
        {
            self.comments.posted.focus_editor = true;
        }
        if let Some(Destination::Reply { thread, root }) = self
            .comments
            .writing
            .compose
            .as_ref()
            .map(|compose| &compose.destination)
            && self
                .threads()
                .iter()
                .any(|previous| previous.id == *thread && self.reply_root(previous) == Some(*root))
            && !threads
                .threads
                .iter()
                .any(|next| next.id == *thread && self.reply_root(next) == Some(*root))
        {
            self.comments.posted.focus_editor = true;
        }
    }

    pub(super) fn deleted_posted_editor(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.posted_editor_id()?;
        if posted_comment(self.threads(), id).is_some() {
            return None;
        }
        let compose = self.comments.writing.compose.as_ref()?;
        let editor = PostedEditor {
            id,
            input: compose.input.clone(),
            can_save: false,
            error: self
                .comments
                .posted
                .edit_error
                .as_ref()
                .filter(|error| error.confirmed_present || error.verification.is_some())
                .cloned(),
        };
        Some(
            div()
                .id("posted-editor-deleted")
                .debug_selector(|| "posted-editor-deleted".into())
                .p(px(space::S3))
                .children(editor.error.is_none().then(|| {
                    div()
                        .text_color(hsla(cx.palette().warning))
                        .child(t("comments.refresh_deleted"))
                }))
                .child(PostedControls::editor_content(
                    &editor,
                    self.posted_changes_wait(),
                    self.comments.posted.sending_edit(),
                    &cx.weak_entity(),
                    cx,
                ))
                .into_any_element(),
        )
    }
}

fn remove_posted_comment(threads: &mut Threads, thread_id: &str, id: u64) {
    threads.threads.retain_mut(|thread| {
        if thread.id != thread_id {
            return true;
        }
        let removed_root = thread
            .root()
            .is_some_and(|root| root.database_id == Some(id));
        thread
            .comments
            .retain(|comment| comment.database_id != Some(id));
        if removed_root {
            let replacement = if thread.rootless == Rootless::Rooted {
                let root = thread.comments.iter().position(|comment| !comment.is_reply);
                if root.is_none() {
                    thread.rootless = Rootless::Rootless;
                }
                root
            } else {
                None
            };
            if let Some(index) =
                replacement.or_else(|| thread.comments.iter().position(|comment| !comment.pending))
            {
                thread.comments[..=index].rotate_right(1);
            }
        }
        thread.commit = thread
            .comments
            .first()
            .and_then(|root| root.original_commit.as_deref())
            .filter(|oid| hunk_review_core::pr::is_oid(oid))
            .map(str::to_ascii_lowercase);
        !thread.comments.is_empty()
    });
}

fn can_save(body: &str, original: &str) -> bool {
    !body.trim().is_empty() && !same_body(body, original)
}

#[derive(Clone)]
pub(super) struct PostedControls {
    editor: Option<PostedEditor>,
    delete: Option<DeleteConfirmation>,
    waiting: bool,
    sending_edit: bool,
    pub(super) panel_focus: Option<FocusHandle>,
}

#[derive(Clone)]
struct PostedEditor {
    id: u64,
    input: Entity<Textarea>,
    can_save: bool,
    error: Option<PostedFailure>,
}

impl Review {
    pub(super) fn posted_controls(&self, thread: &Thread, cx: &App) -> PostedControls {
        let editor = self.posted_editor_id().and_then(|id| {
            let compose = self.comments.writing.compose.as_ref()?;
            thread
                .comments
                .iter()
                .any(|comment| comment.database_id == Some(id))
                .then(|| PostedEditor {
                    id,
                    input: compose.input.clone(),
                    can_save: self.comments.writing.discard.is_none()
                        && can_save(compose.input.read(cx).text(), &compose.original),
                    error: self.comments.posted.edit_error.clone(),
                })
        });
        PostedControls {
            editor,
            delete: self
                .comments
                .posted
                .delete
                .as_ref()
                .filter(|confirm| confirm.thread == thread.id)
                .cloned(),
            waiting: self.posted_changes_wait(),
            sending_edit: self.comments.posted.sending_edit(),
            panel_focus: self
                .comments
                .posted
                .delete_panel_focus
                .as_ref()
                .filter(|(id, _)| *id == thread.id)
                .map(|(_, focus)| focus.clone()),
        }
    }
}

impl PostedControls {
    pub(super) fn active(&self) -> bool {
        self.editor.is_some() || self.delete.is_some()
    }

    pub(super) fn editing(&self, comment: &Comment) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| Some(editor.id) == comment.database_id)
    }

    pub(super) fn actions(
        &self,
        comment: &Comment,
        review: &WeakEntity<Review>,
        cx: &App,
    ) -> impl IntoElement {
        let edit = comment.database_id.filter(|id| {
            !comment.pending
                && comment.can_edit
                && !self.editing(comment)
                && self.delete.as_ref().is_none_or(|confirm| confirm.id != *id)
        });
        let delete = comment.database_id.filter(|_| {
            !comment.pending
                && comment.can_delete
                && !self.editing(comment)
                && self
                    .delete
                    .as_ref()
                    .is_none_or(|confirm| Some(confirm.id) != comment.database_id)
        });
        div()
            .flex()
            .items_center()
            .gap(px(space::S2))
            .children(edit.map(|id| {
                let review = review.clone();
                action_link(
                    format!("posted-edit-{id}"),
                    t("comments.edit"),
                    false,
                    self.waiting,
                    None,
                    cx,
                    move |_, _, cx| {
                        let _ = review.update(cx, |review, cx| review.start_posted_edit(id, cx));
                    },
                )
            }))
            .children(delete.map(|id| {
                let review = review.clone();
                action_link(
                    format!("posted-delete-{id}"),
                    t("comments.delete"),
                    true,
                    self.waiting,
                    None,
                    cx,
                    move |_, window, cx| {
                        let _ = review
                            .update(cx, |review, cx| review.start_posted_delete(id, window, cx));
                    },
                )
            }))
    }

    pub(super) fn editor(
        &self,
        comment: &Comment,
        review: &WeakEntity<Review>,
        cx: &App,
    ) -> Option<AnyElement> {
        let editor = self
            .editor
            .as_ref()
            .filter(|editor| Some(editor.id) == comment.database_id)?;
        Some(Self::editor_content(
            editor,
            self.waiting,
            self.sending_edit,
            review,
            cx,
        ))
    }

    fn editor_content(
        editor: &PostedEditor,
        waiting: bool,
        sending_edit: bool,
        review: &WeakEntity<Review>,
        cx: &App,
    ) -> AnyElement {
        let save = {
            let review = review.clone();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                let _ = review.update(cx, Review::save_composer);
            }
        };
        let cancel = review.clone();
        let retry = review.clone();
        let checking = editor
            .error
            .as_ref()
            .is_some_and(|error| error.verification.is_some());
        div()
            .id("posted-editor")
            .key_context("PostedCommentAction PostedCommentEditor")
            .debug_selector(|| "posted-editor".into())
            .flex()
            .flex_col()
            .gap(px(space::S2))
            .child(editor.input.clone())
            .child(
                div()
                    .text_color(hsla(cx.palette().muted))
                    .child(t("comments.edit_direct")),
            )
            .children(editor.error.as_ref().map(|error| {
                let selector = if checking {
                    "posted-edit-unconfirmed"
                } else {
                    "posted-edit-failed"
                };
                failure(selector, t(error.title(true)), &error.detail, cx).child(
                    div()
                        .id("retry-posted-edit-control")
                        .debug_selector(|| "retry-posted-edit".into())
                        .child(
                            Button::new("retry-posted-edit", t("comments.drafts_retry"))
                                .size(Size::Sm)
                                .disabled(waiting || (!checking && !editor.can_save))
                                .on_click({
                                    let save = save.clone();
                                    move |event, window, cx| {
                                        if checking {
                                            let _ = retry.update(cx, |review, cx| {
                                                review.retry_posted_verification(true, cx)
                                            });
                                        } else {
                                            save(event, window, cx);
                                        }
                                    }
                                }),
                        ),
                )
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::S2))
                    .child(
                        Button::new("cancel-posted-edit", t("comments.cancel"))
                            .size(Size::Sm)
                            .disabled(sending_edit)
                            .on_click(move |_, _, cx| {
                                let _ = cancel.update(cx, Review::cancel_compose);
                            }),
                    )
                    .child(
                        div()
                            .id("posted-save")
                            .debug_selector(|| "posted-save".into())
                            .child(
                                Button::new("save-posted-edit", t("comments.save"))
                                    .size(Size::Sm)
                                    .variant(Variant::Primary)
                                    .disabled(waiting || !editor.can_save || checking)
                                    .on_click(save),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn confirmation(
        &self,
        comment: &Comment,
        review: &WeakEntity<Review>,
        cx: &App,
    ) -> Option<AnyElement> {
        let confirm = self
            .delete
            .as_ref()
            .filter(|confirm| Some(confirm.id) == comment.database_id)?;
        Some(Self::delete_confirmation(
            confirm,
            self.waiting,
            true,
            self.panel_focus.clone(),
            review,
            cx,
        ))
    }

    fn delete_confirmation(
        confirm: &DeleteConfirmation,
        waiting: bool,
        target_visible: bool,
        panel_focus: Option<FocusHandle>,
        review: &WeakEntity<Review>,
        cx: &App,
    ) -> AnyElement {
        let id = confirm.id;
        let cancel = review.clone();
        let delete = review.clone();
        let checking = confirm
            .error
            .as_ref()
            .is_some_and(|error| error.verification.is_some());
        div()
            .id("posted-delete-confirmation")
            .key_context(ACTION_CONTEXT)
            .debug_selector(|| "posted-delete-confirmation".into())
            .flex()
            .flex_col()
            .gap(px(space::S2))
            .p(px(space::S2))
            .bg(hsla(cx.palette().surface_sunken))
            .child(
                div()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(confirm.question.clone()),
            )
            .child(t("comments.delete_undo"))
            .children(confirm.error.as_ref().map(|error| {
                failure(
                    if checking {
                        "posted-delete-unconfirmed"
                    } else {
                        "posted-delete-failed"
                    },
                    t(error.title(false)),
                    &error.detail,
                    cx,
                )
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::S3))
                    .child(action_link(
                        "posted-delete-cancel".to_owned(),
                        t("comments.cancel"),
                        false,
                        waiting,
                        Some(&confirm.cancel),
                        cx,
                        move |_, _, cx| {
                            let _ = cancel.update(cx, |review, cx| review.cancel_posted_delete(cx));
                        },
                    ))
                    .child(
                        div()
                            .id("posted-delete-confirm")
                            .debug_selector(|| "posted-delete-confirm".into())
                            .child(
                                Button::new(
                                    "confirm-posted-delete",
                                    t(if checking {
                                        "comments.drafts_retry"
                                    } else {
                                        "comments.delete"
                                    }),
                                )
                                .size(Size::Sm)
                                .variant(Variant::Danger)
                                .disabled(waiting || (!checking && !target_visible))
                                .on_click(move |_, window, cx| {
                                    if let Some(panel) = panel_focus
                                        .as_ref()
                                        .filter(|panel| panel.is_rendered(window))
                                    {
                                        window.focus(panel, cx);
                                    }
                                    let _ = delete.update(cx, |review, cx| {
                                        if checking {
                                            review.retry_posted_verification(false, cx);
                                        } else {
                                            review.confirm_posted_delete(id, cx);
                                        }
                                    });
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }
}

fn action_link(
    selector: String,
    label: &'static str,
    danger: bool,
    disabled: bool,
    focus: Option<&FocusHandle>,
    cx: &App,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let p = *cx.palette();
    let color = hsla(if disabled {
        p.muted
    } else if danger {
        p.danger
    } else {
        p.accent
    });
    div()
        .id(gpui::SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .role(gpui::Role::Button)
        .aria_label(label)
        .text_size(px(text::SM))
        .text_color(color)
        .rounded(px(2.0))
        .focus_visible(move |style| style.bg(hsla(p.surface_sunken)).underline())
        .when(!disabled, |link| {
            let link = if let Some(focus) = focus {
                link.track_focus(focus)
            } else {
                link.focusable()
            };
            link.tab_stop(true)
                .key_context(ACTION_CONTEXT)
                .cursor_pointer()
                .hover(|style| style.underline())
                .on_click(on_click)
        })
        .child(label)
}

fn failure(
    id: &'static str,
    title: &'static str,
    error: &str,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let p = cx.palette();
    div()
        .id(id)
        .debug_selector(move || id.into())
        .p(px(space::S2))
        .flex()
        .flex_col()
        .gap(px(space::S2))
        .items_start()
        .bg(hsla(p.danger_soft))
        .text_color(hsla(p.danger))
        .child(title)
        .child(error.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hunk_review_core::comments::{
        Changed, CompareStatus, Etags, HeadCheck, NewComment, Preflight, ReviewEvent,
    };
    use std::cell::RefCell;

    #[derive(Default)]
    struct RecordingSink(RefCell<Vec<(u64, Option<String>)>>);

    impl ReviewSink for RecordingSink {
        fn threads_with_pending(&self, _: &PrRef) -> anyhow::Result<Threads> {
            unreachable!()
        }
        fn changed(&self, _: &PrRef, _: &Etags) -> Changed {
            unreachable!()
        }
        fn head(&self, _: &PrRef, _: Option<&str>) -> anyhow::Result<HeadCheck> {
            unreachable!()
        }
        fn preflight(&self, _: &PrRef) -> anyhow::Result<Preflight> {
            unreachable!()
        }
        fn submit(
            &self,
            _: &PrRef,
            _: &str,
            _: ReviewEvent,
            _: &str,
            _: &[NewComment],
        ) -> Result<Option<u64>, SendError> {
            unreachable!()
        }
        fn reply(&self, _: &PrRef, _: u64, _: &str) -> Result<Option<String>, SendError> {
            unreachable!()
        }
        fn edit(&self, _: &PrRef, id: u64, body: &str) -> Result<(), SendError> {
            self.0.borrow_mut().push((id, Some(body.to_owned())));
            Ok(())
        }
        fn delete(&self, _: &PrRef, id: u64) -> Result<(), SendError> {
            self.0.borrow_mut().push((id, None));
            Ok(())
        }
        fn comment(&self, _: &PrRef, _: u64) -> anyhow::Result<Option<String>> {
            unreachable!()
        }
        fn compare(&self, _: &PrRef, _: &str, _: &str) -> anyhow::Result<CompareStatus> {
            unreachable!()
        }
        fn resolve(&self, _: &PrRef, _: &str, _: bool) -> anyhow::Result<bool> {
            unreachable!()
        }
    }

    #[test]
    fn mutations_send_the_exact_body_and_database_id() {
        let sink = RecordingSink::default();
        let pr = PrRef {
            host: "example.test".into(),
            owner: "o".into(),
            repo: "r".into(),
            number: 1,
        };
        let body = "Edited\r\nwith spaces  ";
        Mutation::Edit {
            id: 17,
            body: body.to_owned(),
        }
        .send(&sink, &pr)
        .unwrap();
        Mutation::Delete { id: 18 }.send(&sink, &pr).unwrap();
        assert_eq!(
            *sink.0.borrow(),
            vec![(17, Some(body.to_owned())), (18, None)]
        );
    }

    #[test]
    fn deletion_question_distinguishes_the_viewer_other_authors_and_ghosts() {
        assert_eq!(
            delete_question(Some("ViEwEr"), "viewer"),
            t("comments.delete_question")
        );
        assert_eq!(
            delete_question(Some("octocat"), "viewer"),
            t_args("comments.delete_other_question", &[("login", &"octocat")])
        );
        for author in [None, Some("GhOsT")] {
            assert_eq!(
                delete_question(author, "viewer"),
                t("comments.delete_unknown_question")
            );
        }
    }
}
