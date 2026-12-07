use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Subscription, Task, div, px,
};
use hunk_review_core::comments::{CommentAnchor, GhSink, Preflight, ReviewEvent, SendError};
use hunk_review_core::drafts::{CommentBaseline, Draft, Drafts, DraftsLocked};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::send::{Blocked, SendResult, SendSelection, Stopped, plan_send, send};
use hunk_review_core::session::{FileView, Opened};
use hunk_review_core::timeline::{CommitState, TimelineEntry};
use lievre_gpui::tokens::{space, text};
use lievre_gpui::ui::button::{Button, Size, Variant};
use lievre_gpui::ui::textarea::{Textarea, TextareaEvent};
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::{Review, Session, State, range, short_sha};

pub(super) struct Confirmation {
    pub(super) event: ReviewEvent,
    pub input: Entity<Textarea>,
    pub original: String,
    pub(super) restoring_summary: bool,
    summary_save_failed: bool,
    _events: Subscription,
    validation: Option<Task<()>>,
    scope: Option<SendScope>,
}

struct SendScope {
    head: String,
    versions: Vec<String>,
    anchors: HashMap<String, Vec<CommentAnchor>>,
}

impl SendScope {
    fn selection<'a>(
        &'a self,
        event: ReviewEvent,
        summary: &'a str,
        reply_roots: &'a HashSet<u64>,
        in_hunk: &'a dyn Fn(&str, &CommentAnchor) -> bool,
    ) -> SendSelection<'a> {
        SendSelection {
            event,
            summary,
            loaded_head: &self.head,
            versions: &self.versions,
            reply_roots,
            in_hunk,
            comment_baseline: None,
            empty_comment_fallback: false,
        }
    }

    fn contains(&self, commit: &str, anchor: &CommentAnchor) -> bool {
        self.anchors
            .get(commit)
            .is_some_and(|anchors| anchors.contains(anchor))
    }
}

fn validate(head: &Opened, session: &Session, versions: Vec<String>, drafts: &Drafts) -> SendScope {
    let mut anchors = HashMap::new();
    for (sha, entries) in drafts.by_commit() {
        if !versions.iter().any(|version| version == sha) || !hunk_review_core::pr::is_oid(sha) {
            continue;
        }
        // Keep confirmation local, even if a timeline commit disappeared from the cache.
        let version = if head.shown_head() == sha {
            head.clone()
        } else {
            if head
                .repo
                .rev_parse(&session.runner, &session.git, sha)
                .is_none()
            {
                continue;
            }
            let Ok(version) = head.at_version(session, sha) else {
                continue;
            };
            version
        };
        let mut files = HashMap::new();
        let mut valid = Vec::new();
        for draft in entries {
            let Draft::Comment { anchor, .. } = draft else {
                continue;
            };
            let file = files.entry(anchor.path.as_str()).or_insert_with(|| {
                let file = version
                    .files
                    .iter()
                    .find(|file| file.raw.path() == anchor.path.as_bytes())?;
                if file.binary {
                    return None;
                }
                let FileView::Text {
                    layout, old, new, ..
                } = version.load_file(session, file).ok()?
                else {
                    return None;
                };
                Some((
                    crate::review::file_diff(&layout, &old, &new).hunks,
                    file.raw.has_old() && file.raw.path() != file.raw.old_path,
                ))
            });
            if file
                .as_ref()
                .is_some_and(|(hunks, renamed)| range::in_hunk(hunks, anchor, *renamed))
            {
                valid.push(anchor.clone());
            }
        }
        anchors.insert(sha.to_owned(), valid);
    }
    SendScope {
        head: head.info.head_ref_oid.clone(),
        versions,
        anchors,
    }
}

fn outcome(result: &SendResult) -> (&'static str, Option<String>) {
    let key = match &result.stopped {
        None => "comments.sent",
        Some(Stopped::Blocked(Blocked::PendingReview)) => "comments.pending",
        Some(Stopped::Blocked(Blocked::HeadMoved)) => "comments.head_moved",
        Some(Stopped::Blocked(Blocked::UnconfirmedDrafts)) => "comments.unconfirmed_review_event",
        Some(Stopped::Blocked(Blocked::EmptySummary)) => "comments.needs_summary",
        Some(Stopped::Send(SendError::Unknown { .. })) => "comments.send_unknown",
        Some(Stopped::Send(_)) => "comments.send_failed",
        Some(Stopped::Save(_)) if result.sent > 0 || result.reviews_sent > 0 => {
            "comments.send_save"
        }
        Some(Stopped::Save(_)) => "comments.draft_error",
    };
    let commit = matches!(
        result.stopped,
        Some(Stopped::Send(SendError::Rejected { status: 422, .. }))
    )
    .then(|| result.rejected_commit.clone())
    .flatten();
    (key, commit)
}

