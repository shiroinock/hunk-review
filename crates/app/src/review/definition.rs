use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div,
};
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::lsp::target::read_worktree_text;
use hunk_review_core::lsp::trust_store::Source;
use hunk_review_core::lsp::{
    HoverPosition, Language as LspLanguage, Reason, Status, Trust, utf8_to_utf16,
};
use lievre_gpui::core::code::Position;
use lievre_gpui::core::syntax::{Language, Span, Syntax};
use lievre_gpui::ui::banner::{Banner, Tone};
use lievre_gpui::ui::button::{Button, Size};
use lievre_gpui::ui::code_view::{CodeView, CodeViewEvent};
use lievre_gpui::ui::status_bar::{KeyHint, StatusBar, StatusItem};

use super::{FileState, Ready, Review, State, top_row};
use crate::history::{JumpOrigin, TabId};
use crate::jump::{self, Action, BannerSpec};
use crate::lsp_worker::{DefinitionOutcome, Request, Worker};

const OUTSIDE_LIMIT: u64 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hint {
    Hunk,
    Mark,
    Definition,
    Hover,
    Back,
    Close,
}

fn key_label(key: Hint) -> &'static str {
    match key {
        Hint::Hunk => "j/k",
        Hint::Mark => "Space",
        Hint::Definition => "F12",
        Hint::Hover => "K",
        Hint::Back if cfg!(target_os = "macos") => "⌃-",
        Hint::Back => "Ctrl+-",
        Hint::Close if cfg!(target_os = "macos") => "⌃W",
        Hint::Close => "Ctrl+W",
    }
}

fn status_hints(
    tab: Option<&TabId>,
    has_worker: bool,
    has_back: bool,
) -> impl Iterator<Item = (Hint, &'static str)> {
    let pr = matches!(tab, Some(TabId::Pr(_)));
    let outside = matches!(tab, Some(TabId::Outside(_)));
    [
        (pr, Hint::Hunk, "hunk"),
        (pr, Hint::Mark, t("definition.viewed")),
        (
            tab.is_some() && has_worker,
            Hint::Definition,
            t("definition.hint"),
        ),
        (tab.is_some() && has_worker, Hint::Hover, "hover"),
        (has_back, Hint::Back, t("definition.back")),
        (outside, Hint::Close, t("definition.close")),
    ]
    .into_iter()
    .filter_map(|(available, key, label)| available.then_some((key, label)))
}

pub(super) struct OutsideTab {
    pub path: PathBuf,
    pub view: gpui::Entity<CodeView>,
    source: TabId,
    pub _subscription: Subscription,
}

#[derive(Clone)]
pub(super) struct Press {
    line: u32,
    col: u32,
}

