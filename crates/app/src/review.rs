//! The window: the PR's files on the left (lievre's FileList), the open files as tabs (Tabs),
//! and the selected file's whole diff on the right (UnifiedDiff), every line of it.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Context, Entity, IntoElement, ParentElement, Render, SharedString,
    Styled, Window, div, px,
};
use hunk_review_core::hunk::{Block, Layout, Text};
use hunk_review_core::pr::PrRef;
use hunk_review_core::session::{self, Context as Session, FileView, Opened};
use lievre_gpui::core::diff::{FileDiff, Hunk, Kind, Row};
use lievre_gpui::core::syntax::{Language, Span, Syntax};
use lievre_gpui::tokens::{space, text, weight};
use lievre_gpui::ui::file_list::{FileList, FileListGroup, FileListItem, FileListRow};
use lievre_gpui::ui::tabs::{Tab, Tabs};
use lievre_gpui::ui::text::{Heading, HeadingSize};
use lievre_gpui::ui::unified::UnifiedDiff;
use lievre_gpui::ui::{ActiveTheme, hsla, mono, sans};

/// One file's body.
pub enum FileState {
    Loading,
    Failed(SharedString),
    Binary,
    Shown(Entity<UnifiedDiff>),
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
    /// How long opening the PR took, and each file (read, laid out and colored), for --capture.
    pub timings: Vec<(String, Duration)>,
}

const LIST_WIDTH: f32 = 300.0;

/// What the background work hands the window for one file.
enum Loaded {
    Binary,
    Diff {
        diff: FileDiff,
        /// Syntax colors of base and of head, by line.
        spans: Option<(Vec<Vec<Span>>, Vec<Vec<Span>>)>,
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
    pub fn new(session: Arc<Session>, pr: PrRef, cx: &mut Context<Self>) -> Self {
        let this = Self {
            session,
            pr,
            state: State::Loading,
            timings: Vec::new(),
        };
        this.load(cx);
        this
    }

    fn load(&self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let pr = self.pr.clone();
        let start = Instant::now();
        let task = cx
            .background_executor()
            .spawn(async move { session::open(&session, &pr) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.timings.push(("PR を開く".into(), start.elapsed()));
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
        let start = Instant::now();
        // Reading, laying out and coloring both versions in full all happen off the UI thread.
        let task = cx.background_executor().spawn(async move {
            let change = &opened.files[index];
            let view = session::load_file(&session.runner, &session.git, &opened.repo, change)?;
            Ok::<_, anyhow::Error>(match view {
                FileView::Binary => Loaded::Binary,
                FileView::Text {
                    old,
                    new,
                    layout,
                    long_lines,
                } => {
                    let diff = file_diff(&layout, &old, &new);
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
                    Loaded::Diff { diff, spans }
                }
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let State::Ready(ready) = &mut this.state else {
                    return;
                };
                let state = match result {
                    Err(e) => FileState::Failed(format!("{e:#}").into()),
                    Ok(Loaded::Binary) => FileState::Binary,
                    Ok(Loaded::Diff { diff, spans }) => FileState::Shown(cx.new(|cx| {
                        let mut view = UnifiedDiff::new(diff, cx);
                        if let Some((base, head)) = spans {
                            view.set_spans(base, head, cx);
                        }
                        view
                    })),
                };
                let path = ready.opened.files[index].path();
                ready.files.insert(index, state);
                this.timings.push((path, start.elapsed()));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Whether the selected file has finished loading (for --capture).
    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    pub fn settled(&self) -> bool {
        match &self.state {
            State::Loading => false,
            State::Failed(_) => true,
            State::Ready(ready) => ready
                .selected
                .is_none_or(|i| !matches!(ready.files.get(&i), Some(FileState::Loading) | None)),
        }
    }

    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    pub fn file_count(&self) -> usize {
        match &self.state {
            State::Ready(ready) => ready.opened.files.len(),
            _ => 0,
        }
    }

    /// The selected file's diff, when it is shown (for --capture).
    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    pub fn shown(&self) -> Option<Entity<UnifiedDiff>> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        match ready.files.get(&ready.selected?)? {
            FileState::Shown(view) => Some(view.clone()),
            _ => None,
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
        let files = &ready.opened.files;
        let mut rows: Vec<FileListRow> = vec![FileListGroup::new("PR").count(files.len()).into()];
        rows.extend(files.iter().map(|change| {
            let path = change.path();
            let item = match path.rsplit_once('/') {
                Some((dir, name)) => FileListItem::new(name.to_string()).directory(dir.to_string()),
                None => FileListItem::new(path),
            };
            item.into()
        }));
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
            .child(
                div().flex_1().min_h_0().child(
                    FileList::new("pr-files", rows, ready.selected).on_select(move |i, _, cx| {
                        view.update(cx, |this, cx| this.open_file(i, cx))
                    }),
                ),
            )
            .into_any_element()
    }

    fn tabs(&self, ready: &Ready, cx: &mut Context<Self>) -> AnyElement {
        let tabs: Vec<Tab> = ready
            .tabs
            .iter()
            .map(|&i| Tab::new(file_name(&ready.opened.files[i].path())))
            .collect();
        let selected = ready
            .selected
            .and_then(|s| ready.tabs.iter().position(|&t| t == s))
            .unwrap_or(0);
        let order = ready.tabs.clone();
        let view = cx.entity();
        Tabs::new("file-tabs", tabs, selected)
            .on_select(move |t, _, cx| {
                if let Some(&i) = order.get(t) {
                    view.update(cx, |this, cx| this.open_file(i, cx));
                }
            })
            .into_any_element()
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
                let tabs = self.tabs(ready, cx);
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
                        .child(div().flex_1().min_h_0().child(body)),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hunk_review_core::hunk::{Hunk as GitHunk, LineKind};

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
