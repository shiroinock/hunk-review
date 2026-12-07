use gpui::{
    App, Context, Modifiers, Pixels, Point, ScrollStrategy, UniformListScrollHandle, point, px,
};
use hunk_review_core::i18n::t;
use lievre_gpui::core::code::{Position, Selection, TAB};
use lievre_gpui::core::diff::{FileDiff, Hunk, Row};
use lievre_gpui::ui::code_view::{CodeView, ROW};
use lievre_gpui::ui::split::Side;
use unicode_width::UnicodeWidthChar;

use super::{DiffView, FileState, PrJump, Ready, Review, State};
use crate::diff_mode::DiffMode;
use crate::history::TabId;
use crate::jump::BannerSpec;
use crate::scroll_anchor::ScrollAnchor;
use std::sync::Arc;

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
    Version(Direction),
    Unviewed,
    Mark,
    Move(Motion),
    Definition,
    Back,
    OpenBuried,
    Comment,
    Hover,
    Mode,
    Compare,
    ReloadComments,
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
    refresh_banner: bool,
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
        (Character(","), _, _) if !state.outside => Some(Version(Previous)),
        (Character("."), _, _) if !state.outside => Some(Version(Next)),
        (Character("n"), _, _) => Some(Unviewed),
        (Named("space") | Character(" "), _, _) if state.pr => Some(Mark),
        (Character("v"), _, _) => Some(Mode),
        (Character("r"), _, _) if state.refresh_banner => Some(ReloadComments),
        (Character("c"), _, _) if state.pr => Some(Compare),
        (Character("o"), _, _) if state.pr => Some(OpenBuried),
        (Character("a"), _, _) if state.pr => Some(Comment),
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
    hunk: Option<usize>,
    reveal: bool,
}

pub(super) struct Cursor {
    // Head line and UTF-8 byte column, even in split mode.
    pub(super) position: Position,
    pub(super) anchor: Option<Arc<ScrollAnchor>>,
    drawn: Option<Selection>,
    preferred_column: Option<usize>,
}

impl Cursor {
    pub(super) fn new(position: Position) -> Self {
        Self {
            position,
            anchor: None,
            drawn: None,
            preferred_column: None,
        }
    }
}

fn clamp_hunk(index: usize, len: usize) -> Option<usize> {
    len.checked_sub(1).map(|last| index.min(last))
}

fn next_unviewed(
    files: impl IntoIterator<Item = Vec<bool>>,
    after: Option<(usize, Option<usize>)>,
) -> Option<(usize, usize)> {
    let mut unviewed = files.into_iter().enumerate().flat_map(|(file, marks)| {
        marks
            .into_iter()
            .enumerate()
            .filter_map(move |(hunk, viewed)| (!viewed).then_some((file, hunk)))
    });
    let first = unviewed.next()?;
    if after.is_none_or(|after| (first.0, Some(first.1)) > after) {
        return Some(first);
    }
    unviewed
        .find(|&(file, hunk)| Some((file, Some(hunk))) > after)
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
    let class = |ch: char| {
        if ch.is_whitespace() {
            0
        } else if ch.is_alphanumeric() || ch == '_' {
            1
        } else {
            2
        }
    };
    match direction {
        Direction::Next => {
            let suffix = &text[byte..];
            let kind = class(suffix.chars().next()?);
            let next = suffix
                .trim_start_matches(|ch| class(ch) == kind)
                .trim_start();
            (!next.is_empty()).then_some(text.len() - next.len())
        }
        Direction::Previous => {
            let prefix = text[..byte].trim_end();
            let kind = class(prefix.chars().next_back()?);
            Some(prefix.trim_end_matches(|ch| class(ch) == kind).len())
        }
    }
}

fn visual_advance(column: usize, ch: char) -> usize {
    column
        + if ch == '\t' {
            TAB - column % TAB
        } else {
            ch.width().unwrap_or(0)
        }
}

