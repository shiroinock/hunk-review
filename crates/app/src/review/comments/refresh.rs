use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Styled, Subscription,
    Task, Window, div, px,
};
use hunk_review_core::comments::{
    Comment, CommentsCheck, Etags, GhSink, HeadCheck, ReviewSink, ThreadChanges, Threads,
    compare_threads,
};
use hunk_review_core::i18n::{t, t_args, t_plural};
use hunk_review_core::proc::redact;
use lievre_gpui::tokens::space;
use lievre_gpui::ui::button::{Button, Size};
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::{Review, State, fetch_review_comments, short_sha};

const ACTIVATION_GAP: Duration = Duration::from_secs(30);
const FULL_READ_GAP: Duration = Duration::from_secs(15 * 60);

type CommentRead = (Threads, HashMap<String, bool>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Timer,
    Activation,
}

struct Checked {
    order: u64,
    started: SystemTime,
    read: Option<CommentRead>,
    changes: ThreadChanges,
    time: SystemTime,
}

#[derive(Default)]
pub(super) struct Refresh {
    activation: Option<Subscription>,
    active: bool,
    timer: Option<Task<()>>,
    next_poll: Option<Instant>,
    task: Option<Task<()>>,
    running: Option<Trigger>,
    epoch: u64,
    order: u64,
    installed: u64,
    head_order: u64,
    last_graphql: Option<Instant>,
    activation_owed: Option<u64>,
    head: Option<String>,
    etags: Etags,
    rebuild_validators: bool,
    incomplete: u8,
    reported_incomplete: bool,
    failures: u32,
    logged: HashSet<String>,
    checked: Option<Checked>,
    own_write: bool,
    own_reviews: HashSet<u64>,
    own_replies: HashSet<String>,
    replace_on_next_read: bool,
    pub(super) raw_threads: Option<Threads>,
}

impl Refresh {
    fn next_order(&mut self) -> u64 {
        self.order += 1;
        self.order
    }

    pub(super) fn begin_graphql(&mut self, now: Instant) -> u64 {
        self.last_graphql = Some(now);
        self.next_order()
    }

    pub(super) fn read_is_stale(&self, order: u64) -> bool {
        order <= self.installed
    }

    fn due(&self, now: Instant, gap: Duration) -> bool {
        self.last_graphql
            .is_none_or(|last| now.duration_since(last) >= gap)
    }

    fn interval(&self, base: Duration) -> Duration {
        base.saturating_mul(2_u32.saturating_pow(self.failures))
            .min(base.max(FULL_READ_GAP))
    }

    pub(super) fn clear_comment_etags(&mut self) {
        self.etags.comment_pages.clear();
        self.rebuild_validators = true;
        self.reset_incomplete();
    }

    fn reset_incomplete(&mut self) {
        self.incomplete = 0;
        self.reported_incomplete = false;
    }

    fn accept_pages(&mut self, check: CommentsCheck) {
        self.etags.known_comment_pages = Some(
            check
                .pages
                .iter()
                .filter(|page| page.has_comments)
                .map(|page| page.number)
                .max()
                .unwrap_or(0),
        );
        self.etags.comment_pages = check
            .pages
            .into_iter()
            .filter_map(|page| {
                let etag = if page.not_modified {
                    self.etags.comment_pages.remove(&page.number)
                } else {
                    page.etag
                };
                etag.map(|etag| (page.number, etag))
            })
            .collect();
        self.rebuild_validators = false;
    }

    fn accept_head(&mut self, order: u64, head: HeadCheck) {
        if order <= self.head_order {
            return;
        }
        self.head_order = order;
        if let HeadCheck::Updated { oid, etag } = head {
            self.head = Some(oid);
            self.etags.head = etag;
        }
    }

    fn accept_etags_after_read(&mut self, complete: bool, pages: Option<CommentsCheck>) -> bool {
        if complete {
            self.reset_incomplete();
        } else {
            self.incomplete = self.incomplete.saturating_add(1);
        }
        if let Some(pages) = pages
            && (complete || self.incomplete >= 3)
        {
            self.accept_pages(pages);
            return !complete && !std::mem::replace(&mut self.reported_incomplete, true);
        }
        false
    }

