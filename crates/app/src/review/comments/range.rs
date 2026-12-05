use hunk_review_core::comments::{CommentAnchor, Side};
use lievre_gpui::core::diff::{FileDiff, Hunk, Kind, Row};

#[derive(Clone, Copy)]
pub(super) struct SelectedRow<'a> {
    pub row: &'a Row,
    pub side: Side,
}

fn number(row: &Row, side: Side) -> Option<u32> {
    match side {
        Side::Left => row.old,
        Side::Right => row.new,
    }
}

pub(super) fn contains(hunk: &Hunk, side: Side, line: u32) -> bool {
    let (start, len) = match side {
        Side::Left => (hunk.old_start, hunk.old_len),
        Side::Right => (hunk.new_start, hunk.new_len),
    };
    line >= start && line - start < len
}

pub(super) fn in_hunk(hunks: &[Hunk], anchor: &CommentAnchor, renamed: bool) -> bool {
    let (start_side, start) = anchor.start.unwrap_or((anchor.side, anchor.end));
    if start == 0
        || anchor.end == 0
        || (renamed && (start_side == Side::Left || anchor.side == Side::Left))
        || (start_side == Side::Right && anchor.side == Side::Left)
        || (start_side == anchor.side && start > anchor.end)
    {
        return false;
    }
    hunks
        .iter()
        .any(|hunk| contains(hunk, start_side, start) && contains(hunk, anchor.side, anchor.end))
}

