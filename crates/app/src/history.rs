use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use lievre_gpui::core::code::Position;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TabId {
    Pr(usize),
    Outside(PathBuf),
}

const DEPTH: usize = 50;

#[derive(Default)]
/// 行は 0 始まり。PR タブの項は head 側の行番号を持つ。
pub struct JumpHistory(VecDeque<JumpOrigin>);

#[derive(Debug, PartialEq, Eq)]
pub struct JumpOrigin {
    pub tab: TabId,
    pub line: usize,
    pub caret: Position,
}

impl JumpHistory {
    pub fn push(&mut self, origin: JumpOrigin) {
        if self.0.len() == DEPTH {
            self.0.pop_front();
        }
        self.0.push_back(origin);
    }

    pub fn pop(&mut self) -> Option<JumpOrigin> {
        self.0.pop_back()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn forget_outside(&mut self, path: &Path) {
        self.0
            .retain(|origin| !matches!(&origin.tab, TabId::Outside(p) if p == path));
    }

    pub fn reload(&mut self) {
        self.0.retain(|origin| matches!(origin.tab, TabId::Pr(_)));
    }

    pub fn remap_pr(&mut self, index: impl Fn(usize) -> Option<usize>) {
        self.0.retain_mut(|origin| match &mut origin.tab {
            TabId::Pr(old) => index(*old).is_some_and(|new| {
                *old = new;
                true
            }),
            TabId::Outside(_) => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(tab: TabId, line: usize) -> JumpOrigin {
        JumpOrigin {
            tab,
            line,
            caret: Position::new(line + 1, 3),
        }
    }

    #[test]
    fn keeps_latest_fifty_in_reverse_order() {
        let mut history = JumpHistory::default();
        assert_eq!(history.pop(), None);
        for row in 0..51 {
            history.push(origin(TabId::Pr(0), row));
        }
        for row in (1..=50).rev() {
            assert_eq!(history.pop(), Some(origin(TabId::Pr(0), row)));
        }
        assert_eq!(history.pop(), None);
    }

    #[test]
    fn removes_closed_and_reloaded_outside_tabs() {
        let mut history = JumpHistory::default();
        history.push(origin(TabId::Pr(2), 3));
        history.push(origin(TabId::Outside("other".into()), 5));
        history.push(origin(TabId::Outside("closed".into()), 9));
        history.forget_outside(Path::new("closed"));
        assert_eq!(
            history.pop(),
            Some(origin(TabId::Outside("other".into()), 5))
        );
        history.push(origin(TabId::Outside("other".into()), 5));
        history.reload();
        history.remap_pr(|i| i.checked_sub(1));
        assert_eq!(history.pop(), Some(origin(TabId::Pr(1), 3)));
        assert_eq!(history.pop(), None);
    }
}
