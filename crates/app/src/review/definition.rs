use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use gpui::{
    AnyElement, AppContext, Context, IntoElement, ParentElement, SharedString, Styled,
    Subscription, div, px,
};
use hunk_review_core::lsp::target::read_worktree_text;
use hunk_review_core::lsp::trust_store::Source;
use hunk_review_core::lsp::{Language as LspLanguage, Reason, Status, Trust, utf8_to_utf16};
use lievre_gpui::core::syntax::{Language, Span, Syntax};
use lievre_gpui::tokens::space;
use lievre_gpui::ui::banner::{Banner, Tone};
use lievre_gpui::ui::button::{Badge, Button, Size};
use lievre_gpui::ui::code_view::{CodeView, CodeViewEvent};

use super::{FileState, Ready, Review, State, top_row};
use crate::history::TabId;
use crate::jump::{self, Action, BannerSpec};
use crate::lsp_worker::{DefinitionOutcome, Request, Worker};

const OUTSIDE_LIMIT: u64 = 2_000_000;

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

struct JumpOrigin {
    tab: TabId,
    line: usize,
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

    fn jump_origin(&self, cx: &Context<Review>) -> Option<JumpOrigin> {
        let tab = self.active_tab()?;
        let line = match &tab {
            TabId::Pr(i) => match self.files.get(i) {
                Some(FileState::Shown { view, .. }) => {
                    head_line_at_row(&view.diff(cx).rows, view.top_diff_row(cx))
                }
                _ => 0,
            },
            TabId::Outside(_) => top_row(&self.selected_outside()?.view.read(cx).scroll),
        };
        Some(JumpOrigin { tab, line })
    }
}

impl Review {
    pub(super) fn start_lsp(&mut self, cx: &mut Context<Self>) {
        if !self.lsp_enabled || self.worker.is_some() {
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
            Err(error) => eprintln!("LSP の作業スレッドを作れない: {error:#}"),
        }
    }