    fn installed(&mut self, order: u64) {
        self.installed = order;
        self.read_succeeded(order);
        if self
            .checked
            .as_ref()
            .is_some_and(|checked| checked.read.is_some() && checked.order <= order)
        {
            self.checked = None;
        }
    }

    fn read_succeeded(&mut self, order: u64) {
        if self.activation_owed.is_some_and(|owed| order > owed) {
            self.activation_owed = None;
        }
    }

    fn update_checked_time(&mut self, time: SystemTime) {
        if let Some(checked) = &mut self.checked {
            checked.time = time;
        }
    }

    fn own_comment(&self, comment: &Comment) -> bool {
        !comment.pending
            && (self.own_replies.contains(&comment.id)
                || comment
                    .review_database_id
                    .is_some_and(|id| self.own_reviews.contains(&id)))
    }

    fn acknowledge_visible_posts(&mut self, threads: &Threads) {
        for comment in threads.threads.iter().flat_map(|thread| &thread.comments) {
            if !comment.pending {
                self.own_replies.remove(&comment.id);
                if let Some(id) = comment.review_database_id {
                    self.own_reviews.remove(&id);
                }
            }
        }
    }

    fn record_attempt_result(&mut self, failed: bool) {
        if failed {
            self.failures = self.failures.saturating_add(1);
        } else {
            self.failures = 0;
            self.logged.clear();
        }
    }
}

impl Review {
    pub(in crate::review) fn observe_comment_refresh(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.comments.refresh.activation.is_some() || self.refresh_base().is_zero() {
            return;
        }
        self.comments.refresh.active = window.is_window_active();
        self.comments.refresh.activation =
            Some(cx.observe_window_activation(window, |this, window, cx| {
                this.comment_activation(window.is_window_active(), cx);
            }));
    }

    pub(super) fn comment_activation(&mut self, active: bool, cx: &mut Context<Self>) {
        let refresh = &mut self.comments.refresh;
        if refresh.active == active {
            return;
        }
        refresh.active = active;
        refresh.timer = None;
        if active && refresh.due(cx.background_executor().now(), ACTIVATION_GAP) {
            refresh.activation_owed = Some(refresh.order);
        }
        self.schedule_comment_refresh(cx);
    }

    pub(in crate::review) fn reset_comment_refresh(&mut self) {
        self.cancel_auto_comment_read();
        let refresh = &mut self.comments.refresh;
        *refresh = Refresh {
            activation: refresh.activation.take(),
            active: refresh.active,
            epoch: refresh.epoch,
            order: refresh.order,
            activation_owed: refresh.activation_owed,
            logged: std::mem::take(&mut refresh.logged),
            own_write: refresh.own_write,
            own_reviews: std::mem::take(&mut refresh.own_reviews),
            own_replies: std::mem::take(&mut refresh.own_replies),
            replace_on_next_read: true,
            ..Refresh::default()
        };
    }

    pub(in crate::review) fn cancel_auto_comment_read(&mut self) {
        let refresh = &mut self.comments.refresh;
        if refresh.running.take() == Some(Trigger::Activation) {
            refresh.activation_owed.get_or_insert(refresh.order);
        }
        refresh.epoch += 1;
        refresh.task = None;
    }

    pub(super) fn note_comment_write(&mut self) {
        let refresh = &mut self.comments.refresh;
        refresh.own_write = true;
        if refresh.checked.take().is_some() {
            refresh.clear_comment_etags();
        }
    }

    pub(super) fn note_send_receipts(&mut self, result: &hunk_review_core::send::SendResult) {
        self.note_comment_write();
        self.comments
            .refresh
            .own_reviews
            .extend(result.review_ids.iter().copied());
        self.comments
            .refresh
            .own_replies
            .extend(result.reply_ids.iter().cloned());
    }

    fn refresh_base(&self) -> Duration {
        Duration::from_secs(self.session.config.comments.refresh_minutes.max(0) as u64 * 60)
    }

    fn refresh_write_busy(&self) -> bool {
        self.comments.writing.send_task.is_some()
            || !self.comments.resolving.is_empty()
            || self.comments.posted.busy()
            || self.reloading
            || self.pending_version.is_some()
    }

