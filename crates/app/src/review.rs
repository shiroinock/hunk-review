//! The window: the PR's files on the left, the open files as tabs, and the selected file in
//! full on the right.
use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
    px, uniform_list,
};
use hunk_review_core::hunk::{FileChange, Status};
use hunk_review_core::pr::PrRef;
use hunk_review_core::session::{self, Context as Session, FileView, Opened};
use lievre_gpui::core::line;
use lievre_gpui::core::syntax::{Language, Syntax};
use lievre_gpui::tokens::{radius, space, text, weight};
use lievre_gpui::ui::button::Badge;
use lievre_gpui::ui::code_view::CodeView;
use lievre_gpui::ui::tabs::{Tab, Tabs};
use lievre_gpui::ui::text::{Heading, HeadingSize};
use lievre_gpui::ui::{ActiveTheme, hsla, mono, sans};

/// One file's body.
pub enum FileState {
    Loading,
    Failed(SharedString),
    Binary,
    Shown(Entity<CodeView>),
}

pub struct Ready {
    pub opened: Arc<Opened>,
    /// The open tabs, as indices into `opened.files`.
    pub tabs: Vec<usize>,
    /// The file shown (an index into `opened.files`).
    pub selected: Option<usize>,
    pub files: HashMap<usize, FileState>,
}

pub enum State {
    Loading,
    Failed(SharedString),
    Ready(Ready),
}

pub struct Review {
    session: Arc<Session>,
    pr: PrRef,
    pub state: State,
}

const LIST_ROW: f32 = 32.0;
const LIST_WIDTH: f32 = 300.0;

impl Review {
    pub fn new(session: Arc<Session>, pr: PrRef, cx: &mut Context<Self>) -> Self {
        let this = Self {
            session,
            pr,
            state: State::Loading,
        };
        this.load(cx);
        this
    }