    pub(super) fn did_open_pr(&self, index: usize) {
        if self.reloading {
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

    pub(super) fn record_press(
        &mut self,
        tab: TabId,
        position: Option<Press>,
        jump: bool,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        if ready.active_tab().as_ref() != Some(&tab) {
            return;
        }
        if let Some(position) = position {
            self.presses.insert(tab, position);
        } else {
            self.presses.remove(&tab);
        }
        if jump {
            self.definition_at_press(cx);
        }
    }

    pub(super) fn definition_at_press(&mut self, cx: &mut Context<Self>) {
        let (Some(_), State::Ready(ready)) = (&self.worker, &self.state) else {
            return;
        };
        let Some(origin) = ready.jump_origin(cx) else {
            return;
        };
        let Some(press) = self.presses.get(&origin.tab).cloned() else {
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

    fn send_definition(&self, request: DefinitionRequest, cx: &mut Context<Self>) {
        let Some(worker) = &self.worker else { return };
        let (reply, result) = async_channel::bounded(1);
        worker.send(Request::Definition {
            path: request.path.clone(),
            line: request.press.line,
            utf16_col: request.press.col,
            request_id: request.request_id,
            reply,
        });
        cx.spawn(async move |this, cx| {
            let result = result.recv().await;
            this.update(cx, |this, cx| {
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
                        this.note = Some(BannerSpec::note("LSP が停止"));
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
                self.open_pr_at(index, PrScroll(line), cx);
            }
            Action::OpenOutside { path, line } => {
                self.open_outside(path, line as usize, origin, cx);
            }
        }
    }

    fn push_origin(&mut self, origin: JumpOrigin) -> TabId {
        let JumpOrigin { tab, line } = origin;
        if let TabId::Outside(path) = &tab
            && let State::Ready(ready) = &self.state
            && !ready.outside.iter().any(|tab| tab.path == *path)
        {
            return tab;
        }
        self.history.push(tab.clone(), line);
        tab
    }

    fn open_pr_at(&mut self, index: usize, scroll: PrScroll, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        match ready.files.get(&index) {
            Some(FileState::Shown { view, .. }) => view.scroll_to(scroll, cx),
            Some(FileState::Failed(_) | FileState::Binary) => {}
            _ => {
                ready.jump_scroll.insert(index, scroll);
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
                        let subscription = cx.subscribe(&view, move |this, view, event, cx| {
                            let CodeViewEvent::Pressed {
                                position,
                                modifiers,
                            } = event;
                            let press = view.read(cx).line(position.line).and_then(|line| {
                                Press::new(
                                    u32::try_from(position.line).ok()?,
                                    position.column,
                                    line,
                                )
                            });
                            this.record_press(tab.clone(), press, modifiers.secondary(cx), cx);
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
                        eprintln!("{} を読めない: {error:#}", path.display());
                        this.note = Some(BannerSpec::note("読めない"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn show_outside_jump(
        &mut self,
        path: PathBuf,
        line: usize,
        source: TabId,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if let Some(tab) = ready.outside.iter_mut().find(|tab| tab.path == path) {
            tab.source = source;
            tab.view
                .update(cx, |view, cx| view.scroll_to_line(line, cx));
            self.select_tab(TabId::Outside(path), cx);
        }
    }

    pub(super) fn select_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        self.clear_note(cx);
        match tab {
            TabId::Pr(index) => self.open_file(index, cx),
            TabId::Outside(path) => {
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

    fn close_outside(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        ready.outside.retain(|tab| tab.path != path);
        self.history.forget_outside(&path);
        self.presses.remove(&TabId::Outside(path.clone()));
        if let Some(worker) = &self.worker {
            worker.send(Request::DidClose(path.clone()));
        }
        if ready.selected_outside.as_ref() == Some(&path) {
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
        cx.notify();
    }

    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        let Some((tab, row)) = self.history.pop() else {
            return;
        };
        self.request_id.fetch_add(1, Ordering::AcqRel);
        match tab {
            TabId::Pr(index) => self.open_pr_at(index, PrScroll(row as u32), cx),
            TabId::Outside(path) => {
                self.select_tab(TabId::Outside(path), cx);
                if let State::Ready(ready) = &self.state
                    && let Some(tab) = ready.selected_outside()
                {
                    tab.view.update(cx, |view, cx| view.scroll_to_line(row, cx));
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
        if spec.label.as_ref() == "失敗" {
            banner = banner.tone(Tone::Danger);
        }
        if let Some(source) = &spec.text {
            banner = banner.text(format!("{source} から"));
        }
        if spec.back && !self.history.is_empty() {
            let view = cx.entity();
            banner = banner.action("戻る", move |_, _, cx| {
                view.update(cx, |this, cx| this.go_back(cx));
            });
        }
        banner.into_any_element()
    }

    pub(super) fn outside_close_button(&self, path: PathBuf, cx: &Context<Self>) -> Button {
        let view = cx.entity();
        Button::new("outside-close", "閉じる")
            .size(Size::Sm)
            .on_click(move |_, _, cx| {
                view.update(cx, |this, cx| this.close_outside(path.clone(), cx))
            })
    }

    pub(super) fn lsp_status(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let head: SharedString = ready
            .opened
            .info
            .head_ref_oid
            .chars()
            .take(7)
            .collect::<String>()
            .into();
        let mut bar = div().flex().flex_wrap().items_center().gap(px(space::S2));
        if let Some(status) = self.worker.as_ref().and_then(Worker::snapshot) {
            bar = bar
                .child(Badge::new(status.label(LspLanguage::Ruby)))
                .child(Badge::new(status.label(LspLanguage::TypeScript)));
            match status.trust {
                Trust::Untrusted(Reason::NotConfigured)
                    if *status.status(LspLanguage::Ruby) == Status::Off
                        && ready.opened.pr.host == "github.com" =>
                {
                    let view = cx.entity();
                    if self.confirm_trust {
                        let cancel = view.clone();
                        bar = bar
                            .child("PR のコードを動かす")
                            .child(Button::new("trust-allow", "許す").size(Size::Sm).on_click(
                                move |_, _, cx| {
                                    view.update(cx, |this, cx| this.set_trust(true, cx))
                                },
                            ))
                            .child(
                                Button::new("trust-cancel", "やめる")
                                    .size(Size::Sm)
                                    .on_click(move |_, _, cx| {
                                        cancel.update(cx, |this, cx| {
                                            this.confirm_trust = false;
                                            cx.notify();
                                        })
                                    }),
                            );
                    } else {
                        bar = bar.child(
                            Button::new("trust-confirm", "信頼する")
                                .size(Size::Sm)
                                .on_click(move |_, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.confirm_trust = true;
                                        cx.notify();
                                    })
                                }),
                        );
                    }
                }
                Trust::Untrusted(Reason::CrossRepository) => bar = bar.child("フォーク"),
                Trust::Untrusted(Reason::DependencyDefinition(_)) => bar = bar.child("依存を変更"),
                Trust::Trusted if status.source == Some(Source::Config) => bar = bar.child("設定"),
                Trust::Trusted if status.source == Some(Source::Store) => {
                    let view = cx.entity();
                    bar = bar.child(
                        Button::new("trust-remove", "信頼を外す")
                            .size(Size::Sm)
                            .on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| this.set_trust(false, cx))
                            }),
                    );
                }
                _ => {}
            }
        }
        if !self.queued_lsp.is_empty() {
            bar = bar.child(Badge::new("LSP 要求は再読込待ち"));
        }
        if self.trust_save_failed {
            bar = bar.child(Badge::new("信頼の保存失敗").tone(Tone::Danger));
        }
        let view = cx.entity();
        bar.child(head)
            .child(
                Button::new("status-back", "⌃- 戻る")
                    .size(Size::Sm)
                    .disabled(self.history.is_empty())
                    .on_click(move |_, _, cx| view.update(cx, |this, cx| this.go_back(cx))),
            )
            .into_any_element()
    }

    fn set_trust(&mut self, allow: bool, cx: &mut Context<Self>) {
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
                    eprintln!("信頼の保存失敗: {error:#}");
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
                        self.note = Some(BannerSpec::note("位置を再指定"));
                    } else if self.worker.is_none() {
                        self.note = Some(BannerSpec::note("LSP が停止"));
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
    use crate::history::JumpHistory;
    use lievre_gpui::core::diff::{FileDiff, Kind, Row};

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
            origin: JumpOrigin { tab, line },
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
        history.push(origin.tab, origin.line);
        assert_eq!(history.pop(), Some((tab, 17)));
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
        history.push(TabId::Pr(1), head_line_at_row(&before, 1));
        history.reload();
        history.remap_pr(|index| index.checked_sub(1));
        let (tab, line) = history.pop().unwrap();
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
        let press = Press::new(3, "aあ😀".len(), "aあ😀z").unwrap();
        assert_eq!((press.line, press.col), (3, 4));
        assert!(Press::new(3, 2, "aあ").is_none());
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
                "skip: typescript-language-server・node か HUNK_REVIEW_TSSERVER(絶対の path)が無い"
            );
            return;
        }
        std::fs::write(
            worktree.join("tsconfig.json"),
            r#"{"compilerOptions":{"module":"commonjs"}}"#,
        )
        .unwrap();
        // 'あ' is 3 UTF-8 bytes and 1 UTF-16 unit: the byte column must be converted.
        let line = "const あ = value();";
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
        assert_eq!(press.col, "const あ = va".chars().count() as u32);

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
        let targets = last.unwrap_or_else(|e| panic!("定義が返らない: {e:#}"));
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
        let targets = last.unwrap_or_else(|e| panic!("push のあとの定義が返らない: {e:#}"));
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