    pub(in crate::review) fn schedule_comment_refresh(&mut self, cx: &mut Context<Self>) {
        let base = self.refresh_base();
        if base.is_zero() || !self.comments.refresh.active || !matches!(self.state, State::Ready(_))
        {
            return;
        }
        let busy = self.refresh_write_busy() || self.comments.read_task.is_some();
        let refresh = &mut self.comments.refresh;
        if refresh.task.is_some() {
            return;
        }
        let now = cx.background_executor().now();
        if refresh.activation_owed.is_some() && !busy {
            refresh.timer = None;
            self.start_comment_refresh(Trigger::Activation, cx);
            return;
        }
        if refresh.timer.is_some() {
            return;
        }
        let deadline = *refresh
            .next_poll
            .get_or_insert(now + refresh.interval(base));
        let timer = cx
            .background_executor()
            .timer(deadline.saturating_duration_since(now));
        refresh.timer = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                this.comments.refresh.timer = None;
                this.comments.refresh.next_poll = None;
                if !this.comments.refresh.active
                    || this.refresh_write_busy()
                    || this.comments.read_task.is_some()
                {
                    this.schedule_comment_refresh(cx);
                } else {
                    let trigger = if this.comments.refresh.activation_owed.is_some() {
                        Trigger::Activation
                    } else {
                        Trigger::Timer
                    };
                    this.start_comment_refresh(trigger, cx);
                }
            });
        }));
    }

    fn start_comment_refresh(&mut self, trigger: Trigger, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let base = self.refresh_base();
        let now = cx.background_executor().now();
        let refresh = &mut self.comments.refresh;
        let epoch = refresh.epoch;
        let head_order = refresh.next_order();
        let etags = refresh.etags.clone();
        refresh.running = Some(trigger);
        if trigger == Trigger::Activation {
            refresh.activation_owed = None;
        }
        let activation_read = (trigger == Trigger::Activation).then(|| {
            let order = refresh.begin_graphql(now);
            let started = SystemTime::now();
            let opened = opened.clone();
            let session = session.clone();
            let task = cx.background_executor().spawn(async move {
                let sink = GhSink {
                    runner: &session.runner,
                    gh: &session.gh,
                };
                fetch_review_comments(&sink, &opened, &session, true)
            });
            (order, started, task)
        });
        let check_session = session.clone();
        let pr = opened.pr.clone();
        let (head_sender, head_receiver) = async_channel::bounded(1);
        let check = cx.background_executor().spawn(async move {
            let sink = GhSink {
                runner: &check_session.runner,
                gh: &check_session.gh,
            };
            let mut report_head = |head| {
                let _ = head_sender.try_send(head);
            };
            match trigger {
                Trigger::Timer => sink
                    .changed_with_head(&pr, &etags, &mut report_head)
                    .map(Some),
                Trigger::Activation => {
                    report_head(sink.head(&pr, etags.head.as_deref()));
                    Ok(None)
                }
            }
        });
        refresh.task = Some(cx.spawn(async move |this, cx| {
            let head = head_receiver.recv().await;
            let head_failed = this
                .update(cx, |this, cx| {
                    if this.comments.refresh.epoch != epoch {
                        return false;
                    }
                    let result = head.unwrap_or_else(|error| Err(error.into()));
                    let failed = match result {
                        Ok(head) => {
                            this.comments.refresh.accept_head(head_order, head);
                            false
                        }
                        Err(error) => {
                            this.log_refresh_failure(&error);
                            true
                        }
                    };
                    cx.notify();
                    failed
                })
                .unwrap_or(false);
            let pages = check.await;
            let Some((read_order, started, pages, mut failed)) = this
                .update(cx, |this, cx| {
                    if this.comments.refresh.epoch != epoch {
                        return None;
                    }
                    if trigger == Trigger::Timer
                        && (!this.comments.refresh.active
                            || this.refresh_write_busy()
                            || this.comments.read_task.is_some())
                    {
                        this.finish_refresh_attempt(None, cx);
                        return None;
                    }
                    let mut failed = head_failed;
                    let pages = match pages {
                        Ok(pages) => pages,
                        Err(error) => {
                            this.log_refresh_failure(&error);
                            failed = true;
                            None
                        }
                    };
                    let now = cx.background_executor().now();
                    let needs_read = trigger == Trigger::Activation
                        || this.comments.refresh.due(now, FULL_READ_GAP.max(base))
                        || pages.as_ref().is_some_and(|pages| {
                            pages.needs_threads
                                || this.comments.refresh.rebuild_validators
                                || this.comments.threads.is_none()
                        });
                    if !needs_read {
                        if let Some(pages) = pages {
                            this.comments.refresh.accept_pages(pages);
                        }
                        this.finish_refresh_attempt(Some(failed), cx);
                        return None;
                    }
                    if let Some((order, started, _)) = &activation_read {
                        return Some((*order, *started, pages, failed));
                    }
                    Some((
                        this.comments.refresh.begin_graphql(now),
                        SystemTime::now(),
                        pages,
                        failed,
                    ))
                })
                .ok()
                .flatten()
            else {
                return;
            };
            let task = activation_read.map_or_else(
                || {
                    cx.background_executor().spawn(async move {
                        let sink = GhSink {
                            runner: &session.runner,
                            gh: &session.gh,
                        };
                        fetch_review_comments(&sink, &opened, &session, true)
                    })
                },
                |(_, _, task)| task,
            );
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.comments.refresh.epoch != epoch {
                    return;
                }
                if this.refresh_write_busy()
                    || this.comments.read_task.is_some()
                    || this.comments.refresh.read_is_stale(read_order)
                {
                    if trigger == Trigger::Activation {
                        this.comments
                            .refresh
                            .activation_owed
                            .get_or_insert(head_order);
                    }
                    this.finish_refresh_attempt(None, cx);
                    return;
                }
                match result {
                    Ok(read) => {
                        if this
                            .comments
                            .refresh
                            .accept_etags_after_read(read.0.complete, pages)
                        {
                            this.log_refresh_failure(&anyhow::anyhow!(
                                "{}",
                                t("comments.refresh_incomplete")
                            ));
                        }
                        this.finish_auto_comment_read(read_order, started, read, cx);
                    }
                    Err(error) => {
                        this.comments.refresh.reset_incomplete();
                        this.log_refresh_failure(&error);
                        failed = true;
                    }
                }
                this.finish_refresh_attempt(Some(failed), cx);
            });
        }));
    }

    fn finish_refresh_attempt(&mut self, failed: Option<bool>, cx: &mut Context<Self>) {
        let base = self.refresh_base();
        let refresh = &mut self.comments.refresh;
        refresh.task = None;
        refresh.running = None;
        if let Some(failed) = failed {
            refresh.record_attempt_result(failed);
            if !failed {
                refresh.update_checked_time(SystemTime::now());
            }
        }
        refresh.next_poll = Some(cx.background_executor().now() + refresh.interval(base));
        self.schedule_comment_refresh(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn auto_comment_read_pending(&self) -> bool {
        self.comments.refresh.task.is_some()
    }

    #[cfg(test)]
    pub(super) fn comment_refresh_changes(&self) -> Option<ThreadChanges> {
        self.comments
            .refresh
            .checked
            .as_ref()
            .map(|checked| checked.changes)
    }

    fn log_refresh_failure(&mut self, error: &anyhow::Error) {
        let message = redact(&format!("{error:#}"));
        if self.comments.refresh.logged.insert(message.clone()) {
            self.session
                .runner
                .warn(&t_args("comments.refresh_error", &[("error", &message)]));
        }
    }

    pub(super) fn install_manual_comment_read(
        &mut self,
        order: u64,
        started: SystemTime,
        threads: Threads,
        versions: HashMap<String, bool>,
        cx: &mut Context<Self>,
    ) {
        if self.comments.refresh.read_is_stale(order) {
            return;
        }
        self.install_refreshed_threads(order, started, (threads, versions), cx);
        let refresh = &mut self.comments.refresh;
        refresh.update_checked_time(SystemTime::now());
        if refresh
            .checked
            .as_ref()
            .is_some_and(|checked| checked.read.is_some())
            && let Some(checked) = refresh.checked.take()
        {
            self.finish_auto_comment_read(
                checked.order,
                checked.started,
                checked.read.unwrap(),
                cx,
            );
        }
    }

    pub(super) fn finish_auto_comment_read(
        &mut self,
        order: u64,
        started: SystemTime,
        mut read: CommentRead,
        cx: &mut Context<Self>,
    ) {
        self.exclude_confirmed_missing(&mut read.0);
        let refresh = &mut self.comments.refresh;
        if refresh.read_is_stale(order)
            || refresh
                .checked
                .as_ref()
                .is_some_and(|checked| checked.order >= order)
        {
            return;
        }
        refresh.read_succeeded(order);
        let awaiting_confirmation = self
            .comments
            .writing
            .drafts
            .as_ref()
            .map(|drafts| drafts.unconfirmed_comment_ids(&read.0))
            .unwrap_or_default();
        let have_own_posts = !awaiting_confirmation.is_empty()
            || !refresh.own_reviews.is_empty()
            || !refresh.own_replies.is_empty();
        let mut own_write = refresh.own_write;
        let mut changes =
            self.comments
                .threads
                .as_ref()
                .map_or_else(ThreadChanges::default, |before| {
                    if have_own_posts {
                        let existing: HashMap<_, _> = before
                            .threads
                            .iter()
                            .flat_map(|thread| &thread.comments)
                            .map(|comment| (comment.id.as_str(), comment.pending))
                            .collect();
                        let mut external = read.0.clone();
                        external.threads.retain_mut(|thread| {
                            thread.comments.retain_mut(|comment| {
                                let own = refresh.own_comment(comment)
                                    || awaiting_confirmation.contains(comment.id.as_str());
                                if !own {
                                    return true;
                                }
                                match existing.get(comment.id.as_str()) {
                                    None => {
                                        own_write = true;
                                        false
                                    }
                                    Some(pending) => {
                                        own_write |= *pending;
                                        // Do not count our pending comment becoming submitted.
                                        comment.pending = *pending;
                                        true
                                    }
                                }
                            });
                            !thread.comments.is_empty()
                        });
                        compare_threads(before, &external)
                    } else {
                        compare_threads(before, &read.0)
                    }
                });
        let time = SystemTime::now();
        let changed = changes.updated || changes.new_comments > 0;
        let recover = self.comments.read_failed || self.comments.threads.is_none();
        let read = if recover || !changed || own_write {
            self.install_refreshed_threads(order, started, read, cx);
            if recover && !own_write {
                changes = ThreadChanges::default();
            }
            None
        } else {
            Some(read)
        };
        let refresh = &mut self.comments.refresh;
        if changes.updated || changes.new_comments > 0 {
            refresh.checked = Some(Checked {
                order,
                started,
                read,
                changes,
                time,
            });
        } else {
            refresh.update_checked_time(time);
        }
    }

    fn install_refreshed_threads(
        &mut self,
        order: u64,
        started: SystemTime,
        (mut threads, mut versions): CommentRead,
        cx: &mut Context<Self>,
    ) {
        self.comments.refresh.installed(order);
        self.comments.refresh.own_write = false;
        self.comments.refresh.acknowledge_visible_posts(&threads);
        self.exclude_confirmed_missing(&mut threads);
        self.comments.read_failed = false;
        self.record_installed_comment_read(started);
        let replace = std::mem::take(&mut self.comments.refresh.replace_on_next_read);
        let (threads, raw_threads) = if !replace && !threads.complete {
            (
                preserve_unread_comments(self.comments.threads.as_deref(), threads.clone()),
                Some(threads),
            )
        } else {
            (threads, None)
        };
        if self.comments.threads.as_deref() != Some(&threads) {
            for view in self.shown().iter().chain(self.section_diff_view()) {
                view.blocks().borrow_mut().anchor_refresh_scroll = true;
            }
        }
        self.reconcile_posted_controls(&threads);
        for thread in &threads.threads {
            if let Some(oid) = &thread.commit
                && let Some(available) = self.comments.comment_versions.get(oid)
            {
                versions.entry(oid.clone()).or_insert(*available);
            }
        }
        if !self.update_comment_threads(threads, cx) && self.comments.comment_versions != versions {
            self.refresh_comment_placement();
        }
        self.comments.comment_versions = versions;
        self.comments.refresh.raw_threads = raw_threads;
        self.sync_comment_placement(cx);
        cx.notify();
    }

    pub(super) fn apply_checked_posted_target(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(read) = self
            .comments
            .refresh
            .checked
            .as_ref()
            .and_then(|checked| checked.read.as_ref())
        else {
            return;
        };
        let before = super::edit::posted_comment(self.threads(), id);
        let after = super::edit::posted_comment(&read.0.threads, id);
        let changed = match (before, after) {
            (Some((_, old)), Some((_, new))) => {
                !super::edit::same_body(&old.body, &new.body)
                    || old.minimized != new.minimized
                    || old.minimized_reason != new.minimized_reason
            }
            (Some((thread, _)), None) => !read.0.comments_may_be_missing(&thread.id),
            _ => false,
        };
        if changed && let Some(checked) = self.comments.refresh.checked.take() {
            self.install_refreshed_threads(
                checked.order,
                checked.started,
                checked.read.unwrap(),
                cx,
            );
        }
    }

    fn changed_head(&self) -> Option<(&str, &str)> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let loaded = ready.opened.info.head_ref_oid.as_str();
        let current = self.comments.refresh.head.as_deref()?;
        (!loaded.eq_ignore_ascii_case(current)).then_some((loaded, current))
    }

    pub(in crate::review) fn refresh_has_new_head(&self) -> bool {
        self.changed_head().is_some()
    }

    pub(in crate::review) fn has_comment_refresh_banner(&self) -> bool {
        self.comments.refresh.checked.is_some() || self.refresh_has_new_head()
    }

    pub(in crate::review) fn reload_checked_comments(&mut self, cx: &mut Context<Self>) {
        if self.refresh_write_busy() {
            self.transient_notice("comments.busy", cx);
        } else if self.refresh_has_new_head() {
            self.reload(cx);
        } else if let Some(checked) = self.comments.refresh.checked.take() {
            if let Some(read) = checked.read {
                self.install_refreshed_threads(checked.order, checked.started, read, cx);
            }
            cx.notify();
        }
    }

    pub(in crate::review) fn comment_refresh_banners(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.has_comment_refresh_banner() {
            return None;
        }
        let p = cx.palette();
        let banner = |id: &'static str, title: String, detail: String, caution| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex()
                .items_center()
                .gap(px(space::S3))
                .px(px(space::S3))
                .py(px(space::S2))
                .bg(hsla(if caution { p.warning_soft } else { p.info_soft }))
                .text_color(hsla(if caution { p.warning } else { p.info }))
                .child(title)
                .child(detail)
                .child(
                    Button::new("reload-refresh", t("review.reload"))
                        .size(Size::Sm)
                        .disabled(self.refresh_write_busy())
                        .on_click(cx.listener(|this, _, _, cx| this.reload_checked_comments(cx))),
                )
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(space::S2))
                .children(self.comments.refresh.checked.as_ref().map(|checked| {
                    let count = checked.changes.new_comments;
                    let title = if count == 0 {
                        t("comments.refresh_updated").to_owned()
                    } else {
                        t_plural("comments.refresh_new", count as u64, &[])
                    };
                    banner(
                        "comment-refresh-banner",
                        title,
                        t_args(
                            "comments.refresh_checked",
                            &[("time", &checked_time(checked.time))],
                        ),
                        false,
                    )
                }))
                .children(self.changed_head().map(|(old, new)| {
                    banner(
                        "head-refresh-banner",
                        t("comments.refresh_head").to_owned(),
                        format!("{} → {}", short_sha(old), short_sha(new)),
                        true,
                    )
                }))
                .into_any_element(),
        )
    }
}