fn visual_byte(text: &str, column: usize) -> usize {
    let mut current = 0;
    for (byte, ch) in text.char_indices() {
        current = visual_advance(current, ch);
        if current > column {
            return byte;
        }
    }
    text.len()
}

fn adjacent_line(line: usize, direction: Direction) -> Option<usize> {
    match direction {
        Direction::Next => line.checked_add(1),
        Direction::Previous => line.checked_sub(1),
    }
}

fn move_caret<'a>(
    at: Position,
    motion: Motion,
    preferred_column: &mut Option<usize>,
    text: impl Fn(usize) -> Option<&'a str>,
) -> Option<Position> {
    let current = text(at.line)?;
    let byte = column_at(current, at.column);
    if matches!(motion, Motion::Up | Motion::Down) {
        let column = *preferred_column
            .get_or_insert_with(|| current[..byte].chars().fold(0, visual_advance));
        let direction = if motion == Motion::Up {
            Direction::Previous
        } else {
            Direction::Next
        };
        let line = adjacent_line(at.line, direction)?;
        return Some(Position::new(line, visual_byte(text(line)?, column)));
    }
    *preferred_column = None;
    if let Motion::Word(direction) = motion {
        let (mut line, mut from) = (at.line, byte);
        loop {
            let content = text(line)?;
            if let Some(column) = word_byte(content, from, direction) {
                return Some(Position::new(line, column));
            }
            line = adjacent_line(line, direction)?;
            let next = text(line)?;
            if direction == Direction::Next {
                let start = next.trim_start();
                if !start.is_empty() {
                    return Some(Position::new(line, next.len() - start.len()));
                }
                from = 0;
            } else {
                from = next.len();
            }
        }
    }
    match motion {
        Motion::Left => current[..byte]
            .char_indices()
            .next_back()
            .map(|(column, _)| Position::new(at.line, column))
            .or_else(|| {
                let line = at.line.checked_sub(1)?;
                Some(Position::new(line, text(line)?.len()))
            }),
        Motion::Right => current[byte..]
            .chars()
            .next()
            .map(|ch| Position::new(at.line, byte + ch.len_utf8()))
            .or_else(|| {
                let line = at.line.checked_add(1)?;
                text(line)?;
                Some(Position::new(line, 0))
            }),
        _ => unreachable!(),
    }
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
            Self::Diff(DiffView::Unified(view, ..)) => {
                view.read(cx).selection().map(|s| (Side::Right, s))
            }
            Self::Diff(DiffView::Split(view, ..)) => view.read(cx).selection(),
            Self::Outside(view) => view.read(cx).selection().map(|s| (Side::Right, s)),
        }
    }

    fn select(&self, selection: Option<Selection>, cx: &mut App) {
        match self {
            Self::Diff(DiffView::Unified(view, ..)) => {
                view.update(cx, |view, cx| view.select(selection, cx))
            }
            Self::Diff(DiffView::Split(view, ..)) => view.update(cx, |view, cx| {
                view.select(selection.map(|s| (Side::Right, s)), cx)
            }),
            Self::Outside(view) => view.update(cx, |view, cx| view.select(selection, cx)),
        }
    }

    fn scroll<'a>(&self, cx: &'a App) -> &'a UniformListScrollHandle {
        match self {
            Self::Diff(view) => view.scroll(cx),
            Self::Outside(view) => &view.read(cx).scroll,
        }
    }

    fn drawn_row(&self, row: usize, cx: &App) -> Option<usize> {
        match self {
            Self::Diff(view) => view.drawn_row(row, cx),
            Self::Outside(_) => Some(row),
        }
    }

    fn scroll_to_line(&self, row: usize, cx: &mut App) {
        match self {
            Self::Diff(DiffView::Unified(view, ..)) => {
                view.update(cx, |view, cx| view.scroll_to_line(row, cx))
            }
            Self::Diff(DiffView::Split(view, ..)) => {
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
            Self::Diff(DiffView::Split(..)) => bounds.size.width / 2.0,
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
        Some(hunk) => first_hunk_head_row(diff, hunk)
            .or_else(|| nearest_head_row(diff, hunk.rows.start).map(|(_, row)| row))?,
        None => diff.rows.iter().find(|row| row.new.is_some())?,
    };
    Some(Position::new(
        row.new?.checked_sub(1)? as usize,
        row.text.len() - row.text.trim_start().len(),
    ))
}

fn first_hunk_head_row<'a>(diff: &'a FileDiff, hunk: &Hunk) -> Option<&'a Row> {
    if hunk.new_len == 0 {
        return None;
    }
    diff.rows.get(diff.row_of_new(hunk.new_start.max(1))?)
}

