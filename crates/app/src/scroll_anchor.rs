use std::cmp::Reverse;
use std::collections::HashMap;

use lievre_gpui::core::diff::Row;

const CONTEXT: usize = 2;
const VISIBLE_ROWS: usize = 40;

pub struct ScrollAnchor {
    top: usize,
    before: usize,
    lines: Vec<String>,
}

impl ScrollAnchor {
    pub fn new(rows: &[Row], top: usize) -> Self {
        let top = top.min(rows.len().saturating_sub(1));
        let start = top.saturating_sub(CONTEXT);
        let end = (top + VISIBLE_ROWS + CONTEXT).min(rows.len());
        Self {
            top,
            before: top - start,
            lines: rows[start..end]
                .iter()
                .map(|row| row.text.clone())
                .collect(),
        }
    }

    pub fn restore(&self, rows: &[Row]) -> usize {
        if self.top == 0 {
            return 0;
        }

        self.restore_position(rows)
    }

    pub fn restore_position(&self, rows: &[Row]) -> usize {
        let mut positions: HashMap<&str, Vec<usize>> = self
            .lines
            .iter()
            .map(|line| (line.as_str(), Vec::new()))
            .collect();
        for (i, row) in rows.iter().enumerate() {
            if let Some(matches) = positions.get_mut(row.text.as_str()) {
                matches.push(i);
            }
        }

        let last = rows.len().saturating_sub(1);
        let end = (self.before + VISIBLE_ROWS).min(self.lines.len());
        let candidates = (self.before..end).chain((0..self.before).rev());
        let distance = |top: usize| top.abs_diff(self.top);
        let mut first_ambiguous = None;
        let mut closest_weak = None;
        for i in candidates {
            let line = &self.lines[i];
            let matches = &positions[line.as_str()];
            let mut strong_matches = 0;
            let best = matches
                .iter()
                .map(|&row| {
                    let context = self.context_matches(i, rows, row);
                    if context >= 2 {
                        strong_matches += 1;
                    }
                    let top = (row + self.before).saturating_sub(i).min(last);
                    (context, top)
                })
                .min_by_key(|&(context, top)| (Reverse(context), distance(top)));
            if let Some((context, top)) = best {
                if strong_matches == 1
                    || matches.len() == 1
                        && line.chars().any(char::is_alphanumeric)
                        && self
                            .lines
                            .iter()
                            .filter(|other| *other == line)
                            .nth(1)
                            .is_none()
                {
                    return top;
                }
                if strong_matches > 1 {
                    first_ambiguous.get_or_insert(top);
                } else if context == 1
                    && closest_weak.is_none_or(|previous| distance(top) < distance(previous))
                {
                    closest_weak = Some(top);
                }
            }
        }
        first_ambiguous
            .or(closest_weak)
            .unwrap_or(self.top.min(last))
    }