fn checked_time(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(time)
        .format("%H:%M")
        .to_string()
}

fn preserve_unread_comments(before: Option<&Threads>, mut after: Threads) -> Threads {
    let Some(before) = before.filter(|_| !after.complete) else {
        return after;
    };
    let old: HashMap<_, _> = before
        .threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread))
        .collect();
    for thread in &mut after.threads {
        if !thread.truncated
            && thread.rootless == hunk_review_core::comments::Rootless::Unknown
            && let Some(previous) = old.get(thread.id.as_str())
        {
            let ids: HashSet<_> = thread
                .comments
                .iter()
                .map(|comment| comment.id.clone())
                .collect();
            thread.comments.extend(
                previous
                    .comments
                    .iter()
                    .filter(|comment| !ids.contains(&comment.id))
                    .cloned(),
            );
            hunk_review_core::comments::sort_comments(&mut thread.comments, true);
            // A null node has no identity. An older comment may have been deleted
            // even when the number restored matches the number of missing nodes.
            thread.commit = thread
                .comments
                .first()
                .and_then(|comment| comment.original_commit.as_deref())
                .filter(|oid| hunk_review_core::pr::is_oid(oid))
                .map(str::to_ascii_lowercase);
        }
    }
    let ids: HashSet<_> = after
        .threads
        .iter()
        .map(|thread| thread.id.clone())
        .collect();
    after.threads.extend(
        before
            .threads
            .iter()
            .filter(|thread| {
                !ids.contains(&thread.id)
                    && (after.missing_threads || after.unread_thread_comments.contains(&thread.id))
            })
            .cloned(),
    );
    after
}