fn can_submit(event: ReviewEvent, count: usize, summary: &str) -> bool {
    match event {
        ReviewEvent::Comment => count > 0 || !summary.trim().is_empty(),
        ReviewEvent::Approve => true,
        ReviewEvent::RequestChanges => !summary.trim().is_empty(),
    }
}

struct DisabledReason;

impl gpui::Render for DisabledReason {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.palette();
        div()
            .p(px(space::S2))
            .bg(hsla(p.surface_raised))
            .text_color(hsla(p.text))
            .text_size(px(text::SM))
            .child(t("comments.own_pr"))
    }
}

impl Review {
    fn pending_review(&self) -> bool {
        self.comments
            .threads
            .as_ref()
            .is_some_and(|threads| threads.pending_review)
    }

    fn own_pull_request(&self) -> bool {
        self.comments.threads.as_ref().is_some_and(|threads| {
            threads
                .author
                .as_deref()
                .is_some_and(|author| author.eq_ignore_ascii_case(&threads.viewer))
        })
    }

    pub(in crate::review::comments) fn send_available(&self) -> bool {
        self.comments.threads.is_some()
            && !self.comments.read_failed
            && !self.pending_review()
            && self.drafts_writable()
            && !self.writes_wait()
    }

    fn comments_refresh_in_progress(&self) -> bool {
        self.comments.read_task.is_some()
            || self.comments.resolve_read_pending
            || !self.comments.resolving.is_empty()
    }

    fn reply_roots(&self) -> HashSet<u64> {
        self.threads()
            .iter()
            .filter_map(|thread| self.reply_root(thread))
            .collect()
    }