fn head_row_for_press(diff: &FileDiff, row: usize) -> (Option<usize>, Option<&Row>) {
    let clicked = diff.rows.get(row);
    let hunk = clicked.and_then(|row| {
        row.hunk.or_else(|| {
            let old = row.old?;
            diff.hunks
                .iter()
                .position(|hunk| old >= hunk.old_start && old - hunk.old_start < hunk.old_len)
        })
    });
    if let Some(clicked) = clicked.filter(|row| row.new.is_some()) {
        return (hunk, Some(clicked));
    }
    let head = hunk.and_then(|index| {
        let hunk = &diff.hunks[index];
        hunk.rows
            .clone()
            .filter(|&i| diff.rows[i].new.is_some())
            .min_by_key(|&i| (i.abs_diff(row), i < row))
            .map(|i| &diff.rows[i])
            .or_else(|| first_hunk_head_row(diff, hunk))
    });
    (
        hunk,
        head.or_else(|| nearest_head_row(diff, row).map(|(_, row)| row)),
    )
}

fn clamp_pr_caret(diff: &FileDiff, at: Position) -> Option<Position> {
    let last = diff
        .rows
        .iter()
        .rev()
        .find_map(|row| row.new)?
        .checked_sub(1)? as usize;
    let line = at.line.min(last);
    let row = diff.row_of_new(u32::try_from(line).ok()?.checked_add(1)?)?;
    Some(Position::new(
        line,
        column_at(&diff.rows[row].text, at.column),
    ))
}

fn nearest_head_row(diff: &FileDiff, row: usize) -> Option<(usize, &Row)> {
    let row = row.min(diff.rows.len());
    let after = diff.rows[row..]
        .iter()
        .enumerate()
        .find(|(_, line)| line.new.is_some())
        .map(|(i, line)| (row + i, line));
    let before = diff.rows[..row]
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| line.new.is_some());
    after
        .into_iter()
        .chain(before)
        .min_by_key(|(i, _)| i.abs_diff(row))
}