#[cfg(test)]
mod tests {
    use super::*;
    use hunk_review_core::comments::{CommentPageCheck, Thread};

    #[test]
    fn recovery_allows_an_error_to_be_logged_again() {
        let mut refresh = Refresh::default();
        assert!(refresh.logged.insert("timeout".into()));
        refresh.record_attempt_result(true);
        assert!(!refresh.logged.insert("timeout".into()));
        refresh.record_attempt_result(false);
        assert_eq!(refresh.failures, 0);
        assert!(refresh.logged.insert("timeout".into()));
    }

    #[test]
    fn successful_checks_update_the_time_on_an_already_applied_notice() {
        let original = SystemTime::UNIX_EPOCH;
        let next = original + ACTIVATION_GAP;
        let changes = ThreadChanges {
            new_comments: 1,
            updated: false,
        };
        let mut refresh = Refresh {
            checked: Some(Checked {
                order: 1,
                started: original,
                read: None,
                changes,
                time: original,
            }),
            ..Refresh::default()
        };
        refresh.installed(2);
        refresh.update_checked_time(next);
        let checked = refresh.checked.unwrap();
        assert_eq!(checked.changes, changes);
        assert_eq!(checked.time, next);
    }

    fn page(
        number: usize,
        has_comments: bool,
        etag: Option<&str>,
        not_modified: bool,
    ) -> CommentPageCheck {
        CommentPageCheck {
            number,
            has_comments,
            etag: etag.map(str::to_owned),
            not_modified,
        }
    }