impl Press {
    pub fn new(line: u32, byte: usize, text: &str) -> Option<Self> {
        Some(Self {
            line,
            col: utf8_to_utf16(text, byte)?,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct PrScroll(pub u32);

impl PrScroll {
    pub fn row(self, diff: &lievre_gpui::core::diff::FileDiff) -> Option<usize> {
        diff.row_of_new(self.0.saturating_add(1))
            .or_else(|| diff.rows.iter().rposition(|row| row.new.is_some()))
    }
}

pub(super) enum QueuedLsp {
    Definition(DefinitionRequest),
    Trust(bool),
}

pub(super) struct DefinitionRequest {
    path: PathBuf,
    head_blob: Option<String>,
    press: Press,
    request_id: u64,
    origin: JumpOrigin,
}

impl DefinitionRequest {
    fn current_origin(self, latest: u64) -> Option<JumpOrigin> {
        (self.request_id == latest).then_some(self.origin)
    }
}

pub(super) fn invalidate_on_tab_change(
    id: &AtomicU64,
    previous: Option<TabId>,
    next: Option<TabId>,
) {
    if previous != next {
        id.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy)]
pub(super) struct PrJump {
    pub scroll: PrScroll,
    pub caret: Position,
}

fn head_line_at_row(rows: &[lievre_gpui::core::diff::Row], row: usize) -> usize {
    let row = row.min(rows.len());
    rows[row..]
        .iter()
        .chain(rows[..row].iter().rev())
        .find_map(|row| row.new)
        .unwrap_or(1)
        .saturating_sub(1) as usize
}

impl Ready {
    pub(super) fn active_tab(&self) -> Option<TabId> {
        self.selected_outside
            .clone()
            .map(TabId::Outside)
            .or_else(|| self.selected.map(TabId::Pr))
    }

    pub(super) fn selected_outside(&self) -> Option<&OutsideTab> {
        let path = self.selected_outside.as_ref()?;
        self.outside.iter().find(|tab| &tab.path == path)
    }

    fn tab_name(&self, tab: &TabId) -> SharedString {
        match tab {
            TabId::Pr(i) => super::file_name(&self.opened.files[*i].path()).into(),
            TabId::Outside(path) => self.outside_tab_name(path).into(),
        }
    }

    pub(super) fn outside_tab_name(&self, path: &Path) -> String {
        outside_name(path, self.outside.iter().map(|tab| tab.path.as_path()))
    }

    pub(super) fn outside_banner(&self) -> Option<BannerSpec> {
        let tab = self.selected_outside()?;
        Some(BannerSpec::outside(Some(self.tab_name(&tab.source))))
    }

    fn jump_origin(&self, tab: TabId, caret: Position, cx: &Context<Review>) -> Option<JumpOrigin> {
        let line = match &tab {
            TabId::Pr(i) => match self.files.get(i) {
                Some(FileState::Shown { view, .. }) => {
                    head_line_at_row(&view.diff(cx).rows, view.top_diff_row(cx))
                }
                _ => 0,
            },
            TabId::Outside(_) => top_row(&self.selected_outside()?.view.read(cx).scroll),
        };
        Some(JumpOrigin { tab, line, caret })
    }
}

impl Review {
    #[cfg(test)]
    pub(super) fn select_outside_for_test(&mut self, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            unreachable!()
        };
        let path = PathBuf::from("outside.txt");
        let source = ready.active_tab().unwrap();
        let view = cx.new(|cx| CodeView::new("Outside the diff", None, cx));
        let subscription = cx.subscribe(&view, |_, _, _, _| {});
        ready.outside.push(OutsideTab {
            path: path.clone(),
            view,
            source,
            _subscription: subscription,
        });
        ready.selected_outside = Some(path);
        cx.notify();
    }

    pub(super) fn start_lsp(&mut self, cx: &mut Context<Self>) {
        if !self.lsp_enabled || self.worker.is_some() || self.viewing.is_some() {
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        match Worker::new(
            self.session.clone(),
            ready.opened.clone(),
            self.checkout_trust.clone(),
            self.request_id.clone(),
        ) {
            Ok((worker, updates)) => {
                self.worker = Some(worker);
                cx.spawn(async move |this, cx| {
                    while updates.recv().await.is_ok() {
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => eprintln!(
                "{}",
                t_args(
                    "definition.worker_failed",
                    &[("error", &format_args!("{error:#}"))],
                )
            ),
        }
    }

    pub(super) fn did_open_pr(&self, index: usize) {
        if self.reloading || self.viewing.is_some() {
            return;
        }
        if let (Some(worker), State::Ready(ready)) = (&self.worker, &self.state)
            && let Some(change) = ready.opened.files.get(index)
            && change.raw.has_new()
            && matches!(ready.files.get(&index), Some(FileState::Shown { .. }))
        {
            worker.send(Request::DidOpen(change.path().into()));
        }
    }

    pub(super) fn definition_at_caret(&mut self, cx: &mut Context<Self>) {
        if self.viewing.is_some() {
            return;
        }
        self.clear_all_hover(cx);
        let (Some(_), State::Ready(ready)) = (&self.worker, &self.state) else {
            return;
        };
        let Some((tab, at)) = self.active_caret() else {
            return;
        };
        let Some(origin) = ready.jump_origin(tab.clone(), at, cx) else {
            return;
        };
        let Some(press) = self
            .caret_text(&tab, at, cx)
            .and_then(|text| Press::new(u32::try_from(at.line).ok()?, at.column, text))
        else {
            return;
        };
        let (path, head_blob) = match &origin.tab {
            TabId::Pr(index) => {
                let file = &ready.opened.files[*index];
                (file.path().into(), Some(file.raw.new_oid.clone()))
            }
            TabId::Outside(path) => (path.clone(), None),
        };
        let request_id = self.request_id.fetch_add(1, Ordering::AcqRel) + 1;
        let request = DefinitionRequest {
            path,
            head_blob,
            press,
            request_id,
            origin,
        };
        if self.reloading {
            self.queued_lsp
                .retain(|request| !matches!(request, QueuedLsp::Definition(_)));
            self.queued_lsp.push(QueuedLsp::Definition(request));
            cx.notify();
        } else {
            self.send_definition(request, cx);
        }
    }

    fn send_definition(&mut self, request: DefinitionRequest, cx: &mut Context<Self>) {
        let Some(worker) = &self.worker else { return };
        let (reply, result) = async_channel::bounded(1);
        worker.send(Request::Definition {
            path: request.path.clone(),
            line: request.press.line,
            utf16_col: request.press.col,
            request_id: request.request_id,
            reply,
        });
        self.pending_definition = Some(request.request_id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = result.recv().await;
            this.update(cx, |this, cx| {
                if this.pending_definition == Some(request.request_id) {
                    this.pending_definition = None;
                    cx.notify();
                }
                let latest = this.request_id.load(Ordering::Acquire);
                let Some(origin) = request.current_origin(latest) else {
                    return;
                };
                match result {
                    Ok(reply) if reply.is_current(latest) => {
                        if let DefinitionOutcome::Complete(targets) = reply.outcome {
                            this.apply_definition(targets, origin, cx);
                        }
                    }
                    Err(_) => {
                        this.note = Some(BannerSpec::note(t("definition.lsp_stopped")));
                        cx.notify();
                    }
                    _ => {}
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_definition(
        &mut self,
        result: Result<Vec<hunk_review_core::lsp::Target>>,
        origin: JumpOrigin,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let files: Vec<_> = ready.opened.files.iter().map(|file| file.path()).collect();
        match jump::route_reply(result.as_deref().map_err(|_| ()), &files) {
            Action::Note(note) => {
                self.note = Some(note);
                cx.notify();
            }
            Action::OpenPr { index, line } => {
                self.push_origin(origin);
                self.open_pr_at(
                    index,
                    PrJump {
                        scroll: PrScroll(line),
                        caret: Position::new(line as usize, 0),
                    },
                    cx,
                );
            }
            Action::OpenOutside { path, line } => {
                self.open_outside(path, line as usize, origin, cx);
            }
        }
    }

    fn push_origin(&mut self, origin: JumpOrigin) -> TabId {
        let tab = origin.tab.clone();
        if let TabId::Outside(path) = &tab
            && let State::Ready(ready) = &self.state
            && !ready.outside.iter().any(|tab| tab.path == *path)
        {
            return tab;
        }
        self.history.push(origin);
        tab
    }

    fn open_pr_at(&mut self, index: usize, jump: PrJump, cx: &mut Context<Self>) {
        if !self.guard_write(
            format!("jump-file-{index}"),
            move |this, cx| this.open_pr_at(index, jump, cx),
            cx,
        ) {
            return;
        }
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        match ready.files.get(&index) {
            Some(FileState::Shown { view, .. }) => {
                view.scroll_to(jump.scroll, cx);
                self.prepare_pr_cursor(index, Some(jump), cx);
            }
            Some(FileState::Failed(_) | FileState::Binary) => {}
            _ => {
                ready.jump_scroll.insert(index, jump);
            }
        }
        self.open_file(index, cx);
    }

    fn open_outside(
        &mut self,
        path: PathBuf,
        line: usize,
        origin: JumpOrigin,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        if ready.outside.iter().any(|tab| tab.path == path) {
            let source = self.push_origin(origin);
            self.show_outside_jump(path, line, source, cx);
            return;
        }
        let root = ready.opened.worktree.clone();
        let request_id = self.request_id.load(Ordering::Acquire);
        let read_path = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { read_outside(&root, &read_path) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.request_id.load(Ordering::Acquire) != request_id {
                    return;
                }
                match result {
                    Ok((text, spans)) => {
                        let source = this.push_origin(origin);
                        let State::Ready(ready) = &mut this.state else {
                            return;
                        };
                        let view = cx.new(|cx| {
                            let mut view = CodeView::new(&text, None, cx);
                            if let Some(spans) = spans {
                                view.set_spans(spans, cx);
                            }
                            view
                        });
                        let tab = TabId::Outside(path.clone());
                        let subscription = cx.subscribe(&view, move |this, _, event, cx| {
                            this.outside_code_event(&tab, event, cx);
                        });
                        ready.outside.push(OutsideTab {
                            path: path.clone(),
                            view,
                            source: source.clone(),
                            _subscription: subscription,
                        });
                        this.show_outside_jump(path, line, source, cx);
                    }
                    Err(error) => {
                        eprintln!(
                            "{}",
                            t_args(
                                "definition.read_failed",
                                &[
                                    ("path", &path.display()),
                                    ("error", &format_args!("{error:#}")),
                                ],
                            )
                        );
                        this.note = Some(BannerSpec::note(t("definition.unreadable")));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn outside_code_event(
        &mut self,
        tab: &TabId,
        event: &CodeViewEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            CodeViewEvent::Pressed {
                position,
                modifiers,
            } => {
                self.caret_pressed(tab.clone(), Some(*position), modifiers.secondary(cx), cx);
            }
            CodeViewEvent::Hovered { position, point } => {
                let hover = u32::try_from(position.line).ok().map(|line| HoverPosition {
                    line,
                    byte: position.column,
                });
                self.hover_at(tab, hover, *point, cx);
            }
            CodeViewEvent::HoverEnded => self.hover_ended(tab, cx),
        }
    }

    fn show_outside_jump(
        &mut self,
        path: PathBuf,
        line: usize,
        source: TabId,
        cx: &mut Context<Self>,
    ) {
        let requested_path = path.clone();
        let requested_source = source.clone();
        if !self.guard_write(
            format!("jump-outside-{path:?}-{line}"),
            move |this, cx| this.show_outside_jump(requested_path, line, requested_source, cx),
            cx,
        ) {
            return;
        }
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if let Some(tab) = ready.outside.iter_mut().find(|tab| tab.path == path) {
            tab.source = source;
            tab.view
                .update(cx, |view, cx| view.scroll_to_line(line, cx));
            self.select_tab(TabId::Outside(path.clone()), cx);
            self.set_cursor(TabId::Outside(path), Some(Position::new(line, 0)), cx);
        }
    }

    pub(super) fn select_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        let requested = tab.clone();
        if !self.guard_write(
            format!("tab-{tab:?}"),
            move |this, cx| this.select_tab(requested, cx),
            cx,
        ) {
            return;
        }
        self.clear_note(cx);
        self.clear_all_hover(cx);
        self.deferred_navigation = None;
        match tab {
            TabId::Pr(index) => {
                if matches!(&self.state, State::Ready(ready) if index < ready.opened.files.len()) {
                    self.leave_comment_view(cx);
                }
                self.open_file(index, cx);
            }
            TabId::Outside(path) => {
                if matches!(&self.state, State::Ready(ready)
                    if ready.outside.iter().any(|tab| tab.path == path))
                {
                    self.leave_comment_view(cx);
                }
                if let State::Ready(ready) = &mut self.state
                    && ready.outside.iter().any(|tab| tab.path == path)
                {
                    invalidate_on_tab_change(
                        &self.request_id,
                        ready.active_tab(),
                        Some(TabId::Outside(path.clone())),
                    );
                    if !self.reloading
                        && let Some(worker) = &self.worker
                    {
                        worker.send(Request::DidOpen(path.clone()));
                    }
                    ready.selected_outside = Some(path);
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn close_outside(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let requested = path.clone();
        if !self.guard_write(
            format!("close-tab-{path:?}"),
            move |this, cx| this.close_outside(requested, cx),
            cx,
        ) {
            return;
        }
        self.clear_all_hover(cx);
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        ready.outside.retain(|tab| tab.path != path);
        self.history.forget_outside(&path);
        self.cursors.remove(&TabId::Outside(path.clone()));
        if let Some(worker) = &self.worker {
            worker.send(Request::DidClose(path.clone()));
        }
        let closed_active = ready.selected_outside.as_ref() == Some(&path);
        if closed_active {
            invalidate_on_tab_change(
                &self.request_id,
                Some(TabId::Outside(path)),
                ready.selected.map(TabId::Pr),
            );
            ready.selected_outside = None;
            if let Some(index) = ready.selected {
                self.open_file(index, cx);
            }
        }
        if closed_active {
            self.leave_comment_view(cx);
        }
        cx.notify();
    }

    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        self.clear_all_hover(cx);
        let Some(JumpOrigin { tab, line, caret }) = self.history.pop() else {
            return;
        };
        self.request_id.fetch_add(1, Ordering::AcqRel);
        match tab {
            TabId::Pr(index) => self.open_pr_at(
                index,
                PrJump {
                    scroll: PrScroll(line as u32),
                    caret,
                },
                cx,
            ),
            TabId::Outside(path) => {
                self.select_tab(TabId::Outside(path.clone()), cx);
                if let State::Ready(ready) = &self.state
                    && let Some(tab) = ready.selected_outside()
                {
                    tab.view.update(cx, |view, cx| {
                        view.scroll_to_line(line, cx);
                        view.select(None, cx);
                    });
                    self.set_cursor(TabId::Outside(path), Some(caret), cx);
                }
            }
        }
    }

    pub(super) fn clear_note(&mut self, cx: &mut Context<Self>) {
        if self.note.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn banner_element(&self, spec: &BannerSpec, cx: &Context<Self>) -> AnyElement {
        let mut banner = Banner::new("definition-banner", spec.label.clone());
        if spec.failed {
            banner = banner.tone(Tone::Danger);
        }
        if let Some(source) = &spec.text {
            banner = banner.text(t_args("definition.from", &[("source", source)]));
        }
        if spec.back && !self.history.is_empty() {
            let view = cx.entity();
            banner = banner.action(t("definition.back"), move |_, _, cx| {
                view.update(cx, |this, cx| this.go_back(cx));
            });
        }
        banner.into_any_element()
    }

    pub(super) fn outside_close_button(&self, path: PathBuf, cx: &Context<Self>) -> Button {
        let view = cx.entity();
        Button::new("outside-close", t("definition.close"))
            .size(Size::Sm)
            .on_click(move |_, _, cx| {
                view.update(cx, |this, cx| this.close_outside(path.clone(), cx))
            })
    }

    pub(super) fn lsp_status(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let mut bar = StatusBar::new("lsp-status");
        let historical = self.historical_lsp_label();
        if let Some(label) = &historical {
            bar = bar.start(StatusItem::badge(label.clone(), Tone::Neutral));
        } else if let Some(status) = self.worker.as_ref().and_then(Worker::snapshot) {
            bar = bar
                .start(StatusItem::badge(
                    status.label(LspLanguage::Ruby),
                    Tone::Neutral,
                ))
                .start(StatusItem::badge(
                    status.label(LspLanguage::TypeScript),
                    Tone::Neutral,
                ));
            match status.trust {
                Trust::Untrusted(Reason::NotConfigured)
                    if *status.status(LspLanguage::Ruby) == Status::Off
                        && ready.opened.pr.host == "github.com" =>
                {
                    if self.confirm_trust {
                        bar = bar
                            .start(StatusItem::text(t("definition.run_pr_code")))
                            .start(StatusItem::button(
                                "trust-allow",
                                t("definition.allow"),
                                cx.listener(|this, _, _, cx| this.set_trust(true, cx)),
                            ))
                            .start(StatusItem::button(
                                "trust-cancel",
                                t("definition.cancel"),
                                cx.listener(|this, _, _, cx| {
                                    this.confirm_trust = false;
                                    cx.notify();
                                }),
                            ));
                    } else {
                        bar = bar.start(StatusItem::button(
                            "trust-confirm",
                            t("definition.trust"),
                            cx.listener(|this, _, _, cx| {
                                this.confirm_trust = true;
                                cx.notify();
                            }),
                        ));
                    }
                }
                Trust::Untrusted(Reason::CrossRepository) => {
                    bar = bar.start(StatusItem::text(t("definition.fork")));
                }
                Trust::Untrusted(Reason::DependencyDefinition(_)) => {
                    bar = bar.start(StatusItem::text(t("definition.dependencies_changed")));
                }
                Trust::Trusted if status.source == Some(Source::Config) => {
                    bar = bar.start(StatusItem::text(t("definition.settings")));
                }
                Trust::Trusted if status.source == Some(Source::Store) => {
                    bar = bar.start(StatusItem::button(
                        "trust-remove",
                        t("definition.revoke_trust"),
                        cx.listener(|this, _, _, cx| this.set_trust(false, cx)),
                    ));
                }
                _ => {}
            }
        }
        if !self.queued_lsp.is_empty()
            || self.pending_definition == Some(self.request_id.load(Ordering::Acquire))
            || self.hover.waiting
            || self.key_hover.waiting()
            || self.deferred_navigation.is_some()
        {
            bar = bar.start(StatusItem::text("…"));
        }
        if self.trust_save_failed && historical.is_none() {
            bar = bar.start(StatusItem::badge(
                t("definition.trust_save_failed"),
                Tone::Danger,
            ));
        }
        let active_tab = ready.active_tab();
        let in_section = self.in_comment_section();
        if !in_section && self.has_openable_comment(cx) {
            bar = bar.end(
                div()
                    .id("status-open-buried")
                    .debug_selector(|| "status-open-buried".into())
                    .child(KeyHint::new("o", t("comments.open_buried"))),
            );
        }
        for (key, label) in status_hints(
            active_tab.as_ref().filter(|_| !in_section),
            self.worker.is_some() && historical.is_none(),
            in_section || !self.history.is_empty(),
        ) {
            let label = if key == Hint::Back && in_section {
                t("comments.back")
            } else {
                label
            };
            let hint = KeyHint::new(key_label(key), label);
            bar = match key {
                Hint::Back => bar.end(
                    div()
                        .id("status-back")
                        .debug_selector(|| "status-back".into())
                        .role(gpui::Role::Button)
                        .aria_label(label)
                        .focusable()
                        .tab_stop(true)
                        .cursor_pointer()
                        .child(hint)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.in_comment_section() {
                                this.back_from_comment(cx);
                            } else {
                                this.go_back(cx);
                            }
                        })),
                ),
                _ => bar.end(hint),
            };
        }
        if historical.is_some() {
            div()
                .id("lsp-off-at-version")
                .debug_selector(|| "lsp-off-at-version".into())
                .child(bar)
                .into_any_element()
        } else {
            bar.into_any_element()
        }
    }

    fn set_trust(&mut self, allow: bool, cx: &mut Context<Self>) {
        if self.viewing.is_some() {
            return;
        }
        self.clear_all_hover(cx);
        self.confirm_trust = false;
        self.trust_save_failed = false;
        self.request_id.fetch_add(1, Ordering::AcqRel);
        if self.reloading {
            self.queued_lsp.push(QueuedLsp::Trust(allow));
        } else {
            self.send_trust(allow, cx);
        }
        cx.notify();
    }

    fn send_trust(&mut self, allow: bool, cx: &mut Context<Self>) {
        let (Some(worker), State::Ready(ready)) = (&self.worker, &self.state) else {
            self.trust_save_failed = true;
            return;
        };
        let selected = match ready.active_tab() {
            Some(TabId::Pr(i)) if ready.opened.files[i].raw.has_new() => {
                Some(ready.opened.files[i].path().into())
            }
            Some(TabId::Outside(path)) => Some(path),
            _ => None,
        };
        let (reply, result) = async_channel::bounded(1);
        worker.send(Request::SetTrust {
            allow,
            selected,
            reply,
        });
        cx.spawn(async move |this, cx| {
            let failed = match result.recv().await {
                Ok(Ok(())) => false,
                Ok(Err(error)) => {
                    eprintln!(
                        "{}",
                        t_args(
                            "definition.trust_save_error",
                            &[("error", &format_args!("{error:#}"))],
                        )
                    );
                    true
                }
                Err(_) => true,
            };
            this.update(cx, |this, cx| {
                this.trust_save_failed = failed;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn flush_queued_lsp(&mut self, reloaded: bool, cx: &mut Context<Self>) {
        for request in std::mem::take(&mut self.queued_lsp) {
            match request {
                QueuedLsp::Trust(allow) => self.send_trust(allow, cx),
                QueuedLsp::Definition(mut request)
                    if request.request_id == self.request_id.load(Ordering::Acquire) =>
                {
                    let State::Ready(ready) = &self.state else {
                        continue;
                    };
                    // 再読込後も同じ文書にだけ、押したときの位置を渡す。
                    let same_document = match &request.head_blob {
                        Some(oid) => ready
                            .opened
                            .files
                            .iter()
                            .position(|file| {
                                file.raw.has_new()
                                    && &file.raw.new_oid == oid
                                    && Path::new(&file.path()) == request.path.as_path()
                            })
                            .is_some_and(|index| {
                                request.origin.tab = TabId::Pr(index);
                                true
                            }),
                        None => {
                            !reloaded && ready.outside.iter().any(|tab| tab.path == request.path)
                        }
                    };
                    if !same_document {
                        self.note = Some(BannerSpec::note(t("definition.select_again")));
                    } else if self.worker.is_none() {
                        self.note = Some(BannerSpec::note(t("definition.lsp_stopped")));
                    } else {
                        self.send_definition(request, cx);
                    }
                }
                QueuedLsp::Definition(_) => {}
            }
        }
    }
}

fn outside_name<'a>(path: &Path, paths: impl IntoIterator<Item = &'a Path>) -> String {
    let mut suffix = PathBuf::from(path.file_name().unwrap_or(path.as_os_str()));
    let others: Vec<_> = paths.into_iter().filter(|other| *other != path).collect();
    for parent in path
        .parent()
        .into_iter()
        .flat_map(|parent| parent.components().rev())
    {
        if !others.iter().any(|other| other.ends_with(&suffix)) {
            break;
        }
        suffix = Path::new(parent.as_os_str()).join(suffix);
    }
    suffix.to_string_lossy().into_owned()
}

type OutsideContent = (String, Option<Vec<Vec<Span>>>);

fn read_outside(root: &Path, path: &Path) -> Result<OutsideContent> {
    let text = read_worktree_text(root, path, OUTSIDE_LIMIT)?;
    let spans = Language::from_path(&path.to_string_lossy())
        .map(|language| Syntax::new(language).highlight(&text));
    Ok((text, spans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use gpui::{TestAppContext, VisualTestContext, point, px};
    use hunk_review_core::config::{Config, Dirs};
    use hunk_review_core::hunk::{FileChange, Mode as FileMode, RawEntry, Status as Change};
    use hunk_review_core::lsp::HoverInfo;
    use hunk_review_core::pr::{self, Gh, PrInfo};
    use hunk_review_core::proc::Runner;
    use hunk_review_core::repo::{Git, Repo};
    use hunk_review_core::session::{Context as Session, Opened};
    use lievre_gpui::core::code::Position;
    use lievre_gpui::core::theme::{Mode, Theme};
    use lievre_gpui::tokens::SCHEMES;
    use lievre_gpui::ui::LievreTheme;

    use crate::diff_mode::tests::TempDir;
    use crate::history::JumpHistory;
    use crate::lsp_worker::{HoverReply, HoverRequest};
    use crate::review::hover::diff_hover_position;
    use crate::review_progress::FileProgress;
    use lievre_gpui::core::diff::{FileDiff, Kind, Row};

    fn hover_review(temp: &Path, worker: Worker, cx: &mut Context<Review>) -> Review {
        let pr = pr::parse("owner/repo#1", || unreachable!()).unwrap();
        let head = "1".repeat(40);
        let file = FileChange {
            raw: RawEntry {
                status: Change::Modified,
                old_mode: FileMode(0o100644),
                new_mode: FileMode(0o100644),
                old_oid: "0".repeat(40),
                new_oid: head.clone(),
                old_path: b"pr.ts".to_vec(),
                new_path: b"pr.ts".to_vec(),
            },
            hunks: Vec::new(),
            binary: false,
        };
        let progress = vec![FileProgress::new(&file, None)];
        let opened = Arc::new(
            Opened::detached(
                pr.clone(),
                PrInfo {
                    number: 1,
                    title: "Test".into(),
                    url: String::new(),
                    state: "OPEN".into(),
                    base_ref_name: "main".into(),
                    base_ref_oid: "0".repeat(40),
                    head_ref_name: "topic".into(),
                    head_ref_oid: head,
                    is_cross_repository: false,
                },
                "0".repeat(40),
                vec![file],
                Repo {
                    git_dir: temp.into(),
                },
                temp.into(),
                &temp.join("lease"),
            )
            .unwrap(),
        );
        let session = Arc::new(Session {
            dirs: Dirs {
                cache: temp.join("cache"),
                config: temp.join("config"),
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
        let path = PathBuf::from("outside.ts");
        let view = cx.new(|cx| CodeView::new("const value = 42;", None, cx));
        let tab = TabId::Outside(path.clone());
        let subscription = cx.subscribe(&view, move |this, _, event, cx| {
            this.outside_code_event(&tab, event, cx);
        });
        Review {
            state: State::Ready(Box::new(Ready {
                opened,
                tabs: vec![0],
                selected: Some(0),
                files: Default::default(),
                outside: vec![OutsideTab {
                    path: path.clone(),
                    view,
                    source: TabId::Pr(0),
                    _subscription: subscription,
                }],
                selected_outside: Some(path),
                jump_scroll: Default::default(),
                navigation: Default::default(),
                scroll_anchors: Default::default(),
                progress,
                scanning: false,
                marks: None,
                marks_error: None,
                catchup: Default::default(),
                catchup_pending: Default::default(),
            })),
            worker: Some(worker),
            ..Review::unloaded(session, pr, true)
        }
    }

    fn advance(cx: &TestAppContext, ms: u64) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(ms));
        cx.run_until_parked();
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn comparison_keys_pin_versions_paint_old_rows_and_mark_at_t(cx: &mut TestAppContext) {
        use crate::diff_mode::DiffMode;
        use crate::review::comparison::NormalDiff;
        use crate::review::{DiffView, FileCatchup, file_diff};
        use crate::review_progress::Hunks;
        use hunk_review_core::catchup::HunkState;
        use hunk_review_core::hunk::{Hunk, Layout, LineKind::*, Text};
        use hunk_review_core::interdiff::{ChangedHunk, CompareFrom, Note, PreviousDiff};
        use hunk_review_core::marks::Marks;
        use hunk_review_core::space::{Commit as ChangeCommit, NotMarkedReason};
        use hunk_review_core::timeline::{Commit, CommitState, TimelineEntry};
        use lievre_gpui::ui::{split::SplitDiff, unified::UnifiedDiff};

        let last = "2".repeat(40);
        let pinned = "3".repeat(40);
        let gap_lines = 96;
        let gap = "between\n".repeat(gap_lines);
        let tail = "after\n".repeat(128);
        let last_line = 10 + gap_lines as u32;
        let base = Text::new(
            format!("base first\na\nb\nc\nd\ne\nf\ng\nh\n{gap}base last\n{tail}").into_bytes(),
        );
        let head = Text::new(
            format!("new first\na\nb\nc\nd\ne\nf\ng\nh\n{gap}new last\n{tail}").into_bytes(),
        );
        let layout = Layout::build(
            b"pr.ts",
            &base,
            &head,
            &[
                Hunk {
                    old_start: 1,
                    old_len: 1,
                    new_start: 1,
                    new_len: 1,
                    lines: vec![Del, Add],
                },
                Hunk {
                    old_start: last_line,
                    old_len: 1,
                    new_start: last_line,
                    new_len: 1,
                    lines: vec![Del, Add],
                },
            ],
        )
        .unwrap();
        let previous = Text::new(
            format!("extra\nlast first\na\nb\nc\nlast middle\ne\nf\ng\nh\n{gap}last last\n{tail}")
                .into_bytes(),
        );
        let mut previous_lines = vec![Del, Del, Add, Context, Context, Context, Del, Add];
        previous_lines.extend(std::iter::repeat_n(Context, 4 + gap_lines));
        previous_lines.extend([Del, Add]);
        let previous_layout = Layout::build(
            b"pr.ts",
            &previous,
            &head,
            &[Hunk {
                old_start: 1,
                old_len: last_line + 1,
                new_start: 1,
                new_len: last_line,
                lines: previous_lines,
            }],
        )
        .unwrap();
        let previous = Arc::new(PreviousDiff {
            head: last.clone(),
            old: previous,
            new: head.clone(),
            layout: previous_layout,
        });
        let pinned_text = Text::new(
            format!("pinned first\na\nb\nc\npinned middle\ne\nf\ng\nh\n{gap}new last\n{tail}")
                .into_bytes(),
        );
        let pinned_layout = Layout::build(
            b"pr.ts",
            &pinned_text,
            &head,
            &[
                Hunk {
                    old_start: 1,
                    old_len: 1,
                    new_start: 1,
                    new_len: 1,
                    lines: vec![Del, Add],
                },
                Hunk {
                    old_start: 5,
                    old_len: 1,
                    new_start: 5,
                    new_len: 1,
                    lines: vec![Del, Add],
                },
            ],
        )
        .unwrap();
        let pinned_diff = Arc::new(PreviousDiff {
            head: pinned.clone(),
            old: pinned_text,
            new: head.clone(),
            layout: pinned_layout,
        });

        for mode in DiffMode::OPTIONS {
            let temp = TempDir::new();
            let (worker, _) = Worker::fake_requests();
            cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
            let (review, cx) = cx.add_window_view(|_, cx| {
                let mut review = hover_review(&temp.0, worker, cx);
                review.mode = mode;
                review.comparison.fixture.entries = Some(vec![
                    TimelineEntry::Base {
                        merge_base: "0".repeat(40),
                    },
                    TimelineEntry::Commit(Commit {
                        sha: pinned.clone(),
                        subject: "Fixture".into(),
                        state: CommitState::Current,
                        viewed: 0,
                        available: true,
                        rebased_onto_main: false,
                    }),
                ]);
                review.comparison.fixture.pinned =
                    Some((pinned.clone(), Some(pinned_diff.clone())));
                review.comparison.fixture.explanation = Some(NotMarkedReason {
                    introduced: Some(ChangeCommit {
                        sha: pinned.clone(),
                        subject: String::new(),
                    }),
                    removed: Some(ChangeCommit {
                        sha: "1".repeat(40),
                        subject: String::new(),
                    }),
                });
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                ready.selected_outside = None;
                ready.outside.clear();
                ready.marks = Some(Marks::load(&review.session.dirs, &review.pr).unwrap());
                ready.resolve_hunks(0, Hunks::Known(layout.hunks.clone()));
                ready.catchup.insert(
                    0,
                    FileCatchup::Hunks(vec![
                        HunkState::Changed {
                            from: last.clone(),
                            gone: false,
                            change: ChangedHunk {
                                hunk: 0,
                                previous: previous.clone(),
                                interdiff_hunks: vec![0],
                                current_ranges: std::iter::once(0..1).collect(),
                            },
                        },
                        HunkState::Never,
                    ]),
                );
                let normal = NormalDiff {
                    diff: file_diff(&layout, &base, &head),
                    layout: layout.clone(),
                    spans: None,
                };
                let diff = normal.diff.clone();
                let (view, subscription) = match mode {
                    DiffMode::Unified => {
                        let view = cx.new(|cx| {
                            let mut view = UnifiedDiff::new(diff, cx);
                            view.show_hunks(true, cx);
                            view
                        });
                        let subscription = cx.subscribe(&view, |_, _, _, _| {});
                        (DiffView::Unified(view, Default::default()), subscription)
                    }
                    DiffMode::Split => {
                        let view = cx.new(|cx| {
                            let mut view = SplitDiff::new(diff, cx);
                            view.show_hunks(true, cx);
                            view
                        });
                        let subscription = cx.subscribe(&view, |_, _, _, _| {});
                        (DiffView::Split(view, Default::default()), subscription)
                    }
                };
                ready.files.insert(
                    0,
                    FileState::Shown {
                        view,
                        normal: Some(Arc::new(normal)),
                        _subscription: subscription,
                    },
                );
                // The file loader puts the initial caret in the first hunk.
                review.prepare_pr_cursor(0, None, cx);
                review
            });
            let draw = |cx: &mut VisualTestContext| {
                cx.update(|window, cx| window.draw(cx).clear(cx));
            };
            let old_row = |cx: &VisualTestContext, line: Option<u32>, text: &str| {
                cx.read(|cx| {
                    let State::Ready(ready) = &review.read(cx).state else {
                        unreachable!()
                    };
                    let FileState::Shown { view, .. } = &ready.files[&0] else {
                        unreachable!()
                    };
                    assert!(view.diff(cx).rows.iter().any(|row| {
                        row.kind == Kind::Del && row.old == line && row.text == text
                    }));
                    assert!(view.diff(cx).rows.iter().any(|row| row.text == "base last"));
                });
            };
            let assert_revealed = |cx: &VisualTestContext, hunk: usize| {
                cx.read(|cx| {
                    let review = review.read(cx);
                    let State::Ready(ready) = &review.state else {
                        unreachable!()
                    };
                    let FileState::Shown { view, .. } = &ready.files[&0] else {
                        unreachable!()
                    };
                    let row = view.hunk_display_row(hunk, cx);
                    let scroll = view.scroll(cx).0.borrow();
                    let row_height = super::super::ROW;
                    let offset =
                        (f32::from(review.list_body_height(view)) / (row_height * 4.0)).round();
                    let y = f32::from(scroll.base_handle.offset().y) + row_height * row as f32;
                    let expected = row_height * offset.min(row as f32);
                    assert!((y - expected).abs() < 1.0, "hunk {hunk}: {y} vs {expected}");
                });
            };
            let count_marks = |cx: &VisualTestContext, count| {
                cx.read(|cx| {
                    let review = review.read(cx);
                    let State::Ready(ready) = &review.state else {
                        unreachable!()
                    };
                    let marks = Marks::load(&review.session.dirs, &review.pr).unwrap();
                    assert_eq!(marks.count_at(ready.opened.shown_head()), count);
                    assert_eq!(marks.count_at(&last), 0);
                });
            };
            draw(cx);
            old_row(cx, None, "last first");
            assert!(cx.debug_bounds("compare-old-number-2").is_some());
            cx.simulate_keystrokes("j");
            draw(cx);
            assert_revealed(cx, 1);
            assert!(cx.debug_bounds("compare-old-number-2").is_none());
            cx.simulate_keystrokes("k");
            draw(cx);
            assert_revealed(cx, 0);
            assert!(cx.debug_bounds("compare-old-number-2").is_some());
            cx.simulate_keystrokes("c");
            draw(cx);
            old_row(cx, Some(1), "base first");
            assert!(cx.debug_bounds("compare-old-number-2").is_none());
            cx.simulate_keystrokes("c space");
            count_marks(cx, 2);
            // Catch-up has refreshed to Viewed before the second Space.
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    let State::Ready(ready) = &mut review.state else {
                        unreachable!()
                    };
                    ready.catchup.insert(
                        0,
                        FileCatchup::Hunks(vec![
                            HunkState::Viewed {
                                last: Some(ready.opened.shown_head().to_owned()),
                            };
                            2
                        ]),
                    );
                    cx.notify();
                })
            });
            draw(cx);
            cx.simulate_keystrokes("space");
            count_marks(cx, 0);

            draw(cx);
            let row = cx.debug_bounds("timeline-version-1").unwrap().center();
            let shift = gpui::Modifiers {
                shift: true,
                ..Default::default()
            };
            cx.simulate_click(row, shift);
            draw(cx);
            assert!(cx.debug_bounds("timeline-pinned").is_some());
            // Rebuilding the timeline must leave the pinned comparison usable.
            let entries = cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.timeline = None;
                    cx.notify();
                    review.comparison.fixture.entries.take().unwrap()
                })
            });
            cx.simulate_keystrokes("c");
            draw(cx);
            cx.read(|cx| {
                assert_eq!(
                    review.read(cx).compare_from,
                    CompareFrom::Pinned(pinned.clone())
                )
            });
            old_row(cx, None, "pinned first");
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.set_cursor(TabId::Pr(0), Some(Position::new(4, 0)), cx);
                })
            });
            cx.simulate_keystrokes("space");
            draw(cx);
            assert!(cx.debug_bounds("compare-not-marked").is_some());
            count_marks(cx, 0);
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.comparison.fixture.entries = Some(entries);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes("escape");
            draw(cx);
            assert!(cx.debug_bounds("compare-not-marked").is_none());
            // The pinned version already has T's last change. Split renders that
            // hunk as context, but navigation and marking still use the PR hunk.
            cx.simulate_keystrokes("n");
            draw(cx);
            assert_revealed(cx, 1);
            cx.simulate_keystrokes("space");
            count_marks(cx, 1);
            draw(cx);
            assert!(cx.debug_bounds("compare-not-marked").is_none());
            cx.simulate_keystrokes("space k");
            draw(cx);
            count_marks(cx, 0);
            assert_revealed(cx, 0);
            old_row(cx, None, "pinned first");

            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review
                        .comparison
                        .fixture
                        .entries
                        .as_mut()
                        .unwrap()
                        .truncate(1);
                    review.build_timeline(cx);
                    assert_eq!(review.pinned, None);
                    assert_eq!(review.compare_from, CompareFrom::Last);
                })
            });
            draw(cx);
            assert!(cx.debug_bounds("timeline-pinned").is_none());
            cx.simulate_keystrokes("c");
            cx.read(|cx| assert_eq!(review.read(cx).compare_from, CompareFrom::Main));
            old_row(cx, Some(1), "base first");

            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    let State::Ready(ready) = &mut review.state else {
                        unreachable!()
                    };
                    ready.catchup.insert(
                        0,
                        FileCatchup::Hunks(vec![
                            HunkState::Note(Note::PreviousVersionUnavailable),
                            HunkState::Changed {
                                from: pinned.clone(),
                                gone: false,
                                change: ChangedHunk {
                                    hunk: 1,
                                    previous: pinned_diff.clone(),
                                    interdiff_hunks: Vec::new(),
                                    current_ranges: std::iter::once(last_line - 1..last_line)
                                        .collect(),
                                },
                            },
                        ]),
                    );
                    cx.notify();
                })
            });
            cx.simulate_keystrokes("c");
            draw(cx);
            assert!(cx.debug_bounds("compare-unavailable").is_some());
            old_row(cx, Some(1), "base first");
            cx.simulate_keystrokes("j space");
            draw(cx);
            assert_revealed(cx, 1);
            count_marks(cx, 1);
            assert!(cx.debug_bounds("compare-not-marked").is_none());
        }
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn timeline_switches_hunks_and_suspends_lsp(cx: &mut TestAppContext) {
        use hunk_review_core::catchup::HunkState;
        use hunk_review_core::i18n::t_args;
        use hunk_review_core::marks::{MarkTarget, Marks};
        use hunk_review_core::session::FileView;
        use hunk_review_core::timeline::{CommitState, TimelineEntry};
        use std::process::Command;

        hunk_review_core::i18n::set_test_locale("ja");
        let temp = TempDir::new();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(&temp.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        let commit = |file: &str, text: &str| {
            std::fs::write(temp.0.join(file), format!("{text}\n")).unwrap();
            git(&["add", file]);
            git(&["commit", "-m", text]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-b", "main"]);
        let base = commit("pr.ts", "const value = 0;");
        git(&["switch", "-c", "gone"]);
        let gone = commit("gone.ts", "const other = 1;");
        git(&["switch", "-c", "topic", "main"]);
        let first = commit("pr.ts", "const value = 1;");
        let second = commit("pr.ts", "const value = 2;");
        let head = commit("z.ts", "const latest = 3;");

        let (worker, requests) = Worker::fake_requests();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| {
            let mut review = hover_review(&temp.0, worker, cx);
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            let opened = Arc::get_mut(&mut ready.opened).unwrap();
            opened.repo.git_dir = temp.0.join(".git");
            opened.info.base_ref_oid = base.clone();
            opened.info.head_ref_oid = head.clone();
            opened.merge_base = base.clone();
            let session = &review.session;
            let files = |oid: &str| {
                opened
                    .repo
                    .diff(&session.runner, &session.git, &base, oid)
                    .unwrap()
            };
            let mut marks = Marks::load(&review.session.dirs, &review.pr).unwrap();
            for oid in [&first, &gone] {
                let file = &files(oid)[0];
                let FileView::Text { layout, .. } = opened.load_file(session, file).unwrap() else {
                    unreachable!()
                };
                marks
                    .set(
                        &session.runner,
                        &session.git,
                        MarkTarget::new(&file.path(), &layout.hunks[0]),
                        true,
                        oid,
                        &base,
                    )
                    .unwrap();
            }
            opened.files = files(&head);
            review.head = Some(ready.opened.clone());
            ready.selected_outside = None;
            ready.outside.clear();
            ready.progress = ready
                .opened
                .files
                .iter()
                .map(|file| FileProgress::new(file, Some(&marks)))
                .collect();
            ready.marks = Some(marks);
            review.open_file(0, cx);
            review.scan_progress(review.head.clone().unwrap(), vec![0, 1], cx);
            review.build_timeline(cx);
            review.classify_hunks(None, cx);
            review
        });
        cx.run_until_parked();
        let draw = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let bounds = |cx: &mut VisualTestContext, selector| cx.debug_bounds(selector).unwrap();
        draw(cx);
        assert!(
            bounds(cx, "timeline-base").center().y < bounds(cx, "timeline-version-1").center().y
        );
        assert!(
            bounds(cx, "timeline-version-3").center().y
                < bounds(cx, "timeline-version-4").center().y
        );
        // At head the Viewing pill sits on the head row.
        let badge = bounds(cx, "timeline-viewing").center();
        assert!(bounds(cx, "timeline-version-3").contains(&badge));
        assert!(cx.debug_bounds("catchup-never").is_some());
        // Compare from sits in its own bar under the Viewing line, with the compared versions.
        assert!(bounds(cx, "viewing-line").center().y < bounds(cx, "compare-bar").center().y);
        assert!(bounds(cx, "compare-bar").contains(&bounds(cx, "compare-range").center()));
        let toggle = bounds(cx, "files-toggle").center();
        cx.simulate_click(toggle, Default::default());
        cx.read(|cx| assert!(review.read(cx).files_folded));
        draw(cx);
        let toggle = bounds(cx, "files-toggle").center();
        cx.simulate_click(toggle, Default::default());
        cx.read(|cx| assert!(!review.read(cx).files_folded));
        cx.read(|cx| {
            let rows = &review.read(cx).timeline.as_ref().unwrap().entries;
            assert!(matches!(&rows[4], TimelineEntry::Commit(commit)
                if commit.sha == gone && commit.state == CommitState::Gone));
        });
        while requests.try_recv().is_ok() {}

        let row = bounds(cx, "timeline-version-2");
        cx.simulate_click(row.center(), Default::default());
        cx.run_until_parked();
        draw(cx);
        let badge = bounds(cx, "timeline-viewing").center();
        assert!(bounds(cx, "timeline-version-2").contains(&badge));
        assert!(cx.debug_bounds("catchup-never").is_none());
        assert!(cx.debug_bounds("catchup-changed").is_some());
        assert!(cx.debug_bounds("lsp-off-at-version").is_some());
        cx.read(|cx| {
            let review = review.read(cx);
            assert_eq!(review.viewing.as_deref(), Some(second.as_str()));
            assert_eq!(
                review.historical_lsp_label(),
                Some(t_args("review.lsp_off_at", &[("sha", &&second[..7])]))
            );
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert!(
                matches!(ready.catchup[&0].hunk(0), Some(HunkState::Changed { from, .. }) if from == &first)
            );
        });
        cx.simulate_keystrokes("escape f12 K");
        cx.run_until_parked();
        assert!(requests.try_recv().is_err());
        cx.simulate_keystrokes("space");
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds("catchup-changed").is_none());
        assert!(cx.debug_bounds("catchup-viewed-hidden").is_some());
        cx.read(|cx| {
            let review = review.read(cx);
            let marks = Marks::load(&review.session.dirs, &review.pr).unwrap();
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let target = MarkTarget::new("pr.ts", &ready.progress[0].hunks.spans().unwrap()[0]);
            assert_eq!(marks.viewed_heads(&target)[0].0, second);
            assert_eq!(marks.count_at(&head), 0);
        });

        for (keys, expected) in [
            (".", Some(gone.as_str())),
            (".", None),
            (",", Some(gone.as_str())),
            (",", Some(second.as_str())),
            (". .", None),
        ] {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
            cx.read(|cx| assert_eq!(review.read(cx).viewing.as_deref(), expected));
        }
        draw(cx);
        assert!(cx.debug_bounds("lsp-off-at-version").is_none());
        let badge = bounds(cx, "timeline-viewing").center();
        assert!(bounds(cx, "timeline-version-3").contains(&badge));
        // The Gone snapshot has a different file. Select a TypeScript hunk to exercise F12 at head.
        cx.update(|_, cx| review.update(cx, |review, cx| review.open_file(0, cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("f12");
        assert!(
            requests
                .try_iter()
                .any(|request| matches!(request, Request::Definition { .. }))
        );
    }

    fn hover_reply(request: &HoverRequest) -> HoverReply {
        HoverReply {
            request_id: request.request_id,
            outcome: Ok(Some(HoverInfo {
                markdown: "value".into(),
                plain: false,
            })),
        }
    }

    #[gpui::test]
    fn stage4_key_followup_back_clears_outside_selection(cx: &mut TestAppContext) {
        use lievre_gpui::core::code::Selection;

        let temp = TempDir::new();
        let (worker, _) = Worker::fake_requests();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| hover_review(&temp.0, worker, cx));
        let origin = TabId::Outside("outside.ts".into());
        let caret = Position::new(0, 2);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                let view = ready.selected_outside().unwrap().view.clone();
                view.update(cx, |view, cx| {
                    view.select(
                        Some(Selection {
                            anchor: Position::new(0, 0),
                            head: Position::new(0, 5),
                        }),
                        cx,
                    )
                });
                ready.files.insert(0, FileState::Binary);
                review.history.push(JumpOrigin {
                    tab: origin.clone(),
                    line: 0,
                    caret,
                });
                review.open_file(0, cx);
            });
        });
        cx.simulate_keystrokes("ctrl--");
        cx.read(|cx| {
            let review = review.read(cx);
            assert_eq!(review.active_caret(), Some((origin, caret)));
            assert!(review.caret_is_selection(cx));
        });
    }

    #[gpui::test]
    fn stage4_delete_press_space_marks_the_clicked_hunk(cx: &mut TestAppContext) {
        use crate::diff_mode::DiffMode;
        use crate::review::{DiffView, file_diff};
        use crate::review_progress::Hunks;
        use hunk_review_core::hunk::{Hunk, Layout, LineKind::*, Text};
        use hunk_review_core::marks::Marks;
        use lievre_gpui::ui::{split::SplitDiff, unified::UnifiedDiff};

        for mode in DiffMode::OPTIONS {
            let temp = TempDir::new();
            let (worker, requests) = Worker::fake_requests();
            cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
            let (review, cx) = cx.add_window_view(|_, cx| {
                let mut review = hover_review(&temp.0, worker, cx);
                let before = Text::new(b"old1\na\nb\nc\nd\nremove\nz\n".to_vec());
                let after = Text::new(b"new1\na\nb\nc\nd\nz\n".to_vec());
                let git_hunks = [
                    Hunk {
                        old_start: 1,
                        old_len: 1,
                        new_start: 1,
                        new_len: 1,
                        lines: vec![Del, Add],
                    },
                    Hunk {
                        old_start: 5,
                        old_len: 3,
                        new_start: 5,
                        new_len: 2,
                        lines: vec![Context, Del, Context],
                    },
                ];
                let layout = Layout::build(b"pr.ts", &before, &after, &git_hunks).unwrap();
                let diff = file_diff(&layout, &before, &after);
                let (view, subscription) = match mode {
                    DiffMode::Unified => {
                        let view = cx.new(|cx| UnifiedDiff::new(diff, cx));
                        let subscription = cx.subscribe(&view, |_, _, _, _| {});
                        (DiffView::Unified(view, Default::default()), subscription)
                    }
                    DiffMode::Split => {
                        let view = cx.new(|cx| SplitDiff::new(diff, cx));
                        let subscription = cx.subscribe(&view, |_, _, _, _| {});
                        (DiffView::Split(view, Default::default()), subscription)
                    }
                };
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                ready.marks = Some(Marks::load(&review.session.dirs, &review.pr).unwrap());
                ready.resolve_hunks(0, Hunks::Known(layout.hunks));
                ready.selected_outside = None;
                ready.files.insert(
                    0,
                    FileState::Shown {
                        view,
                        normal: None,
                        _subscription: subscription,
                    },
                );
                review
            });
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.pr_caret_pressed(TabId::Pr(0), Position::new(6, 0), None, true, cx);
                    review.restore_caret_after_press(cx);
                })
            });
            cx.read(|cx| {
                let review = review.read(cx);
                assert_eq!(
                    review.active_caret(),
                    Some((TabId::Pr(0), Position::new(4, 0)))
                );
                assert!(!review.caret_is_selection(cx));
            });
            cx.simulate_keystrokes("space");
            cx.read(|cx| {
                let State::Ready(ready) = &review.read(cx).state else {
                    unreachable!()
                };
                assert_eq!(ready.viewed(0), [false, true]);
            });
            assert!(
                !requests
                    .try_iter()
                    .any(|request| matches!(request, Request::Definition { .. }))
            );
        }
    }