    fn load(&self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let pr = self.pr.clone();
        let task = cx
            .background_executor()
            .spawn(async move { session::open(&session, &pr) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(opened) => {
                        let first = (!opened.files.is_empty()).then_some(0);
                        this.state = State::Ready(Ready {
                            opened: Arc::new(opened),
                            tabs: Vec::new(),
                            selected: None,
                            files: HashMap::new(),
                        });
                        if let Some(first) = first {
                            this.open_file(first, cx);
                        }
                    }
                    Err(e) => this.state = State::Failed(format!("{e:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Opens file `index` in a tab (if it is not open yet) and shows it.
    pub fn open_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        if !ready.tabs.contains(&index) {
            ready.tabs.push(index);
        }
        ready.selected = Some(index);
        cx.notify();
        if ready.files.contains_key(&index) {
            return;
        }
        ready.files.insert(index, FileState::Loading);
        let opened = ready.opened.clone();
        let session = self.session.clone();
        let task = cx.background_executor().spawn(async move {
            let change = &opened.files[index];
            session::load_file(&session.runner, &session.git, &opened.repo, change)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let State::Ready(ready) = &mut this.state else {
                    return;
                };
                let path = ready.opened.files[index].path();
                let state = match result {
                    Err(e) => FileState::Failed(format!("{e:#}").into()),
                    Ok(FileView::Binary) => FileState::Binary,
                    Ok(FileView::Text {
                        old,
                        new,
                        long_lines,
                        ..
                    }) => {
                        let source = if ready.opened.files[index].raw.has_new() {
                            new
                        } else {
                            old
                        };
                        let source = String::from_utf8_lossy(&source.bytes).into_owned();
                        let syntax = (!long_lines)
                            .then(|| Language::from_path(&path))
                            .flatten()
                            .map(Syntax::new);
                        FileState::Shown(cx.new(|cx| CodeView::new(&source, syntax.as_ref(), cx)))
                    }
                };
                ready.files.insert(index, state);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Whether the selected file has finished loading (for --capture).
    pub fn settled(&self) -> bool {
        match &self.state {
            State::Loading => false,
            State::Failed(_) => true,
            State::Ready(ready) => ready
                .selected
                .is_none_or(|i| !matches!(ready.files.get(&i), Some(FileState::Loading) | None)),
        }
    }

    pub fn file_count(&self) -> usize {
        match &self.state {
            State::Ready(ready) => ready.opened.files.len(),
            _ => 0,
        }
    }

    fn header(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
        let p = cx.palette();
        let info = &ready.opened.info;
        div()
            .flex()
            .flex_col()
            .gap(px(space::S1))
            .child(
                Heading::new(format!("#{} {}", info.number, info.title))
                    .level(1)
                    .size(HeadingSize::Subsection),
            )
            .child(
                div()
                    .font(mono(weight::REGULAR))
                    .text_size(px(text::MONO_MIN))
                    .text_color(hsla(p.muted))
                    .child(format!(
                        "{}/{} · {} → {} · {}",
                        self.pr.owner,
                        self.pr.repo,
                        info.head_ref_name,
                        info.base_ref_name,
                        &info.head_ref_oid[..7]
                    )),
            )
            .into_any_element()
    }

    fn file_list(&self, ready: &Ready, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let view = cx.entity();
        let count = ready.opened.files.len();
        let heading = div()
            .px(px(space::S4))
            .pt(px(space::S4))
            .pb(px(space::S2))
            .font(sans(weight::BOLD))
            .text_size(px(text::XS))
            .line_height(px(line::body(text::XS)))
            .text_color(hsla(p.muted))
            .child(format!("PR ({count})"));
        let list = uniform_list("pr-files", count, move |range, _, cx| {
            let review = view.read(cx);
            let State::Ready(ready) = &review.state else {
                return Vec::new();
            };
            range
                .map(|i| {
                    file_row(
                        &ready.opened.files[i],
                        i,
                        ready.selected == Some(i),
                        &view,
                        cx,
                    )
                })
                .collect()
        })
        .flex_1();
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
                    .pt(px(space::S4))
                    .font(sans(weight::BOLD))
                    .text_size(px(text::MD))
                    .child("hunk-review"),
            )
            .child(heading)
            .child(list)
            .into_any_element()
    }

    fn tabs(&self, ready: &Ready) -> impl IntoElement {
        let tabs: Vec<Tab> = ready
            .tabs
            .iter()
            .map(|&i| Tab::new(file_name(&ready.opened.files[i].path())))
            .collect();
        let selected = ready
            .selected
            .and_then(|s| ready.tabs.iter().position(|&t| t == s))
            .unwrap_or(0);
        Tabs::new("file-tabs", tabs, selected)
    }

    fn body(&self, ready: &Ready, cx: &Context<Self>) -> AnyElement {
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
        match ready.selected.and_then(|i| ready.files.get(&i)) {
            None if ready.opened.files.is_empty() => note("変更なし".into()),
            None | Some(FileState::Loading) => note("…".into()),
            Some(FileState::Binary) => note("2 進".into()),
            Some(FileState::Failed(e)) => note(e.clone()),
            Some(FileState::Shown(view)) => view.clone().into_any_element(),
        }
    }
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn file_row(
    change: &FileChange,
    index: usize,
    selected: bool,
    view: &Entity<Review>,
    cx: &gpui::App,
) -> AnyElement {
    let p = *cx.palette();
    let path = change.path();
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (Some(d.to_string()), n.to_string()),
        None => (None, path.clone()),
    };
    let mark = match change.raw.status {
        Status::Added => Some("新規"),
        Status::Deleted => Some("削除"),
        Status::Renamed(_) => Some("改名"),
        _ => None,
    };
    let view = view.clone();
    div()
        .id(("pr-file", index))
        .h(px(LIST_ROW))
        .px(px(space::S4))
        .flex()
        .items_center()
        .gap(px(space::S2))
        .cursor_pointer()
        .font(sans(if selected {
            weight::BOLD
        } else {
            weight::REGULAR
        }))
        .text_size(px(text::SM))
        .text_color(hsla(if selected { p.text } else { p.muted }))
        .when(selected, |el| el.bg(hsla(p.selected)))
        .hover(move |s| s.bg(hsla(p.surface_sunken)))
        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.open_file(index, cx)))
        .child(div().flex_none().whitespace_nowrap().child(name))
        .children(dir.map(|d| {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(text::XS))
                .text_color(hsla(p.subtle))
                .child(d)
        }))
        .child(div().flex_1())
        .children(mark.map(Badge::new))
        .into_any_element()
}

impl Render for Review {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *cx.palette();
        let root = div()
            .size_full()
            .flex()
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
            State::Loading => root.child(message("読み込み中 …".into())),
            State::Failed(e) => root.child(message(e.clone())),
            State::Ready(ready) => {
                let list = self.file_list(ready, cx);
                let header = self.header(ready, cx);
                let tabs = self.tabs(ready);
                let body = self.body(ready, cx);
                root.child(list).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap(px(space::S3))
                        .p(px(space::S4))
                        .child(header)
                        .child(tabs)
                        .child(div().flex_1().min_h_0().rounded(px(radius::MD)).child(body)),
                )
            }
        }
    }
}