    #[test]
    fn validators_wait_for_complete_read_or_three_consecutive_partial_reads() {
        let mut refresh = Refresh::default();
        refresh.accept_pages(CommentsCheck {
            pages: vec![
                page(1, true, Some("old"), false),
                page(2, false, Some("empty"), false),
            ],
            needs_threads: true,
        });
        let changes = CommentsCheck {
            pages: vec![
                page(1, true, None, true),
                page(2, true, Some("full"), false),
            ],
            needs_threads: true,
        };
        assert!(!refresh.accept_etags_after_read(false, Some(changes.clone())));
        assert!(!refresh.accept_etags_after_read(false, Some(changes.clone())));
        assert_eq!(refresh.etags.known_comment_pages, Some(1));
        assert_eq!(refresh.etags.comment_pages[&2], "empty");
        assert!(refresh.accept_etags_after_read(false, Some(changes.clone())));
        assert_eq!(refresh.etags.known_comment_pages, Some(2));
        assert_eq!(refresh.etags.comment_pages[&1], "old");
        assert_eq!(refresh.etags.comment_pages[&2], "full");
        assert!(!refresh.accept_etags_after_read(false, Some(changes)));
        refresh.clear_comment_etags();
        assert!(refresh.etags.comment_pages.is_empty());
        assert_eq!(refresh.etags.known_comment_pages, Some(2));
        refresh.accept_etags_after_read(
            true,
            Some(CommentsCheck {
                pages: vec![
                    page(1, false, Some("empty-again"), false),
                    page(2, false, None, false),
                ],
                needs_threads: true,
            }),
        );
        assert_eq!(refresh.etags.known_comment_pages, Some(0));
        assert!(!refresh.etags.comment_pages.contains_key(&2));
    }