pub(super) fn selection(
    path: &str,
    normal: &FileDiff,
    rows: &[SelectedRow<'_>],
    renamed: bool,
    gone: bool,
) -> Option<CommentAnchor> {
    if gone {
        return None;
    }
    let first = rows.first()?;
    let last = rows.last()?;
    let convert = first.side == Side::Right && last.side == Side::Left;
    let (start_side, start) = if convert {
        (Side::Left, first.row.old?)
    } else {
        (first.side, number(first.row, first.side)?)
    };
    let end = number(last.row, last.side)?;
    let anchor = CommentAnchor {
        path: path.to_owned(),
        start: ((start_side, start) != (last.side, end)).then_some((start_side, start)),
        side: last.side,
        end,
    };
    if !in_hunk(&normal.hunks, &anchor, renamed) {
        return None;
    }
    // Every selected row must belong to the same PR hunk. Include the gap
    // between the endpoints when mapping a mixed-side range into PR order.
    let locate = |side, line| match side {
        Side::Left => normal.row_of_old(line),
        Side::Right => normal.row_of_new(line),
    };
    let from = locate(start_side, start)?;
    let to = locate(last.side, end)?;
    (from <= to
        && normal.hunks.iter().any(|hunk| {
            contains(hunk, start_side, start)
                && contains(hunk, last.side, end)
                && rows.iter().all(|selected| {
                    let side = if convert { Side::Left } else { selected.side };
                    number(selected.row, side).is_some_and(|line| {
                        contains(hunk, side, line)
                            && locate(side, line).is_some_and(|row| (from..=to).contains(&row))
                    })
                })
        }))
    .then_some(anchor)
}

pub(super) fn gutter_rows<'a>(
    normal: &'a FileDiff,
    displayed: &FileDiff,
    hunk: usize,
    compared: bool,
) -> Option<Vec<SelectedRow<'a>>> {
    let band = displayed.hunks.get(hunk)?.rows.clone();
    let shown = displayed.rows.get(band)?;
    let pr_hunk = if compared {
        let mut hits = normal.hunks.iter().filter(|candidate| {
            shown
                .iter()
                .filter_map(|row| row.new)
                .any(|line| contains(candidate, Side::Right, line))
        });
        let only = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        only
    } else {
        normal.hunks.get(hunk)?
    };
    let changes = normal.rows.get(pr_hunk.rows.clone())?;
    if let Some(row) = changes.iter().find(|row| row.kind == Kind::Add) {
        if compared && displayed.row_of_new(row.new?).is_none() {
            return None;
        }
        return Some(vec![SelectedRow {
            row,
            side: Side::Right,
        }]);
    }
    if compared {
        return None;
    }
    Some(
        changes
            .iter()
            .filter(|row| row.kind == Kind::Del)
            .map(|row| SelectedRow {
                row,
                side: Side::Left,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> FileDiff {
        let row = |kind, old, new| Row {
            kind,
            old,
            new,
            text: String::new(),
            hunk: None,
        };
        FileDiff {
            rows: vec![
                row(Kind::Context, Some(1), Some(1)),
                row(Kind::Context, Some(2), Some(2)),
                row(Kind::Del, Some(3), None),
                row(Kind::Add, None, Some(3)),
                row(Kind::Context, Some(4), Some(4)),
                row(Kind::Del, Some(8), None),
                row(Kind::Del, Some(9), None),
                row(Kind::Context, Some(10), Some(8)),
            ],
            hunks: vec![
                Hunk {
                    rows: 2..4,
                    old_start: 2,
                    old_len: 3,
                    new_start: 2,
                    new_len: 3,
                },
                Hunk {
                    rows: 5..7,
                    old_start: 8,
                    old_len: 3,
                    new_start: 8,
                    new_len: 1,
                },
            ],
        }
    }

    #[test]
    fn range_respects_pr_hunks_sides_and_version() {
        let diff = fixture();
        let at = |row, side| SelectedRow {
            row: &diff.rows[row],
            side,
        };
        let select = |rows: &[SelectedRow<'_>]| selection("new.txt", &diff, rows, false, false);
        assert_eq!(select(&[at(3, Side::Right)]).unwrap().start, None);
        let mixed = select(&[at(2, Side::Left), at(3, Side::Right)]).unwrap();
        assert_eq!(
            (mixed.start, mixed.side, mixed.end),
            (Some((Side::Left, 3)), Side::Right, 3)
        );
        let converted = select(&[at(1, Side::Right), at(2, Side::Left)]).unwrap();
        assert_eq!(
            (converted.start, converted.side, converted.end),
            (Some((Side::Left, 2)), Side::Left, 3)
        );
        assert!(select(&[at(3, Side::Right), at(5, Side::Left)]).is_none());
        assert!(select(&[at(1, Side::Right), at(3, Side::Right), at(2, Side::Left)]).is_none());
        assert!(select(&[at(0, Side::Right)]).is_none());
        assert!(select(&[at(3, Side::Right), at(7, Side::Right)]).is_none());
        assert!(selection("new.txt", &diff, &[at(2, Side::Left)], true, false).is_none());
        assert!(selection("new.txt", &diff, &[at(3, Side::Right)], true, false).is_some());
        assert!(selection("new.txt", &diff, &[at(3, Side::Right)], false, true).is_none());
        let mut historical = diff.rows[1].clone();
        historical.old = None;
        assert!(
            select(&[SelectedRow {
                row: &historical,
                side: Side::Left
            }])
            .is_none()
        );
        assert!(
            select(&[SelectedRow {
                row: &historical,
                side: Side::Right
            }])
            .is_some()
        );
    }

    #[test]
    fn gutter_uses_pr_changes_and_rejects_ambiguous_comparisons() {
        let diff = fixture();
        let add = gutter_rows(&diff, &diff, 0, false).unwrap();
        assert_eq!(add[0].row.new, Some(3));
        let deleted = gutter_rows(&diff, &diff, 1, false).unwrap();
        let anchor = selection("x", &diff, &deleted, false, false).unwrap();
        assert_eq!(
            (anchor.start, anchor.side, anchor.end),
            (Some((Side::Left, 8)), Side::Left, 9)
        );
        assert!(gutter_rows(&diff, &diff, 1, true).is_none());
        let mut compare = diff.clone();
        compare.hunks[0].rows = 3..8;
        assert!(gutter_rows(&diff, &compare, 0, true).is_none());
        compare.hunks[0].rows = 0..1;
        assert!(gutter_rows(&diff, &compare, 0, true).is_none());
        compare.hunks[0].rows = 3..5;
        assert_eq!(
            gutter_rows(&diff, &compare, 0, true).unwrap()[0].row.new,
            Some(3)
        );
    }
}