    fn send_versions(&self, head: &str) -> Vec<String> {
        let mut versions: Vec<_> = self
            .timeline_entries()
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| match entry {
                TimelineEntry::Commit(commit) if commit.state == CommitState::Current => {
                    Some(commit.sha.clone())
                }
                _ => None,
            })
            .collect();
        if !versions.iter().any(|version| version == head) {
            versions.push(head.to_owned());
        }
        versions
    }

    pub(super) fn open_send(&mut self, cx: &mut Context<Self>) {
        if self.draft_lock_retry_blocks_write(cx)
            || !self.send_available()
            || self.comments.writing.send.is_some()
            || !self.guard_posted_transition("open-send", Self::open_send, cx)
        {
            return;
        }
        let Some(head) = self.head.clone() else {
            return;
        };
        if !self.begin_drafts_write_or_retry(cx, Self::open_send) {
            return;
        }
        self.clear_hint();
        self.comments.writing.notice = None;
        self.refresh_unconfirmed_drafts(cx);
        let drafts = self.comments.writing.drafts.clone().unwrap();
        let event = if self.own_pull_request() || drafts.review_is_unconfirmed() {
            ReviewEvent::Comment
        } else {
            drafts.review_event().unwrap_or(ReviewEvent::Comment)
        };
        let original = if drafts.review_is_unconfirmed() {
            String::new()
        } else {
            drafts.review_body().unwrap_or_default().to_owned()
        };
        let input = cx.new(|cx| {
            Textarea::new(t("comments.summary"), cx)
                .min_lines(2)
                .max_lines(5)
                .placeholder(t("comments.summary"))
        });
        let events = cx.subscribe(&input, |this, _, event, cx| match event {
            TextareaEvent::Changed => {
                this.comments.writing.discard = None;
                let keep_event =
                    this.comments.writing.send.as_ref().is_some_and(|send| {
                        this.can_choose_review_event(send.input.read(cx).text())
                    });
                if let Some(send) = &mut this.comments.writing.send {
                    send.summary_save_failed = false;
                    if !keep_event {
                        send.event = ReviewEvent::Comment;
                    }
                }
                cx.notify();
            }
            TextareaEvent::Submit => this.submit_review(cx),
            TextareaEvent::Cancel => this.cancel_send(cx),
        });
        let session = self.session.clone();
        let versions = self.send_versions(&head.info.head_ref_oid);
        let task = cx
            .background_executor()
            .spawn(async move { validate(&head, &session, versions, &drafts) });
        let validation = cx.spawn(async move |this, cx| {
            let scope = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(send) = &mut this.comments.writing.send {
                    send.scope = Some(scope);
                    send.validation = None;
                    cx.notify();
                }
            });
        });
        self.comments.writing.pending_focus = Some((input.clone(), original.clone()));
        self.comments.writing.send = Some(Confirmation {
            event,
            input,
            original,
            restoring_summary: true,
            summary_save_failed: false,
            _events: events,
            validation: Some(validation),
            scope: None,
        });
        cx.notify();
    }

    pub(super) fn restore_reconciled_review(&mut self, cx: &mut Context<Self>) {
        let Some(drafts) = &self.comments.writing.drafts else {
            return;
        };
        let Some(body) = drafts.review_body() else {
            return;
        };
        let event = if self.own_pull_request() {
            ReviewEvent::Comment
        } else {
            drafts.review_event().unwrap_or(ReviewEvent::Comment)
        };
        if let Some(send) = &mut self.comments.writing.send
            && (send.input.read(cx).text().trim().is_empty()
                || send.input.read(cx).text() == send.original)
        {
            send.event = event;
            send.original = body.to_owned();
            send.restoring_summary = true;
            self.comments.writing.pending_focus = Some((send.input.clone(), body.to_owned()));
            cx.notify();
        }
    }

    fn clear_unconfirmed_review(&mut self, cx: &mut Context<Self>) {
        if self.writes_wait() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        if self.drafts_writable()
            && self.begin_drafts_write_or_retry(cx, Self::clear_unconfirmed_review)
            && let Some(drafts) = &self.comments.writing.drafts
            && drafts.review_is_unconfirmed()
        {
            let mut drafts = drafts.clone();
            drafts.clear_review();
            self.persist_drafts(drafts, Ok(()), cx);
        }
    }

    pub(super) fn cancel_send(&mut self, cx: &mut Context<Self>) {
        if self.cancel_discard("cancel-send", cx) {
            return;
        }
        self.guard_cancel_input("cancel-send", cx);
    }

    fn can_choose_review_event(&self, summary: &str) -> bool {
        self.comments.writing.drafts.as_ref().is_none_or(|drafts| {
            !drafts.review_is_unconfirmed()
                || (!summary.trim().is_empty()
                    && summary.trim() != drafts.review_body().unwrap_or_default().trim())
        })
    }

    fn select_event(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        if self.send_available()
            && self
                .comments
                .writing
                .send
                .as_ref()
                .is_some_and(|send| self.can_choose_review_event(send.input.read(cx).text()))
            && (event == ReviewEvent::Comment
                || (!self.own_pull_request()
                    && !self
                        .comments
                        .writing
                        .drafts
                        .as_ref()
                        .is_some_and(Drafts::has_unconfirmed_drafts)))
            && let Some(send) = &mut self.comments.writing.send
        {
            send.event = event;
            cx.notify();
        }
    }

    pub(in crate::review::comments) fn sendable(&self, cx: &App) -> Option<(usize, Vec<String>)> {
        let send = self.comments.writing.send.as_ref()?;
        let scope = send.scope.as_ref()?;
        let drafts = self.comments.writing.drafts.as_ref()?;
        let roots = self.reply_roots();
        let in_hunk = |commit: &str, anchor: &CommentAnchor| scope.contains(commit, anchor);
        let selection = scope.selection(send.event, send.input.read(cx).text(), &roots, &in_hunk);
        let plan = plan_send(
            drafts,
            &selection,
            &Preflight {
                head: scope.head.clone(),
                pending_review: false,
            },
        )
        .ok()?;
        Some((drafts.count() - plan.unsendable.len(), plan.unsendable))
    }

    pub(super) fn submit_review(&mut self, cx: &mut Context<Self>) {
        if self.comments.posted.deferred_read {
            self.transient_notice("comments.send_after_posted_control", cx);
            return;
        }
        if !self.send_available() {
            if self.writes_wait() {
                self.transient_notice("comments.busy", cx);
            }
            return;
        }
        if self.comments.writing.discard.is_some() {
            return;
        }
        if self.comments.writing.send.is_none()
            || !self.begin_drafts_write_or_retry(cx, Self::submit_review)
        {
            return;
        }
        if self.waiting_for_send_baseline() {
            return;
        }
        let confirmation = self.comments.writing.send.as_ref().unwrap();
        let summary = confirmation.input.read(cx).text();
        let waiting = self
            .comments
            .writing
            .drafts
            .as_ref()
            .is_some_and(Drafts::review_is_unconfirmed);
        if confirmation.restoring_summary || (waiting && self.comments.read_task.is_some()) {
            self.transient_notice("comments.checking_sent", cx);
            return;
        }
        if self.comments_refresh_in_progress() {
            self.transient_notice("comments.busy", cx);
            return;
        }
        let Some((count, _)) = self.sendable(cx) else {
            return;
        };
        let choose_event = self.can_choose_review_event(summary);
        let summary = if !choose_event || summary.trim().is_empty() {
            String::new()
        } else {
            summary.to_owned()
        };
        let event = if choose_event {
            confirmation.event
        } else {
            ReviewEvent::Comment
        };
        if !can_submit(event, count, &summary)
            || (event != ReviewEvent::Comment && self.own_pull_request())
        {
            return;
        }
        let scope = confirmation.scope.as_ref().unwrap();
        let Some(head) = self
            .head
            .clone()
            .filter(|head| head.info.head_ref_oid == scope.head)
        else {
            // The open Send was built for another head; opening it again rebuilds it.
            self.transient_notice("comments.send_stale", cx);
            return;
        };
        let scope = SendScope {
            head: scope.head.clone(),
            versions: scope.versions.clone(),
            anchors: scope.anchors.clone(),
        };
        if waiting && !summary.is_empty() {
            let mut drafts = self.comments.writing.drafts.clone().unwrap();
            drafts.set_review(&summary, event);
            if !self.persist_drafts(drafts, Ok(()), cx) {
                let summary_save_failed =
                    self.comments.writing.notice == Some(("comments.draft_error", None));
                self.comments
                    .writing
                    .send
                    .as_mut()
                    .unwrap()
                    .summary_save_failed = summary_save_failed;
                return;
            }
        }
        let mut drafts = self.comments.writing.drafts.clone().unwrap();
        let comment_baseline = self
            .comments
            .refresh
            .raw_threads
            .as_ref()
            .or(self.comments.threads.as_deref())
            .map(CommentBaseline::from_threads);
        let roots = self.reply_roots();
        let session = self.session.clone();
        self.cancel_auto_comment_read();
        let task = cx.background_executor().spawn(async move {
            let sink = GhSink {
                runner: &session.runner,
                gh: &session.gh,
            };
            let in_hunk = |commit: &str, anchor: &CommentAnchor| scope.contains(commit, anchor);
            let selection = SendSelection {
                comment_baseline: comment_baseline.as_ref(),
                ..scope.selection(event, &summary, &roots, &in_hunk)
            };
            let url = head.pr.https_url();
            let review = head.interdiff(&session, &url);
            let result = head.with_attempted(|attempted| {
                send(&sink, &mut drafts, &selection, &review, attempted)
            });
            (drafts, result)
        });
        self.clear_hint();
        self.comments.writing.send_task = Some(cx.spawn(async move |this, cx| {
            let (drafts, result) = task.await;
            let _ = this.update(cx, |this, cx| this.finish_send(drafts, result, cx));
        }));
        self.invalidate_thread_controls();
        cx.notify();
    }

    pub(super) fn finish_send(
        &mut self,
        drafts: Drafts,
        result: SendResult,
        cx: &mut Context<Self>,
    ) {
        if result.sent > 0 || result.reviews_sent > 0 {
            self.note_send_receipts(&result);
        } else if matches!(
            &result.stopped,
            Some(Stopped::Send(SendError::Unknown { .. }))
        ) && drafts.has_unconfirmed()
        {
            self.note_comment_write();
        }
        if let Some(error) = &result.unconfirmed_save_error
            && !error.is::<DraftsLocked>()
        {
            super::warn_comments(&self.session, "comments.draft_error_detail", error);
        }
        let writing = &mut self.comments.writing;
        if let Some(error) = &result.unconfirmed_save_error {
            writing.unconfirmed_save_failed = !error.is::<DraftsLocked>();
        } else if result.drafts_saved {
            writing.unconfirmed_save_failed = false;
        }
        writing.check_loaded_drafts = drafts.has_unconfirmed();
        writing.drafts = Some(drafts);
        // Keep the summary only when GitHub surely created nothing; after an
        // unknown failure a second press could post the same review twice.
        let nothing_sent = result.sent == 0
            && result.reviews_sent == 0
            && matches!(
                result.stopped,
                Some(
                    Stopped::Blocked(_)
                        | Stopped::Save(_)
                        | Stopped::Send(SendError::Rejected { .. } | SendError::Other(_))
                )
            );
        if !nothing_sent {
            writing.send = None;
        }
        writing.send_task = None;
        writing.hint = None;
        writing.notice = (!nothing_sent
            || !matches!(&result.stopped, Some(Stopped::Save(error)) if error.is::<DraftsLocked>()))
        .then(|| outcome(&result));
        self.invalidate_thread_controls();
        self.read_comments_for_drafts(cx);
        cx.notify();
    }

    pub(in crate::review) fn send_button(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("send-review-control")
            .debug_selector(|| "send-review-control".into())
            .child(
                Button::new("send", t("comments.send"))
                    .size(Size::Sm)
                    .disabled(!self.send_available() || self.comments.writing.send.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.open_send(cx))),
            )
    }

    pub(in crate::review) fn send_notice(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let delete_failure = self.delete_failure_notice(cx);
        let notice = self
            .comments
            .writing
            .notice
            .as_ref()
            .filter(|notice| notice.0 != "comments.head_moved" || !self.refresh_has_new_head());
        let lock_notice = self
            .comments
            .writing
            .drafts
            .as_ref()
            .filter(|drafts| !drafts.writable() && self.comments.writing.draft_lock_retry.is_none())
            .map(|drafts| {
                if drafts.lock_error().is_some() {
                    ("drafts-lock-error", "comments.draft_error")
                } else {
                    ("drafts-locked", "comments.drafts_locked")
                }
            });
        let unconfirmed_save_failed = self.comments.writing.unconfirmed_save_failed;
        let notice =
            notice.filter(|notice| lock_notice.is_none() || notice.0 != "comments.draft_error");
        let unconfirmed_save_failed = unconfirmed_save_failed
            && lock_notice.is_none()
            && !notice.is_some_and(|notice| notice.0 == "comments.draft_error");
        // A hint holds only while its reason does; it is not cleared when it stops
        // holding, so work that starts later clears it (see `clear_hint`).
        let hint = self.comments.writing.hint.filter(|hint| match *hint {
            "comments.busy" => self.writes_wait() || self.comments_refresh_in_progress(),
            "comments.send_after_posted_control" => self.comments.posted.deferred_read,
            "comments.drafts_locked" => {
                !self.drafts_writable()
                    && !lock_notice.is_some_and(|(_, key)| key == "comments.drafts_locked")
            }
            "comments.draft_missing" => self.composer_draft_missing(),
            "comments.refresh_deleted" | "comments.thread_removed" | "comments.delete_changed" => {
                true
            }
            "comments.checking_sent" => {
                self.comments
                    .writing
                    .send
                    .as_ref()
                    .is_some_and(|send| send.restoring_summary)
                    || self
                        .comments
                        .writing
                        .drafts
                        .as_ref()
                        .is_some_and(Drafts::has_unconfirmed)
            }
            _ => self.comments.writing.send.is_some(),
        });
        let pending =
            self.pending_review() && !notice.is_some_and(|notice| notice.0 == "comments.pending");
        if !pending
            && lock_notice.is_none()
            && !unconfirmed_save_failed
            && notice.is_none()
            && hint.is_none()
            && delete_failure.is_none()
        {
            return None;
        }
        let p = cx.palette();
        Some(
            div()
                .id("review-send-notice")
                .debug_selector(|| "review-send-notice".into())
                .flex()
                .flex_col()
                .px(px(space::S3))
                .py(px(space::S2))
                .bg(hsla(p.warning_soft))
                .text_color(hsla(p.warning))
                .children(pending.then(|| t("comments.pending")))
                .children(lock_notice.map(|(id, key)| {
                    div()
                        .id(id)
                        .debug_selector(move || id.into())
                        .flex()
                        .items_center()
                        .gap(px(space::S2))
                        .child(t(key))
                        .child(
                            div()
                                .id("retry-draft-lock-control")
                                .debug_selector(|| "retry-draft-lock-control".into())
                                .child(
                                    Button::new("retry-draft-lock", t("comments.drafts_retry"))
                                        .size(Size::Sm)
                                        .disabled(self.writes_wait())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if !this.drafts_writable() && !this.writes_wait() {
                                                this.begin_drafts_write(cx);
                                            }
                                        })),
                                ),
                        )
                }))
                .children(unconfirmed_save_failed.then(|| t("comments.draft_error")))
                .children(hint.map(t))
                .children(delete_failure)
                .children(notice.map(|notice| {
                    div().flex().gap(px(space::S2)).child(t(notice.0)).children(
                        notice
                            .1
                            .as_ref()
                            .map(|sha| t_args("comments.reviews", &[("sha", &short_sha(sha))])),
                    )
                }))
                .into_any_element(),
        )
    }

    pub(in crate::review) fn send_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let send = self.comments.writing.send.as_ref()?;
        let summary = send.input.read(cx).text();
        let needs_summary = send.event == ReviewEvent::RequestChanges && summary.trim().is_empty();
        let (count, mut unsendable) = self.sendable(cx).unwrap_or_default();
        let drafts = self.comments.writing.drafts.as_ref()?;
        let waiting = drafts.review_is_unconfirmed();
        let choose_event = self.can_choose_review_event(summary);
        let send_summary = if choose_event { summary } else { "" };
        let waiting_with_input = waiting && !summary.trim().is_empty() && send.summary_save_failed;
        unsendable.retain(|id| drafts.unconfirmed(id).is_none());
        let busy = self.comments.writing.send_task.is_some();
        let own = self.own_pull_request();
        let unconfirmed_drafts = drafts.has_unconfirmed_drafts();
        let refreshing_comments = self.comments_refresh_in_progress();
        let disabled = !self.send_available()
            || self.comments.posted.deferred_read
            || self.waiting_for_send_baseline()
            || refreshing_comments
            || send.scope.is_none()
            || (send.event != ReviewEvent::Comment && (own || unconfirmed_drafts))
            || send.restoring_summary
            || !can_submit(send.event, count, send_summary);
        let latest = match (&self.state, &self.head) {
            (State::Ready(ready), Some(head))
                if send.event != ReviewEvent::Comment
                    && ready.opened.shown_head() != head.info.head_ref_oid =>
            {
                Some(t_args(
                    "comments.reviews_latest",
                    &[("sha", &short_sha(&head.info.head_ref_oid))],
                ))
            }
            _ => None,
        };
        let p = cx.palette();
        Some(
            div()
                .id("send-confirmation")
                .debug_selector(|| "send-confirmation".into())
                .flex()
                .flex_col()
                .gap(px(space::S2))
                .p(px(space::S3))
                .bg(hsla(p.surface))
                .children(
                    (self.comments.posted.deferred_read
                        && self.comments.writing.hint
                            != Some("comments.send_after_posted_control"))
                    .then(|| {
                        div()
                            .id("send-after-posted-control")
                            .debug_selector(|| "send-after-posted-control".into())
                            .text_color(hsla(p.muted))
                            .child(t("comments.send_after_posted_control"))
                    }),
                )
                .children(self.waiting_for_send_baseline().then(|| {
                    div()
                        .id("send-fresh-read")
                        .debug_selector(|| "send-fresh-read".into())
                        .text_color(hsla(p.muted))
                        .child(t("comments.send_fresh_read"))
                }))
                .children(
                    (refreshing_comments && !self.waiting_for_send_baseline()).then(|| {
                        div().text_color(hsla(p.muted)).child(t(if waiting {
                            "comments.checking_sent"
                        } else {
                            "comments.busy"
                        }))
                    }),
                )
                .child(
                    div().flex().gap(px(space::S2)).children(
                        [
                            ("review-comment", "comments.comment", ReviewEvent::Comment),
                            ("review-approve", "comments.approve", ReviewEvent::Approve),
                            (
                                "review-request-changes",
                                "comments.request_changes",
                                ReviewEvent::RequestChanges,
                            ),
                        ]
                        .into_iter()
                        .map(|(id, label, event)| {
                            let unavailable = own && event != ReviewEvent::Comment;
                            div()
                                .id(id)
                                .debug_selector(move || id.into())
                                .when(unavailable, |el| {
                                    el.tooltip(|_, cx| cx.new(|_| DisabledReason).into())
                                })
                                .child(
                                    Button::new(id, t(label))
                                        .size(Size::Sm)
                                        .variant(if event == send.event {
                                            Variant::Primary
                                        } else {
                                            Variant::Secondary
                                        })
                                        .disabled(
                                            unavailable
                                                || busy
                                                || !choose_event
                                                || (event != ReviewEvent::Comment
                                                    && unconfirmed_drafts),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_event(event, cx)
                                        })),
                                )
                        }),
                    ),
                )
                .children(latest)
                .when_else(
                    busy,
                    |panel| {
                        panel.child(
                            div()
                                .px(px(space::S2))
                                .py(px(space::S1))
                                .text_color(hsla(p.muted))
                                .child(summary.to_owned()),
                        )
                    },
                    |panel| panel.child(send.input.clone()),
                )
                .children(unconfirmed_drafts.then(|| {
                    div()
                        .id("unconfirmed-review-event")
                        .debug_selector(|| "unconfirmed-review-event".into())
                        .text_color(hsla(p.warning))
                        .child(t("comments.unconfirmed_review_event"))
                }))
                .children(waiting_with_input.then(|| {
                    div()
                        .id("unconfirmed-summary-input")
                        .debug_selector(|| "unconfirmed-summary-input".into())
                        .text_color(hsla(p.warning))
                        .child(t("comments.unconfirmed_summary_input"))
                }))
                .children(needs_summary.then(|| {
                    div()
                        .text_color(hsla(p.warning))
                        .child(t("comments.needs_summary"))
                }))
                .children(drafts.has_unconfirmed().then(|| {
                    div()
                        .id("unconfirmed-drafts")
                        .debug_selector(|| "unconfirmed-drafts".into())
                        .max_h(px(168.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .child(t("comments.checking_sent"))
                        .children(waiting.then(|| {
                            let event = match drafts.review_event().unwrap_or(ReviewEvent::Comment)
                            {
                                ReviewEvent::Comment => "comments.comment",
                                ReviewEvent::Approve => "comments.approve",
                                ReviewEvent::RequestChanges => "comments.request_changes",
                            };
                            div()
                                .id("unconfirmed-review")
                                .debug_selector(|| "unconfirmed-review".into())
                                .flex()
                                .flex_col()
                                .gap(px(space::S2))
                                .child(t(event))
                                .child(drafts.review_body().unwrap_or_default().to_owned())
                                .child(
                                    div()
                                        .id("delete-unconfirmed-review-control")
                                        .debug_selector(|| {
                                            "delete-unconfirmed-review-control".into()
                                        })
                                        .child(
                                            Button::new(
                                                "delete-unconfirmed-review",
                                                t("comments.delete"),
                                            )
                                            .size(Size::Sm)
                                            .disabled(self.writes_wait() || !self.drafts_writable())
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.clear_unconfirmed_review(cx)
                                                }),
                                            ),
                                        ),
                                )
                        }))
                        .children(
                            drafts
                                .iter()
                                .filter(|draft| drafts.unconfirmed(draft.id()).is_some())
                                .map(|draft| self.draft_element(draft, false, cx)),
                        )
                }))
                .children((!unsendable.is_empty()).then(|| {
                    div()
                        .id("unsendable-drafts")
                        .max_h(px(168.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .child(t_args(
                            "comments.unsendable",
                            &[("count", &unsendable.len())],
                        ))
                        .children(
                            self.drafts()
                                .filter(|draft| unsendable.iter().any(|id| id == draft.id()))
                                .map(|draft| self.draft_element(draft, false, cx)),
                        )
                }))
                .child(
                    div()
                        .flex()
                        .gap(px(space::S2))
                        .child(
                            div()
                                .id("submit-review-control")
                                .debug_selector(|| "submit-review-control".into())
                                .child(
                                    Button::new(
                                        "submit-review",
                                        if count == 0 {
                                            t("comments.send_review").to_owned()
                                        } else {
                                            t_args("comments.send_count", &[("count", &count)])
                                        },
                                    )
                                    .size(Size::Sm)
                                    .variant(Variant::Primary)
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, _, _, cx| this.submit_review(cx))),
                                ),
                        )
                        .child(
                            Button::new("cancel-send", t("comments.cancel"))
                                .size(Size::Sm)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_send(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    #[cfg(feature = "capture")]
    pub(crate) fn capture_open_send(&mut self, cx: &mut Context<Self>) {
        self.open_send(cx);
    }

    #[cfg(feature = "capture")]
    pub(crate) fn capture_send_ready(&self) -> bool {
        self.comments
            .writing
            .send
            .as_ref()
            .is_some_and(|send| send.scope.is_some())
    }
}
