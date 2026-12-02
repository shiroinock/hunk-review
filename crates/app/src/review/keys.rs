use gpui::{
    App, Context, Modifiers, Pixels, Point, ScrollStrategy, UniformListScrollHandle, point, px,
};
use lievre_gpui::core::code::{Position, Selection};
use lievre_gpui::core::diff::FileDiff;
use lievre_gpui::ui::code_view::{CodeView, ROW};
use lievre_gpui::ui::split::Side;

use super::{DiffView, FileState, PrScroll, Ready, Review, State};
use crate::diff_mode::DiffMode;
use crate::history::TabId;
use crate::jump::BannerSpec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key<'a> {
    Named(&'a str),
    Character(&'a str),
}

impl<'a> From<&'a str> for Key<'a> {
    fn from(key: &'a str) -> Self {
        if key.len() == 1 {
            Self::Character(key)
        } else {
            Self::Named(key)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Next,
    Previous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Motion {
    Left,
    Right,
    Up,
    Down,
    Word(Direction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Hunk(Direction),
    File(Direction),
    Unviewed,
    Mark,
    Move(Motion),
    Definition,
    Back,
    Hover,
    Mode,
    Escape,
    Tab(Direction),
    Close,
    IgnoreTab,
}

#[derive(Default)]
pub(super) struct KeyState {
    pub typing: bool,
    pr: bool,
    outside: bool,
}

pub(super) fn resolve(key: Key<'_>, modifiers: Modifiers, state: KeyState) -> Option<Command> {
    use Command::*;
    use Direction::*;
    use Key::*;
    if state.typing || modifiers.alt || modifiers.platform || modifiers.function {
        return None;
    }
    match (key, modifiers.control, modifiers.shift) {
        (Named("tab"), true, false) => Some(Tab(Next)),
        (Named("tab"), true, true) => Some(Tab(Previous)),
        (Character("-"), true, false) => Some(Back),
        (Character("w"), true, false) if state.outside => Some(Close),
        (Character("k" | "K"), false, true) => Some(Hover),
        (_, true, _) | (_, _, true) => None,
        (Named("tab"), _, _) => Some(IgnoreTab),
        (Character("j"), _, _) if state.pr => Some(Hunk(Next)),
        (Character("k"), _, _) if state.pr => Some(Hunk(Previous)),
        (Character("]"), _, _) if state.pr => Some(File(Next)),
        (Character("["), _, _) if state.pr => Some(File(Previous)),
        (Character("n"), _, _) => Some(Unviewed),
        (Named("space") | Character(" "), _, _) if state.pr => Some(Mark),
        (Character("v"), _, _) => Some(Mode),
        (Named("left"), _, _) => Some(Move(Motion::Left)),
        (Named("right"), _, _) => Some(Move(Motion::Right)),
        (Named("up"), _, _) => Some(Move(Motion::Up)),
        (Named("down"), _, _) => Some(Move(Motion::Down)),
        (Character("w"), _, _) => Some(Move(Motion::Word(Next))),
        (Character("b"), _, _) => Some(Move(Motion::Word(Previous))),
        (Named("f12"), _, _) => Some(Definition),
        (Named("escape" | "esc"), _, _) => Some(Escape),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    hunk: usize,
    reveal: bool,
}

impl Navigation {
    pub fn reloaded(&mut self) {
        self.reveal = false;
    }
}

pub(super) struct Cursor {
    // Head line and UTF-8 byte column, even in split mode.
    position: Position,
    drawn: Option<Selection>,
}

fn clamp_hunk(index: usize, len: usize) -> Option<usize> {
    len.checked_sub(1).map(|last| index.min(last))
}

fn next_unviewed(
    files: impl IntoIterator<Item = Vec<bool>>,
    after: Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    let mut unviewed = files.into_iter().enumerate().flat_map(|(file, marks)| {
        marks
            .into_iter()
            .enumerate()
            .filter_map(move |(hunk, viewed)| (!viewed).then_some((file, hunk)))
    });
    let first = unviewed.next()?;
    if after.is_none_or(|after| first > after) {
        return Some(first);
    }
    unviewed
        .find(|position| Some(*position) > after)
        .or(Some(first))
}

fn adjacent(index: usize, len: usize, direction: Direction) -> Option<usize> {
    match direction {
        Direction::Next => index.checked_add(1).filter(|&index| index < len),
        Direction::Previous => index.checked_sub(1),
    }
}

fn next_hunk(
    counts: &[usize],
    file: usize,
    hunk: usize,
    direction: Direction,
) -> Option<(usize, usize)> {
    if let Some(hunk) = clamp_hunk(hunk, *counts.get(file)?)
        .and_then(|hunk| adjacent(hunk, counts[file], direction))
    {
        return Some((file, hunk));
    }
    match direction {
        Direction::Next => (file + 1..counts.len())
            .find(|&file| counts[file] > 0)
            .map(|file| (file, 0)),
        Direction::Previous => (0..file)
            .rev()
            .find(|&file| counts[file] > 0)
            .map(|file| (file, counts[file] - 1)),
    }
}

fn column_at(text: &str, mut byte: usize) -> usize {
    byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

fn word_byte(text: &str, byte: usize, direction: Direction) -> Option<usize> {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    match direction {
        Direction::Next => {
            let ch = text.get(byte..)?.chars().next()?;
            let rest = &text[byte + ch.len_utf8()..];
            Some(if word(ch) {
                text.len() - rest.trim_start_matches(word).len()
            } else {
                byte + ch.len_utf8()
            })
        }
        Direction::Previous => {
            let ch = text.get(..byte)?.chars().next_back()?;
            let rest = &text[..byte - ch.len_utf8()];
            Some(if word(ch) {
                rest.trim_end_matches(word).len()
            } else {
                rest.len()
            })
        }
    }
}

fn move_caret<'a>(
    at: Position,
    motion: Motion,
    text: impl Fn(usize) -> Option<&'a str>,
) -> Option<Position> {
    let current = text(at.line)?;
    let byte = column_at(current, at.column);
    let (direction, column) = match motion {
        Motion::Left => (
            Direction::Previous,
            current[..byte].char_indices().next_back().map(|(i, _)| i),
        ),
        Motion::Right => (
            Direction::Next,
            current[byte..]
                .chars()
                .next()
                .map(|ch| byte + ch.len_utf8()),
        ),
        Motion::Up => (Direction::Previous, None),
        Motion::Down => (Direction::Next, None),
        Motion::Word(direction) => (direction, word_byte(current, byte, direction)),
    };
    if let Some(column) = column {
        return Some(Position::new(at.line, column));
    }
    let next = match direction {
        Direction::Next => at.line.checked_add(1)?,
        Direction::Previous => at.line.checked_sub(1)?,
    };
    let text = text(next)?;
    let column = match motion {
        Motion::Up | Motion::Down => text
            .char_indices()
            .nth(current[..byte].chars().count())
            .map_or(text.len(), |(byte, _)| byte),
        _ if direction == Direction::Previous => text.len(),
        _ => 0,
    };
    Some(Position::new(next, column))
}

#[derive(Clone)]
enum Pane {
    Diff(DiffView),
    Outside(gpui::Entity<CodeView>),
}

impl Pane {
    fn line<'a>(&self, line: usize, cx: &'a App) -> Option<(usize, &'a str)> {
        match self {
            Self::Diff(view) => {
                let diff = view.diff(cx);
                let row = diff.row_of_new(u32::try_from(line).ok()?.checked_add(1)?)?;
                Some((row, diff.rows[row].text.as_str()))
            }
            Self::Outside(view) => Some((line, view.read(cx).line(line)?)),
        }
    }

    fn selection(&self, cx: &App) -> Option<(Side, Selection)> {
        match self {
            Self::Diff(DiffView::Unified(view)) => {
                view.read(cx).selection().map(|s| (Side::Right, s))
            }
            Self::Diff(DiffView::Split(view)) => view.read(cx).selection(),
            Self::Outside(view) => view.read(cx).selection().map(|s| (Side::Right, s)),
        }
    }

    fn select(&self, selection: Option<Selection>, cx: &mut App) {
        match self {
            Self::Diff(DiffView::Unified(view)) => {
                view.update(cx, |view, cx| view.select(selection, cx))
            }
            Self::Diff(DiffView::Split(view)) => view.update(cx, |view, cx| {
                view.select(selection.map(|s| (Side::Right, s)), cx)
            }),
            Self::Outside(view) => view.update(cx, |view, cx| view.select(selection, cx)),
        }
    }

    fn scroll<'a>(&self, cx: &'a App) -> &'a UniformListScrollHandle {
        match self {
            Self::Diff(DiffView::Unified(view)) => &view.read(cx).scroll,
            Self::Diff(DiffView::Split(view)) => &view.read(cx).scroll,
            Self::Outside(view) => &view.read(cx).scroll,
        }
    }

    fn drawn_row(&self, row: usize, cx: &App) -> Option<usize> {
        match self {
            Self::Diff(DiffView::Split(view)) => view
                .read(cx)
                .rows()
                .iter()
                .position(|pair| pair.right == Some(row)),
            _ => Some(row),
        }
    }

    fn scroll_to_line(&self, row: usize, cx: &mut App) {
        match self {
            Self::Diff(DiffView::Unified(view)) => {
                view.update(cx, |view, cx| view.scroll_to_line(row, cx))
            }
            Self::Diff(DiffView::Split(view)) => {
                view.update(cx, |view, cx| view.scroll_to_line(row, cx))
            }
            Self::Outside(view) => view.update(cx, |view, cx| view.scroll_to_line(row, cx)),
        }
    }

    fn caret_point(&self, row: usize, cx: &App) -> Option<Point<Pixels>> {
        let scroll = self.scroll(cx).0.borrow();
        let bounds = scroll.base_handle.bounds();
        let y = scroll.base_handle.offset().y + px(ROW * self.drawn_row(row, cx)? as f32);
        let x = match self {
            Self::Diff(DiffView::Split(_)) => bounds.size.width / 2.0,
            _ => px(0.0),
        };
        Some(point(
            bounds.origin.x + x,
            bounds.origin.y + (y + px(ROW)).clamp(px(ROW), bounds.size.height.max(px(ROW))),
        ))
    }
}

impl Ready {
    fn pane(&self, tab: &TabId) -> Option<Pane> {
        match tab {
            TabId::Pr(index) => match self.files.get(index)? {
                FileState::Shown { view, .. } => Some(Pane::Diff(view.clone())),
                _ => None,
            },
            TabId::Outside(path) => self
                .outside
                .iter()
                .find(|tab| &tab.path == path)
                .map(|tab| Pane::Outside(tab.view.clone())),
        }
    }
}

fn hunk_caret(diff: &FileDiff, hunk: usize) -> Option<Position> {
    let row = match diff.hunks.get(hunk) {
        Some(hunk) if hunk.new_len > 0 => &diff.rows[diff.row_of_new(hunk.new_start.max(1))?],
        Some(_) => return None,
        None => diff.rows.iter().find(|row| row.new.is_some())?,
    };
    Some(Position::new(
        row.new?.checked_sub(1)? as usize,
        row.text.len() - row.text.trim_start().len(),
    ))
}

fn hunk_at(diff: &FileDiff, line: usize) -> Option<usize> {
    if diff.hunks.is_empty() {
        return None;
    }
    let row = diff.row_of_new(u32::try_from(line).ok()?.checked_add(1)?)?;
    Some(
        diff.hunks
            .partition_point(|hunk| {
                if hunk.new_len > 0 {
                    hunk.new_start as usize <= line + 1
                } else {
                    hunk.rows.start <= row
                }
            })
            .saturating_sub(1),
    )
}

impl Review {
    pub(super) fn key_state(&self) -> KeyState {
        let tab = match &self.state {
            State::Ready(ready) => ready.active_tab(),
            _ => None,
        };
        KeyState {
            typing: false,
            pr: matches!(tab, Some(TabId::Pr(_))),
            outside: matches!(tab, Some(TabId::Outside(_))),
        }
    }

    pub(super) fn run_command(&mut self, command: Command, cx: &mut Context<Self>) {
        if self.deferred_navigation.take().is_some() {
            cx.notify();
        }
        match command {
            Command::Definition => self.definition_at_caret(cx),
            Command::Hover => self.hover_at_caret(cx),
            Command::Back => self.go_back(cx),
            Command::Mode => self.set_mode(
                match self.mode {
                    DiffMode::Unified => DiffMode::Split,
                    DiffMode::Split => DiffMode::Unified,
                },
                cx,
            ),
            Command::Move(motion) => self.move_cursor(motion, cx),
            Command::Escape | Command::IgnoreTab => {}
            _ => self.navigate(command, cx),
        }
    }

    fn navigate(&mut self, command: Command, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let tab = ready.active_tab();
        let current = match tab {
            Some(TabId::Pr(index)) => Some((
                index,
                ready.navigation.get(&index).map_or(0, |nav| nav.hunk),
            )),
            _ => None,
        };
        match command {
            Command::Hunk(direction) => {
                let Some((file, hunk)) = current else { return };
                let counts: Vec<_> = ready
                    .progress
                    .iter()
                    .map(|progress| {
                        progress.hunks.spans().map_or_else(
                            || progress.count.map_or(0, |count| count.total),
                            <[_]>::len,
                        )
                    })
                    .collect();
                let next = next_hunk(&counts, file, hunk, direction);
                if ready.scanning && next.is_none_or(|(next, _)| next != file) {
                    self.defer_navigation(command, cx);
                } else if let Some((file, hunk)) = next {
                    self.reveal_hunk(file, hunk, cx);
                }
            }
            Command::File(direction) => {
                if let Some((file, _)) = current
                    && let Some(file) = adjacent(file, ready.opened.files.len(), direction)
                {
                    self.reveal_hunk(file, 0, cx);
                }
            }
            Command::Unviewed => {
                if ready.scanning {
                    self.defer_navigation(command, cx);
                } else if let Some((file, hunk)) = next_unviewed(
                    (0..ready.progress.len()).map(|i| ready.viewed(i)),
                    current.filter(|(i, _)| !ready.viewed(*i).is_empty()),
                ) {
                    self.reveal_hunk(file, hunk, cx);
                } else {
                    let label = if ready.progress.iter().any(|file| file.hunks.is_pending()) {
                        "失敗"
                    } else {
                        "済"
                    };
                    self.note = Some(BannerSpec::note(label));
                    cx.notify();
                }
            }
            Command::Mark => {
                if let Some((file, hunk)) = current {
                    let viewed = ready.viewed(file);
                    if let Some(hunk) = clamp_hunk(hunk, viewed.len()) {
                        self.save_mark(file, hunk, !viewed[hunk], cx);
                    } else if matches!(ready.files.get(&file), Some(FileState::Loading)) {
                        self.defer_navigation(command, cx);
                    }
                }
            }
            Command::Tab(direction) => {
                let mut tabs = ready.tab_order();
                tabs.sort_by_key(|tab| match tab {
                    TabId::Pr(index) => *index,
                    TabId::Outside(_) => usize::MAX,
                });
                if let Some(index) =
                    tab.and_then(|tab| tabs.iter().position(|candidate| *candidate == tab))
                {
                    let next = adjacent(index, tabs.len(), direction).unwrap_or(match direction {
                        Direction::Next => 0,
                        Direction::Previous => tabs.len() - 1,
                    });
                    self.select_tab(tabs[next].clone(), cx);
                }
            }
            Command::Close => {
                if let Some(TabId::Outside(path)) = tab {
                    self.close_outside(path, cx);
                }
            }
            _ => unreachable!(),
        }
    }

    fn defer_navigation(&mut self, command: Command, cx: &mut Context<Self>) {
        self.deferred_navigation = Some(command);
        cx.notify();
    }

    pub(super) fn resume_navigation(&mut self, cx: &mut Context<Self>) {
        if let Some(command) = self.deferred_navigation.take() {
            self.navigate(command, cx);
        }
    }

    fn reveal_hunk(&mut self, file: usize, hunk: usize, cx: &mut Context<Self>) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        let nav = ready.navigation.entry(file).or_default();
        nav.hunk = hunk;
        nav.reveal = true;
        self.open_file(file, cx);
    }

    pub(super) fn prepare_pr_cursor(
        &mut self,
        file: usize,
        jump: Option<PrScroll>,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        let tab = TabId::Pr(file);
        let Some(Pane::Diff(view)) = ready.pane(&tab) else {
            return;
        };
        let nav = ready.navigation.entry(file).or_default();
        let diff = view.diff(cx);
        nav.hunk = clamp_hunk(nav.hunk, diff.hunks.len()).unwrap_or(0);
        let reveal = std::mem::take(&mut nav.reveal);
        if self.cursors.contains_key(&tab) && jump.is_none() && !reveal {
            self.draw_cursor(&tab, cx);
            return;
        }
        let caret = match jump {
            Some(line) => line
                .row(diff)
                .and_then(|i| diff.rows[i].new)
                .map(|line| Position::new((line - 1) as usize, 0)),
            None => hunk_caret(diff, nav.hunk),
        };
        if jump.is_some()
            && let Some(hunk) = caret.and_then(|at| hunk_at(diff, at.line))
        {
            nav.hunk = hunk;
        }
        if reveal {
            let offset = (f32::from(self.body_height.get()) / (ROW * 4.0)).round() as usize;
            let pane = Pane::Diff(view.clone());
            let row = match &view {
                DiffView::Unified(_) => diff.hunks.get(nav.hunk).map_or(0, |hunk| hunk.rows.start),
                DiffView::Split(view) if !diff.hunks.is_empty() => {
                    view.read(cx).band(nav.hunk).start
                }
                DiffView::Split(_) => 0,
            };
            pane.scroll(cx)
                .scroll_to_item_strict_with_offset(row, ScrollStrategy::Top, offset);
        }
        self.set_cursor(tab, caret, cx);
    }

    pub(super) fn set_cursor(&mut self, tab: TabId, at: Option<Position>, cx: &mut Context<Self>) {
        if let Some(position) = at {
            let cursor = self.cursors.entry(tab.clone()).or_insert(Cursor {
                position,
                drawn: None,
            });
            cursor.position = position;
            self.draw_cursor(&tab, cx);
        } else if let Some(cursor) = self.cursors.remove(&tab)
            && let Some(pane) = self.pane(&tab)
            && cursor.drawn.is_some()
            && pane.selection(cx) == cursor.drawn.map(|selection| (Side::Right, selection))
        {
            pane.select(None, cx);
        }
    }

    fn pane(&self, tab: &TabId) -> Option<Pane> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        ready.pane(tab)
    }

    fn draw_cursor(&mut self, tab: &TabId, cx: &mut Context<Self>) {
        let Some(pane) = self.pane(tab) else { return };
        let Some(cursor) = self.cursors.get_mut(tab) else {
            return;
        };
        if let Some((side, actual)) = pane.selection(cx)
            && !actual.is_empty()
            && (side != Side::Right || Some(actual) != cursor.drawn)
        {
            cursor.drawn = None;
            return;
        }
        let Some((row, text)) = pane.line(cursor.position.line, cx) else {
            return;
        };
        let byte = column_at(text, cursor.position.column);
        cursor.position.column = byte;
        let anchor = Position::new(row, byte);
        // Lievre only paints selection backgrounds over source characters.
        let head = text[byte..]
            .chars()
            .next()
            .map_or(anchor, |ch| Position::new(row, byte + ch.len_utf8()));
        let selection = Selection { anchor, head };
        cursor.drawn = Some(selection);
        if pane.selection(cx) != Some((Side::Right, selection)) {
            pane.select(Some(selection), cx);
        }
    }

    pub(super) fn caret_is_selection(&self, cx: &App) -> bool {
        let Some((tab, _)) = self.active_caret() else {
            return false;
        };
        let Some(selection) = self.cursors[&tab].drawn else {
            return false;
        };
        self.pane(&tab).and_then(|pane| pane.selection(cx)) == Some((Side::Right, selection))
    }

    pub(super) fn restore_caret_after_press(&mut self, cx: &mut Context<Self>) {
        if let State::Ready(ready) = &self.state
            && let Some(tab) = ready.active_tab()
        {
            self.draw_cursor(&tab, cx);
        }
    }

    pub(super) fn caret_pressed(
        &mut self,
        tab: TabId,
        at: Option<Position>,
        jump: bool,
        cx: &mut Context<Self>,
    ) {
        if !matches!(&self.state, State::Ready(ready) if ready.active_tab().as_ref() == Some(&tab))
        {
            return;
        }
        if let Some(position) = at {
            self.update_current_hunk(&tab, position.line, cx);
            // Lievre owns the selection until the pointer is released.
            self.cursors.insert(
                tab,
                Cursor {
                    position,
                    drawn: None,
                },
            );
        }
        if jump {
            self.definition_at_caret(cx);
        }
    }

    fn update_current_hunk(&mut self, tab: &TabId, line: usize, cx: &App) {
        if let (&TabId::Pr(index), State::Ready(ready)) = (tab, &mut self.state)
            && let Some(FileState::Shown { view, .. }) = ready.files.get(&index)
            && let Some(hunk) = hunk_at(view.diff(cx), line)
        {
            ready.navigation.entry(index).or_default().hunk = hunk;
        }
    }

    fn move_cursor(&mut self, motion: Motion, cx: &mut Context<Self>) {
        let Some((tab, at)) = self.active_caret() else {
            return;
        };
        let Some(pane) = self.pane(&tab) else { return };
        let Some(at) = move_caret(at, motion, |line| pane.line(line, cx).map(|(_, text)| text))
        else {
            return;
        };
        self.ensure_caret_visible(&tab, at, cx);
        self.update_current_hunk(&tab, at.line, cx);
        self.set_cursor(tab, Some(at), cx);
    }

    pub(super) fn ensure_caret_visible(&self, tab: &TabId, at: Position, cx: &mut Context<Self>) {
        let Some(pane) = self.pane(tab) else { return };
        let Some((row, _)) = pane.line(at.line, cx) else {
            return;
        };
        let need_scroll = pane.drawn_row(row, cx).is_some_and(|drawn| {
            let scroll = pane.scroll(cx).0.borrow();
            let y = scroll.base_handle.offset().y + px(ROW * drawn as f32);
            y < px(0.0) || y + px(ROW) > scroll.base_handle.bounds().size.height
        });
        if need_scroll {
            pane.scroll_to_line(row, cx);
        }
    }

    pub(super) fn active_caret(&self) -> Option<(TabId, Position)> {
        let State::Ready(ready) = &self.state else {
            return None;
        };
        let tab = ready.active_tab()?;
        let position = self.cursors.get(&tab)?.position;
        Some((tab, position))
    }

    pub(super) fn caret_text<'a>(&self, tab: &TabId, at: Position, cx: &'a App) -> Option<&'a str> {
        self.pane(tab)?.line(at.line, cx).map(|(_, text)| text)
    }

    pub(super) fn caret_point(&self, tab: &TabId, at: Position, cx: &App) -> Option<Point<Pixels>> {
        let pane = self.pane(tab)?;
        let (row, _) = pane.line(at.line, cx)?;
        pane.caret_point(row, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Command::*;
    use Direction::*;

    #[test]
    fn stage4_keys_table() {
        for (stroke, expected) in [
            ("j", Some(Hunk(Next))),
            ("k", Some(Hunk(Previous))),
            ("]", Some(File(Next))),
            ("[", Some(File(Previous))),
            ("n", Some(Unviewed)),
            ("space", Some(Mark)),
            ("v", Some(Mode)),
            ("left", Some(Move(Motion::Left))),
            ("right", Some(Move(Motion::Right))),
            ("up", Some(Move(Motion::Up))),
            ("down", Some(Move(Motion::Down))),
            ("w", Some(Move(Motion::Word(Next)))),
            ("b", Some(Move(Motion::Word(Previous)))),
            ("f12", Some(Definition)),
            ("ctrl--", Some(Back)),
            ("K", Some(Hover)),
            ("escape", Some(Escape)),
            ("ctrl-tab", Some(Tab(Next))),
            ("ctrl-shift-tab", Some(Tab(Previous))),
            ("tab", Some(IgnoreTab)),
            ("ctrl-w", None),
            ("cmd-j", None),
            ("alt-k", None),
            ("shift-j", None),
            ("ctrl-f12", None),
            ("/", None),
        ] {
            let stroke = gpui::Keystroke::parse(stroke).unwrap();
            let key = Key::from(stroke.key.as_str());
            assert_eq!(
                resolve(
                    key,
                    stroke.modifiers,
                    KeyState {
                        pr: true,
                        ..KeyState::default()
                    }
                ),
                expected
            );
            assert_eq!(
                resolve(
                    key,
                    stroke.modifiers,
                    KeyState {
                        typing: true,
                        pr: true,
                        outside: true
                    }
                ),
                None
            );
        }
        let outside = || KeyState {
            outside: true,
            ..KeyState::default()
        };
        assert_eq!(
            resolve(Key::from("w"), Modifiers::control(), outside()),
            Some(Close)
        );
        assert_eq!(
            resolve(Key::from("j"), Modifiers::default(), outside()),
            None
        );
        assert_eq!(
            resolve(Key::from("n"), Modifiers::default(), outside()),
            Some(Unviewed)
        );
    }

    #[test]
    fn stage4_keys_unviewed_wrap_and_hunk_boundaries() {
        let marks = || [vec![true, false], vec![], vec![false, true]];
        assert_eq!(next_unviewed(marks(), None), Some((0, 1)));
        assert_eq!(next_unviewed(marks(), Some((0, 1))), Some((2, 0)));
        assert_eq!(next_unviewed(marks(), Some((2, 0))), Some((0, 1)));
        assert_eq!(next_unviewed([vec![], vec![true]], None), None);
        assert_eq!(clamp_hunk(5, 0), None);
        assert_eq!(clamp_hunk(5, 2), Some(1));
        let counts = &[3, 0, 2, 0];
        assert_eq!(next_hunk(counts, 0, 0, Previous), None);
        assert_eq!(next_hunk(counts, 0, 0, Next), Some((0, 1)));
        assert_eq!(next_hunk(counts, 0, 20, Next), Some((2, 0)));
        assert_eq!(next_hunk(counts, 2, 0, Previous), Some((0, 2)));
        assert_eq!(next_hunk(counts, 3, 0, Previous), Some((2, 1)));
        assert_eq!(next_hunk(counts, 2, 1, Next), None);
    }

    #[test]
    fn stage4_keys_caret_uses_utf8_boundaries_and_head_lines() {
        for (at, motion, expected) in [
            ((0, 0), Motion::Right, Some((0, 1))),
            ((0, 1), Motion::Right, Some((0, 4))),
            ((0, 4), Motion::Left, Some((0, 1))),
            ((0, 2), Motion::Right, Some((0, 4))),
            ((0, 1), Motion::Word(Next), Some((0, 6))),
            ((0, 6), Motion::Word(Next), Some((0, 7))),
            ((0, 7), Motion::Word(Previous), Some((0, 6))),
            ((0, 6), Motion::Word(Previous), Some((0, 1))),
            ((0, 8), Motion::Right, Some((1, 0))),
            ((1, 0), Motion::Left, Some((0, 8))),
            ((0, 4), Motion::Down, Some((1, 0))),
            ((1, 0), Motion::Down, Some((2, 0))),
            ((2, 1), Motion::Right, None),
            ((0, 0), Motion::Up, None),
        ] {
            let lines = ["\tあ_x()", "", "z"];
            assert_eq!(
                move_caret(Position::new(at.0, at.1), motion, |line| lines
                    .get(line)
                    .copied()),
                expected.map(|(line, byte)| Position::new(line, byte))
            );
        }
    }

    #[test]
    fn stage4_keys_deletion_hunks_use_head_context_when_present() {
        use lievre_gpui::core::diff::diff;

        let context = diff("before\nremoved\n after\n", "before\n after\n", 1);
        assert_eq!(hunk_caret(&context, 0), Some(Position::new(0, 0)));
        assert_eq!(hunk_at(&context, 1), Some(0));

        let deleted = diff("removed\n", "", 1);
        assert_eq!(clamp_hunk(3, deleted.hunks.len()), Some(0));
        assert_eq!(hunk_caret(&deleted, 0), None);

        let unchanged = diff("\tあ\n", "\tあ\n", 1);
        assert_eq!(hunk_at(&unchanged, 0), None);
        assert_eq!(hunk_caret(&unchanged, 0), Some(Position::new(0, 1)));
    }
}
