use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use gpui::{TestAppContext, VisualTestContext};
use hunk_review_core::config::{Config, Dirs};
use hunk_review_core::i18n::set_test_locale;
use hunk_review_core::marks::Marks;
use hunk_review_core::pr::{Gh, PrInfo, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{Git, Repo};
use lievre_gpui::core::theme::{Mode, Theme};
use lievre_gpui::tokens::SCHEMES;
use lievre_gpui::ui::LievreTheme;

use super::super::super::{FileState, Ready, TabId, top_row};
use super::*;
use crate::diff_mode::tests::TempDir;
use crate::review_progress::FileProgress;

struct Fixture {
    temp: TempDir,
    session: Arc<Session>,
    opened: Arc<Opened>,
    commented: String,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new();
        let root = &temp.0;
        git(root, &["init", "-b", "main"]);
        let commit = |parent: Option<&str>, line: &str, message: &str| {
            fs::write(
                root.join("file.txt"),
                format!("context\n{line}\nkeep\ntrailing\n"),
            )
            .unwrap();
            git(root, &["add", "file.txt"]);
            let tree = git(root, &["write-tree"]);
            let mut args = vec!["commit-tree", &tree, "-m", message];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            git(root, &args)
        };
        let base = commit(None, "before", "base");
        let commented = commit(Some(&base), "anchor", "commented");
        let head = commit(Some(&commented), "after", "change the line");
        let kept = commit(Some(&base), "after", "older detached version");
        git(root, &["update-ref", "refs/heads/main", &head]);

        let node = |id, oid: Option<&str>, resolved, replies: bool| {
            let commit = oid.map_or("null".to_owned(), |oid| format!(r#"{{"oid":"{oid}"}}"#));
            let reply = if replies {
                r#",{"databaseId":2,"author":{"login":"bob"},"body":"I checked","createdAt":"2026-12-04T00:05:00Z","originalCommit":null,"diffHunk":"","replyTo":{"databaseId":1}}"#
            } else {
                ""
            };
            format!(
                r#"{{"id":"{id}","path":"file.txt","diffSide":"RIGHT","startDiffSide":"RIGHT","originalLine":2,"originalStartLine":1,"isResolved":{resolved},"subjectType":"LINE","comments":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{{"databaseId":1,"author":null,"body":"First line\nSecond line","createdAt":"2026-12-04T00:00:00Z","originalCommit":{commit},"diffHunk":"@@ -2 +2 @@\n-old\n+anchor","replyTo":null}}{reply}]}}}}"#
            )
        };
        let nodes = [
            node("buried", Some(&commented), false, true),
            node("kept", Some(&kept), true, false),
            node("unavailable", None, false, false),
            node("visible", Some(&head), false, false),
        ]
        .join(",");
        let response = format!(
            r#"{{"data":{{"viewer":{{"login":"viewer"}},"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{nodes}]}}}}}}}}}}"#
        );
        fs::write(root.join("comments.json"), response).unwrap();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        fs::write(&gh, r#"#!/bin/sh
set -eu
test "$1 $2 $3 $4 $5" = "api --hostname example.test graphql -f"
case "$6" in
  *'reviewThreads(first: 50, after: $cursor)'*) ;;
  *) exit 2 ;;
esac
while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "${0%/*}/../comments.json"
"#).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let runner = Runner::with(Some(&path), &[], root.clone(), None);
        let session = Arc::new(Session {
            dirs: Dirs {
                config: root.join("config"),
                cache: root.join("cache"),
                state: root.join("state"),
            },
            config: Config::default(),
            git: Git {
                program: runner.resolve("git").unwrap(),
            },
            gh: Gh {
                program: runner.resolve("gh").unwrap(),
                wrapper: Vec::new(),
            },
            runner,
        });
        let repo = Repo {
            git_dir: root.join(".git"),
        };
        let files = repo
            .diff(&session.runner, &session.git, &base, &head)
            .unwrap();
        let opened = Arc::new(
            Opened::detached(
                PrRef {
                    host: "example.test".into(),
                    owner: "o".into(),
                    repo: "r".into(),
                    number: 1,
                },
                PrInfo {
                    number: 1,
                    title: "Comments".into(),
                    url: String::new(),
                    state: "OPEN".into(),
                    base_ref_name: "main".into(),
                    base_ref_oid: base.clone(),
                    head_ref_name: "topic".into(),
                    head_ref_oid: head.clone(),
                    is_cross_repository: false,
                },
                base,
                files,
                repo,
                root.clone(),
                &root.join("lease"),
            )
            .unwrap(),
        );
        Self {
            temp,
            session,
            opened,
            commented,
            head,
        }
    }

    fn review(&self, cx: &mut Context<Review>) -> Review {
        let opened = self.opened.clone();
        let mut review = Review::unloaded(self.session.clone(), opened.pr.clone(), false);
        let marks = Marks::load(&review.session.dirs, &opened.pr).unwrap();
        let progress = opened
            .files
            .iter()
            .map(|file| FileProgress::new(file, Some(&marks)))
            .collect();
        review.head = Some(opened.clone());
        review.state = State::Ready(Box::new(Ready {
            opened,
            tabs: vec![0],
            selected: Some(0),
            files: HashMap::new(),
            outside: Vec::new(),
            selected_outside: None,
            jump_scroll: HashMap::new(),
            navigation: HashMap::new(),
            scroll_anchors: HashMap::new(),
            progress,
            scanning: false,
            marks: Some(marks),
            marks_error: None,
            catchup: HashMap::new(),
            catchup_pending: BTreeSet::new(),
        }));
        review.build_timeline(cx);
        review.read_comments(cx);
        review.open_file(0, cx);
        review
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", "2026-12-04T00:02:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-04T00:02:00Z")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.test"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let point = cx.debug_bounds(selector).unwrap().center();
    cx.simulate_click(point, Default::default());
    cx.run_until_parked();
    draw(cx);
}

#[gpui::test]
fn comments_timeline_threads_and_sections(cx: &mut TestAppContext) {
    set_test_locale("en");
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.run_until_parked();
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    for selector in [
        "timeline-comment-0",
        "comment-replies-0",
        "comment-resolved-1",
        "comment-version-0",
        "comment-version-1",
        "comment-threads",
        "comments-resolved-hidden",
        "comment-buried-0",
        "comments-buried-pill",
        "status-open-buried",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    let original = cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        let placement = &review.comments.placed.as_ref().unwrap().placement;
        assert_eq!((placement.unresolved, placement.resolved), (3, 1));
        assert!(matches!(
            placement.threads[1].row,
            comments::TimelineRow::Kept(_)
        ));
        assert_eq!(placement.threads[2].row, comments::TimelineRow::Unavailable);
        (ready.active_tab(), top_row(view.scroll(cx)))
    });

    // A visible comment opens its anchored row in the existing file view.
    click(cx, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-thread-panel").is_some());
    assert!(cx.debug_bounds("since-comment").is_none());

    cx.simulate_keystrokes("o");
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("since-comment").is_some());
    assert!(cx.debug_bounds("commented-version").is_some());
    assert!(cx.debug_bounds("comment-now").is_some());
    assert!(cx.debug_bounds("comment-old-number-2").is_some());
    assert!(cx.debug_bounds("comment-since-status").is_some());
    let root = cx.debug_bounds("comment-message-0").unwrap().center().y;
    let change = cx.debug_bounds("comment-change-0").unwrap().center().y;
    let reply = cx.debug_bounds("comment-message-1").unwrap().center().y;
    assert!(root < change && change < reply);
    let before_section = cx.update(|_, cx| {
        let review = review.read(cx);
        let section = review.comments.section.as_ref().unwrap();
        assert_eq!(section.now, fixture.head);
        let content = section.content.as_ref().unwrap();
        assert_eq!(content.version.as_deref(), Some(fixture.commented.as_str()));
        assert_eq!(content.history.status, SinceStatus::LinesChanged);
        assert_eq!(content.history.commits[0].sha, fixture.head);
        let SectionView::Diff(view) = &content.view else {
            unreachable!()
        };
        let diff = view.read(cx).diff();
        assert_eq!(diff.rows[diff.row_of_old(2).unwrap()].text, "anchor");
        assert_eq!(diff.rows[diff.row_of_new(2).unwrap()].text, "after");
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        top_row(view.scroll(cx))
    });
    cx.simulate_keystrokes("ctrl--");
    draw(cx);
    assert!(cx.debug_bounds("since-comment").is_none());
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), original.0);
        assert_eq!(top_row(view.scroll(cx)), before_section);
    });
    click(cx, "comments-buried-pill");
    assert!(cx.debug_bounds("since-comment").is_some());
    click(cx, "comments-back-control");
    assert!(cx.debug_bounds("since-comment").is_none());

    // Opening an unavailable thread shows only the stored fragment on the left.
    click(cx, "comment-thread-2");
    assert!(cx.debug_bounds("comment-fallback").is_some());
    cx.update(|_, cx| {
        let content = review
            .read(cx)
            .comments
            .section
            .as_ref()
            .unwrap()
            .content
            .as_ref()
            .unwrap();
        assert_eq!(content.history.status, SinceStatus::CheckByComparing);
        let SectionView::Snippet { rows, right, .. } = &content.view else {
            unreachable!()
        };
        assert_eq!(
            rows.rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["old", "anchor"]
        );
        assert_eq!(right.len(), 4);
        assert_eq!(right.line(1), "after");
    });

    // A version switch re-places the same response even if gh is now unavailable.
    fs::remove_file(fixture.temp.0.join("comments.json")).unwrap();
    cx.simulate_keystrokes(",");
    cx.run_until_parked();
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("comments-unavailable").is_none());
    assert!(cx.debug_bounds("since-comment").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        assert_eq!(ready.opened.shown_head(), fixture.commented);
        assert!(review.target(0, cx).is_some());
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let thread = review.threads()[0].clone();
            review.open_comment_section(thread, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        let content = section.content.as_ref().unwrap();
        assert_eq!(content.history.status, SinceStatus::Untouched);
        assert!(content.history.commits.is_empty());
    });
}

#[gpui::test]
fn failed_comment_read_leaves_diff_and_version_navigation_available(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fs::remove_file(fixture.temp.0.join("comments.json")).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    assert!(cx.debug_bounds("comment-threads").is_none());
    cx.simulate_keystrokes(",");
    cx.run_until_parked();
    draw(cx);
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), Some(TabId::Pr(0)));
        assert_eq!(ready.opened.shown_head(), fixture.commented);
        assert!(matches!(ready.files[&0], FileState::Shown { .. }));
    });
    assert!(cx.debug_bounds("comments-unavailable").is_some());
}