    #[test]
    fn read_order_activation_debt_and_backoff_are_independent_of_rest_validators() {
        let mut refresh = Refresh::default();
        let now = Instant::now();
        let old = refresh.begin_graphql(now);
        refresh.activation_owed = Some(old);
        refresh.installed(old);
        assert!(refresh.activation_owed.is_some());
        let new = refresh.begin_graphql(now + ACTIVATION_GAP);
        refresh.installed(new);
        assert!(refresh.activation_owed.is_none());
        refresh.accept_head(
            new,
            HeadCheck::Updated {
                oid: "latest".into(),
                etag: Some("v2".into()),
            },
        );
        refresh.accept_head(
            old,
            HeadCheck::Updated {
                oid: "old".into(),
                etag: None,
            },
        );
        assert_eq!(refresh.head.as_deref(), Some("latest"));
        assert_eq!(refresh.etags.head.as_deref(), Some("v2"));
        assert!(!refresh.due(now + FULL_READ_GAP, FULL_READ_GAP));
        assert!(refresh.due(now + ACTIVATION_GAP + FULL_READ_GAP, FULL_READ_GAP));
        let base = Duration::from_secs(180);
        refresh.failures = 1;
        assert_eq!(refresh.interval(base), Duration::from_secs(360));
        refresh.failures = u32::MAX;
        assert_eq!(refresh.interval(base), FULL_READ_GAP);
    }

