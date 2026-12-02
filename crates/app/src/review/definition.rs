use std::path::{Path, PathBuf};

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
use lievre_gpui::ui::button::{Badge, Button, Size};
use lievre_gpui::ui::code_view::{CodeView, CodeViewEvent};

use super::{FileState, Ready, Review, State, top_row};
use crate::history::TabId;
use crate::jump::{self, Action, BannerSpec};
use crate::lsp_worker::{Request, Worker};

const OUTSIDE_LIMIT: u64 = 2_000_000;

pub(super) struct OutsideTab {
    pub path: PathBuf,
    pub view: gpui::Entity<CodeView>,
    pub banner: BannerSpec,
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
pub(super) enum PrScroll {
    Head(u32),
    Row(usize),
}

impl PrScroll {
    pub fn row(self, diff: &lievre_gpui::core::diff::FileDiff) -> Option<usize> {
        match self {
            Self::Head(line) => diff.row_of_new(line.checked_add(1)?),
            Self::Row(row) => Some(row),
        }
    }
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
            TabId::Outside(path) => outside_name(path).into(),
        }
    }

    fn jump_origin(&self, cx: &Context<Review>) -> Option<(TabId, usize)> {
        let tab = self.active_tab()?;
        let row = match &tab {
            TabId::Pr(i) => match self.files.get(i) {
                Some(FileState::Shown { view, .. }) => view.top_diff_row(cx),
                _ => 0,
            },
            TabId::Outside(_) => top_row(&self.selected_outside()?.view.read(cx).scroll),
        };
        Some((tab, row))
    }
}

impl Review {
    pub(super) fn start_lsp(&mut self, cx: &mut Context<Self>) {
        if self.worker.is_some() {
            return;
        }
        let State::Ready(ready) = &self.state else {
            return;
        };
        match Worker::new(self.session.clone(), ready.opened.clone()) {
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
        if self.reloading {
            return;
        }
        let (Some(worker), State::Ready(ready)) = (&self.worker, &self.state) else {
            return;
        };
        let Some(tab) = ready.active_tab() else {
            return;
        };
        let Some(Press { line, col }) = self.presses.get(&tab).cloned() else {
            return;
        };
        let path = match tab {
            TabId::Pr(index) => ready.opened.files[index].path().into(),
            TabId::Outside(path) => path,
        };
        self.request_id += 1;
        let (reply, result) = async_channel::bounded(1);
        worker.send(Request::Definition {
            path,
            line,
            utf16_col: col,
            request_id: self.request_id,
            reply,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(reply) = result.recv().await {
                this.update(cx, |this, cx| {
                    if reply.is_current(this.request_id) {
                        this.apply_definition(reply.targets, cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    fn apply_definition(
        &mut self,
        result: Result<Vec<hunk_review_core::lsp::Target>>,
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
                self.push_origin(cx);
                self.open_pr_at(index, PrScroll::Head(line), cx);
            }
            Action::OpenOutside { path, line } => self.open_outside(path, line as usize, cx),
        }
    }

    fn push_origin(&mut self, cx: &Context<Self>) -> Option<SharedString> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let (tab, row) = ready.jump_origin(cx)?;
        let name = ready.tab_name(&tab);
        self.history.push(tab, row);
        Some(name)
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

    fn open_outside(&mut self, path: PathBuf, line: usize, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        if ready.outside.iter().any(|tab| tab.path == path) {
            let source = self.push_origin(cx);
            self.show_outside_jump(path, line, source, cx);
            return;
        }
        let root = ready.opened.worktree.clone();
        let request_id = self.request_id;
        let read_path = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { read_outside(&root, &read_path) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.request_id != request_id {
                    return;
                }
                match result {
                    Ok((text, spans)) => {
                        let source = this.push_origin(cx);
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
                            banner: BannerSpec::outside(source.clone()),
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
        source: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if let Some(tab) = ready.outside.iter_mut().find(|tab| tab.path == path) {
            tab.banner = BannerSpec::outside(source);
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
        self.request_id += 1;
        match tab {
            TabId::Pr(index) => self.open_pr_at(index, PrScroll::Row(row), cx),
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
        let view = cx.entity();
        let mut banner = div()
            .flex()
            .items_center()
            .gap(px(space::S2))
            .child(Badge::new(spec.label.clone()));
        if let Some(source) = &spec.text {
            banner = banner.child(format!("{source} から"));
        }
        if spec.back {
            banner = banner.child(
                Button::new("jump-back", "戻る")
                    .size(Size::Sm)
                    .disabled(self.history.is_empty())
                    .on_click(move |_, _, cx| view.update(cx, |this, cx| this.go_back(cx))),
            );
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
                            .child(
                                Button::new("trust-allow", "許す")
                                    .size(Size::Sm)
                                    .disabled(self.reloading)
                                    .on_click(move |_, _, cx| {
                                        view.update(cx, |this, cx| this.set_trust(true, cx))
                                    }),
                            )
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
                                .disabled(self.reloading)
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
                            .disabled(self.reloading)
                            .on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| this.set_trust(false, cx))
                            }),
                    );
                }
                _ => {}
            }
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
        if self.reloading {
            return;
        }
        let (Some(worker), State::Ready(ready)) = (&self.worker, &self.state) else {
            return;
        };
        let selected = match ready.active_tab() {
            Some(TabId::Pr(i)) if ready.opened.files[i].raw.has_new() => {
                Some(ready.opened.files[i].path().into())
            }
            Some(TabId::Outside(path)) => Some(path),
            _ => None,
        };
        self.confirm_trust = false;
        self.request_id += 1;
        worker.send(Request::SetTrust { allow, selected });
        cx.notify();
    }
}

pub(super) fn outside_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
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

    #[test]
    fn press_uses_the_byte_column_to_find_the_utf16_column() {
        let press = Press::new(3, "aあ😀".len(), "aあ😀z").unwrap();
        assert_eq!((press.line, press.col), (3, 4));
        assert!(Press::new(3, 2, "aあ").is_none());
    }
}