    #[gpui::test]
    fn stage4_key_fixes_navigation_and_selection(cx: &mut TestAppContext) {
        use crate::review::DiffView;
        use crate::review_progress::Hunks;
        use hunk_review_core::hunk::{Layout, Text};
        use lievre_gpui::core::code::Selection;
        use lievre_gpui::ui::unified::UnifiedDiff;

        let temp = TempDir::new();
        let (worker, requests) = Worker::fake_requests();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| {
            let mut review = hover_review(&temp.0, worker, cx);
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            let base = Text::new(b"a\nb\nold\nc\na\nb\nold2\n".to_vec());
            let head = Text::new(b"a\nb\nnew\nc\na\nb\nnew2\n".to_vec());
            let diff = lievre_gpui::core::diff::diff(
                "a\nb\nold\nc\na\nb\nold2\n",
                "a\nb\nnew\nc\na\nb\nnew2\n",
                0,
            );
            let span = Layout::whole(b"pr.ts", &base, &head).hunks.remove(0);
            for index in 0..3 {
                if index > 0 {
                    let opened = Arc::get_mut(&mut ready.opened).unwrap();
                    let mut file = opened.files[0].clone();
                    file.raw.new_path = format!("{index}.ts").into_bytes();
                    file.binary = index == 1;
                    ready.progress.push(FileProgress::new(&file, None));
                    opened.files.push(file);
                }
                let state = if index == 1 {
                    FileState::Binary
                } else {
                    ready.resolve_hunks(index, Hunks::Known(vec![span.clone(), span.clone()]));
                    let view = cx.new(|cx| UnifiedDiff::new(diff.clone(), cx));
                    let subscription = cx.subscribe(&view, |_, _, _, _| {});
                    FileState::Shown {
                        view: DiffView::Unified(view, Default::default()),
                        normal: None,
                        _subscription: subscription,
                    }
                };
                ready.files.insert(index, state);
            }
            ready.selected_outside = None;
            review
        });
        let tab = TabId::Pr(0);
        let assert_caret = |cx: &VisualTestContext, tab, line, byte| {
            assert_eq!(
                cx.read(|cx| review.read(cx).active_caret()),
                Some((tab, Position::new(line, byte)))
            );
        };
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.caret_pressed(tab.clone(), Some(Position::new(1, 0)), false, cx);
            })
        });
        cx.simulate_keystrokes("j");
        assert_caret(cx, tab.clone(), 2, 0);
        cx.simulate_keystrokes("]");
        assert!(cx.read(|cx| review.read(cx).active_caret().is_none()));
        cx.simulate_keystrokes("n");
        assert_caret(cx, TabId::Pr(2), 2, 0);
        cx.update(|_, cx| {
            review.update(cx, |review, _| {
                review.history.push(JumpOrigin {
                    tab: tab.clone(),
                    line: 0,
                    caret: Position::new(6, 2),
                });
            })
        });
        cx.simulate_keystrokes("ctrl--");
        assert_caret(cx, tab.clone(), 6, 2);
        cx.simulate_keystrokes("k");
        assert_caret(cx, tab.clone(), 2, 0);
        let view = cx.read(|cx| {
            let State::Ready(ready) = &review.read(cx).state else {
                unreachable!()
            };
            let Some(FileState::Shown {
                view: DiffView::Unified(view, ..),
                ..
            }) = ready.files.get(&0)
            else {
                unreachable!()
            };
            view.clone()
        });
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.select(
                    Some(Selection {
                        anchor: Position::new(0, 0),
                        head: Position::new(1, 1),
                    }),
                    cx,
                )
            });
        });
        cx.simulate_keystrokes("right");
        assert_caret(cx, tab.clone(), 2, 1);
        assert!(cx.read(|cx| review.read(cx).caret_is_selection(cx)));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.select(Some(Selection::caret(Position::new(2, 1))), cx)
            });
            review.update(cx, |review, cx| {
                review.pr_caret_pressed(tab.clone(), Position::new(2, 1), None, true, cx);
                review.restore_caret_after_press(cx);
            })
        });
        assert_caret(cx, tab, 2, 1);
        assert!(cx.read(|cx| view.read(cx).selection().unwrap().is_empty()));
        assert!(
            !requests
                .try_iter()
                .any(|request| matches!(request, Request::Definition { .. }))
        );
    }

    #[gpui::test]
    fn stage4_keys_review_in_both_views(cx: &mut TestAppContext) {
        hunk_review_core::i18n::set_test_locale("ja");
        use gpui::Focusable;
        use hunk_review_core::hunk::{Hunk, LineKind::*};
        use hunk_review_core::lsp::Target;
        use hunk_review_core::marks::Marks;
        use std::process::Command;

        use crate::diff_mode::DiffMode;
        use crate::lsp_worker::Definition;
        use crate::review::DiffView;

        for mode in DiffMode::OPTIONS {
            let temp = TempDir::new();
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(&temp.0)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{:?}: {}",
                    args,
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8(output.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "--bare", "."]);
            let context = "same\n".repeat(28);
            let tail = "tail\n".repeat(40);
            std::fs::write(
                temp.0.join("base.txt"),
                format!("old\nkept\nobsolete\n\n{context}old_tail\n{tail}"),
            )
            .unwrap();
            std::fs::write(
                temp.0.join("head.txt"),
                format!("\t\u{3042}_x()\nkept\n\n{context}new_tail\n{tail}"),
            )
            .unwrap();
            std::fs::write(temp.0.join("definition.ts"), "export function value() {}\n").unwrap();
            let old_oid = git(&["--git-dir=.", "hash-object", "-w", "base.txt"]);
            let new_oid = git(&["--git-dir=.", "hash-object", "-w", "head.txt"]);
            let (worker, requests) = Worker::fake_requests();
            cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
            let (review, cx) = cx.add_window_view(|_, cx| {
                let mut review = hover_review(&temp.0, worker, cx);
                review.mode = mode;
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                ready.selected_outside = None;
                let opened = Arc::get_mut(&mut ready.opened).unwrap();
                let file = &mut opened.files[0];
                file.raw.old_oid = old_oid;
                file.raw.new_oid = new_oid;
                file.hunks = vec![
                    Hunk {
                        old_start: 1,
                        old_len: 4,
                        new_start: 1,
                        new_len: 3,
                        lines: vec![Del, Add, Context, Del, Context],
                    },
                    Hunk {
                        old_start: 33,
                        old_len: 1,
                        new_start: 32,
                        new_len: 1,
                        lines: vec![Del, Add],
                    },
                ];
                let mut second = file.clone();
                second.raw.old_path = b"second.ts".to_vec();
                second.raw.new_path = b"second.ts".to_vec();
                opened.files.push(second);
                ready.marks = Some(Marks::load(&review.session.dirs, &review.pr).unwrap());
                ready.progress = opened
                    .files
                    .iter()
                    .map(|file| FileProgress::new(file, ready.marks.as_ref()))
                    .collect();
                review
            });
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    let State::Ready(ready) = &review.state else {
                        unreachable!()
                    };
                    review.scan_progress(ready.opened.clone(), vec![0, 1], cx);
                    review.open_file(0, cx);
                })
            });
            cx.run_until_parked();
            let file0 = TabId::Pr(0);
            let file1 = TabId::Pr(1);
            let assert_caret = |cx: &VisualTestContext, tab: &TabId, line, column| {
                cx.read(|cx| {
                    assert_eq!(
                        review.read(cx).active_caret().as_ref(),
                        Some(&(tab.clone(), Position::new(line, column)))
                    )
                });
            };
            let shown = |cx: &gpui::App| {
                let State::Ready(ready) = &review.read(cx).state else {
                    unreachable!()
                };
                let Some(FileState::Shown { view, .. }) = ready.files.get(&0) else {
                    panic!("diff did not load")
                };
                view.clone()
            };
            cx.update(|window, cx| {
                let focus = match shown(cx) {
                    DiffView::Unified(view, ..) => view.focus_handle(cx),
                    DiffView::Split(view, ..) => view.focus_handle(cx),
                };
                window.focus(&focus, cx);
            });
            assert_caret(cx, &file0, 0, 1);
            cx.simulate_keystrokes("j space");
            assert_caret(cx, &file0, 31, 0);
            cx.update(|window, cx| {
                use super::super::ROW;

                window.draw(cx).clear(cx);
                let (row, scroll) = match shown(cx) {
                    DiffView::Unified(view, ..) => {
                        let view = view.read(cx);
                        (view.diff().hunks[1].rows.start, view.scroll.clone())
                    }
                    DiffView::Split(view, ..) => {
                        let view = view.read(cx);
                        (view.band(1).start, view.scroll.clone())
                    }
                };
                let scroll = &scroll.0.borrow().base_handle;
                let height = f32::from(scroll.bounds().size.height);
                let y = f32::from(scroll.offset().y) + ROW * row as f32;
                assert!(height > 0.0);
                assert!(
                    (y - height / 4.0).abs() <= ROW / 2.0 + 2.0,
                    "{y} vs {height}/4"
                );
            });
            cx.read(|cx| {
                let review = review.read(cx);
                let State::Ready(ready) = &review.state else {
                    unreachable!()
                };
                let saved = Marks::load(&review.session.dirs, &review.pr).unwrap();
                let file = &ready.opened.files[0];
                let hunk = &ready.progress[0].hunks.spans().unwrap()[1];
                assert!(saved.is_viewed(&hunk_review_core::marks::MarkTarget::new(
                    &file.path(),
                    hunk
                )));
            });
            cx.simulate_keystrokes("n");
            assert_caret(cx, &file1, 0, 1);
            cx.simulate_keystrokes("k");
            assert_caret(cx, &file0, 31, 0);
            cx.simulate_keystrokes("] [ right down down");
            assert_caret(cx, &file0, 2, 0);
            assert!(cx.read(|cx| review.read(cx).caret_is_selection(cx)));
            cx.simulate_keystrokes("up up");
            assert_caret(cx, &file0, 0, 4);
            cx.simulate_keystrokes("f12");
            let request = requests
                .try_iter()
                .find(|request| matches!(request, Request::Definition { .. }))
                .unwrap();
            let Request::Definition {
                line,
                utf16_col,
                request_id,
                reply,
                ..
            } = request
            else {
                unreachable!()
            };
            assert_eq!((line, utf16_col), (0, 2));
            reply
                .try_send(Definition {
                    request_id,
                    outcome: DefinitionOutcome::Complete(Ok(vec![Target::InRepo {
                        path: "definition.ts".into(),
                        line: 0,
                        character: 0,
                    }])),
                })
                .unwrap_or_else(|_| panic!("definition reply closed"));
            cx.run_until_parked();
            let definition = TabId::Outside("definition.ts".into());
            assert_caret(cx, &definition, 0, 0);
            cx.simulate_keystrokes("K");
            let request = requests
                .try_iter()
                .find_map(|request| match request {
                    Request::Hover(request) => Some(request),
                    _ => None,
                })
                .unwrap();
            assert!(request.start);
            assert_eq!(request.path, Path::new("definition.ts"));
            assert_eq!(request.position, HoverPosition { line: 0, byte: 0 });
            request
                .reply
                .try_send(hover_reply(&request))
                .unwrap_or_else(|_| panic!("hover reply closed"));
            cx.run_until_parked();
            assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_some()));
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.hover_at(
                        &definition,
                        Some(HoverPosition { line: 0, byte: 1 }),
                        point(px(10.0), px(10.0)),
                        cx,
                    );
                    review.hover_ended(&definition, cx);
                })
            });
            assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_some()));
            cx.simulate_keystrokes("escape");
            assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_none()));
            for (outcome, label) in [
                (Ok(None), "\u{306a}\u{3057}"),
                (Err(anyhow::anyhow!("timeout")), "\u{5931}\u{6557}"),
            ] {
                cx.simulate_keystrokes("K");
                let request = requests
                    .try_iter()
                    .find_map(|request| match request {
                        Request::Hover(request) => Some(request),
                        _ => None,
                    })
                    .unwrap();
                request
                    .reply
                    .try_send(HoverReply {
                        request_id: request.request_id,
                        outcome,
                    })
                    .unwrap_or_else(|_| panic!("hover reply closed"));
                cx.run_until_parked();
                assert!(cx.read(|cx| {
                    review
                        .read(cx)
                        .note
                        .as_ref()
                        .is_some_and(|note| note.label == label)
                }));
                cx.simulate_keystrokes("escape");
                assert!(cx.read(|cx| review.read(cx).note.is_none()));
            }
            cx.simulate_keystrokes("ctrl--");
            assert_caret(cx, &file0, 0, 4);
            cx.simulate_keystrokes("v");
            cx.read(|cx| {
                let review = review.read(cx);
                let wanted = DiffMode::OPTIONS[1 - mode.selected()];
                assert_eq!(review.mode, wanted);
                assert_eq!(
                    crate::diff_mode::load(&review.session.dirs.state.join("diff-mode")),
                    wanted
                );
                assert!(matches!(
                    (wanted, shown(cx)),
                    (DiffMode::Unified, DiffView::Unified(..))
                        | (DiffMode::Split, DiffView::Split(..))
                ));
            });
            cx.simulate_keystrokes("ctrl-shift-tab");
            assert_caret(cx, &definition, 0, 0);
            cx.simulate_keystrokes("ctrl-w ctrl-tab");
            assert_caret(cx, &file1, 0, 1);
            cx.read(|cx| {
                let State::Ready(ready) = &review.read(cx).state else {
                    unreachable!()
                };
                assert!(
                    ready
                        .outside
                        .iter()
                        .all(|tab| tab.path != Path::new("definition.ts"))
                );
            });
        }
    }

    #[gpui::test]
    fn hover_debounces_code_events_ignores_late_answers_and_clears_on_end(cx: &mut TestAppContext) {
        let temp = TempDir::new();
        let (worker, mut take_hover) = Worker::fake_hover();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| hover_review(&temp.0, worker, cx));
        let code = cx.read(|cx| {
            let State::Ready(ready) = &review.read(cx).state else {
                unreachable!()
            };
            ready.selected_outside().unwrap().view.clone()
        });
        let emit = |cx: &mut VisualTestContext, event: CodeViewEvent| {
            cx.update(|_, cx| code.update(cx, |_, cx| cx.emit(event)));
            cx.run_until_parked();
        };
        let hovered = |byte| CodeViewEvent::Hovered {
            position: Position::new(0, byte),
            point: point(px(400.0), px(100.0)),
        };
        emit(cx, hovered(6));
        advance(cx, 200);
        emit(cx, hovered(7));
        advance(cx, 299);
        assert!(take_hover().is_none());
        advance(cx, 1);
        let first = take_hover().unwrap();
        assert_eq!(first.position, HoverPosition { line: 0, byte: 7 });
        assert!(!first.start);
        emit(cx, hovered(8));
        assert!(first.reply.try_send(hover_reply(&first)).is_err());
        advance(cx, 300);
        let latest = take_hover().unwrap();
        assert_ne!(first.request_id, latest.request_id);
        assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_none()));
        latest.reply.try_send(hover_reply(&latest)).unwrap();
        cx.run_until_parked();
        assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_some()));
        emit(cx, CodeViewEvent::HoverEnded);
        assert!(cx.read(|cx| review.read(cx).hover_element(cx).is_none()));
    }

    #[gpui::test]
    fn hover_uses_only_head_diff_positions(cx: &mut TestAppContext) {
        let temp = TempDir::new();
        let (worker, mut take_hover) = Worker::fake_hover();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| hover_review(&temp.0, worker, cx));
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                ready.selected_outside = None;
                cx.notify();
            })
        });
        for (left, new) in [(false, None), (true, Some(4)), (false, Some(4))] {
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.hover_at(
                        &TabId::Pr(0),
                        diff_hover_position(left, new, 1),
                        gpui::Point::default(),
                        cx,
                    );
                })
            });
            advance(cx, 300);
            let request = take_hover();
            if !left && new.is_some() {
                let request = request.unwrap();
                assert_eq!(request.path, Path::new("pr.ts"));
                assert_eq!(request.position, HoverPosition { line: 3, byte: 1 });
            } else {
                assert!(request.is_none());
            }
        }
    }

    #[test]
    fn status_hints_list_only_available_keys() {
        let pr = TabId::Pr(0);
        let outside = TabId::Outside("other.ts".into());
        let hints = |tab, back| {
            status_hints(Some(tab), true, back)
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hints(&pr, false),
            [Hint::Hunk, Hint::Mark, Hint::Definition, Hint::Hover]
        );
        assert_eq!(
            hints(&outside, true),
            [Hint::Definition, Hint::Hover, Hint::Back, Hint::Close]
        );
        assert_eq!(key_label(Hint::Definition), "F12");
        assert_eq!(
            key_label(Hint::Back),
            if cfg!(target_os = "macos") {
                "⌃-"
            } else {
                "Ctrl+-"
            }
        );
        assert_eq!(
            key_label(Hint::Close),
            if cfg!(target_os = "macos") {
                "⌃W"
            } else {
                "Ctrl+W"
            }
        );
    }

    #[test]
    fn status_hints_hide_f12_without_worker() {
        let pr = TabId::Pr(0);
        let keys = |back| {
            status_hints(Some(&pr), false, back)
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(false), [Hint::Hunk, Hint::Mark]);
        assert_eq!(keys(true), [Hint::Hunk, Hint::Mark, Hint::Back]);
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn status_bar_hides_back_until_history_has_an_entry(cx: &mut TestAppContext) {
        let temp = TempDir::new();
        let (worker, _take_hover) = Worker::fake_hover();
        cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
        let (review, cx) = cx.add_window_view(|_, cx| hover_review(&temp.0, worker, cx));
        assert!(cx.debug_bounds("status-back").is_none());
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.history.push(JumpOrigin {
                    tab: TabId::Pr(0),
                    line: 0,
                    caret: Position::new(0, 0),
                });
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("status-back").is_some());
    }

    #[test]
    fn outside_labels_add_only_the_parent_components_needed_for_collisions() {
        let paths = [
            "index.d.ts",
            "packages/a/types/index.d.ts",
            "packages/b/types/index.d.ts",
            "lib/index.d.ts",
            "src/other.ts",
        ]
        .map(Path::new);
        let names = paths.map(|path| outside_name(path, paths));
        assert_eq!(
            names,
            [
                "index.d.ts",
                "a/types/index.d.ts",
                "b/types/index.d.ts",
                "lib/index.d.ts",
                "other.ts"
            ]
        );
        assert_eq!(outside_name(paths[1], [paths[1]]), "index.d.ts");
    }

    fn pressed_definition(request_id: u64, tab: TabId, line: usize) -> DefinitionRequest {
        DefinitionRequest {
            path: "first.ts".into(),
            head_blob: Some("head-blob".into()),
            press: Press { line: 24, col: 3 },
            request_id,
            origin: JumpOrigin {
                tab,
                line,
                caret: Position::new(line + 1, 3),
            },
        }
    }

    #[test]
    fn switching_tabs_discards_a_late_definition_reply_even_after_switching_back() {
        let latest = AtomicU64::new(1);
        let first = TabId::Pr(0);
        let other = TabId::Outside("other.ts".into());
        let request = pressed_definition(latest.load(Ordering::Acquire), first.clone(), 17);
        invalidate_on_tab_change(&latest, Some(first.clone()), Some(other.clone()));
        invalidate_on_tab_change(&latest, Some(other), Some(first));
        assert!(
            request
                .current_origin(latest.load(Ordering::Acquire))
                .is_none()
        );
    }

    #[test]
    fn accepted_definition_keeps_the_tab_and_line_from_the_press() {
        let latest = AtomicU64::new(1);
        let tab = TabId::Pr(0);
        let request = pressed_definition(latest.load(Ordering::Acquire), tab.clone(), 17);
        invalidate_on_tab_change(&latest, Some(tab.clone()), Some(tab.clone()));
        let origin = request
            .current_origin(latest.load(Ordering::Acquire))
            .unwrap();
        let mut history = JumpHistory::default();
        history.push(origin);
        assert_eq!(
            history.pop(),
            Some(JumpOrigin {
                tab,
                line: 17,
                caret: Position::new(18, 3)
            })
        );
    }

    #[test]
    fn history_resolves_the_head_line_after_diff_rows_move() {
        let row = |old, new: Option<u32>| Row {
            kind: if new.is_some() {
                Kind::Context
            } else {
                Kind::Del
            },
            old,
            new,
            text: String::new(),
            hunk: None,
        };
        let before = [
            row(Some(1), Some(1)),
            row(Some(2), None),
            row(Some(3), Some(2)),
        ];
        let mut history = JumpHistory::default();
        history.push(JumpOrigin {
            tab: TabId::Pr(1),
            line: head_line_at_row(&before, 1),
            caret: Position::new(1, 0),
        });
        history.reload();
        history.remap_pr(|index| index.checked_sub(1));
        let JumpOrigin { tab, line, .. } = history.pop().unwrap();
        assert_eq!((tab, line), (TabId::Pr(0), 1));

        let after = FileDiff {
            rows: vec![
                row(Some(1), Some(1)),
                row(Some(2), Some(2)),
                row(Some(3), None),
            ],
            hunks: Vec::new(),
        };
        assert_eq!(PrScroll(line as u32).row(&after), Some(1));
        assert_eq!(head_line_at_row(&after.rows, 2), 1);
    }

    #[test]
    fn press_uses_the_byte_column_to_find_the_utf16_column() {
        let press = Press::new(3, "a\u{3042}😀".len(), "a\u{3042}😀z").unwrap();
        assert_eq!((press.line, press.col), (3, 4));
        assert!(Press::new(3, 2, "a\u{3042}").is_none());
    }

    /// Stage 3's completion condition, without a window: a press (line and byte column) becomes
    /// a UTF-16 position, a real typescript-language-server answers, `route_reply` picks the
    /// tab, and the history takes the way back. Skips without the server on PATH.
    #[test]
    fn a_press_jumps_to_a_definition_in_the_repo() {
        use crate::diff_mode::tests::TempDir;
        use hunk_review_core::config::{Config, Dirs};
        use hunk_review_core::lsp::{LspManager, Target, TrustInput};
        use hunk_review_core::proc::Runner;

        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs_tmp = TempDir::new();
        let dirs = Dirs {
            cache: dirs_tmp.0.join("cache"),
            state: dirs_tmp.0.join("state"),
            config: dirs_tmp.0.join("config"),
        };
        let worktree = dirs.worktrees().join("pr-1");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(dirs.empty()).unwrap();
        let runner = Runner::with(
            Some(&path),
            std::slice::from_ref(&dirs.cache),
            dirs.empty(),
            None,
        );
        if runner.resolve("typescript-language-server").is_err()
            || runner.resolve("node").is_err()
            || !std::env::var_os("HUNK_REVIEW_TSSERVER").is_some_and(|tsserver| {
                Path::new(&tsserver).is_absolute() && Path::new(&tsserver).is_file()
            })
        {
            println!(
                "skip: typescript-language-server, node, or absolute HUNK_REVIEW_TSSERVER missing"
            );
            return;
        }
        std::fs::write(
            worktree.join("tsconfig.json"),
            r#"{"compilerOptions":{"module":"commonjs"}}"#,
        )
        .unwrap();
        // 'あ' is 3 UTF-8 bytes and 1 UTF-16 unit: the byte column must be converted.
        let line = "const \u{3042} = value();";
        std::fs::write(
            worktree.join("a.ts"),
            format!("import {{ value }} from './b';\n{line}\n"),
        )
        .unwrap();
        std::fs::write(
            worktree.join("b.ts"),
            "export function value() { return 42; }\n",
        )
        .unwrap();
        let byte = line.find("value").unwrap() + 2;
        let press = Press::new(1, byte, line).unwrap();
        assert_eq!(press.col, "const \u{3042} = va".chars().count() as u32);

        let changed = ["a.ts".to_string()];
        let input = TrustInput {
            base: ("github.com", "o", "r"),
            trusted_repos: &[],
            is_cross_repository: false,
            changed_paths: &changed,
            changed_symlinks: &[],
        };
        let mut manager =
            LspManager::new(&runner, &worktree, &dirs, &Config::default(), &input).unwrap();
        let expected = Target::InRepo {
            path: "b.ts".into(),
            line: 0,
            character: 16,
        };
        // tsserver answers with the import itself (or an error) until its project has loaded.
        let mut asked = || manager.definition("a.ts", press.line, press.col);
        let mut last = Ok(Vec::new());
        for _ in 0..240 {
            last = asked();
            if last.as_ref().is_ok_and(|t| t.first() == Some(&expected)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let targets = last.unwrap_or_else(|e| panic!("Definition missing: {e:#}"));
        assert_eq!(targets.first(), Some(&expected));

        // b.ts is not in the PR: a tab outside it. (The way back is the history's own unit test;
        // this test does not claim it.)
        let files = ["a.ts"];
        assert_eq!(
            jump::route_reply(Ok(&targets), &files),
            Action::OpenOutside {
                path: "b.ts".into(),
                line: 0
            }
        );
        // After a push that changes b.ts too, the same press lands in a PR file: its tab.
        let both = ["a.ts".to_string(), "b.ts".to_string()];
        manager.commit_retrust(&TrustInput {
            changed_paths: &both,
            ..input
        });
        let in_pr = Target::InPr {
            path: "b.ts".into(),
            line: 0,
            character: 16,
        };
        let mut last = Ok(Vec::new());
        for _ in 0..240 {
            last = manager.definition("a.ts", press.line, press.col);
            if last.as_ref().is_ok_and(|t| t.first() == Some(&in_pr)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let targets = last.unwrap_or_else(|e| panic!("Definition missing after push: {e:#}"));
        assert_eq!(targets.first(), Some(&in_pr));
        assert_eq!(
            jump::route_reply(Ok(&targets), &["a.ts", "b.ts"]),
            Action::OpenPr { index: 1, line: 0 }
        );
        // The file is read as the head's version, inside the worktree only.
        assert!(read_outside(&worktree, Path::new("b.ts")).is_ok());
        // A file that exists outside the worktree is still refused.
        std::fs::write(worktree.parent().unwrap().join("outside.ts"), "secret\n").unwrap();
        assert!(read_outside(&worktree, Path::new("../outside.ts")).is_err());
    }
}