    fn context_matches(&self, i: usize, rows: &[Row], row: usize) -> usize {
        let before = self.lines[..i]
            .iter()
            .rev()
            .zip(rows[..row].iter().rev())
            .take(CONTEXT)
            .take_while(|(line, neighbor)| *line == &neighbor.text)
            .count();
        let after = self.lines[i + 1..]
            .iter()
            .zip(&rows[row + 1..])
            .take(CONTEXT)
            .take_while(|(line, neighbor)| *line == &neighbor.text)
            .count();
        before + after
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lievre_gpui::core::diff::Kind;

    fn rows(lines: &[&str]) -> Vec<Row> {
        lines
            .iter()
            .map(|&text| Row {
                kind: Kind::Context,
                old: None,
                new: None,
                text: text.into(),
                hunk: None,
            })
            .collect()
    }

    fn restore(before: &[&str], top: usize, after: &[&str]) -> usize {
        ScrollAnchor::new(&rows(before), top).restore(&rows(after))
    }

    #[test]
    fn unchanged_lines_keep_the_same_top() {
        let lines = ["a", "}", "", "}", "b"];
        for top in 0..lines.len() {
            assert_eq!(restore(&lines, top, &lines), top);
        }
    }

    #[test]
    fn additions_and_removals_above_move_the_top_with_its_text() {
        let lines = ["a", "b", "top", "c", "d"];
        assert_eq!(restore(&lines, 2, &["a", "new", "b", "top", "c", "d"]), 3);
        assert_eq!(restore(&lines, 2, &["a", "top", "c", "d"]), 1);
    }

    #[test]
    fn additions_and_removals_below_keep_the_top() {
        let lines = ["a", "top", "b", "c", "d"];
        assert_eq!(restore(&lines, 1, &["a", "top", "new", "b", "c", "d"]), 1);
        assert_eq!(restore(&lines, 1, &["a", "top", "c", "d"]), 1);
    }

    #[test]
    fn rewritten_or_removed_top_keeps_the_next_anchor_at_its_height() {
        let lines = ["a", "b", "top", "c", "d"];
        assert_eq!(
            restore(&lines, 2, &["new", "a", "b", "edited", "c", "d"]),
            3
        );
        assert_eq!(restore(&lines, 2, &["a", "b", "c", "d"]), 1);
        assert_eq!(
            restore(&lines, 4, &["new", "a", "b", "top", "c", "edit"]),
            5
        );
    }

    #[test]
    fn repeated_lines_use_the_surrounding_text() {
        let lines = ["first", "}", "", "between", "target", "}", "", "last"];
        let shifted = [
            "first", "}", "", "between", "new", "target", "}", "", "last",
        ];
        assert_eq!(restore(&lines, 5, &shifted), 6);
        assert_eq!(restore(&lines, 6, &shifted), 7);
        let repeated = ["}", "a", "}", "a", "}", "a"];
        assert_eq!(restore(&repeated, 2, &repeated), 2);
        let closer_wrong = [
            "first", "}", "", "between", "other", "}", "", "new", "target", "}", "", "last",
        ];
        assert_eq!(restore(&lines, 5, &closer_wrong), 9);
    }

    #[test]
    fn a_unique_row_below_anchors_repeated_blocks_after_an_insertion() {
        let block = |name| {
            [
                "#[test]",
                name,
                "    setup();",
                "    run();",
                "    check();",
                "}",
                "",
            ]
        };
        let a = block("fn a() {");
        let b = block("fn b() {");
        let c = block("fn c() {");
        let d = block("fn d() {");
        let inserted = block("fn new() {");
        let before = [a, b, c, d].concat();
        let after = [a, inserted, b, c, d].concat();
        let top = 2 * c.len() + 4;
        assert_eq!(restore(&before, top, &after), top + 7);
    }

    #[test]
    fn an_ambiguous_strong_match_beats_a_closer_weak_match() {
        let lines = ["discarded", "}", "?", "/"];
        let changed = ["+", "}", "?", "X", "}", "?", "/", "}", "?", "/"];
        assert_eq!(restore(&lines, 1, &changed), 4);
    }

    #[test]
    fn a_removed_repeated_top_does_not_jump_to_the_other_copy() {
        let lines = ["a", "}", "b", "c", "d", "}", "e"];
        assert_eq!(restore(&lines, 1, &["a", "b", "c", "d", "}", "e"]), 0);
    }

    #[test]
    fn a_shared_blank_line_does_not_anchor_a_removed_brace() {
        let lines = ["x", "}", "", "fn b"];
        let changed = ["x", "", "fn b", "p", "q", "r", "y", "}", "", "fn c"];
        assert_eq!(restore(&lines, 1, &changed), 0);
    }

    #[test]
    fn the_closest_weak_match_wins_when_there_is_no_strong_match() {
        let lines = ["{", "}", "", "]", ")"];
        let changed = ["<", "<", "]", ")", "<", "<", "}", ""];
        assert_eq!(restore(&lines, 1, &changed), 0);
    }

    #[test]
    fn a_unique_unicode_alphanumeric_line_can_anchor_without_context() {
        let cat = "\u{732b}";
        assert_eq!(restore(&["[", cat, "]"], 1, &["(", ")", cat, "}"]), 2);
    }

    #[test]
    fn a_bare_punctuation_match_keeps_the_old_row_number() {
        assert_eq!(restore(&["a", "}", "b"], 1, &["(", "[", "]", "}"]), 1);
    }

    #[test]
    fn no_match_keeps_the_old_number_within_the_new_bounds() {
        let lines = ["a", "b", "c", "d"];
        assert_eq!(restore(&lines, 2, &["w", "x", "y", "z"]), 2);
        assert_eq!(restore(&lines, 2, &["w", "x"]), 1);
        assert_eq!(restore(&lines, 2, &[]), 0);
    }

    #[test]
    fn matches_short_files_and_anchors_at_the_last_row() {
        assert_eq!(restore(&["top"], 0, &["new", "top"]), 0);
        assert_eq!(restore(&["a", "top"], 1, &["new", "a", "top"]), 2);
        assert_eq!(restore(&[], 0, &["a"]), 0);
    }

    #[test]
    fn additions_at_the_start_are_visible_when_already_at_the_top() {
        let lines = ["a", "b", "c"];
        assert_eq!(restore(&lines, 0, &["new", "a", "b", "c"]), 0);
    }
}