pub(super) fn restore_pr_caret(
    diff: &FileDiff,
    anchor: &ScrollAnchor,
    byte: usize,
) -> Option<Position> {
    let (_, row) = nearest_head_row(diff, anchor.restore_position(&diff.rows))?;
    Some(Position::new(
        row.new?.checked_sub(1)? as usize,
        column_at(&row.text, byte),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HunkPosition {
    BeforeFirst,
    In(usize),
    After(usize),
}

impl HunkPosition {
    fn index(self) -> Option<usize> {
        match self {
            Self::BeforeFirst => None,
            Self::In(index) | Self::After(index) => Some(index),
        }
    }
}

fn hunk_position(diff: &FileDiff, line: usize) -> HunkPosition {
    let Some(row) = u32::try_from(line)
        .ok()
        .and_then(|line| line.checked_add(1))
        .and_then(|line| diff.row_of_new(line))
    else {
        return HunkPosition::BeforeFirst;
    };
    let Some(index) = diff
        .hunks
        .partition_point(|hunk| hunk.rows.start <= row)
        .checked_sub(1)
    else {
        return HunkPosition::BeforeFirst;
    };
    if row < diff.hunks[index].rows.end {
        HunkPosition::In(index)
    } else {
        HunkPosition::After(index)
    }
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
            refresh_banner: self.has_comment_refresh_banner(),
        }
    }

    pub(super) fn run_command(&mut self, command: Command, cx: &mut Context<Self>) {
        if command == Command::ReloadComments {
            if self.has_comment_refresh_banner() {
                self.reload_checked_comments(cx);
            }
            return;
        }
        if matches!(
            command,
            Command::File(_) | Command::Tab(_) | Command::Close | Command::Back | Command::Unviewed
        ) && !self.guard_write(
            format!("key-{command:?}"),
            move |this, cx| this.run_command(command, cx),
            cx,
        ) {
            return;
        }
        if matches!(
            command,
            Command::Hunk(_)
                | Command::File(_)
                | Command::Unviewed
                | Command::Tab(_)
                | Command::Version(_)
        ) {
            self.cancel_pending_comment_reveal(cx);
        }
        if self.in_comment_section() {
            match command {
                Command::Back => self.back_from_comment(cx),
                Command::Comment => self.start_line_comment(None, cx),
                Command::Tab(direction) => self.navigate(Command::Tab(direction), cx),
                _ => {}
            }
            return;
        }
        if self.deferred_navigation.take().is_some() {
            cx.notify();
        }
        match command {
            Command::Compare => self.cycle_compare_from(cx),
            Command::Definition => self.definition_at_caret(cx),
            Command::Hover => self.hover_at_caret(cx),
            Command::Back => self.go_back(cx),
            Command::OpenBuried => self.open_buried(cx),
            Command::Comment => self.start_line_comment(None, cx),
            Command::Version(direction) => self.step_version(direction, cx),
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

    fn current_hunk(&self, ready: &Ready, index: usize, cx: &App) -> HunkPosition {
        if let Some(hunk) = ready.navigation.get(&index).and_then(|nav| nav.hunk) {
            return HunkPosition::In(hunk);
        }
        if let Some(FileState::Shown { view, normal, .. }) = ready.files.get(&index)
            && let Some(cursor) = self.cursors.get(&TabId::Pr(index))
        {
            let diff = normal
                .as_ref()
                .map_or_else(|| view.diff(cx), |file| &file.diff);
            return hunk_position(diff, cursor.position.line);
        }
        HunkPosition::BeforeFirst
    }

    pub(super) fn comparison_hunk(&self, ready: &Ready, file: usize, cx: &App) -> usize {
        self.current_hunk(ready, file, cx).index().unwrap_or(0)
    }

    pub(super) fn comment_current_hunk(
        &self,
        ready: &Ready,
        file: usize,
        cx: &App,
    ) -> Option<usize> {
        self.current_hunk(ready, file, cx).index()
    }

    fn navigate(&mut self, command: Command, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let tab = ready.active_tab();
        let current = match tab {
            Some(TabId::Pr(index)) => Some((index, self.current_hunk(ready, index, cx))),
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
                let next = match (hunk, direction) {
                    (HunkPosition::BeforeFirst, Direction::Next) if counts[file] > 0 => {
                        Some((file, 0))
                    }
                    (HunkPosition::After(index), Direction::Previous) => Some((file, index)),
                    _ => next_hunk(&counts, file, hunk.index().unwrap_or(0), direction),
                };
                if ready.scanning && next.is_none_or(|(next, _)| next != file) {
                    self.defer_navigation(command, cx);
                } else if let Some((file, hunk)) = next {
                    self.navigate_to_hunk(file, hunk, cx);
                }
            }
            Command::File(direction) => {
                if let Some((file, _)) = current
                    && let Some(file) = adjacent(file, ready.opened.files.len(), direction)
                {
                    self.navigate_to_hunk(file, 0, cx);
                }
            }
            Command::Unviewed => {
                if ready.scanning {
                    self.defer_navigation(command, cx);
                } else if let Some((file, hunk)) = next_unviewed(
                    (0..ready.progress.len()).map(|i| ready.viewed(i)),
                    current.map(|(file, hunk)| (file, hunk.index())),
                ) {
                    self.navigate_to_hunk(file, hunk, cx);
                } else {
                    let note = if ready.progress.iter().any(|file| file.hunks.is_pending()) {
                        BannerSpec::failed()
                    } else {
                        BannerSpec::note(t("review_progress.done"))
                    };
                    self.note = Some(note);
                    cx.notify();
                }
            }
            Command::Mark => {
                if let Some((file, hunk)) = current {
                    let viewed = ready.viewed(file);
                    if let Some(hunk) = clamp_hunk(hunk.index().unwrap_or(0), viewed.len()) {
                        if !self.mark_comparison(cx) {
                            self.save_mark(file, hunk, !viewed[hunk], cx);
                        }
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

    pub(super) fn reveal_hunk(&mut self, file: usize, hunk: usize, cx: &mut Context<Self>) {
        if !self.guard_write(
            format!("reveal-hunk-{file}-{hunk}"),
            move |this, cx| this.reveal_hunk(file, hunk, cx),
            cx,
        ) {
            return;
        }
        self.leave_comment_view(cx);
        self.navigate_to_hunk(file, hunk, cx);
    }

    fn navigate_to_hunk(&mut self, file: usize, hunk: usize, cx: &mut Context<Self>) {
        if matches!(&self.state, State::Ready(ready) if ready.active_tab() != Some(TabId::Pr(file)))
            && !self.guard_write(
                format!("navigate-hunk-{file}-{hunk}"),
                move |this, cx| this.navigate_to_hunk(file, hunk, cx),
                cx,
            )
        {
            return;
        }
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        let nav = ready.navigation.entry(file).or_default();
        nav.hunk = Some(hunk);
        nav.reveal = true;
        if ready.active_tab() == Some(TabId::Pr(file)) {
            self.load_file_tab(file, cx);
        } else {
            self.open_file(file, cx);
        }
    }

    pub(super) fn prepare_pr_cursor(
        &mut self,
        file: usize,
        jump: Option<PrJump>,
        cx: &mut Context<Self>,
    ) {
        let State::Ready(ready) = &mut self.state else {
            return;
        };
        let tab = TabId::Pr(file);
        let Some(Pane::Diff(view)) = ready.pane(&tab) else {
            if matches!(
                ready.files.get(&file),
                Some(FileState::Binary | FileState::Failed(_))
            ) {
                self.cursors.remove(&tab);
            }
            return;
        };
        let nav = ready.navigation.entry(file).or_default();
        let diff = match ready.files.get(&file) {
            Some(FileState::Shown {
                normal: Some(normal),
                ..
            }) if nav.reveal => &normal.diff,
            _ => view.diff(cx),
        };
        nav.hunk = nav.hunk.and_then(|hunk| clamp_hunk(hunk, diff.hunks.len()));
        let hunk = nav.hunk.unwrap_or(0);
        let reveal = std::mem::take(&mut nav.reveal);
        let old = self.cursors.get(&tab).map(|cursor| cursor.position);
        let caret = if let Some(jump) = jump {
            clamp_pr_caret(diff, jump.caret)
        } else if reveal {
            hunk_caret(diff, hunk)
        } else {
            old.and_then(|at| clamp_pr_caret(diff, at))
                .or_else(|| hunk_caret(diff, hunk))
        };
        if jump.is_some() {
            nav.hunk = None;
        }
        if jump.is_some()
            && let Some(pane) = self.pane(&tab)
        {
            pane.select(None, cx);
        }
        if jump.is_some() || reveal || caret != old {
            self.set_cursor(tab, caret, cx);
        } else {
            self.draw_cursor(&tab, cx);
        }
        if reveal {
            self.sync_comparison(cx);
            let offset = (f32::from(self.list_body_height(&view)) / (ROW * 4.0)).round() as usize;
            view.scroll(cx).scroll_to_item_strict_with_offset(
                view.hunk_display_row(hunk, cx),
                ScrollStrategy::Top,
                offset,
            );
        }
    }

    pub(super) fn set_cursor(&mut self, tab: TabId, at: Option<Position>, cx: &mut Context<Self>) {
        if let Some(position) = at {
            let cursor = self
                .cursors
                .entry(tab.clone())
                .or_insert_with(|| Cursor::new(position));
            cursor.position = position;
            cursor.preferred_column = None;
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

    pub(super) fn draw_cursor(&mut self, tab: &TabId, cx: &mut Context<Self>) {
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
        if let Some(tab) = self.pressed_caret.take()
            && matches!(&self.state, State::Ready(ready) if ready.active_tab().as_ref() == Some(&tab))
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
        self.pressed_caret = None;
        let Some(position) = at else {
            self.cursors.remove(&tab);
            self.reset_current_hunk(&tab);
            return;
        };
        self.reset_current_hunk(&tab);
        // Lievre owns the selection until the pointer is released.
        self.pressed_caret = Some(tab.clone());
        self.cursors.insert(tab, Cursor::new(position));
        if jump {
            self.definition_at_caret(cx);
        }
    }

    pub(super) fn pr_caret_pressed(
        &mut self,
        tab: TabId,
        clicked: Position,
        head: Option<Position>,
        jump: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(head) = head {
            self.caret_pressed(tab, Some(head), jump, cx);
        } else if matches!(&self.state, State::Ready(ready) if ready.active_tab().as_ref() == Some(&tab))
        {
            let (hunk, position) = match self.pane(&tab) {
                Some(Pane::Diff(view)) => {
                    let (hunk, row) = head_row_for_press(view.diff(cx), clicked.line);
                    let position = row.and_then(|row| {
                        Some(Position::new(
                            row.new?.checked_sub(1)? as usize,
                            column_at(&row.text, clicked.column),
                        ))
                    });
                    (hunk, position)
                }
                _ => (None, None),
            };
            self.caret_pressed(tab.clone(), None, false, cx);
            if let (&TabId::Pr(index), Some(hunk), State::Ready(ready)) =
                (&tab, hunk, &mut self.state)
            {
                ready.navigation.entry(index).or_default().hunk = Some(hunk);
            }
            if let Some(position) = position {
                self.cursors.insert(tab, Cursor::new(position));
            }
        }
    }

    fn reset_current_hunk(&mut self, tab: &TabId) {
        if let (&TabId::Pr(index), State::Ready(ready)) = (tab, &mut self.state)
            && let Some(nav) = ready.navigation.get_mut(&index)
        {
            nav.hunk = None;
        }
    }

    fn move_cursor(&mut self, motion: Motion, cx: &mut Context<Self>) {
        let Some((tab, at)) = self.active_caret() else {
            return;
        };
        let Some(pane) = self.pane(&tab) else { return };
        let mut preferred = self.cursors[&tab].preferred_column;
        let next = move_caret(at, motion, &mut preferred, |line| {
            pane.line(line, cx).map(|(_, text)| text)
        });
        if !self.caret_is_selection(cx) && pane.selection(cx).is_some() {
            pane.select(None, cx);
        }
        let next = next.unwrap_or(at);
        self.ensure_caret_visible(&tab, next, cx);
        self.reset_current_hunk(&tab);
        self.set_cursor(tab.clone(), Some(next), cx);
        self.cursors.get_mut(&tab).unwrap().preferred_column = preferred;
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
        if let TabId::Pr(index) = tab
            && !matches!(ready.files.get(&index), Some(FileState::Shown { .. }))
        {
            return None;
        }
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
                        outside: true,
                        ..KeyState::default()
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
    fn version_keys_apply_without_an_outside_tab() {
        for (key, direction) in [(",", Previous), (".", Next)] {
            let key = Key::from(key);
            for (state, expected) in [
                (
                    KeyState {
                        pr: true,
                        ..KeyState::default()
                    },
                    Some(Version(direction)),
                ),
                (
                    KeyState {
                        outside: true,
                        ..KeyState::default()
                    },
                    None,
                ),
                (KeyState::default(), Some(Version(direction))),
            ] {
                assert_eq!(resolve(key, Modifiers::default(), state), expected);
            }
        }
    }

    #[test]
    fn stage4_keys_unviewed_wrap_and_hunk_boundaries() {
        let marks = || [vec![true, false], vec![], vec![false, true]];
        assert_eq!(next_unviewed(marks(), None), Some((0, 1)));
        assert_eq!(next_unviewed(marks(), Some((0, Some(1)))), Some((2, 0)));
        assert_eq!(next_unviewed(marks(), Some((2, Some(0)))), Some((0, 1)));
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
            ((0, 6), Motion::Word(Next), Some((2, 0))),
            ((0, 7), Motion::Word(Previous), Some((0, 6))),
            ((0, 6), Motion::Word(Previous), Some((0, 1))),
            ((0, 8), Motion::Right, Some((1, 0))),
            ((1, 0), Motion::Left, Some((0, 8))),
            ((0, 4), Motion::Down, Some((1, 0))),
            ((1, 0), Motion::Down, Some((2, 0))),
            ((2, 1), Motion::Right, None),
            ((0, 0), Motion::Up, None),
        ] {
            let lines = ["\t\u{3042}_x()", "", "z"];
            assert_eq!(
                move_caret(Position::new(at.0, at.1), motion, &mut None, |line| lines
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
        assert_eq!(hunk_position(&context, 1), HunkPosition::After(0));

        let deleted = diff("removed\n", "", 1);
        assert_eq!(clamp_hunk(3, deleted.hunks.len()), Some(0));
        assert_eq!(hunk_caret(&deleted, 0), None);

        let unchanged = diff("\t\u{3042}\n", "\t\u{3042}\n", 1);
        assert_eq!(hunk_position(&unchanged, 0), HunkPosition::BeforeFirst);
        assert_eq!(hunk_caret(&unchanged, 0), Some(Position::new(0, 1)));
    }

    #[test]
    fn stage4_key_fixes_words_and_visual_column() {
        let lines = ["\t\u{3042}_x  !", "", "   one   two", "\t\u{5b57} more"];
        let text = |line| lines.get(line).copied();
        let mut preferred = None;
        let at = Position::new(0, 4);
        let blank = move_caret(at, Motion::Down, &mut preferred, text).unwrap();
        assert_eq!(blank, Position::new(1, 0));
        assert_eq!(preferred, Some(6));
        let below = move_caret(blank, Motion::Down, &mut preferred, text).unwrap();
        assert_eq!(below, Position::new(2, 6));
        assert_eq!(
            move_caret(below, Motion::Up, &mut preferred, text),
            Some(blank)
        );
        assert_eq!(
            move_caret(blank, Motion::Up, &mut preferred, text),
            Some(at)
        );
        let punctuation = move_caret(at, Motion::Word(Next), &mut preferred, text).unwrap();
        assert_eq!(punctuation, Position::new(0, 8));
        assert_eq!(preferred, None);
        let one = move_caret(punctuation, Motion::Word(Next), &mut preferred, text).unwrap();
        assert_eq!(one, Position::new(2, 3));
        assert_eq!(
            move_caret(one, Motion::Word(Previous), &mut preferred, text),
            Some(punctuation)
        );
        assert_eq!(
            move_caret(one, Motion::Word(Next), &mut preferred, text),
            Some(Position::new(2, 9))
        );
    }

    #[test]
    fn stage4_key_fixes_line_mapping_and_empty_file_order() {
        use lievre_gpui::core::diff::diff;

        let new = diff("a\nb\nc\nd\nz", "a\nb\nc\nd\n\t\u{3042}", 0);
        assert_eq!(hunk_position(&new, 2), HunkPosition::BeforeFirst);
        let at = clamp_pr_caret(&new, Position::new(99, 3)).unwrap();
        assert_eq!(at, Position::new(4, 1));
        assert_eq!(hunk_position(&new, at.line), HunkPosition::In(0));
        let marks = || [vec![false], vec![], vec![false]];
        assert_eq!(next_unviewed(marks(), Some((1, Some(0)))), Some((2, 0)));
        assert_eq!(next_unviewed(marks(), Some((2, Some(0)))), Some((0, 0)));
    }

    #[test]
    fn stage4_key_followup_hunk_edges_and_delete_only_motion() {
        use lievre_gpui::core::diff::diff;

        let changes = diff("a\nold\nb\nc\nold2\nd", "a\nnew\nb\nc\nnew2\nd", 1);
        assert_eq!(hunk_position(&changes, 0), HunkPosition::BeforeFirst);
        assert_eq!(hunk_position(&changes, 1), HunkPosition::In(0));
        assert_eq!(
            hunk_position(&changes, 5),
            HunkPosition::After(changes.hunks.len() - 1)
        );
        let marks = || [vec![false, false], vec![false]];
        assert_eq!(next_unviewed(marks(), Some((0, None))), Some((0, 0)));
        assert_eq!(
            next_unviewed([vec![true, false]], Some((0, None))),
            Some((0, 1))
        );

        let deletion = diff("a\nremoved\n  next", "a\n  next", 0);
        assert_eq!(deletion.hunks[0].new_len, 0);
        assert_eq!(hunk_caret(&deletion, 0), Some(Position::new(1, 2)));
        assert_eq!(
            nearest_head_row(&deletion, deletion.hunks[0].rows.start)
                .unwrap()
                .1
                .new,
            Some(2)
        );
    }

    #[test]
    fn stage4_key_followup_caret_follows_content_on_reload() {
        use lievre_gpui::core::diff::diff;

        let before = diff("", "\u{3042}target\ncontext\ncontext2", 0);
        let anchor = ScrollAnchor::new(&before.rows, 0);
        let after = diff(
            "\u{3042}target\ncontext\ncontext2",
            "inserted\n\u{3042}target\ncontext\ncontext2",
            1,
        );
        assert_eq!(anchor.restore(&after.rows), 0);
        assert_eq!(
            restore_pr_caret(&after, &anchor, 3),
            Some(Position::new(1, 3))
        );

        let gone = diff("", "b", 0);
        assert_eq!(
            restore_pr_caret(&gone, &anchor, 3),
            Some(Position::new(0, 1))
        );
    }

    #[test]
    fn stage4_key_followup_words_group_punctuation() {
        let text = "one::two -> three";
        let next = |byte| word_byte(text, byte, Next);
        let previous = |byte| word_byte(text, byte, Previous);
        assert_eq!(next(0), Some(3));
        assert_eq!(next(3), Some(5));
        assert_eq!(next(5), Some(9));
        assert_eq!(next(9), Some(12));
        assert_eq!(previous(12), Some(9));
        assert_eq!(previous(5), Some(3));
    }

    #[test]
    fn stage4_delete_press_prefers_head_rows_in_the_hunk() {
        use lievre_gpui::core::diff::{Kind, diff};

        let before = "old1\na\nb\nc\nd\nremove1\nremove2\nremove3\nz";
        let changed = diff(before, "new1\na\nb\nc\nd\nreplacement\nz", 1);
        let deleted = diff(before, "new1\na\nb\nc\nd\nz", 1);
        for (diff, expected) in [(&changed, "replacement"), (&deleted, "d")] {
            let clicked = diff
                .rows
                .iter()
                .position(|row| row.text == "remove1" && row.kind == Kind::Del)
                .unwrap();
            let (hunk, head) = head_row_for_press(diff, clicked);
            assert_eq!(hunk, Some(1));
            assert_eq!(head.unwrap().text, expected);
        }
        let (hunk, head) = head_row_for_press(&changed, 3);
        assert_eq!(hunk, None);
        assert_eq!(head.unwrap().text, "b");
        let context = changed.rows.iter().position(|row| row.text == "d").unwrap();
        let (hunk, head) = head_row_for_press(&changed, context);
        assert_eq!(hunk, Some(1));
        assert_eq!(head.unwrap().text, "d");
    }
}