    #[test]
    fn partial_reads_restore_only_unread_nodes_and_sort_the_replies() {
        let thread = |id: &str, comments: &[&str], truncated| Thread {
            id: id.into(),
            truncated,
            comments: comments
                .iter()
                .map(|id| Comment {
                    id: (*id).into(),
                    is_reply: *id != "root",
                    created_at: match *id {
                        "early" => "2026-01-01T00:00:01Z",
                        "middle" => "2026-01-01T00:00:02Z",
                        "late" => "2026-01-01T00:00:03Z",
                        _ => "2026-01-01T00:00:04Z",
                    }
                    .into(),
                    ..Comment::default()
                })
                .collect(),
            ..Thread::default()
        };
        let read = |complete, threads| Threads {
            complete,
            missing_threads: false,
            unread_thread_comments: Default::default(),
            threads,
            viewer: "viewer".into(),
            author: None,
            pending_review: false,
        };
        let before = read(
            true,
            vec![
                thread("a", &["root", "early", "late"], false),
                thread("b", &["root", "removed"], false),
                thread("c", &["root"], false),
                thread("d", &["root"], false),
            ],
        );
        let mut unread = thread("a", &["middle", "late"], false);
        unread.rootless = hunk_review_core::comments::Rootless::Unknown;
        let mut response = read(false, vec![unread, thread("b", &["root"], false)]);
        response.unread_thread_comments.insert("c".into());
        let partial = preserve_unread_comments(Some(&before), response.clone());
        assert!(!partial.complete);
        assert_eq!(
            partial
                .threads
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            partial.threads[0]
                .comments
                .iter()
                .map(|comment| comment.id.as_str())
                .collect::<Vec<_>>(),
            ["root", "early", "middle", "late"]
        );
        assert_eq!(partial.threads[1].comments.len(), 1);
        assert_eq!(
            partial.threads[0].rootless,
            hunk_review_core::comments::Rootless::Unknown
        );
        let before_replacement = read(true, vec![thread("a", &["root", "old-reply"], false)]);
        let mut replacement = thread("a", &["root"], false);
        replacement.rootless = hunk_review_core::comments::Rootless::Unknown;
        let restored =
            preserve_unread_comments(Some(&before_replacement), read(false, vec![replacement]));
        // The sole null node could be a different reply from the restored one.
        assert_eq!(restored.threads[0].comments.len(), 2);
        assert_eq!(
            restored.threads[0].rootless,
            hunk_review_core::comments::Rootless::Unknown
        );
        response.missing_threads = true;
        assert_eq!(
            preserve_unread_comments(Some(&before), response)
                .threads
                .len(),
            4
        );
        let truncated = preserve_unread_comments(
            Some(&before),
            read(true, vec![thread("a", &["root"], true)]),
        );
        assert_eq!(truncated.threads.len(), 1);
        assert_eq!(truncated.threads[0].comments.len(), 1);
        let truncated_partial = preserve_unread_comments(
            Some(&before),
            read(false, vec![thread("a", &["root"], true)]),
        );
        assert_eq!(truncated_partial.threads.len(), 1);
        assert_eq!(truncated_partial.threads[0].comments.len(), 1);
        let complete = preserve_unread_comments(
            Some(&before),
            read(true, vec![thread("a", &["root"], false)]),
        );
        assert_eq!(complete.threads[0].comments.len(), 1);
    }
}
