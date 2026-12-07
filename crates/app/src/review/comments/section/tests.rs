use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Focusable, Pixels, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext};
use hunk_review_core::comments::Rootless;
use hunk_review_core::config::{Config, Dirs};
use hunk_review_core::i18n::set_test_locale;
use hunk_review_core::interdiff::{CompareFrom, PreviousDiff};
use hunk_review_core::marks::Marks;
use hunk_review_core::pr::{Gh, PrInfo, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{Git, Repo};
use lievre_gpui::core::theme::{Mode, Theme};
use lievre_gpui::tokens::SCHEMES;
use lievre_gpui::ui::LievreTheme;

use super::super::super::{DiffMode, FileState, Ready, TabId, top_row};
use super::super::blocks::INLINE_PANEL_MAX_HEIGHT;
use super::*;
use crate::diff_mode::tests::TempDir;
use crate::review_progress::FileProgress;

// A Japanese phrase for the wrapping fixtures, escaped for the catalog check.
const JAPANESE_PHRASE: &str =
    "\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{9577}\u{3044}\u{6bb5}\u{843d}\u{3092}";

struct Fixture {
    temp: TempDir,
    session: Arc<Session>,
    opened: Arc<Opened>,
    commented: String,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        Self::with_file_comment(false)
    }

    fn with_file_comment(file_only: bool) -> Self {
        Self::build(file_only, false, false)
    }

    fn with_second_file() -> Self {
        Self::build(false, true, false)
    }

    fn set_comment_body(&self, body: &str) {
        let page = self.temp.0.join("comments.json");
        let response = fs::read_to_string(&page).unwrap();
        let original = r"First line\nSecond line";
        assert!(response.contains(original));
        fs::write(page, response.replace(original, &body.replace('\n', r"\n"))).unwrap();
    }

    fn build(file_only: bool, second_file: bool, second_hunk: bool) -> Self {
        Self::build_with_pending(file_only, second_file, second_hunk, false)
    }

    fn build_with_pending(
        file_only: bool,
        second_file: bool,
        second_hunk: bool,
        include_pending: bool,
    ) -> Self {
        let temp = TempDir::new();
        let root = &temp.0;
        git(root, &["init", "-b", "main"]);
        let commit = |parent: Option<&str>, line: &str, message: &str| {
            let mut text = format!("context\n{line}\nkeep\ntrailing\n");
            if second_hunk {
                text.push_str(&"unchanged\n".repeat(20));
                text.push_str(line);
                text.push('\n');
            }
            fs::write(root.join("file.txt"), &text).unwrap();
            git(root, &["add", "file.txt"]);
            if second_file {
                fs::write(root.join("other.txt"), &text).unwrap();
                git(root, &["add", "other.txt"]);
            }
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
            let reply = if include_pending && id == "visible" {
                r#",{"id":"pending-reply","state":"PENDING","author":{"login":"viewer"},"body":"Pending reply","createdAt":"2026-12-04T00:05:00Z","originalCommit":null,"diffHunk":"","replyTo":{"fullDatabaseId":"1"}}"#
            } else if replies {
                r#",{"databaseId":2,"author":{"login":"bob"},"body":"I checked","createdAt":"2026-12-04T00:05:00Z","originalCommit":null,"diffHunk":"","replyTo":{"databaseId":1}}"#
            } else {
                ""
            };
            let node = format!(
                r#"{{"id":"{id}","path":"file.txt","diffSide":"RIGHT","startDiffSide":"RIGHT","originalLine":2,"originalStartLine":1,"isResolved":{resolved},"viewerCanResolve":true,"viewerCanUnresolve":true,"subjectType":"LINE","comments":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{{"databaseId":1,"author":null,"body":"First line\nSecond line","createdAt":"2026-12-04T00:00:00Z","originalCommit":{commit},"diffHunk":"@@ -2 +2 @@\n-old\n+anchor","replyTo":null}}{reply}]}}}}"#
            );
            if include_pending && id == "buried" {
                node.replace(
                    r#""viewerCanResolve":true"#,
                    r#""viewerCanResolve":true,"viewerCanReply":true,"isOutdated":true"#,
                )
                .replace(
                    r#""databaseId":1,"author":null"#,
                    r#""fullDatabaseId":"1","state":"PENDING","author":{"login":"viewer"}"#,
                )
                .replace(r#""replyTo":null}"#, r#""replyTo":null},null"#)
                .replace(
                    r#""originalCommit":null"#,
                    &format!(r#""originalCommit":{commit}"#),
                )
            } else {
                node
            }
        };
        let nodes = if file_only {
            node("file", Some(&head), false, false)
                .replace(r#""subjectType":"LINE""#, r#""subjectType":"FILE""#)
        } else {
            [
                node("buried", Some(&commented), false, true),
                node("kept", Some(&kept), true, false),
                node("unavailable", None, false, false),
                node("visible", Some(&head), false, false),
            ]
            .join(",")
        };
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
        let runner = Runner::with(
            Some(&path),
            &[],
            root.clone(),
            Some(root.join("commands.log")),
        );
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

    fn apply_successful_reload(&self, review: &mut Review, cx: &mut Context<Review>) {
        review.cleanup_started = true;
        review.apply_loaded_review(self.opened.clone(), self.opened.clone(), None, cx);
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

fn advance_resize_clock(cx: &mut VisualTestContext, ms: u64) {
    let executor = cx.update(|_, cx| cx.background_executor().clone());
    cx.run_until_parked();
    executor.advance_clock(Duration::from_millis(ms));
    cx.run_until_parked();
    draw(cx);
}

fn with_layout<T>(cx: &mut VisualTestContext, f: impl FnOnce(&mut Window, &mut App) -> T) -> T {
    let mut result = None;
    cx.draw(
        point(px(0.0), px(0.0)),
        size(AvailableSpace::MinContent, AvailableSpace::MinContent),
        |window, cx| {
            result = Some(f(window, cx));
            div()
        },
    );
    result.unwrap()
}

#[track_caller]
fn wait_for_review(cx: &mut VisualTestContext, entity: &gpui::Entity<Review>) {
    wait_for_review_work(cx, entity, true);
}

#[track_caller]
fn wait_for_review_work(
    cx: &mut VisualTestContext,
    entity: &gpui::Entity<Review>,
    wait_for_resolves: bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        // Rendering starts placement/comparison work and can open a file for a queued reveal.
        draw(cx);
        let pending = cx.update(|_, cx| {
            let review = entity.read(cx);
            let comments = &review.comments;
            [
                (review.reloading, "reload"),
                (review.pending_version.is_some(), "version"),
                (review.timeline_task.is_some(), "timeline"),
                (
                    matches!(&review.state, State::Ready(ready)
                        if ready.scanning || ready.files.values().any(|file| matches!(file, FileState::Loading))),
                    "files",
                ),
                (comments.read_task.is_some(), "comment read"),
                (review.auto_comment_read_pending(), "automatic comment read"),
                (comments.posted.busy(), "posted comment write"),
                (comments.writing.draft_lock_retry.is_some(), "draft lock retry"),
                (comments.placement_task.is_some(), "comment placement"),
                (comments.historical_task.is_some(), "historical placement"),
                (wait_for_resolves && !comments.resolving.is_empty(), "resolve"),
                (
                    comments.section.as_ref().is_some_and(|section| section.content.is_none()),
                    "comment section",
                ),
                (
                    comments.reveal.as_ref().is_some_and(|reveal| reveal.pending),
                    "comment reveal",
                ),
            ]
            .into_iter()
            .filter_map(|(pending, name)| pending.then_some(name))
            .collect::<Vec<_>>()
        });
        if pending.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "review work timed out: {pending:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[track_caller]
fn click(cx: &mut VisualTestContext, review: &gpui::Entity<Review>, selector: &'static str) {
    let point = cx.debug_bounds(selector).unwrap().center();
    cx.simulate_click(point, Default::default());
    wait_for_review(cx, review);
}

fn writing_window<'a>(
    cx: &'a mut TestAppContext,
    fixture: &Fixture,
) -> (gpui::Entity<Review>, &'a mut VisualTestContext) {
    set_test_locale("en");
    cx.update(|cx| {
        cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper)));
        lievre_gpui::ui::textarea::init(cx);
    });
    cx.add_window_view(|_, cx| {
        let mut review = fixture.review(cx);
        review.load_drafts();
        review
    })
}

fn click_gutter_comment(cx: &mut VisualTestContext, review: &gpui::Entity<Review>) {
    let click = cx.update(|_, cx| {
        let view = review.read(cx).shown().unwrap();
        let scroll = view.scroll(cx).0.borrow().base_handle.clone();
        let bounds = scroll.bounds();
        let row = view.hunk_display_row(0, cx);
        point(
            bounds.origin.x + px(36.),
            bounds.origin.y + scroll.offset().y + px((row as f32 + 0.5) * ROW),
        )
    });
    cx.simulate_click(click, Default::default());
    draw(cx);
}

fn submit_textarea(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    });
    draw(cx);
}

#[gpui::test]
fn compose_gutter_a_discard_refresh_and_save(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |this, cx| this.set_cursor(TabId::Pr(0), None, cx)));
    click_gutter_comment(cx, &review);
    assert!(cx.debug_bounds("comment-composer").is_some());
    let composer_rows = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let view = review.read(cx).shown().unwrap();
            let blocks = view.blocks().borrow();
            let block = blocks
                .slots
                .iter()
                .find(|slot| slot.id == "comment-composer".into())
                .unwrap();
            block.end - block.start
        })
    };
    let initial_rows = composer_rows(cx);
    cx.simulate_input("draft-body");
    cx.simulate_keystrokes("space enter enter enter enter");
    draw(cx);
    assert!(composer_rows(cx) > initial_rows);
    cx.update(|_, cx| {
        review.update(cx, |this, cx| {
            this.read_comments(cx);
            this.open_file(1, cx);
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("discard-panel").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_none());
    assert!(cx.debug_bounds("comment-composer").is_some());
    submit_textarea(cx);
    let drafts =
        hunk_review_core::drafts::Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    assert_eq!(drafts.count(), 1);
    assert!(
        matches!(drafts.iter().next(), Some(hunk_review_core::drafts::Draft::Comment {
        commit, anchor, body, ..
    }) if commit == &fixture.head && anchor.path == "file.txt" && anchor.end == 2 && body.trim_end() == "draft-body"),
        "{drafts:?}"
    );
    assert!(cx.debug_bounds("draft-panel").is_some());
    cx.update(|_, cx| {
        review.update(cx, |this, cx| {
            this.set_cursor(
                TabId::Pr(0),
                Some(lievre_gpui::core::code::Position::new(1, 0)),
                cx,
            );
            assert_eq!(this.drafts().count(), 1);
        })
    });
    cx.simulate_keystrokes("a");
    draw(cx);
    assert!(cx.debug_bounds("comment-composer").is_some());
    cx.simulate_input("second body");
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("comment-composer").is_none());
    cx.update(|_, cx| review.update(cx, |this, cx| this.view_version(&fixture.commented, cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("draft-panel").is_none());
    cx.update(|_, cx| assert_eq!(review.read(cx).drafts().count(), 1));
}

#[gpui::test]
fn comment_key_falls_back_to_the_current_hunk_between_hunks(cx: &mut TestAppContext) {
    use lievre_gpui::core::code::Position;

    let fixture = Fixture::build(false, false, true);
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|window, cx| {
        review.update(cx, |this, cx| {
            let view = this.shown().unwrap();
            let diff = view.diff(cx);
            let gap = diff.row_of_new(11).unwrap();
            assert_eq!(diff.hunks.len(), 2);
            assert!(!diff.hunks.iter().any(|hunk| hunk.rows.contains(&gap)));
            this.set_cursor(TabId::Pr(0), Some(Position::new(10, 0)), cx);
            window.focus(&this.focus.as_ref().unwrap().0, cx);
        })
    });
    cx.simulate_keystrokes("a");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let this = review.read(cx);
        assert!(this.comments.writing.compose.is_some(), "{:?}", this.note);
    });
    assert!(cx.debug_bounds("comment-composer").is_some());
    cx.simulate_input("comment on the first hunk");
    submit_textarea(cx);
    cx.update(|_, cx| {
        assert!(matches!(
            review.read(cx).drafts().next(),
            Some(hunk_review_core::drafts::Draft::Comment { anchor, .. })
                if anchor.end == 2 && anchor.start.is_none()
        ));
    });
}

fn write_send_sink(fixture: &Fixture, head: &str, pending: bool, result: &str) {
    let root = &fixture.temp.0;
    let preflight = format!(
        r#"{{"data":{{"repository":{{"pullRequest":{{"headRefOid":"{head}","reviews":{{"totalCount":{count}}}}}}}}}}}"#,
        count = u8::from(pending)
    );
    fs::write(root.join("preflight.json"), preflight + "\n").unwrap();
    fs::write(root.join("send-result"), format!("{result}\n")).unwrap();
    fs::write(
        root.join("bin/gh"),
        r#"#!/bin/sh
set -eu
root=${0%/*}/..
case "$4" in
  graphql)
    case "$6" in
      *'reviewThreads(first: 50, after: $cursor)'*)
        printf '%s\n' read >> "$root/reads"
        file=comments.json
        if [ -f "$root/posts" ] && [ -f "$root/sent-comments.json" ]; then
          file=sent-comments.json
        fi ;;
      *headRefOid*) file=preflight.json ;;
      *) exit 2 ;;
    esac
    while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$root/$file"
    ;;
  -X)
    test "$5" = POST
    while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done >> "$root/posts"
    IFS= read -r result < "$root/send-result"
    case "$result" in
      ok) printf '{}\n' ;;
      rejected) printf 'gh: rejected (HTTP 422)\n' >&2; exit 1 ;;
      unknown) printf 'lost response\n' >&2; exit 1 ;;
      *) exit 2 ;;
    esac ;;
  repos/*/compare/*) printf '{"status":"diverged"}\n' ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
}

fn posted_comment_fixture(fixture: &Fixture, result: &str) -> String {
    let root = &fixture.temp.0;
    let mut page = fs::read_to_string(root.join("comments.json")).unwrap();
    let fields = r#""databaseId":1,"author":null"#;
    let start = page.rfind(fields).unwrap();
    page.replace_range(
        start..start + fields.len(),
        r#""id":"posted","fullDatabaseId":"17","viewerCanUpdate":true,"viewerCanDelete":true,"author":{"login":"Viewer"}"#,
    );
    fs::write(root.join("comments.json"), &page).unwrap();
    fs::write(root.join("mutation-result"), format!("{result}\n")).unwrap();
    fs::write(
        root.join("bin/gh"),
        r#"#!/bin/sh
set -eu
root=${0%/*}/..
test "$1 $2 $3" = "api --hostname example.test"
case "$4" in
  graphql)
    case "$6" in *'reviewThreads(first: 50, after: $cursor)'*) ;; *) exit 2 ;; esac
    if [ -f "$root/mutation-started" ]; then
      printf 'read\n' >> "$root/mutation-reads"
      if [ -f "$root/fail-read" ]; then exit 1; fi
      if [ -f "$root/mutation-comments.json" ]; then
        cat "$root/mutation-comments.json"
        exit 0
      fi
    fi
    cat "$root/comments.json" ;;
  -i)
    case "$5" in repos/o/r/pulls/comments/*) ;; *) exit 2 ;; esac
    printf 'GET\n' >> "$root/direct-reads"
    if [ -f "$root/direct-comment" ]; then
      cat "$root/direct-comment"
      case "$(head -n 1 "$root/direct-comment")" in *" 200 "*) exit 0 ;; *) exit 1 ;; esac
    fi
    printf 'HTTP/2.0 200 OK\n\n%s' '{"body":"First line\nSecond line"}' ;;
  -X)
    test "$6" = repos/o/r/pulls/comments/17
    case "$5" in
      PATCH) test "$7 $8" = "--input -"; cat >> "$root/patch-body" ;;
      DELETE) test "$#" = 6 ;;
      *) exit 2 ;;
    esac
    printf '%s\n' "$5" >> "$root/mutation-started"
    IFS= read -r result < "$root/mutation-result"
    case "$result" in
      ok) printf '{}\n' ;;
      rejected) printf 'gh: denied (HTTP 404)\n' >&2; exit 1 ;;
      unknown) printf 'lost reply\n' >&2; exit 1 ;;
      *) exit 2 ;;
    esac ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    page
}

fn write_direct_comment(root: &Path, reply: &str) {
    fs::write(root.join("direct-comment"), reply).unwrap();
}

fn set_posted_input(cx: &mut VisualTestContext, review: &gpui::Entity<Review>, body: &str) {
    cx.update(|window, cx| {
        let input = review
            .read(cx)
            .comments
            .writing
            .compose
            .as_ref()
            .unwrap()
            .input
            .clone();
        input.update(cx, |input, cx| input.set_text(body, window, cx));
        window.focus(&input.read(cx).focus_handle(cx), cx);
    });
    draw(cx);
}

#[gpui::test]
fn posted_edit_and_delete_eligibility_and_keyboard_order(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");

    for (editable, deletable, pending, id, expected) in [
        (false, true, false, Some(17), (false, true)),
        (true, false, false, Some(17), (true, false)),
        (true, true, true, Some(17), (false, false)),
        (true, true, false, None, (false, false)),
        (true, true, false, Some(17), (true, true)),
    ] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
                let comment = &mut threads.threads[0].comments[0];
                comment.can_edit = editable;
                comment.can_delete = deletable;
                comment.pending = pending;
                comment.database_id = id;
                review.update_comment_threads(threads, cx);
                cx.notify();
            })
        });
        wait_for_review(cx, &review);
        assert_eq!(
            (
                cx.debug_bounds("posted-edit-17").is_some(),
                cx.debug_bounds("posted-delete-17").is_some()
            ),
            expected,
        );
    }
    click(cx, &review, "posted-edit-17");
    assert!(cx.debug_bounds("posted-delete-17").is_none());
    assert!(cx.debug_bounds("posted-editor").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("posted-editor").is_none());
    let edit = focus_posted_control(cx, "posted-edit-17");
    let delete = focus_posted_control(cx, "posted-delete-17");
    assert_ne!(edit, delete, "the two links must focus separately");
    cx.update(|window, cx| window.focus(&edit, cx));
    draw(cx);
    cx.simulate_keystrokes("tab");
    draw(cx);
    assert!(
        cx.update(|window, _| delete.is_focused(window)),
        "Tab from Edit must select Delete"
    );
    activate_focused(cx, "space");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-edit-17").is_none());
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    draw(cx);
    activate_focused(cx, "enter");
    draw(cx);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
    assert!(!fixture.temp.0.join("mutation-started").exists());
    focus_posted_control(cx, "posted-delete-17");
    cx.simulate_keystrokes("shift-tab");
    draw(cx);
    activate_focused(cx, "space");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-editor").is_some());
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        assert!(
            !ready.viewed(0)[0],
            "Space on comment actions must not mark a hunk viewed"
        );
    });
}

fn focus_posted_control(cx: &mut VisualTestContext, selector: &'static str) -> gpui::FocusHandle {
    let at = cx.debug_bounds(selector).unwrap().center();
    let away = point(px(0.0), px(0.0));
    let left = gpui::MouseButton::Left;
    cx.simulate_mouse_move(at, None, Default::default());
    cx.simulate_mouse_down(at, left, Default::default());
    cx.simulate_mouse_move(away, Some(left), Default::default());
    cx.simulate_mouse_up(away, left, Default::default());
    draw(cx);
    cx.update(|window, cx| window.focused(cx).unwrap())
}

fn activate_focused(cx: &mut VisualTestContext, key: &'static str) {
    cx.simulate_keystrokes(key);
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse(key).unwrap(),
    });
}

#[gpui::test]
fn held_comment_rows_refresh_posted_controls_and_focus_during_placement(cx: &mut TestAppContext) {
    use super::super::edit::Mutation;

    let fixture = Fixture::new();
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.invalidate_comment_placement();
            review.comments.placement_task = Some(gpui::Task::ready(()));
            cx.notify();
        })
    });
    draw(cx);
    let edit = cx.debug_bounds("posted-edit-17").unwrap().center();
    cx.simulate_click(edit, Default::default());
    draw(cx);
    assert!(cx.debug_bounds("posted-editor").is_some());
    cx.update(|window, cx| {
        let review = review.read(cx);
        assert!(review.comment_placement_is_loading());
        let input = &review.comments.writing.compose.as_ref().unwrap().input;
        assert!(input.read(cx).focus_handle(cx).is_focused(window));
    });

    set_posted_input(cx, &review, "edited body");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.finish_posted_mutation(
                Mutation::Edit {
                    id: 17,
                    body: "edited body".into(),
                },
                Ok(()),
                cx,
            );
            review.cancel_comment_read();
            review.comments.placement_task = Some(gpui::Task::ready(()));
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("posted-editor").is_none());
    assert!(cx.debug_bounds("comment-inline-visible").is_some());

    let delete = cx.debug_bounds("posted-delete-17").unwrap().center();
    cx.simulate_click(delete, Default::default());
    draw(cx);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    draw(cx);
    activate_focused(cx, "enter");
    draw(cx);
    assert!(
        cx.debug_bounds("posted-delete-confirmation").is_none(),
        "Cancel must receive focus while placement waits"
    );
    assert!(!fixture.temp.0.join("mutation-started").exists());

    let delete = cx.debug_bounds("posted-delete-17").unwrap().center();
    cx.simulate_click(delete, Default::default());
    draw(cx);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.finish_posted_mutation(Mutation::Delete { id: 17 }, Ok(()), cx);
            review.cancel_comment_read();
            review.comments.placement_task = Some(gpui::Task::ready(()));
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
    assert!(cx.debug_bounds("comment-inline-visible").is_none());
}

#[gpui::test]
fn posted_link_focus_does_not_consume_review_navigation(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.open_file(1, cx)));
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-3");
    focus_posted_control(cx, "posted-edit-17");
    cx.update(|window, cx| {
        let review = review.read(cx);
        assert!(review.write_handles_keys("space", window, cx));
        assert!(!review.write_handles_keys("j", window, cx));
        assert!(!review.write_handles_keys("k", window, cx));
    });
    cx.simulate_keystrokes("ctrl-tab");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), Some(TabId::Pr(1)));
    });
}

#[gpui::test]
fn posted_editor_and_delete_confirmation_buttons_own_space_and_enter(cx: &mut TestAppContext) {
    for key in ["space", "enter"] {
        let fixture = Fixture::new();
        let page = posted_comment_fixture(&fixture, "rejected");
        let root = &fixture.temp.0;
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "timeline-comment-3");
        assert!(cx.debug_bounds("comment-inline-visible").is_some());
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.set_cursor(
                    TabId::Pr(0),
                    Some(lievre_gpui::core::code::Position::new(1, 0)),
                    cx,
                );
            })
        });
        click(cx, &review, "posted-edit-17");
        set_posted_input(cx, &review, "edited by keyboard");
        cx.simulate_keystrokes("tab tab");
        draw(cx);
        activate_focused(cx, key);
        wait_for_review(cx, &review);
        assert!(
            cx.debug_bounds("posted-edit-failed").is_some(),
            "Save with {key}"
        );
        assert_eq!(
            fs::read_to_string(root.join("mutation-started")).unwrap(),
            "PATCH\n"
        );

        fs::write(root.join("mutation-result"), "ok\n").unwrap();
        fs::write(
            root.join("mutation-comments.json"),
            page.replace(r"First line\nSecond line", "edited by keyboard"),
        )
        .unwrap();
        set_posted_input(cx, &review, "edited by keyboard");
        cx.simulate_keystrokes("tab");
        draw(cx);
        activate_focused(cx, key);
        wait_for_review(cx, &review);
        assert!(
            cx.debug_bounds("posted-editor").is_none(),
            "Retry with {key}"
        );
        assert_eq!(
            fs::read_to_string(root.join("mutation-started")).unwrap(),
            "PATCH\nPATCH\n"
        );

        click(cx, &review, "posted-edit-17");
        cx.simulate_keystrokes("tab");
        draw(cx);
        activate_focused(cx, key);
        wait_for_review(cx, &review);
        assert!(
            cx.debug_bounds("posted-editor").is_none(),
            "Cancel edit with {key}"
        );

        click(cx, &review, "posted-delete-17");
        draw(cx);
        activate_focused(cx, key);
        wait_for_review(cx, &review);
        assert!(
            cx.debug_bounds("posted-delete-confirmation").is_none(),
            "Cancel deletion with {key}"
        );
        assert_eq!(
            fs::read_to_string(root.join("mutation-started")).unwrap(),
            "PATCH\nPATCH\n"
        );

        fs::write(
            root.join("mutation-comments.json"),
            r#"{"data":{"viewer":{"login":"viewer"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#,
        )
        .unwrap();
        click(cx, &review, "posted-delete-17");
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        activate_focused(cx, key);
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
        assert_eq!(
            fs::read_to_string(root.join("mutation-started")).unwrap(),
            "PATCH\nPATCH\nDELETE\n"
        );
        cx.update(|_, cx| {
            let review = review.read(cx);
            assert!(review.threads().is_empty(), "Confirm deletion with {key}");
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert!(
                !ready.viewed(0)[0],
                "{key} on comment buttons must not mark a hunk viewed"
            );
        });
    }
}

#[gpui::test]
fn posted_edit_discards_safely_and_keeps_a_successful_body_after_read_failure(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let root = &fixture.temp.0;
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    cx.update(|_, cx| {
        let review = review.read(cx);
        let compose = review.comments.writing.compose.as_ref().unwrap();
        assert_eq!(compose.input.read(cx).text(), "First line\nSecond line");
    });
    set_posted_input(cx, &review, "First line\r\nSecond line");
    click(cx, &review, "posted-save");
    assert!(!root.join("mutation-started").exists());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_none());
    assert!(cx.debug_bounds("posted-editor").is_none());

    click(cx, &review, "posted-edit-17");
    set_posted_input(cx, &review, "   ");
    click(cx, &review, "posted-save");
    assert!(!root.join("mutation-started").exists());
    set_posted_input(cx, &review, "updated body  ");
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_none());
    assert!(cx.debug_bounds("posted-editor").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| review.view_version(&fixture.commented, cx));
    });
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_none());
    assert!(cx.debug_bounds("posted-editor").is_some());

    fs::write(root.join("fail-read"), "").unwrap();
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            review.save_composer(cx);
            assert!(review.comments.posted.sending());
            assert!(review.escape_writing(window, cx));
            assert_eq!(review.comments.writing.hint, Some("comments.busy"));
            assert!(!review.write_close(cx));
            review.reload(cx);
            review.view_version(&fixture.commented, cx);
            assert!(!review.reloading);
            assert!(review.pending_version.is_none());
            assert!(review.comments.writing.compose.is_some());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-editor").is_none());
    assert!(cx.debug_bounds("posted-edit-failed").is_none());
    assert_eq!(
        fs::read_to_string(root.join("patch-body")).unwrap(),
        r#"{"body":"updated body  "}"#
    );
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(review.threads()[0].comments[0].body, "updated body  ");
        assert!(review.threads()[0].comments[0].edited);
        assert!(review.comments.read_failed);
        assert_eq!(review.drafts().count(), 0);
    });
}

#[gpui::test]
fn a_waiting_read_with_changed_body_blocks_saving_the_posted_edit(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    set_posted_input(cx, &review, "My edited text");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.threads[0].comments[0].body = "Edited elsewhere".into();
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (latest, HashMap::new()),
                cx,
            );
            assert!(review.has_comment_refresh_banner());
            review.save_composer(cx);
            assert!(!review.comments.posted.sending());
            assert_eq!(review.comments.writing.hint, Some("comments.edit_changed"));
            assert_eq!(review.threads()[0].comments[0].body, "Edited elsewhere");
            let compose = review.comments.writing.compose.as_ref().unwrap();
            assert_eq!(compose.input.read(cx).text(), "My edited text");
        })
    });
    assert!(!fixture.temp.0.join("patch-body").exists());
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            review.cancel_compose(cx);
            review.discard_changes(window, cx);
            assert!(review.comments.writing.hint.is_none());
        })
    });
}

#[gpui::test]
fn a_delayed_unconfirmed_reply_is_not_new_with_or_without_review_receipts(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Draft;
    use hunk_review_core::send::SendResult;

    for has_review_receipt in [false, true] {
        let fixture = Fixture::with_file_comment(true);
        posted_comment_fixture(&fixture, "ok");
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let mut latest = review.comments.threads.as_deref().unwrap().clone();
                let draft = Draft::reply(17, "Unconfirmed reply".into()).unwrap();
                let ids = [draft.id().to_owned()];
                let drafts = review.comments.writing.drafts.as_mut().unwrap();
                drafts.add(draft).unwrap();
                let started = std::time::SystemTime::now();
                drafts.mark_unconfirmed(&ids, started).unwrap();
                if has_review_receipt {
                    review.note_send_receipts(&SendResult {
                        review_ids: vec![900],
                        ..SendResult::default()
                    });
                } else {
                    review.note_comment_write();
                }
                // The immediate post-send read has no reply yet and clears own_write.
                let now = cx.background_executor().now();
                let order = review.comments.refresh.begin_graphql(now);
                review.install_manual_comment_read(
                    order,
                    started,
                    latest.clone(),
                    HashMap::new(),
                    cx,
                );
                latest.threads[0].comments.extend([
                    Comment {
                        id: "mine".into(),
                        author: Some("VIEWER".into()),
                        body: "Unconfirmed reply".into(),
                        created_at: "2026-12-04T00:01:00Z".into(),
                        reply_to: Some(17),
                        is_reply: true,
                        ..Comment::default()
                    },
                    Comment {
                        id: "viewer-browser".into(),
                        author: Some("viewer".into()),
                        body: "Different reply from the browser".into(),
                        created_at: "2026-12-04T00:02:00Z".into(),
                        reply_to: Some(17),
                        is_reply: true,
                        ..Comment::default()
                    },
                ]);
                if has_review_receipt {
                    latest.threads[0].comments.push(Comment {
                        id: "review-comment".into(),
                        review_database_id: Some(900),
                        author: Some("viewer".into()),
                        ..Comment::default()
                    });
                }
                let order = review
                    .comments
                    .refresh
                    .begin_graphql(cx.background_executor().now());
                review.finish_auto_comment_read(
                    order,
                    std::time::SystemTime::now(),
                    (latest, HashMap::new()),
                    cx,
                );
                assert_eq!(
                    review.threads()[0].comments.len(),
                    3 + usize::from(has_review_receipt)
                );
                assert_eq!(review.comment_refresh_changes().unwrap().new_comments, 1);
            })
        });
    }
}

#[gpui::test]
fn posted_edit_verifies_by_id_despite_incomplete_and_truncated_lists(cx: &mut TestAppContext) {
    for (result, direct, panel) in [
        (
            "rejected",
            "HTTP/2.0 200 OK\n\n{\"body\":\"changed\\r\\nbody\"}",
            "posted-edit-failed",
        ),
        ("rejected", "", "posted-editor-deleted"),
        (
            "unknown",
            "HTTP/2.0 200 OK\n\n{\"body\":\"not changed\"}",
            "posted-edit-failed",
        ),
        (
            "unknown",
            "HTTP/2.0 200 OK\n\n{\"body\":\"changed\\r\\nbody\"}",
            "",
        ),
        (
            "unknown",
            "HTTP/2.0 404 Not Found\n\n{}",
            "posted-editor-deleted",
        ),
        (
            "unknown",
            "HTTP/2.0 503 Unavailable\n\n{}",
            "posted-edit-unconfirmed",
        ),
    ] {
        let fixture = Fixture::with_file_comment(true);
        let page = posted_comment_fixture(&fixture, result);
        let root = &fixture.temp.0;
        write_direct_comment(root, direct);
        let listed = if direct.is_empty() {
            page.replace(r#""fullDatabaseId":"17""#, r#""fullDatabaseId":"18""#)
        } else {
            page.replace(r"First line\nSecond line", r"changed\r\nbody")
                .replace(r#""nodes":[{"id":"file""#, r#""nodes":[null,{"id":"file""#)
                .replace(
                    r#""comments":{"pageInfo":{"hasNextPage":false}"#,
                    r#""comments":{"pageInfo":{"hasNextPage":true}"#,
                )
        };
        fs::write(root.join("mutation-comments.json"), listed).unwrap();
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        click(cx, &review, "posted-edit-17");
        set_posted_input(cx, &review, "changed\nbody");
        click(cx, &review, "posted-save");
        assert_eq!(root.join("direct-reads").exists(), result == "unknown");
        assert_eq!(cx.debug_bounds("posted-editor").is_none(), panel.is_empty());
        assert!(root.join("mutation-reads").exists());
        if !panel.is_empty() {
            assert!(cx.debug_bounds(panel).is_some(), "{panel}");
            cx.update(|_, cx| {
                let compose = review.read(cx).comments.writing.compose.as_ref().unwrap();
                assert_eq!(compose.input.read(cx).text(), "changed\nbody");
            });
        }
        if panel == "posted-edit-unconfirmed" {
            write_direct_comment(root, "HTTP/2.0 200 OK\n\n{\"body\":\"changed\\nbody\"}");
            click(cx, &review, "retry-posted-edit");
            assert!(cx.debug_bounds("posted-editor").is_none());
            assert_eq!(
                fs::read_to_string(root.join("mutation-started")).unwrap(),
                "PATCH\n"
            );
            assert_eq!(
                fs::read_to_string(root.join("direct-reads")).unwrap(),
                "GET\nGET\n"
            );
        }
    }
}

#[gpui::test]
fn posted_delete_verifies_by_id_and_installs_the_list_independently(cx: &mut TestAppContext) {
    for (result, read, direct, panel) in [
        ("ok", "missing", 200, ""),
        ("rejected", "incomplete", 404, ""),
        ("unknown", "truncated", 404, ""),
        ("unknown", "present", 200, "posted-delete-failed"),
        ("unknown", "incomplete", 503, "posted-delete-unconfirmed"),
        ("unknown", "truncated", 503, "posted-delete-unconfirmed"),
        ("unknown", "failed", 200, "posted-delete-failed"),
    ] {
        let fixture = Fixture::with_file_comment(true);
        let page = posted_comment_fixture(&fixture, result);
        let root = &fixture.temp.0;
        write_direct_comment(
            root,
            &format!("HTTP/2.0 {direct} Response\n\n{{\"body\":\"original\"}}"),
        );
        let missing = page.replace(r#""fullDatabaseId":"17""#, r#""fullDatabaseId":"18""#);
        let response = match read {
            "present" => page,
            "incomplete" => {
                missing.replace(r#""nodes":[{"id":"file""#, r#""nodes":[null,{"id":"file""#)
            }
            "truncated" => missing.replace(
                r#""comments":{"pageInfo":{"hasNextPage":false}"#,
                r#""comments":{"pageInfo":{"hasNextPage":true}"#,
            ),
            _ => missing.clone(),
        };
        fs::write(root.join("mutation-comments.json"), response).unwrap();
        if read == "failed" {
            fs::write(root.join("fail-read"), "").unwrap();
        }
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        click(cx, &review, "posted-delete-17");
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
        assert!(cx.debug_bounds("comment-thread-panel").is_some());
        assert!(!root.join("mutation-started").exists());

        click(cx, &review, "posted-delete-17");
        if result == "ok" {
            click(cx, &review, "posted-delete-confirm");
        } else {
            cx.update(|window, cx| {
                review.update(cx, |review, cx| {
                    review.confirm_posted_delete(17, cx);
                    assert!(review.comments.posted.sending());
                    assert!(!review.escape_writing(window, cx));
                    assert!(!review.write_close(cx));
                })
            });
        }

        wait_for_review(cx, &review);
        let verified = panel.is_empty();
        if !verified {
            assert!(cx.debug_bounds(panel).is_some(), "{read} {panel}");
        }
        assert_eq!(
            cx.debug_bounds("posted-delete-confirmation").is_none(),
            verified,
            "{read}"
        );
        assert_eq!(
            fs::read_to_string(root.join("mutation-started")).unwrap(),
            "DELETE\n"
        );
        assert!(root.join("mutation-reads").exists());
        cx.update(|_, cx| {
            let review = review.read(cx);
            let id = review.threads()[0].comments[0].database_id;
            assert_eq!(
                id,
                Some(if matches!(read, "present" | "failed") {
                    17
                } else {
                    18
                })
            );
            assert_eq!(review.send_available(), read != "failed");
        });
        if direct == 503 {
            write_direct_comment(root, "HTTP/2.0 404 Not Found\n\n{}");
            click(cx, &review, "posted-delete-confirm");
            assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
            assert_eq!(
                fs::read_to_string(root.join("mutation-started")).unwrap(),
                "DELETE\n"
            );
            assert_eq!(
                fs::read_to_string(root.join("direct-reads")).unwrap(),
                "GET\nGET\n"
            );
        }
    }
}

#[gpui::test]
fn automatic_truncated_read_keeps_the_failed_delete_confirmation(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "unknown");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-delete-17");
    click(cx, &review, "posted-delete-confirm");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-delete-failed").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.threads[0].truncated = true;
            latest.threads[0].comments[0].database_id = Some(18);
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (latest, HashMap::new()),
                cx,
            );
            assert_eq!(review.threads()[0].comments[0].database_id, Some(18));
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    assert!(cx.debug_bounds("posted-delete-failed").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.threads[0].truncated = false;
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (latest, HashMap::new()),
                cx,
            );
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    click(cx, &review, "posted-delete-cancel");
}

#[gpui::test]
fn open_reply_can_be_saved_when_its_root_is_visible_in_an_unknown_thread(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    let page = posted_comment_fixture(&fixture, "ok").replace(
        r#""id":"file","path":"file.txt""#,
        r#""id":"file","viewerCanReply":true,"path":"file.txt""#,
    );
    let path = fixture.temp.0.join("comments.json");
    fs::write(&path, &page).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "comment-reply-control");
    set_posted_input(cx, &review, "Keep this reply");
    fs::write(
        &path,
        page.replace(r#""replyTo":null}]"#, r#""replyTo":null},null]"#),
    )
    .unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| {
        assert_eq!(review.threads()[0].rootless, Rootless::Unknown);
        assert_eq!(review.threads()[0].root().unwrap().database_id, Some(17));
        assert_eq!(review.reply_root(&review.threads()[0]), Some(17));
        review.save_composer(cx);
        assert!(review.comments.writing.compose.is_none());
        assert!(matches!(review.drafts().next(), Some(hunk_review_core::drafts::Draft::Reply { reply_to: 17, body, .. }) if body == "Keep this reply"));
    }));
}

#[gpui::test]
fn an_unread_reply_target_shows_a_warning_and_keeps_the_draft_save_available(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::with_file_comment(true);
    let page = posted_comment_fixture(&fixture, "ok").replace(
        r#""id":"file","path":"file.txt""#,
        r#""id":"file","viewerCanReply":true,"path":"file.txt""#,
    );
    fs::write(fixture.temp.0.join("comments.json"), page).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "comment-reply-control");
    set_posted_input(cx, &review, "Keep this reply");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.complete = false;
            let thread = &mut latest.threads[0];
            thread.rootless = Rootless::Unknown;
            thread.truncated = true;
            thread.comments[0].database_id = Some(18);
            thread.comments[0].is_reply = true;
            thread.comments[0].reply_to = Some(17);
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.install_manual_comment_read(
                order,
                std::time::SystemTime::now(),
                latest,
                HashMap::new(),
                cx,
            );
            assert!(review.reply_root(&review.threads()[0]).is_none());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("fixed-comment-composer").is_some());
    assert!(cx.debug_bounds("reply-destination-issue").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.save_composer(cx);
            assert!(review.comments.writing.compose.is_none());
            assert!(matches!(
                review.drafts().next(),
                Some(hunk_review_core::drafts::Draft::Reply { reply_to: 17, .. })
            ));
        })
    });
}

#[gpui::test]
fn a_reply_draft_edit_can_be_saved_after_its_root_disappears(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    let page = posted_comment_fixture(&fixture, "ok").replace(
        r#""id":"file","path":"file.txt""#,
        r#""id":"file","viewerCanReply":true,"path":"file.txt""#,
    );
    let path = fixture.temp.0.join("comments.json");
    fs::write(&path, &page).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "comment-reply-control");
    set_posted_input(cx, &review, "Original draft");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.save_composer(cx);
            let id = review.drafts().next().unwrap().id().to_owned();
            review.edit_draft(&id, cx);
        })
    });
    draw(cx);
    set_posted_input(cx, &review, "Edited draft");
    fs::write(
        &path,
        page.replace(r#""replyTo":null"#, r#""replyTo":{"fullDatabaseId":"42"}"#),
    )
    .unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("fixed-comment-composer").is_some());
    cx.update(|_, cx| review.update(cx, |review, cx| {
        assert!(review.reply_root(&review.threads()[0]).is_none());
        review.save_composer(cx);
        assert!(review.comments.writing.compose.is_none());
        assert!(matches!(review.drafts().next(), Some(hunk_review_core::drafts::Draft::Reply { reply_to: 17, body, .. }) if body == "Edited draft"));
    }));
}

#[gpui::test]
fn confirming_delete_reports_a_changed_or_missing_target_from_a_waiting_read(
    cx: &mut TestAppContext,
) {
    for deleted in [false, true] {
        let fixture = Fixture::with_file_comment(true);
        posted_comment_fixture(&fixture, "ok");
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        click(cx, &review, "posted-delete-17");
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let mut latest = review.comments.threads.as_deref().unwrap().clone();
                if deleted {
                    latest.threads.clear();
                } else {
                    latest.threads[0].comments[0].body = "Changed elsewhere".into();
                }
                let order = review
                    .comments
                    .refresh
                    .begin_graphql(cx.background_executor().now());
                review.finish_auto_comment_read(
                    order,
                    std::time::SystemTime::now(),
                    (latest, HashMap::new()),
                    cx,
                );
                assert!(review.has_comment_refresh_banner());
                review.confirm_posted_delete(17, cx);
                assert!(!review.comments.posted.sending());
                assert_eq!(
                    review.comments.writing.hint,
                    Some(if deleted {
                        "comments.refresh_deleted"
                    } else {
                        "comments.delete_changed"
                    })
                );
            })
        });
        draw(cx);
        assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
        assert!(cx.debug_bounds("review-send-notice").is_some());
        assert!(!fixture.temp.0.join("mutation-started").exists());
    }
}

#[gpui::test]
fn timed_refresh_uses_etags_and_r_applies_the_waiting_result(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    let root = &fixture.temp.0;
    let page = posted_comment_fixture(&fixture, "ok");
    let gh = root.join("bin/gh");
    let original = fs::read_to_string(&gh).unwrap();
    let conditional = r#"#!/bin/sh
set -eu
root="${0%/*}/.."
case "$*" in
  *" -i "*"/comments?per_page=100&page=1")
    printf '%s\n' "$*" >> "$root/rest.log"
    etag=$(cat "$root/etag")
    case "$*" in
      *"If-None-Match: $etag"*) printf 'HTTP/2.0 304 Not Modified\r\n\r\n'; exit 1 ;;
    esac
    printf 'HTTP/2.0 200 OK\r\nETag: %s\r\n\r\n[]\n' "$etag"
    exit 0 ;;
  *" -i "*"/pulls/"*)
    printf 'HTTP/2.0 200 OK\r\nETag: head\r\n\r\n{"head":{"sha":"%s"}}\n' "$(cat "$root/rest-head")"
    exit 0 ;;
  *" graphql "*) printf 'read\n' >> "$root/graphql.log" ;;
esac
"#;
    fs::write(
        &gh,
        format!(
            "{conditional}{}",
            original.lines().skip(1).collect::<Vec<_>>().join("\n")
        ),
    )
    .unwrap();
    fs::write(root.join("etag"), "empty").unwrap();
    fs::write(root.join("rest-head"), &fixture.head).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.comment_activation(true, cx)));
    let count_reads = || {
        fs::read_to_string(root.join("graphql.log"))
            .unwrap()
            .lines()
            .count()
    };
    let initial = count_reads();
    advance_resize_clock(cx, 180_000);
    wait_for_review(cx, &review);
    assert_eq!(count_reads(), initial + 1);
    assert!(cx.debug_bounds("comment-refresh-banner").is_none());
    cx.simulate_keystrokes("r");
    wait_for_review(cx, &review);
    assert_eq!(count_reads(), initial + 1);

    let changed = page.replace(r"First line\nSecond line", "Changed outside");
    fs::write(root.join("comments.json"), changed).unwrap();
    fs::write(root.join("etag"), "empty-again").unwrap();
    advance_resize_clock(cx, 180_000);
    wait_for_review(cx, &review);
    let rest = fs::read_to_string(root.join("rest.log")).unwrap();
    assert!(rest.contains("If-None-Match: empty"));
    assert_eq!(count_reads(), initial + 1);
    for _ in 0..4 {
        advance_resize_clock(cx, 180_000);
        wait_for_review(cx, &review);
    }
    assert_eq!(count_reads(), initial + 2);
    assert!(cx.debug_bounds("comment-refresh-banner").is_some());
    cx.update(|_, cx| {
        assert_eq!(
            review.read(cx).threads()[0].comments[0].body,
            "First line\nSecond line"
        )
    });
    cx.simulate_keystrokes("r");
    draw(cx);
    assert!(cx.debug_bounds("comment-refresh-banner").is_none());
    cx.update(|_, cx| {
        assert_eq!(
            review.read(cx).threads()[0].comments[0].body,
            "Changed outside"
        )
    });

    cx.update(|_, cx| review.update(cx, |review, cx| review.comment_activation(false, cx)));
    advance_resize_clock(cx, 180_000);
    wait_for_review(cx, &review);
    assert_eq!(count_reads(), initial + 2);
    fs::write(
        root.join("rest-head"),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )
    .unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comments.writing.send_task = Some(Task::ready(()));
            review.comment_activation(true, cx);
        })
    });
    assert_eq!(count_reads(), initial + 2);
    cx.update(|_, cx| review.update(cx, |review, _| review.comments.writing.send_task = None));
    wait_for_review(cx, &review);
    assert_eq!(count_reads(), initial + 3);
    assert!(cx.debug_bounds("head-refresh-banner").is_some());
}

#[gpui::test]
fn delayed_send_receipts_are_kept_until_each_post_appears(cx: &mut TestAppContext) {
    use hunk_review_core::send::SendResult;

    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let before = review.comments.threads.as_deref().unwrap().clone();
            let now = cx.background_executor().now();
            let old_order = review.comments.refresh.begin_graphql(now);
            let own = [
                Comment {
                    id: "reply-sent-here".into(),
                    author: Some("viewer".into()),
                    ..Comment::default()
                },
                Comment {
                    id: "review-sent-here".into(),
                    author: Some("viewer".into()),
                    review_database_id: Some(900),
                    ..Comment::default()
                },
            ];
            let external = Comment {
                id: "reply-sent-in-browser".into(),
                author: Some("viewer".into()),
                ..Comment::default()
            };
            review.note_send_receipts(&SendResult {
                reply_ids: vec!["reply-sent-here".into()],
                review_ids: vec![900],
                ..SendResult::default()
            });
            // Reloading the PR can still return the snapshot from before both posts.
            review.reset_comment_refresh();
            let manual_order = review.comments.refresh.begin_graphql(now);
            review.install_manual_comment_read(
                manual_order,
                std::time::SystemTime::now(),
                before.clone(),
                HashMap::new(),
                cx,
            );
            let [reply, review_comment] = own;
            let mut after = before.clone();
            after.threads[0].comments.push(reply);
            let order = review.comments.refresh.begin_graphql(now);
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (after.clone(), HashMap::new()),
                cx,
            );
            assert_eq!(review.threads()[0].comments.len(), 2);
            assert!(!review.has_comment_refresh_banner());

            after.threads[0].comments.extend([review_comment, external]);
            let order = review.comments.refresh.begin_graphql(now);
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (after.clone(), HashMap::new()),
                cx,
            );
            assert!(!review.comments.read_failed);
            assert_eq!(review.threads()[0].comments.len(), 4);
            assert_eq!(review.comment_refresh_changes().unwrap().new_comments, 1);
            review.finish_auto_comment_read(
                old_order,
                std::time::SystemTime::now(),
                (before, HashMap::new()),
                cx,
            );
            assert_eq!(review.threads()[0].comments.len(), 4);
            assert_eq!(review.comment_refresh_changes().unwrap().new_comments, 1);
            let order = review.comments.refresh.begin_graphql(now);
            review.install_manual_comment_read(
                order,
                std::time::SystemTime::now(),
                after.clone(),
                HashMap::new(),
                cx,
            );
            assert_eq!(review.comment_refresh_changes().unwrap().new_comments, 1);
            let order = review.comments.refresh.begin_graphql(now);
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (after, HashMap::new()),
                cx,
            );
            assert_eq!(review.comment_refresh_changes().unwrap().new_comments, 1);
            review.reload_checked_comments(cx);
            assert!(!review.has_comment_refresh_banner());
        })
    });
}

#[gpui::test]
fn editing_applies_the_waiting_read_only_after_discard(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_fixture_with_deletable_reply(&fixture);
    let file = fixture.temp.0.join("comments.json");
    let page = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        page.replace(
            r#""fullDatabaseId":"18","viewerCanDelete":true"#,
            r#""fullDatabaseId":"18","viewerCanUpdate":true,"viewerCanDelete":true"#,
        ),
    )
    .unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    set_posted_input(cx, &review, "unsaved text");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.threads[0].comments[1].body = "Updated elsewhere".into();
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (latest, HashMap::new()),
                cx,
            );
            review.start_posted_edit(18, cx);
            assert!(review.has_comment_refresh_banner());
            assert_eq!(review.posted_editor_id(), Some(17));
            assert!(review.cancel_discard("keep-editing", cx));
            assert!(review.has_comment_refresh_banner());
            assert_eq!(review.threads()[0].comments[1].body, "Another comment");
            review.start_posted_edit(18, cx);
        })
    });
    cx.update(|window, cx| review.update(cx, |review, cx| review.discard_changes(window, cx)));
    draw(cx);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.has_comment_refresh_banner());
        assert_eq!(review.posted_editor_id(), Some(18));
        assert_eq!(
            review.comments.writing.compose.as_ref().unwrap().original,
            "Updated elsewhere"
        );
    });
}

#[gpui::test]
fn delete_uses_the_waiting_read_and_reports_a_missing_target_without_send(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut latest = review.comments.threads.as_deref().unwrap().clone();
            latest.threads.clear();
            let order = review
                .comments
                .refresh
                .begin_graphql(cx.background_executor().now());
            review.finish_auto_comment_read(
                order,
                std::time::SystemTime::now(),
                (latest, HashMap::new()),
                cx,
            );
            assert!(review.has_comment_refresh_banner());
        })
    });
    click(cx, &review, "posted-delete-17");
    assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
    assert!(cx.debug_bounds("review-send-notice").is_some());
    assert!(!fixture.temp.0.join("mutation-started").exists());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.has_comment_refresh_banner());
        assert!(review.threads().is_empty());
        assert_eq!(
            review.comments.writing.hint,
            Some("comments.refresh_deleted")
        );
    });
}

#[gpui::test]
fn disappearing_inline_edit_and_reply_move_to_the_fixed_composer(cx: &mut TestAppContext) {
    for editing in [true, false] {
        let fixture = Fixture::new();
        let page = posted_comment_fixture(&fixture, "ok").replace(
            r#""id":"visible","path":"file.txt""#,
            r#""id":"visible","viewerCanReply":true,"path":"file.txt""#,
        );
        let path = fixture.temp.0.join("comments.json");
        fs::write(&path, &page).unwrap();
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(
            cx,
            &review,
            if editing {
                "posted-edit-17"
            } else {
                "comment-reply-control"
            },
        );
        set_posted_input(cx, &review, "Unsent text");
        assert!(cx.debug_bounds("fixed-comment-composer").is_none());
        let input = cx.update(|_, cx| {
            let review = review.read(cx);
            assert!(!review.in_comment_section());
            review
                .comments
                .writing
                .compose
                .as_ref()
                .unwrap()
                .input
                .clone()
        });

        let start = page.find(r#""id":"posted""#).unwrap();
        let replacement = page[start..]
            .replacen(
                r#""id":"posted","fullDatabaseId":"17""#,
                r#""id":"replacement","fullDatabaseId":"18""#,
                1,
            )
            .replacen(
                r#""replyTo":null"#,
                r#""replyTo":{"fullDatabaseId":"17"}"#,
                1,
            );
        fs::write(&path, format!("{}{replacement}", &page[..start])).unwrap();
        cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("fixed-comment-composer").is_some());
        assert_eq!(cx.debug_bounds("posted-editor-deleted").is_some(), editing);
        assert!(cx.update(|window, cx| {
            assert_eq!(input.read(cx).text(), "Unsent text");
            input.read(cx).focus_handle(cx).is_focused(window)
        }));
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                assert!(!review.in_comment_section());
                review.save_composer(cx);
                assert!(review.comments.writing.compose.is_some());
                assert_eq!(
                    review.comments.writing.hint,
                    Some("comments.refresh_deleted")
                );
                assert_eq!(review.drafts().count(), 0);
            })
        });
        assert!(!fixture.temp.0.join("mutation-started").exists());
    }
}

#[gpui::test]
fn pr_reload_installs_incomplete_comments_without_restoring_old_entries(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert_eq!(cx.update(|_, cx| review.read(cx).threads().len()), 1);
    fs::write(
        fixture.temp.0.join("comments.json"),
        r#"{"errors":[{"message":"partial"}],"data":{"viewer":{"login":"viewer"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[null]}}}}}"#,
    )
    .unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    assert_eq!(cx.update(|_, cx| review.read(cx).threads().len()), 1);
    cx.update(|_, cx| review.update(cx, |review, cx| fixture.apply_successful_reload(review, cx)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.comments.threads.as_ref().unwrap().complete);
        assert!(review.threads().is_empty());
    });
}

#[gpui::test]
fn installed_read_moves_deleted_editor_to_fixed_panel_and_reconciles_drafts(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::drafts::Draft;

    let fixture = Fixture::with_file_comment(true);
    let page = posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.select_outside_for_test(cx);
            review.open_comment_section(review.threads()[0].clone(), cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        assert!(ready.selected_outside().is_some());
        assert!(review.in_comment_section());
    });
    click(cx, &review, "posted-edit-17");

    let response = page
        .replace(r#""fullDatabaseId":"17""#, r#""fullDatabaseId":"18""#)
        .replace(r#""replyTo":null"#, r#""replyTo":{"fullDatabaseId":"42"}"#)
        .replace(r"First line\nSecond line", "Sent reply");
    fs::write(fixture.temp.0.join("comments.json"), response).unwrap();
    let draft = Draft::reply(42, "Sent reply".into()).unwrap();
    let id = draft.id().to_owned();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let drafts = review.comments.writing.drafts.as_mut().unwrap();
            drafts.add(draft).unwrap();
            drafts
                .mark_unconfirmed(
                    std::slice::from_ref(&id),
                    std::time::SystemTime::now() - Duration::from_secs(300),
                )
                .unwrap();
            review.comments.writing.check_loaded_drafts = true;
            review.read_comments_for_drafts(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.comments.read_failed);
        assert_eq!(review.threads()[0].comments[0].database_id, Some(18));
        assert_eq!(review.drafts().count(), 0);
        assert_eq!(review.posted_editor_id(), Some(17));
        assert_eq!(
            review
                .comments
                .writing
                .compose
                .as_ref()
                .unwrap()
                .input
                .read(cx)
                .text(),
            "First line\nSecond line"
        );
    });
    assert!(cx.debug_bounds("posted-editor").is_some());
    assert!(cx.debug_bounds("posted-editor-deleted").is_some());

    cx.simulate_keystrokes("escape");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.comments.read_failed);
        assert_eq!(review.threads()[0].comments[0].database_id, Some(18));
        assert_eq!(review.drafts().count(), 0);
        assert!(review.posted_editor_id().is_none());
    });
}

fn posted_fixture_with_deletable_reply(fixture: &Fixture) {
    let page = posted_comment_fixture(fixture, "ok").replace(
        r#""replyTo":null}]"#,
        r#""replyTo":null},{"id":"second","fullDatabaseId":"18","viewerCanDelete":true,"author":{"login":"viewer"},"body":"Another comment","createdAt":"2026-12-04T00:01:00Z","diffHunk":"","replyTo":{"fullDatabaseId":"17"}}]"#,
    );
    let root = &fixture.temp.0;
    fs::write(root.join("comments.json"), page).unwrap();
    let gh = root.join("bin/gh");
    let script = fs::read_to_string(&gh)
        .unwrap()
        .replace("pulls/comments/17", "pulls/comments/18");
    fs::write(&gh, script).unwrap();
}

#[gpui::test]
fn discard_keeps_text_and_the_pending_transition_while_a_delete_is_sending(
    cx: &mut TestAppContext,
) {
    for transition in ["reload", "version", "send"] {
        let fixture = Fixture::with_file_comment(true);
        posted_fixture_with_deletable_reply(&fixture);
        fs::write(fixture.temp.0.join("fail-read"), "").unwrap();
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        click(cx, &review, "posted-edit-17");
        set_posted_input(cx, &review, "unsaved text");
        cx.update(|_, cx| {
            review.update(cx, |review, cx| match transition {
                "reload" => review.reload(cx),
                "version" => review.view_version(&fixture.commented, cx),
                _ => review.open_send(cx),
            })
        });
        draw(cx);
        assert!(cx.debug_bounds("discard-panel").is_some());
        click(cx, &review, "posted-delete-18");
        cx.update(|window, cx| {
            review.update(cx, |review, cx| {
                review.confirm_posted_delete(18, cx);
                assert!(review.comments.posted.sending());
                review.discard_changes(window, cx);
                assert!(review.comments.writing.discard.is_some());
                let compose = review.comments.writing.compose.as_ref().unwrap();
                assert_eq!(compose.input.read(cx).text(), "unsaved text");
                assert!(!review.reloading);
                assert!(review.pending_version.is_none());
            })
        });
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("discard-panel").is_some());
        if transition == "version" {
            cx.update(|window, cx| {
                review.update(cx, |review, cx| {
                    review.discard_changes(window, cx);
                    assert!(review.pending_version.is_some());
                    assert!(review.comments.writing.compose.is_none());
                })
            });
            wait_for_review(cx, &review);
        }
    }
}

#[gpui::test]
fn posted_verification_allows_window_close_and_protects_unsaved_edit_text(cx: &mut TestAppContext) {
    use super::super::edit::Mutation;
    use hunk_review_core::comments::SendError;

    for edit in [false, true] {
        let fixture = Fixture::with_file_comment(true);
        posted_comment_fixture(&fixture, "unknown");
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        let mutation = if edit {
            click(cx, &review, "posted-edit-17");
            set_posted_input(cx, &review, "unsaved text");
            Mutation::Edit {
                id: 17,
                body: "unsaved text".into(),
            }
        } else {
            click(cx, &review, "posted-delete-17");
            Mutation::Delete { id: 17 }
        };
        cx.update(|window, cx| {
            review.update(cx, |review, cx| {
                review.finish_posted_mutation(
                    mutation,
                    Err(SendError::Unknown {
                        message: "lost response".into(),
                    }),
                    cx,
                );
                assert!(review.comments.posted.verifying());
                assert!(review.comments.read_task.is_none());
                assert!(!review.comments.posted.sending());
                assert_eq!(review.write_close(cx), !edit);
                if edit {
                    assert!(review.comments.writing.discard.is_some());
                    let compose = review.comments.writing.compose.as_ref().unwrap();
                    assert_eq!(compose.input.read(cx).text(), "unsaved text");
                    review.discard_changes(window, cx);
                    assert!(review.comments.writing.compose.is_none());
                    assert!(review.comments.writing.discard.is_none());
                }
            })
        });
    }
}

#[gpui::test]
fn escape_from_posted_editor_leaves_another_delete_confirmation_open(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_fixture_with_deletable_reply(&fixture);
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    click(cx, &review, "posted-delete-18");
    set_posted_input(cx, &review, "unsaved edit");
    focus_posted_control(cx, "posted-save");
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_some());
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    set_posted_input(cx, &review, "unsaved edit");
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_none());
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    set_posted_input(cx, &review, "First line\nSecond line");
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("posted-editor").is_none());
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
}

#[gpui::test]
fn closing_a_dirty_editor_does_not_start_a_comment_read(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_fixture_with_deletable_reply(&fixture);
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    set_posted_input(cx, &review, "unsaved edit");
    click(cx, &review, "posted-delete-18");

    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            let generation = review.comments.read_generation;
            assert!(!review.write_close(cx));
            review.discard_changes(window, cx);
            assert_eq!(review.comments.read_generation, generation);
            assert!(review.comments.read_task.is_none());
        })
    });
}

#[gpui::test]
fn posted_edit_leaves_a_minimized_comments_expansion_state_untouched(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    let page = posted_comment_fixture(&fixture, "ok").replace(
        r#""viewerCanUpdate":true"#,
        r#""viewerCanUpdate":true,"isMinimized":true"#,
    );
    fs::write(fixture.temp.0.join("comments.json"), page).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("comment-detail-0").is_none());
    click(cx, &review, "posted-edit-17");
    click(cx, &review, "comment-hidden-toggle-0");
    assert!(cx.debug_bounds("posted-editor").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("comment-detail-0").is_none());
}

#[gpui::test]
fn posted_delete_allows_navigation_but_removes_the_comment_even_if_the_read_fails(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::build(true, true, false);
    posted_comment_fixture(&fixture, "ok");
    fs::write(fixture.temp.0.join("fail-read"), "").unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-delete-17");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.confirm_posted_delete(17, cx);
            assert!(review.comments.posted.sending());
            review.open_file(1, cx);
            assert!(!review.in_comment_section());
            assert!(matches!(&review.state, State::Ready(ready)
                if ready.active_tab() == Some(TabId::Pr(1))));
            review.reload(cx);
            review.view_version(&fixture.commented, cx);
            assert!(!review.reloading);
            assert!(review.pending_version.is_none());
            assert!(!review.write_close(cx));
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.read_failed);
        assert!(review.threads().is_empty());
    });
    assert!(cx.debug_bounds("posted-edit-17").is_none());
    assert!(cx.debug_bounds("posted-delete-17").is_none());
}

#[gpui::test]
fn posted_delete_failure_is_reported_after_moving_to_another_file(cx: &mut TestAppContext) {
    for result in ["rejected", "unknown"] {
        let fixture = Fixture::build(true, true, false);
        posted_comment_fixture(&fixture, result);
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "comment-thread-0");
        click(cx, &review, "posted-delete-17");
        let focus = cx.update(|window, cx| {
            review.update(cx, |review, cx| {
                review.confirm_posted_delete(17, cx);
                review.open_file(1, cx);
                let focus = review.focus.as_ref().unwrap().0.clone();
                window.focus(&focus, cx);
                focus
            })
        });
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
        assert!(
            cx.debug_bounds("posted-delete-notice").is_some(),
            "{result}"
        );
        assert!(cx.update(|window, _| focus.is_focused(window)));
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(
            cx.debug_bounds("posted-delete-notice").is_some(),
            "Escape must ignore the hidden confirmation"
        );
        click(cx, &review, "comment-thread-0");
        assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
        assert!(
            cx.debug_bounds("posted-delete-failed").is_some(),
            "{result}"
        );
        if result == "rejected" {
            click(cx, &review, "posted-delete-cancel");
        } else {
            fs::write(
                fixture.temp.0.join("mutation-comments.json"),
                r#"{"data":{"viewer":{"login":"viewer"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#,
            )
            .unwrap();
            cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
            wait_for_review(cx, &review);
            assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
            click(cx, &review, "posted-delete-cancel");
        }
        assert!(
            cx.debug_bounds("posted-delete-confirmation").is_none(),
            "{result}"
        );
        assert!(
            cx.debug_bounds("posted-delete-notice").is_none(),
            "{result}"
        );
    }
}

#[gpui::test]
fn posted_delete_restores_tab_order_to_the_surviving_thread(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_fixture_with_deletable_reply(&fixture);
    fs::write(fixture.temp.0.join("fail-read"), "").unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-delete-18");
    click(cx, &review, "posted-delete-confirm");
    assert!(cx.debug_bounds("posted-delete-confirmation").is_none());
    let restored = cx.update(|window, cx| {
        let review = review.read(cx);
        let controls = review.posted_controls(&review.threads()[0], cx);
        assert!(controls.panel_focus.is_none());
        assert!(review.write_handles_keys("enter", window, cx));
        window.focused(cx).unwrap()
    });
    cx.simulate_keystrokes("tab");
    draw(cx);
    assert!(cx.update(|window, cx| review.read(cx).write_handles_keys("enter", window, cx)));
    cx.simulate_keystrokes("shift-tab");
    draw(cx);
    assert!(cx.update(|window, _| restored.is_focused(window)));
    activate_focused(cx, "enter");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-editor").is_some());
}

#[gpui::test]
fn posted_delete_confirmation_ignores_disabled_clicks_and_survives_send_cancel(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "send-review-control");
    click(cx, &review, "posted-delete-17");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comments.writing.send_task = Some(gpui::Task::ready(()));
            review.write_changed(cx);
        })
    });
    draw(cx);
    let cancel = cx.debug_bounds("posted-delete-cancel").unwrap().center();
    cx.simulate_click(cancel, Default::default());
    draw(cx);
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comments.writing.send_task = None;
            review.cancel_send(cx);
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("send-confirmation").is_none());
    assert!(cx.debug_bounds("posted-delete-confirmation").is_some());
}

#[gpui::test]
fn escape_cancels_send_while_a_posted_deletion_is_sending(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "rejected");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "send-review-control");
    click(cx, &review, "posted-delete-17");
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            review.confirm_posted_delete(17, cx);
            assert!(review.comments.posted.sending());
            assert!(review.escape_writing(window, cx));
            assert!(review.comments.writing.send.is_none());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("posted-delete-failed").is_some());
}

#[gpui::test]
fn draft_submit_shortcut_waits_for_reload_and_version_switch(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click_gutter_comment(cx, &review);
    cx.simulate_input("draft text");
    for reload in [true, false] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.reloading = reload;
                review.pending_version = (!reload).then(|| fixture.commented.clone());
                review.write_changed(cx);
            })
        });
        submit_textarea(cx);
        cx.update(|_, cx| {
            let review = review.read(cx);
            assert_eq!(review.comments.writing.hint, Some("comments.busy"));
            assert_eq!(review.drafts().count(), 0);
            let compose = review.comments.writing.compose.as_ref().unwrap();
            assert_eq!(compose.input.read(cx).text(), "draft text");
        });
    }
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.reloading = false;
            review.pending_version = None;
            review.write_changed(cx);
        })
    });
    submit_textarea(cx);
    assert_eq!(cx.update(|_, cx| review.read(cx).drafts().count()), 1);
}

#[gpui::test]
fn posted_edit_keeps_text_entered_after_saving(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    fs::write(fixture.temp.0.join("fail-read"), "").unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    set_posted_input(cx, &review, "sent body");
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            review.save_composer(cx);
            let input = review
                .comments
                .writing
                .compose
                .as_ref()
                .unwrap()
                .input
                .clone();
            input.update(cx, |input, cx| input.set_text("next edit", window, cx));
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let compose = review.comments.writing.compose.as_ref().unwrap();
        assert_eq!(compose.original, "sent body");
        assert_eq!(compose.input.read(cx).text(), "next edit");
        assert_eq!(review.threads()[0].comments[0].body, "sent body");
    });
    assert!(cx.debug_bounds("posted-editor").is_some());
}

#[gpui::test]
fn posted_editor_keeps_its_input_and_focus_during_other_work(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    posted_comment_fixture(&fixture, "ok");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comment-thread-0");
    click(cx, &review, "posted-edit-17");
    let input = cx.update(|_, cx| {
        review
            .read(cx)
            .comments
            .writing
            .compose
            .as_ref()
            .unwrap()
            .input
            .clone()
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comments.writing.draft_lock_retry = Some(gpui::Task::ready(()));
            review.comments.resolving.insert(
                "another-thread".into(),
                (review.generation, gpui::Task::ready(())),
            );
            review.write_changed(cx);
        })
    });
    draw(cx);
    assert!(cx.update(|window, cx| input.read(cx).focus_handle(cx).is_focused(window)));
    cx.simulate_input("still typing");
    draw(cx);
    assert!(cx.update(|_, cx| input.read(cx).text().contains("still typing")));
    submit_textarea(cx);
    assert!(!fixture.temp.0.join("mutation-started").exists());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comments.writing.draft_lock_retry = None;
            review.comments.resolving.clear();
            review.write_changed(cx);
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.update(|window, cx| input.read(cx).focus_handle(cx).is_focused(window)));
}

#[gpui::test]
fn a_partial_read_allows_send_and_supplies_its_confirmation_baseline(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let root = &fixture.temp.0;
    let thread = r#"{"id":"visible","path":"file.txt","diffSide":"RIGHT","originalLine":2,"isResolved":false,"subjectType":"LINE","comments":{"pageInfo":{"hasNextPage":false},"nodes":[{"id":"root","fullDatabaseId":"42","body":"Root","createdAt":"2019-12-31T23:59:59Z","diffHunk":"","originalCommit":{"oid":"HEAD"},"replyTo":null},{"id":"old-reply","fullDatabaseId":"41","author":{"login":"viewer"},"body":"May have been posted","createdAt":"2020-01-01T00:00:00Z","diffHunk":"","replyTo":{"fullDatabaseId":"42"}},{"id":"","fullDatabaseId":"40","author":{"login":"viewer"},"body":"May have been posted","createdAt":"2020-01-01T00:00:00Z","diffHunk":"","replyTo":{"fullDatabaseId":"42"}}REPLY]}}"#;
    let response = |reply: &str| {
        let node = thread
            .replace("HEAD", &fixture.head)
            .replace("REPLY", reply);
        format!(
            r#"{{"data":{{"viewer":{{"login":"viewer"}},"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{node}]}}}}}}}}}}"#
        )
    };
    let initial = response("");
    fs::write(
        root.join("comments.json"),
        format!(
            r#"{{"errors":[{{"message":"partial"}}],{}"#,
            initial.strip_prefix('{').unwrap()
        ),
    )
    .unwrap();
    let sent_comments = root.join("sent-comments.json");
    fs::write(&sent_comments, initial).unwrap();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    drafts
        .add(Draft::reply(42, "May have been posted".into()).unwrap())
        .unwrap();
    drafts.save().unwrap();
    drop(drafts);
    write_send_sink(&fixture, &fixture.head, false, "unknown");
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert!(!cx.update(|_, cx| review.read(cx).comments.threads.as_ref().unwrap().complete));
    click(cx, &review, "send-review-control");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cx.update(|_, cx| review.read(cx).sendable(cx).is_some()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.run_until_parked();
        draw(cx);
    }
    click(cx, &review, "submit-review-control");
    while cx.update(|_, cx| review.read(cx).comments.writing.send_task.is_some()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.run_until_parked();
        draw(cx);
    }
    wait_for_review(cx, &review);
    assert_eq!(cx.update(|_, cx| review.read(cx).drafts().count()), 1);
    let mut persisted = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    assert_eq!(persisted.count(), 1);
    assert!(persisted.has_unconfirmed());
    let no_match = cx.update(|_, cx| review.read(cx).comments.threads.clone().unwrap());
    assert!(no_match.complete);
    assert!(!persisted.reconcile_at(
        &no_match,
        std::time::SystemTime::now() + Duration::from_secs(180),
    ));
    assert!(persisted.has_unconfirmed());
    let pr = &fixture.opened.pr;
    let path = fixture.session.dirs.state.join(format!(
        "drafts/{}/{}/{}/pr-{}.json",
        pr.host, pr.owner, pr.repo, pr.number,
    ));
    let saved = fs::read_to_string(path).unwrap();
    assert!(saved.contains(r#""unconfirmedAfter": "2020-01-01T00:00:00+00:00""#));
    assert!(saved.contains(r#""unconfirmedBaselineIncomplete": true"#));
    assert!(saved.contains(r#""old-reply""#));
    assert!(!saved.contains(r#""new-reply""#));
    fs::write(
        sent_comments,
        response(r#",{"id":"new-reply","fullDatabaseId":"43","author":{"login":"viewer"},"body":"May have been posted","createdAt":"2020-01-01T00:00:00Z","diffHunk":"","replyTo":{"fullDatabaseId":"42"}}"#),
    ).unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    assert_eq!(cx.update(|_, cx| review.read(cx).drafts().count()), 0);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| assert!(review.begin_drafts_write(cx)));
    });
    assert_eq!(
        Drafts::load(&fixture.session.dirs, &fixture.opened.pr)
            .unwrap()
            .count(),
        0
    );
}

#[gpui::test]
fn confirmation_guards_and_send_results_refresh_comments(cx: &mut TestAppContext) {
    for (head_changed, pending, result, save_failure, expected) in [
        (false, true, "ok", false, "comments.pending"),
        (true, false, "ok", false, "comments.head_moved"),
        (false, false, "rejected", false, "comments.send_failed"),
        (false, false, "unknown", false, "comments.send_unknown"),
        (false, false, "ok", true, "comments.send_save"),
        (false, false, "ok", false, "comments.sent"),
    ] {
        let fixture = Fixture::new();
        let moved = "1".repeat(40);
        write_send_sink(
            &fixture,
            if head_changed { &moved } else { &fixture.head },
            pending,
            result,
        );
        let (review, cx) = writing_window(cx, &fixture);
        cx.update(|_, cx| {
            review.update(cx, |this, cx| {
                this.cancel_comment_read();
                this.comments.threads = None;
                assert!(!this.send_available());
                this.read_comments(cx);
            })
        });
        wait_for_review(cx, &review);
        click_gutter_comment(cx, &review);
        cx.simulate_input("send this");
        submit_textarea(cx);
        cx.update(|_, cx| {
            review.update(cx, |this, _| {
                assert_eq!(this.drafts().count(), 1);
                let mut threads = (**this.comments.threads.as_ref().unwrap()).clone();
                threads.pending_review = true;
                this.comments.threads = Some(Arc::new(threads.clone()));
                assert!(!this.send_available());
                threads.pending_review = false;
                this.comments.threads = Some(Arc::new(threads));
                this.comments.read_failed = true;
                assert!(!this.send_available());
                this.comments.read_failed = false;
                assert!(this.send_available());
            })
        });
        click(cx, &review, "send-review-control");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cx.update(|_, cx| review.read(cx).sendable(cx).is_some()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
            draw(cx);
        }
        assert_eq!(
            cx.update(|_, cx| review.read(cx).sendable(cx).unwrap().0),
            1
        );
        cx.update(|_, cx| {
            review.update(cx, |this, cx| {
                let threads = Arc::make_mut(this.comments.threads.as_mut().unwrap());
                threads.author = Some(threads.viewer.clone());
                cx.notify();
            })
        });
        draw(cx);
        click(cx, &review, "review-approve");
        click(cx, &review, "review-request-changes");
        cx.update(|_, cx| {
            review.update(cx, |this, cx| {
                assert_eq!(
                    this.comments.writing.send.as_ref().unwrap().event,
                    hunk_review_core::comments::ReviewEvent::Comment
                );
                Arc::make_mut(this.comments.threads.as_mut().unwrap()).author = None;
                cx.notify();
            })
        });
        draw(cx);
        click(cx, &review, "review-request-changes");
        click(cx, &review, "submit-review-control");
        assert!(!fixture.temp.0.join("posts").exists());
        click(cx, &review, "review-comment");
        if save_failure {
            let path = fixture
                .session
                .dirs
                .state
                .join("drafts/example.test/o/r/pr-1.json");
            fs::remove_file(&path).unwrap();
            fs::create_dir(path).unwrap();
        }
        let generation = cx.update(|_, cx| review.read(cx).comments.read_generation);
        click(cx, &review, "submit-review-control");
        while cx.update(|_, cx| review.read(cx).comments.writing.send_task.is_some()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
            draw(cx);
        }
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            let this = review.read(cx);
            let notice = this.comments.writing.notice.as_ref().unwrap();
            assert_eq!(notice.0, expected);
            assert_eq!(notice.1.is_some(), result == "rejected");
            assert!(this.comments.read_generation > generation);
            assert_eq!(
                this.comments.writing.send.is_none(),
                // An unknown failure may have created the review on GitHub,
                // so the confirmation closes instead of inviting a resend.
                matches!(
                    expected,
                    "comments.sent" | "comments.send_save" | "comments.send_unknown"
                )
            );
            assert_eq!(
                this.drafts().count(),
                usize::from(!matches!(expected, "comments.sent" | "comments.send_save"))
            );
        });
    }
}

#[gpui::test]
fn preflight_stop_keeps_the_review_summary_and_event(cx: &mut TestAppContext) {
    use hunk_review_core::comments::ReviewEvent;

    for expected in [
        "comments.pending",
        "comments.head_moved",
        "comments.send_failed",
        "comments.draft_error",
    ] {
        let fixture = Fixture::new();
        let moved = "1".repeat(40);
        let head = if expected == "comments.head_moved" {
            &moved
        } else {
            &fixture.head
        };
        write_send_sink(&fixture, head, expected == "comments.pending", "ok");
        if expected == "comments.send_failed" {
            fs::write(fixture.temp.0.join("preflight.json"), "malformed\n").unwrap();
        }
        let (review, cx) = writing_window(cx, &fixture);
        cx.simulate_resize(size(px(1000.0), px(1000.0)));
        wait_for_review(cx, &review);
        click(cx, &review, "send-review-control");
        let deadline = Instant::now() + Duration::from_secs(10);
        while cx.update(|_, cx| review.read(cx).sendable(cx).is_none()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
            draw(cx);
        }
        if expected == "comments.draft_error" {
            // The summary is saved right before the first request; failing
            // that save means nothing reached GitHub.
            let path = fixture
                .session
                .dirs
                .state
                .join("drafts/example.test/o/r/pr-1.json");
            let _ = fs::remove_file(&path);
            fs::create_dir_all(path).unwrap();
        }
        click(cx, &review, "review-request-changes");
        cx.update(|window, cx| {
            let send = review.read(cx).comments.writing.send.as_ref().unwrap();
            assert_eq!(send.event, ReviewEvent::RequestChanges);
            window.focus(&send.input.read(cx).focus_handle(cx), cx);
        });
        cx.simulate_input("Please keep this summary");
        submit_textarea(cx);
        while cx.update(|_, cx| review.read(cx).comments.writing.send_task.is_some()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("send-confirmation").is_some());
        assert!(cx.debug_bounds("review-send-notice").is_some());
        cx.update(|_, cx| {
            let writing = &review.read(cx).comments.writing;
            let send = writing.send.as_ref().unwrap();
            assert_eq!(send.event, ReviewEvent::RequestChanges);
            assert_eq!(send.input.read(cx).text(), "Please keep this summary");
            assert_eq!(writing.notice.as_ref().unwrap().0, expected);
            // A failed save leaves the summary in memory only.
            assert_eq!(
                writing.drafts.as_ref().unwrap().review_body().is_some(),
                expected == "comments.draft_error"
            );
        });
        assert!(!fixture.temp.0.join("posts").exists());
    }
}

#[gpui::test]
fn reply_drafts_tab_activation_space_and_close_guard(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-reply-control").is_none());
    cx.update(|_, cx| {
        review.update(cx, |this, cx| {
            let mut threads = (**this.comments.threads.as_ref().unwrap()).clone();
            let visible = threads
                .threads
                .iter_mut()
                .find(|thread| thread.id == "visible")
                .unwrap();
            visible.can_reply = true;
            visible.comments[0].database_id = Some(1);
            this.update_comment_threads(threads, cx);
            this.set_cursor(
                TabId::Pr(0),
                Some(lievre_gpui::core::code::Position::new(1, 0)),
                cx,
            );
        })
    });
    wait_for_review(cx, &review);
    click(cx, &review, "comment-reply-control");
    assert!(cx.debug_bounds("comment-composer").is_some());
    cx.simulate_input("reply-body");
    assert!(!cx.simulate_close());
    draw(cx);
    assert!(cx.debug_bounds("discard-panel").is_some());
    cx.simulate_keystrokes("escape");
    draw(cx);
    let focus = cx.update(|window, cx| window.focused(cx).unwrap());
    cx.simulate_keystrokes("tab");
    draw(cx);
    assert!(!cx.update(|window, _| focus.is_focused(window)));
    cx.simulate_keystrokes("shift-tab");
    draw(cx);
    assert!(cx.update(|window, _| focus.is_focused(window)));
    cx.simulate_keystrokes("tab space");
    draw(cx);
    cx.update(|_, cx| {
        let this = review.read(cx);
        assert_eq!(this.drafts().count(), 0);
        let State::Ready(ready) = &this.state else {
            panic!("review not ready")
        };
        assert!(ready.viewed(0)[0]);
    });
    cx.simulate_keystrokes("enter");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
    });
    draw(cx);
    let drafts =
        hunk_review_core::drafts::Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    assert!(
        matches!(drafts.iter().next(), Some(hunk_review_core::drafts::Draft::Reply {
        reply_to: 1, body, ..
    }) if body == "reply-body"),
        "{drafts:?}"
    );
}

#[gpui::test]
fn drafts_in_confirmation_cannot_be_opened_or_saved_for_editing(cx: &mut TestAppContext) {
    use hunk_review_core::comments::{CommentAnchor, Side};
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::comment(
        fixture.head.clone(),
        CommentAnchor {
            path: "file.txt".into(),
            side: Side::Right,
            end: 2,
            start: None,
        },
        "Original draft".into(),
    )
    .unwrap();
    let ids = [draft.id().to_owned()];
    drafts.add(draft).unwrap();
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.edit_draft(&ids[0], cx)));
    draw(cx);
    cx.simulate_input(" edited");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let composer = review.comments.writing.compose.as_ref().unwrap();
            assert!(composer.input.read(cx).text().ends_with(" edited"));
            let drafts = review.comments.writing.drafts.as_mut().unwrap();
            drafts
                .mark_unconfirmed(&ids, std::time::SystemTime::now())
                .unwrap();
            drafts.save().unwrap();
        });
    });
    submit_textarea(cx);
    let persisted = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    assert!(persisted.unconfirmed(&ids[0]).is_some());
    assert!(
        matches!(persisted.iter().next(), Some(Draft::Comment { body, .. }) if body == "Original draft")
    );
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.comments.writing.compose.is_some());
            review.comments.writing.compose = None;
            review.edit_draft(&ids[0], cx);
            assert!(review.comments.writing.compose.is_none());
            assert_eq!(review.comments.writing.hint, Some("comments.checking_sent"));
        });
    });
}

#[gpui::test]
fn saving_an_edit_to_a_removed_draft_keeps_the_composer_text(cx: &mut TestAppContext) {
    use hunk_review_core::comments::{CommentAnchor, Side};
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::comment(
        fixture.head.clone(),
        CommentAnchor {
            path: "file.txt".into(),
            side: Side::Right,
            end: 2,
            start: None,
        },
        "Original draft".into(),
    )
    .unwrap();
    let id = draft.id().to_owned();
    drafts.add(draft).unwrap();
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.edit_draft(&id, cx)));
    draw(cx);
    cx.simulate_input(" edited");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let composer = review.comments.writing.compose.as_ref().unwrap();
            assert_eq!(composer.input.read(cx).text(), "Original draft edited");
            let drafts = review.comments.writing.drafts.as_mut().unwrap();
            assert!(drafts.remove(&id));
            drafts.save().unwrap();
        });
    });
    submit_textarea(cx);
    assert!(cx.debug_bounds("review-send-notice").is_some());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(review.comments.writing.hint, Some("comments.draft_missing"));
        let composer = review.comments.writing.compose.as_ref().unwrap();
        assert_eq!(composer.input.read(cx).text(), "Original draft edited");
        assert_eq!(review.drafts().count(), 0);
    });
}

#[gpui::test]
fn a_composer_that_loses_its_lock_reports_the_blocked_save(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click_gutter_comment(cx, &review);
    cx.simulate_input("Still in the composer");

    let pr = &fixture.opened.pr;
    let lock = fixture.session.dirs.state.join(format!(
        "drafts/{}/{}/{}/pr-{}.json.lock",
        pr.host, pr.owner, pr.repo, pr.number,
    ));
    fs::remove_file(lock).unwrap();
    cx.update(|_, cx| review.update(cx, |review, _| review.load_drafts()));
    submit_textarea(cx);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.drafts_writable());
        assert_eq!(review.comments.writing.hint, Some("comments.drafts_locked"));
        let composer = review.comments.writing.compose.as_ref().unwrap();
        assert_eq!(composer.input.read(cx).text(), "Still in the composer");
        assert_eq!(review.drafts().count(), 0);
    });
}

#[gpui::test]
fn a_save_blocked_by_another_draft_writer_only_shows_the_lock_banner(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Drafts;

    let fixture = Fixture::new();
    let mut first = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    first.begin_write().unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let drafts = review.comments.writing.drafts.clone().unwrap();
            assert!(!review.persist_drafts(drafts, Ok(()), cx));
            assert!(review.comments.writing.notice.is_none());
            assert!(!review.drafts_writable());
        });
    });
    draw(cx);
    assert!(cx.debug_bounds("drafts-locked").is_some());
    assert!(cx.debug_bounds("drafts-lock-error").is_none());
    drop(first);
    click(cx, &review, "retry-draft-lock-control");
    assert!(cx.debug_bounds("drafts-locked").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.drafts_writable());
        assert!(review.comments.writing.notice.is_none());
    });
}

#[gpui::test]
fn a_second_draft_window_is_read_only_until_it_retries_the_lock(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let mut first = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::reply(42, "Saved reply".into()).unwrap();
    let id = draft.id().to_owned();
    first.add(draft).unwrap();
    first.save().unwrap();

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
            let thread = threads
                .threads
                .iter_mut()
                .find(|thread| thread.id == "visible")
                .unwrap();
            thread.comments[0].database_id = Some(42);
            thread.can_reply = true;
            review.update_comment_threads(threads, cx);
            assert!(review.drafts_writable());
            review.start_line_comment(Some(0), cx);
            assert!(!review.drafts_writable());
            review.start_reply("visible", cx);
            assert!(review.comments.writing.compose.is_none());
            review.delete_draft(&id, cx);
            assert_eq!(review.drafts().count(), 1);
        });
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("drafts-locked").is_some());
    assert!(cx.debug_bounds("draft-panel").is_some());
    assert!(cx.debug_bounds("comment-reply-control").is_none());
    click(cx, &review, "retry-draft-lock-control");
    assert!(cx.debug_bounds("drafts-locked").is_some());

    drop(first);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.load_drafts();
            assert!(!review.drafts_writable());
            assert!(!review.send_available());
            review.start_line_comment(Some(0), cx);
            review.start_reply("visible", cx);
            review.delete_draft(&id, cx);
            assert_eq!(review.drafts().count(), 1);
            assert!(review.comments.writing.compose.is_none());
        });
    });
    draw(cx);
    assert_eq!(
        cx.update(|_, cx| review
            .read(cx)
            .shown()
            .unwrap()
            .blocks()
            .borrow()
            .comment_gutter),
        Some(false)
    );
    cx.simulate_keystrokes("a");
    click(cx, &review, "send-review-control");
    cx.update(|_, cx| {
        let writing = &review.read(cx).comments.writing;
        assert!(writing.send.is_none() && writing.compose.is_none());
    });
    click(cx, &review, "retry-draft-lock-control");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.drafts_writable());
            assert!(review.send_available());
            review.start_line_comment(Some(0), cx);
            assert!(review.comments.writing.compose.is_some());
        });
    });
    draw(cx);
    assert!(cx.debug_bounds("drafts-locked").is_none());
}

#[gpui::test]
fn a_lock_acquired_after_reload_is_kept_without_replaying_the_composer_action(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::drafts::Drafts;

    let fixture = Fixture::new();
    let mut first = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    first.begin_write().unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.start_line_comment(Some(0), cx);
            assert!(review.comments.writing.draft_lock_retry.is_some());
            review.start_line_comment(Some(0), cx);
            assert_eq!(review.comments.writing.hint, Some("comments.busy"));
            review.clear_hint();
            review.open_send(cx);
            assert_eq!(review.comments.writing.hint, Some("comments.busy"));
            assert!(review.comments.writing.send.is_none());
            review.generation += 1;
            review.load_drafts();
            drop(first);
        });
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.writing.drafts.as_ref().unwrap().owns_lock());
        assert!(review.comments.writing.compose.is_none());
    });
}

#[gpui::test]
fn a_lock_retry_error_after_reload_is_kept_and_reported(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Drafts;

    let fixture = Fixture::new();
    let pr = &fixture.opened.pr;
    let lock = fixture.session.dirs.state.join(format!(
        "drafts/{}/{}/{}/pr-{}.json.lock",
        pr.host, pr.owner, pr.repo, pr.number,
    ));
    let mut first = Drafts::load(&fixture.session.dirs, pr).unwrap();
    first.begin_write().unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.start_line_comment(Some(0), cx);
            assert!(review.comments.writing.draft_lock_retry.is_some());
            review.generation += 1;
            fs::remove_file(&lock).unwrap();
            fs::create_dir(&lock).unwrap();
            review.load_drafts();
        });
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("drafts-lock-error").is_some());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(
            review
                .comments
                .writing
                .drafts
                .as_ref()
                .unwrap()
                .lock_error()
                .is_some()
        );
        assert_eq!(
            review.comments.writing.notice,
            Some(("comments.draft_error", None))
        );
        assert!(review.comments.writing.compose.is_none());
    });
}

#[gpui::test]
fn save_lock_contention_reports_partial_sends(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::DraftsLocked;
    use hunk_review_core::send::{SendResult, Stopped};

    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    for (sent, expected) in [(0, None), (1, Some(("comments.send_save", None)))] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let drafts = review.comments.writing.drafts.clone().unwrap();
                review.finish_send(
                    drafts,
                    SendResult {
                        sent,
                        stopped: Some(Stopped::Save(DraftsLocked.into())),
                        ..SendResult::default()
                    },
                    cx,
                );
                assert_eq!(review.comments.writing.notice, expected);
            });
        });
        wait_for_review(cx, &review);
    }
}

#[gpui::test]
fn acquiring_a_changed_draft_file_waits_for_a_fresh_send_baseline(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Drafts;

    let fixture = Fixture::new();
    write_send_sink(&fixture, &fixture.head, false, "ok");
    let root = &fixture.temp.0;
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    let mut writer = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    writer.set_review_body("Saved in another window");
    writer.save().unwrap();
    drop(writer);
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            let previous = review.comments.read_generation;
            review.open_send(cx);
            assert!(review.waiting_for_send_baseline());
            assert!(review.comments.read_generation > previous);
            assert!(review.comments.read_task.is_some());
            review.submit_review(cx);
            assert!(review.comments.writing.send_task.is_none());
        });
        window.draw(cx).clear(cx);
    });
    assert!(cx.debug_bounds("send-fresh-read").is_some());
    assert!(!root.join("posts").exists());
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("send-fresh-read").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.waiting_for_send_baseline());
        assert_eq!(
            review
                .comments
                .writing
                .send
                .as_ref()
                .unwrap()
                .input
                .read(cx)
                .text(),
            "Saved in another window"
        );
    });
}

#[gpui::test]
fn a_draft_lock_open_error_uses_the_draft_error_notice(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Drafts;

    let fixture = Fixture::new();
    let pr = &fixture.opened.pr;
    let drafts = Drafts::load(&fixture.session.dirs, pr).unwrap();
    drop(drafts);
    let lock = fixture.session.dirs.state.join(format!(
        "drafts/{}/{}/{}/pr-{}.json.lock",
        pr.host, pr.owner, pr.repo, pr.number,
    ));
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::create_dir(&lock).unwrap();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("drafts-lock-error").is_none());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| assert!(!review.begin_drafts_write(cx)));
    });
    draw(cx);
    assert!(cx.debug_bounds("drafts-lock-error").is_some());
    assert!(cx.debug_bounds("drafts-locked").is_none());
    fs::remove_dir(lock).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.load_drafts();
            assert!(!review.send_available());
            cx.notify();
        });
    });
    draw(cx);
    assert!(cx.debug_bounds("drafts-lock-error").is_some());
    click(cx, &review, "retry-draft-lock-control");
    assert!(cx.debug_bounds("drafts-lock-error").is_none());
    assert!(cx.update(|_, cx| review.read(cx).send_available()));
}

#[gpui::test]
fn unconfirmed_review_does_not_restore_its_event_and_can_be_removed_or_rewritten(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::comments::ReviewEvent;
    use hunk_review_core::drafts::{Draft, Drafts};

    for rewrite in [false, true] {
        let fixture = Fixture::new();
        let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
        drafts.set_review("Maybe sent", ReviewEvent::Approve);
        drafts
            .add(Draft::reply(42, "A sendable reply".into()).unwrap())
            .unwrap();
        drafts.save().unwrap();
        drop(drafts);
        let pr = &fixture.opened.pr;
        let path = fixture.session.dirs.state.join(format!(
            "drafts/{}/{}/{}/pr-{}.json",
            pr.host, pr.owner, pr.repo, pr.number
        ));
        let json = fs::read_to_string(&path).unwrap().replace(
            r#""event": "APPROVE""#,
            r#""event": "APPROVE", "unconfirmed": "2026-12-04T10:00:00Z""#,
        );
        fs::write(&path, json).unwrap();
        let comments = fixture.temp.0.join("comments.json");
        let response = fs::read_to_string(&comments).unwrap();
        let (before, after) = response.rsplit_once(r#""databaseId":1"#).unwrap();
        fs::write(comments, format!(r#"{before}"fullDatabaseId":"42"{after}"#)).unwrap();
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        click(cx, &review, "send-review-control");
        wait_for_review(cx, &review);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cx.update(|_, cx| review.read(cx).sendable(cx).is_some()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
            draw(cx);
        }
        assert_eq!(
            cx.update(|_, cx| review.read(cx).sendable(cx).unwrap().0),
            1
        );
        assert!(cx.debug_bounds("unconfirmed-review").is_some());
        cx.update(|_, cx| {
            let send = review.read(cx).comments.writing.send.as_ref().unwrap();
            assert_eq!(send.event, ReviewEvent::Comment);
            assert!(send.input.read(cx).text().is_empty());
        });
        if rewrite {
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    review.comments.writing.unconfirmed_save_failed = true;
                    review.comments.writing.notice = Some(("comments.draft_error", None));
                    cx.notify();
                });
            });
            let backup = path.with_extension("backup");
            fs::rename(&path, &backup).unwrap();
            fs::create_dir(&path).unwrap();
            cx.simulate_input("New summary");
            draw(cx);
            assert!(cx.debug_bounds("unconfirmed-summary-input").is_none());
            assert!(cx.debug_bounds("unconfirmed-review").is_some());
            submit_textarea(cx);
            assert!(cx.debug_bounds("unconfirmed-summary-input").is_some());
            assert!(cx.debug_bounds("unconfirmed-review").is_some());
            cx.update(|_, cx| {
                let writing = &review.read(cx).comments.writing;
                assert!(writing.send_task.is_none());
                assert!(writing.unconfirmed_save_failed);
                assert_eq!(
                    writing.send.as_ref().unwrap().input.read(cx).text(),
                    "New summary"
                );
            });
            fs::remove_dir(&path).unwrap();
            fs::rename(backup, &path).unwrap();
            cx.simulate_input(" revised");
            let persisted = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
            assert!(persisted.review_is_unconfirmed());
            assert_eq!(persisted.review_body(), Some("Maybe sent"));
            click(cx, &review, "review-request-changes");
            assert_eq!(
                cx.update(|_, cx| review
                    .read(cx)
                    .comments
                    .writing
                    .send
                    .as_ref()
                    .unwrap()
                    .event),
                ReviewEvent::RequestChanges
            );
            click(cx, &review, "submit-review-control");
        } else {
            click(cx, &review, "delete-unconfirmed-review-control");
        }
        draw(cx);
        assert!(cx.debug_bounds("unconfirmed-review").is_none());
        assert!(!cx.update(|_, cx| review.read(cx).comments.writing.unconfirmed_save_failed));
        let persisted = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
        assert_eq!(
            persisted.review_event(),
            rewrite.then_some(ReviewEvent::RequestChanges)
        );
        assert!(!persisted.review_is_unconfirmed());
    }
}

#[gpui::test]
fn a_reconciled_review_restores_its_summary_and_event_in_the_open_send_panel(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::comments::ReviewEvent;
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let pr = &fixture.opened.pr;
    let draft = Draft::reply(42, "No posted reply".into()).unwrap();
    let id = draft.id().to_owned();
    let mut drafts = Drafts::load(&fixture.session.dirs, pr).unwrap();
    drafts.add(draft).unwrap();
    drafts
        .mark_unconfirmed(
            std::slice::from_ref(&id),
            std::time::SystemTime::now() - Duration::from_secs(180),
        )
        .unwrap();
    drafts.set_review("Saved approval summary", ReviewEvent::Approve);
    drafts.save().unwrap();
    drop(drafts);
    let path = fixture.session.dirs.state.join(format!(
        "drafts/{}/{}/{}/pr-{}.json",
        pr.host, pr.owner, pr.repo, pr.number
    ));
    let json = fs::read_to_string(&path).unwrap().replace(
        r#""event": "APPROVE""#,
        &format!(r#""event": "APPROVE", "unconfirmed": "2026-12-04T10:00:00Z", "unconfirmedDrafts": ["{id}"]"#),
    );
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    fs::write(path, json).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, _| {
            review.comments.writing.drafts = Some(Drafts::load(&fixture.session.dirs, pr).unwrap());
        });
    });
    assert!(cx.update(|_, cx| {
        review
            .read(cx)
            .comments
            .writing
            .drafts
            .as_ref()
            .unwrap()
            .review_is_unconfirmed()
    }));
    click(cx, &review, "send-review-control");
    wait_for_review(cx, &review);
    draw(cx);
    cx.run_until_parked();
    cx.update(|_, cx| {
        let review = review.read(cx);
        let send = review.comments.writing.send.as_ref().unwrap();
        assert!(
            !review
                .comments
                .writing
                .drafts
                .as_ref()
                .unwrap()
                .review_is_unconfirmed()
        );
        assert_eq!(send.event, ReviewEvent::Approve);
        assert_eq!(send.original, "Saved approval summary");
        assert_eq!(send.input.read(cx).text(), send.original);
    });
}

#[gpui::test]
fn loading_an_overdue_draft_starts_a_confirmation_read(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::reply(42, "No matching reply".into()).unwrap();
    let id = draft.id().to_owned();
    drafts.add(draft).unwrap();
    drafts
        .mark_unconfirmed(
            std::slice::from_ref(&id),
            std::time::SystemTime::now() - Duration::from_secs(180),
        )
        .unwrap();
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let drafts = review.comments.writing.drafts.as_ref().unwrap();
        assert!(drafts.unconfirmed(&id).is_none());
        assert_eq!(drafts.count(), 1);
    });
}

#[gpui::test]
fn an_unconfirmed_draft_triggers_one_timed_read_when_the_grace_period_ends(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::reply(42, "No matching reply".into()).unwrap();
    let ids = [draft.id().to_owned()];
    drafts.add(draft).unwrap();
    drafts
        .mark_unconfirmed(&ids, std::time::SystemTime::now())
        .unwrap();
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    let generation = cx.update(|_, cx| review.read(cx).comments.read_generation);
    advance_resize_clock(cx, 60_000);
    assert_eq!(
        cx.update(|_, cx| review.read(cx).comments.read_generation),
        generation
    );
    advance_resize_clock(cx, 61_000);
    wait_for_review(cx, &review);
    assert_eq!(
        cx.update(|_, cx| review.read(cx).comments.read_generation),
        generation + 1
    );
    advance_resize_clock(cx, 121_000);
    wait_for_review(cx, &review);
    assert_eq!(
        cx.update(|_, cx| review.read(cx).comments.read_generation),
        generation + 1
    );
}

#[gpui::test]
fn send_restores_review_event_and_lists_unconfirmed_drafts_while_the_read_is_partial(
    cx: &mut TestAppContext,
) {
    use hunk_review_core::comments::ReviewEvent;
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let comments = fixture.temp.0.join("comments.json");
    let response = fs::read_to_string(&comments).unwrap();
    let data = response.strip_prefix('{').unwrap();
    fs::write(
        comments,
        format!(r#"{{"errors":[{{"message":"partial"}}],{data}"#),
    )
    .unwrap();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    let draft = Draft::reply(42, "Maybe sent".into()).unwrap();
    let id = draft.id().to_owned();
    drafts.add(draft).unwrap();
    drafts
        .mark_unconfirmed(std::slice::from_ref(&id), std::time::SystemTime::now())
        .unwrap();
    drafts.set_review("Saved review", ReviewEvent::RequestChanges);
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "send-review-control");
    assert!(cx.debug_bounds("unconfirmed-drafts").is_some());
    assert!(cx.debug_bounds("unconfirmed-review-event").is_some());
    cx.update(|_, cx| {
        let send = review.read(cx).comments.writing.send.as_ref().unwrap();
        assert_eq!(send.event, ReviewEvent::RequestChanges);
        assert_eq!(send.input.read(cx).text(), "Saved review");
    });
    submit_textarea(cx);
    assert!(cx.update(|_, cx| review.read(cx).comments.writing.send_task.is_none()));
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("send-confirmation").is_none());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
            threads.complete = true;
            threads.author = Some(threads.viewer.clone());
            let root = &mut threads.threads[3].comments[0];
            root.database_id = Some(42);
            threads.threads[3].comments.push(Comment {
                author: Some(threads.viewer.clone()),
                body: "Maybe sent".into(),
                reply_to: Some(42),
                is_reply: true,
                created_at: "2099-01-01T00:00:00Z".into(),
                ..Comment::default()
            });
            review.update_comment_threads(threads, cx);
        });
    });
    wait_for_review(cx, &review);
    click(cx, &review, "send-review-control");
    assert!(cx.debug_bounds("unconfirmed-drafts").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(
            review.comments.writing.send.as_ref().unwrap().event,
            ReviewEvent::Comment
        );
        assert_eq!(review.drafts().count(), 0);
    });
}

#[gpui::test]
fn a_saved_reply_to_a_rootless_thread_is_unplaced_and_unsendable(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::{Draft, Drafts};

    let fixture = Fixture::new();
    let draft = Draft::reply(42, "Saved reply".into()).unwrap();
    let draft_id = draft.id().to_owned();
    let mut drafts = Drafts::load(&fixture.session.dirs, &fixture.opened.pr).unwrap();
    drafts.add(draft).unwrap();
    drafts.save().unwrap();
    drop(drafts);

    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
            let thread = threads
                .threads
                .iter_mut()
                .find(|thread| thread.id == "visible")
                .unwrap();
            thread.can_reply = true;
            thread.rootless = Rootless::Rootless;
            thread.comments[0].database_id = Some(42);
            thread.comments[0].is_reply = true;
            review.update_comment_threads(threads, cx);
            review.start_reply("visible", cx);
            assert!(review.comments.writing.compose.is_none());
        });
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    assert!(cx.debug_bounds("comment-reply-control").is_none());
    assert!(cx.debug_bounds("draft-panel").is_none());

    click(cx, &review, "send-review-control");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cx.update(|_, cx| review.read(cx).sendable(cx).is_some()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.run_until_parked();
        draw(cx);
    }
    assert_eq!(
        cx.update(|_, cx| review.read(cx).sendable(cx)),
        Some((0, vec![draft_id]))
    );
    assert!(cx.debug_bounds("draft-panel").is_some());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
            let thread = threads
                .threads
                .iter_mut()
                .find(|thread| thread.id == "visible")
                .unwrap();
            thread.rootless = Rootless::Rooted;
            thread.comments[0].is_reply = false;
            review.update_comment_threads(threads, cx);
            assert_eq!(review.sendable(cx), Some((1, Vec::new())));
        });
    });
}

#[test]
fn reply_target_is_the_first_non_pending_root_with_a_database_id() {
    use super::super::write::thread_root;

    let mut thread = Thread {
        comments: vec![
            Comment {
                database_id: Some(1),
                pending: true,
                ..Comment::default()
            },
            Comment {
                database_id: Some(2),
                is_reply: true,
                ..Comment::default()
            },
            Comment::default(),
            Comment {
                database_id: Some(3),
                ..Comment::default()
            },
            Comment {
                database_id: Some(4),
                ..Comment::default()
            },
        ],
        ..Thread::default()
    };
    assert_eq!(thread_root(&thread), Some(3));
    for state in [Rootless::Rootless, Rootless::Unknown] {
        thread.rootless = state;
        assert_eq!(thread_root(&thread), None);
    }
    thread.rootless = Rootless::Rooted;
    thread.comments.truncate(3);
    assert_eq!(thread_root(&thread), None);
    thread.comments.clear();
    assert_eq!(thread_root(&thread), None);
}

#[gpui::test]
fn gone_draft_renders_on_kept_version_and_stays_unsendable(cx: &mut TestAppContext) {
    use hunk_review_core::drafts::Draft;
    use hunk_review_core::timeline::{Commit, CommitState, TimelineEntry};
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    let gone = cx.update(|_, cx| {
        review.update(cx, |this, cx| {
            let gone = this
                .threads()
                .iter()
                .find(|thread| thread.id == "kept")
                .unwrap()
                .commit
                .clone()
                .unwrap();
            let drafts = this.comments.writing.drafts.as_mut().unwrap();
            drafts
                .add(
                    Draft::comment(
                        gone.clone(),
                        CommentAnchor {
                            path: "file.txt".into(),
                            start: None,
                            side: Side::Right,
                            end: 2,
                        },
                        "gone-body".into(),
                    )
                    .unwrap(),
                )
                .unwrap();
            drafts.save().unwrap();
            let mut entries = this.timeline_entries().unwrap().to_vec();
            entries.push(TimelineEntry::Commit(Commit {
                sha: gone.clone(),
                subject: "kept".into(),
                state: CommitState::Gone,
                viewed: 1,
                available: true,
                rebased_onto_main: false,
            }));
            this.comparison.fixture.entries = Some(entries);
            cx.notify();
            gone
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("draft-panel").is_none());
    cx.update(|_, cx| review.update(cx, |this, cx| this.view_version(&gone, cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("draft-panel").is_some());
    cx.update(|_, cx| review.update(cx, |this, cx| this.start_line_comment(Some(0), cx)));
    draw(cx);
    assert!(cx.debug_bounds("comment-composer").is_none());
    click(cx, &review, "send-review-control");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cx.update(|_, cx| review.read(cx).sendable(cx).is_some()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.run_until_parked();
        draw(cx);
    }
    assert_eq!(
        cx.update(|_, cx| review.read(cx).sendable(cx).unwrap().0),
        0
    );
    assert!(cx.debug_bounds("send-confirmation").is_some());
}

#[gpui::test]
fn comments_timeline_threads_and_sections(cx: &mut TestAppContext) {
    set_test_locale("en");
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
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

    // A visible comment opens its block in the existing file view.
    click(cx, &review, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
    assert!(cx.debug_bounds("since-comment").is_none());

    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    assert!(cx.debug_bounds("commented-version").is_some());
    assert!(cx.debug_bounds("comment-now").is_some());
    assert!(cx.debug_bounds("comment-old-number-2").is_some());
    assert!(cx.debug_bounds("comment-inline-buried").is_some());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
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
        let diff = view.diff(cx);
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
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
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
    click(cx, &review, "comments-buried-pill");
    assert!(cx.debug_bounds("since-comment").is_some());
    click(cx, &review, "comments-back-control");
    assert!(cx.debug_bounds("since-comment").is_none());

    // Opening an unavailable thread shows only the stored fragment on the left.
    click(cx, &review, "comment-thread-2");
    assert!(cx.debug_bounds("comment-fallback").is_some());
    assert!(cx.debug_bounds("commented-version").is_some());
    assert!(cx.debug_bounds("comment-now").is_some());
    assert!(cx.debug_bounds("comment-force-pushed").is_none());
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
        assert_eq!(
            content.history.fallback,
            Some(FallbackReason::ComparisonUnavailable)
        );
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
    cx.simulate_keystrokes(", .");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    cx.update(|_, cx| assert!(review.read(cx).viewing.is_none()));
    cx.simulate_keystrokes("ctrl--");
    cx.simulate_keystrokes(",");
    wait_for_review(cx, &review);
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
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        let content = section.content.as_ref().unwrap();
        assert_eq!(content.history.status, SinceStatus::Untouched);
        assert!(content.history.commits.is_empty());
    });
}

#[gpui::test]
fn resolved_threads_can_be_shown_opened_and_hidden_from_the_list(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-thread-1").is_none());
    click(cx, &review, "comments-resolved-hidden");
    let unresolved = cx.debug_bounds("comment-thread-3").unwrap();
    let resolved = cx.debug_bounds("comment-thread-1").unwrap();
    assert!(resolved.center().y > unresolved.center().y);
    click(cx, &review, "comments-resolved-hidden");
    assert!(cx.debug_bounds("comment-thread-1").is_none());
    click(cx, &review, "comments-resolved-hidden");
    click(cx, &review, "comment-thread-1");
    assert!(cx.debug_bounds("comment-expand-kept").is_some());
}

#[gpui::test]
fn resolved_list_closes_when_the_last_resolved_thread_is_reopened(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    click(cx, &review, "comments-resolved-hidden");
    assert!(cx.debug_bounds("comment-thread-1").is_some());

    for resolved in [false, true] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
                threads.threads[1].resolved = resolved;
                review.update_comment_threads(threads, cx);
                cx.notify();
            });
        });
        wait_for_review(cx, &review);
        assert_eq!(
            cx.debug_bounds("comments-resolved-hidden").is_some(),
            resolved
        );
        assert_eq!(cx.debug_bounds("comment-thread-1").is_some(), !resolved);
    }
}

#[gpui::test]
fn pending_roots_and_replies_are_drawn_without_counting_them(cx: &mut TestAppContext) {
    let fixture = Fixture::build_with_pending(false, false, false, true);
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("timeline-comment-0").is_some());
    assert!(cx.debug_bounds("comment-thread-0").is_some());
    for selector in [
        "timeline-comment-pending-0",
        "timeline-comment-outdated-0",
        "comment-pending-0",
        "comment-outdated-0",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(cx.debug_bounds("comment-buried-0").is_none());
    assert!(cx.debug_bounds("comment-replies-0").is_none());
    assert!(cx.debug_bounds("comment-replies-3").is_none());
    assert!(cx.debug_bounds("review-send-notice").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let threads = review.comments.threads.as_ref().unwrap();
            assert!(threads.pending_review);
            let thread = &threads.threads[0];
            assert_eq!(thread.rootless, Rootless::Unknown);
            assert!(!thread.comments[0].pending);
            assert!(thread.comments[1].pending);
            assert!(thread.root_pending());
            assert_eq!(super::super::timeline_comment_preview(thread), "First line");
            assert!(threads.threads[3].comments[1].pending);
            assert!(!review.send_available());
            assert!(!review.buried_in_file(cx).unwrap_or_default().contains(&0));
            assert!(!review.comment_targets(cx).threads[0].buried);
            let placement = &review.comments.placed.as_ref().unwrap().placement;
            assert_eq!(placement.threads.len(), threads.threads.len());
            assert_eq!((placement.unresolved, placement.resolved), (2, 1));
            assert!(review.comment_progress_label().unwrap().starts_with("1/3"));
            assert!(
                review
                    .timeline_comment_count(&placement.threads[0].row, cx)
                    .is_none()
            );
        });
    });
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("thread-panel-comment-pending-1").is_some());
    assert!(cx.debug_bounds("comment-resolve-buried").is_none());
    assert!(cx.debug_bounds("comment-reply-control").is_none());
    assert!(cx.debug_bounds("comment-message-0").is_some());
}

#[test]
fn timeline_preview_uses_the_root_and_replaces_a_hidden_body() {
    let root = Comment {
        body: "Private first line\nPrivate second line".into(),
        author: Some("GHOST".into()),
        minimized_reason: Some("LOW_QUALITY".into()),
        ..Comment::default()
    };
    let mut thread = Thread {
        comments: vec![root],
        ..Thread::default()
    };
    assert_eq!(
        super::super::timeline_comment_preview(&thread),
        "Private first line"
    );
    thread.comments[0].minimized = true;
    assert_eq!(
        super::super::timeline_comment_preview(&thread),
        t_args(
            "comments.hidden_with_reason",
            &[
                ("reason", &t("comments.hidden_reason.low_quality")),
                ("login", &t("comments.ghost"))
            ],
        )
    );
}

#[gpui::test]
fn failed_comment_read_leaves_diff_and_version_navigation_available(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fs::remove_file(fixture.temp.0.join("comments.json")).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    assert!(cx.debug_bounds("comment-threads").is_none());
    assert!(cx.debug_bounds("status-open-buried").is_none());
    cx.simulate_keystrokes(",");
    wait_for_review(cx, &review);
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

#[gpui::test]
fn failed_reveal_can_return_from_its_section(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.files.insert(0, FileState::Loading);
            review.open_thread(3, cx);
            assert!(review.comments.reveal.as_ref().unwrap().pending);
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready
                .files
                .insert(0, FileState::Failed("read failed".into()));
        });
    });
    draw(cx);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    cx.simulate_keystrokes("ctrl--");
    draw(cx);
    assert!(cx.debug_bounds("since-comment").is_none());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
}

#[gpui::test]
fn file_comment_keeps_its_column_and_threads_survive_missing_marks(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("hunks-at-heading").is_some());
    assert!(cx.debug_bounds("comment-threads").is_some());
    assert!(cx.debug_bounds("comments-buried-pill").is_none());
    assert!(cx.debug_bounds("comment-buried-0").is_none());
    assert!(cx.debug_bounds("status-open-buried").is_none());
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("comment-thread-panel").is_some());
    assert!(cx.debug_bounds("comment-resolve-file").is_some());
    assert!(cx.debug_bounds("since-comment").is_none());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.marks = None;
            cx.notify();
        });
    });
    draw(cx);
    assert!(cx.debug_bounds("hunks-at-heading").is_none());
    assert!(cx.debug_bounds("catchup-never").is_none());
    assert!(cx.debug_bounds("comment-threads").is_some());
    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_none());
}

#[gpui::test]
fn capture_waits_for_comments_and_opens_threads_in_list_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| {
        let review = fixture.review(cx);
        assert!(!review.capture_comments_settled());
        review
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("timeline-comment-0").is_some());
    assert!(cx.debug_bounds("comment-threads").is_some());
    cx.update(|_, cx| {
        review.update(cx, |review, _| {
            assert!(review.capture_comments_settled());
            review.invalidate_comment_placement();
            assert!(!review.capture_comments_settled());
        })
    });
    wait_for_review(cx, &review);
    for (index, selector) in [(0, "since-comment"), (2, "comment-inline-visible")] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                assert!(review.capture_comments_settled());
                review.open_capture_thread(index, cx).unwrap();
                assert_eq!(review.capture_thread_ready(), Some(false));
            })
        });
        wait_for_review(cx, &review);
        assert_eq!(
            cx.update(|_, cx| review.read(cx).capture_thread_ready()),
            Some(true)
        );
        assert!(cx.debug_bounds(selector).is_some());
    }
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.open_capture_thread(3, cx).is_err())
        })
    });
}

#[gpui::test]
fn capture_stops_waiting_after_a_failed_comment_read(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fs::remove_file(fixture.temp.0.join("comments.json")).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.read_failed);
        assert!(review.capture_comments_settled());
    });
}

#[gpui::test]
fn multi_line_reveal_keeps_the_anchor_above_its_block(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    crate::diff_mode::save(
        &fixture.session.dirs.state.join("diff-mode"),
        crate::diff_mode::DiffMode::Split,
    )
    .unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let short_window = with_layout(cx, |window, cx| {
        let window_size = window.viewport_size();
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            review.finish_comment_reveal(cx);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            let first = view.diff(cx).row_of_new(1).unwrap();
            let end = view.diff(cx).row_of_new(2).unwrap();
            let blocks = review.file_comment_blocks(0, view, window, cx);
            let index = blocks.len() - 1;
            assert_eq!(blocks[index].after, end);
            assert_eq!(blocks[index].side, BlockSide::Right);
            assert_eq!(blocks[0].height, 33.0);
            let scroll = view.scroll(cx).0.borrow().deferred_scroll_to_item.unwrap();
            assert_eq!(scroll.item_index, view.drawn_row(first, cx).unwrap());
            let thread = &review.threads()[3];
            let block = review.thread_block_rows(view, thread).unwrap();
            let height = view.scroll(cx).0.borrow().base_handle.bounds().size.height;
            assert!(px((block.end - scroll.item_index) as f32 * ROW) <= height);
            assert!(review.revealed_thread(cx).is_none());

            review.comments.block_revision += 1;
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            assert!(
                review
                    .thread_block_rows(view, &review.threads()[3])
                    .is_none()
            );
            assert!(review.revealed_thread(cx).is_some());
            size(
                window_size.width,
                window_size.height - height + px(ROW * 3.0),
            )
        })
    });
    let full_window = cx.update(|window, _| window.viewport_size());
    cx.simulate_resize(short_window);
    draw(cx);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            review.finish_comment_reveal(cx);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            let first = view
                .drawn_row(view.diff(cx).row_of_new(1).unwrap(), cx)
                .unwrap();
            let end = view
                .drawn_row(view.diff(cx).row_of_new(2).unwrap(), cx)
                .unwrap();
            let block = review
                .thread_block_rows(view, &review.threads()[3])
                .unwrap();
            let scroll = view.scroll(cx).0.borrow();
            let height = scroll.base_handle.bounds().size.height;
            assert!(px((block.end - first) as f32 * ROW) > height);
            assert_eq!(scroll.deferred_scroll_to_item.unwrap().item_index, end);
        });
    });
    cx.simulate_resize(full_window);

    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-old-number-1").is_some());
    assert!(cx.debug_bounds("comment-old-number-2").is_some());
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        let SectionView::Diff(view) = &section.content.as_ref().unwrap().view else {
            unreachable!()
        };
        assert_eq!(top_row(view.scroll(cx)), 0);
    });
}

#[gpui::test]
fn inline_thread_height_follows_wrapping_in_each_diff_view(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let paragraph = JAPANESE_PHRASE.repeat(6);
    let short_paragraph = JAPANESE_PHRASE.repeat(5);
    fixture.set_comment_body(&format!(
        "{paragraph}\n\n{short_paragraph}\n\n{short_paragraph}"
    ));
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));

    for (mode, section, narrow_width) in [
        (DiffMode::Unified, false, 950.0),
        (DiffMode::Split, false, 1140.0),
        (DiffMode::Unified, true, 1460.0),
    ] {
        crate::diff_mode::save(&fixture.session.dirs.state.join("diff-mode"), mode).unwrap();
        let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
        cx.simulate_resize(size(px(narrow_width), px(900.0)));
        wait_for_review(cx, &review);
        let (panel, last_entry, body, action) = if section {
            click(cx, &review, "comments-buried-pill");
            (
                "comment-inline-buried",
                "comment-since-status",
                "comment-messages-buried",
                "comment-resolve-buried",
            )
        } else {
            cx.update(|_, cx| review.update(cx, |review, cx| review.open_thread(3, cx)));
            (
                "comment-inline-visible",
                "comment-message-0",
                "comment-messages-visible",
                "comment-resolve-visible",
            )
        };
        wait_for_review(cx, &review);
        advance_resize_clock(cx, 150);
        let narrow = assert_thread_fits(cx, panel, last_entry, body, action);

        cx.simulate_resize(size(px(1740.0), px(900.0)));
        draw(cx);
        advance_resize_clock(cx, 150);
        let wide = assert_thread_fits(cx, panel, last_entry, body, action);
        assert!(
            wide < narrow,
            "{mode:?} section={section}: {wide} >= {narrow}"
        );
    }
}

#[track_caller]
fn assert_thread_fits(
    cx: &mut VisualTestContext,
    panel: &'static str,
    last_entry: &'static str,
    body: &'static str,
    action: &'static str,
) -> Pixels {
    let panel = cx.debug_bounds(panel).unwrap();
    let last = cx.debug_bounds(last_entry).unwrap();
    let body = cx.debug_bounds(body).unwrap();
    let action = cx.debug_bounds(action).unwrap();
    assert!(last.bottom() <= body.bottom(), "{last:?} exceeds {body:?}");
    assert!(
        last.bottom() <= action.top(),
        "{last:?} overlaps {action:?}"
    );
    // These fixtures wrap identically at the drawn width and the rounded-down width.
    // Other widths may leave one extra line box for each extra measurement wrap.
    assert!(
        body.bottom() - last.bottom() < px(ROW),
        "extra space after {last_entry}: {last:?} in {body:?}"
    );
    assert!(action.bottom() <= panel.bottom());
    assert!(panel.bottom() - action.bottom() < px(ROW));
    panel.size.height
}

#[gpui::test]
fn capped_inline_thread_scrolls_without_moving_resolve(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let paragraph = JAPANESE_PHRASE.repeat(3);
    fixture.set_comment_body(&[paragraph.as_str(); 40].join("\n\n"));
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(1040.0), px(900.0)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.open_thread(3, cx)));
    wait_for_review(cx, &review);
    draw(cx);

    let panel = cx.debug_bounds("comment-inline-visible").unwrap();
    let body = cx.debug_bounds("comment-messages-visible").unwrap();
    let message = cx.debug_bounds("comment-message-0").unwrap();
    let action = cx.debug_bounds("comment-resolve-visible").unwrap();
    assert_eq!(panel.size.height, px(INLINE_PANEL_MAX_HEIGHT));
    assert!(message.bottom() > body.bottom());
    assert!(body.bottom() <= action.top() && action.bottom() <= panel.bottom());

    cx.simulate_event(ScrollEvent {
        position: body.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-90.0))),
        ..Default::default()
    });
    draw(cx);
    assert!(cx.debug_bounds("comment-message-0").unwrap().top() < message.top());
    assert_eq!(cx.debug_bounds("comment-resolve-visible"), Some(action));
}

#[gpui::test]
fn inline_markdown_list_fits_without_scrolling(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.set_comment_body("- a\n- b\n- c\n- d");
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| review.update(cx, |review, cx| review.open_thread(3, cx)));
    wait_for_review(cx, &review);
    assert_thread_fits(
        cx,
        "comment-inline-visible",
        "comment-message-0",
        "comment-messages-visible",
        "comment-resolve-visible",
    );
}

#[gpui::test]
fn section_measures_wrapped_commit_subjects(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(1140.0), px(900.0)));
    wait_for_review(cx, &review);
    click(cx, &review, "comments-buried-pill");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let section = review.comments.section.as_mut().unwrap();
            let history = &mut section.content.as_mut().unwrap().history;
            history.commits[0].message = "A long commit subject for the narrow column ".repeat(4);
            review.comments.block_revision += 1;
            cx.notify();
        });
    });
    draw(cx);
    let history = cx.debug_bounds("comment-change-0").unwrap();
    assert!(history.size.height > px(lievre_gpui::core::line::body(text::SM)));
    let badge = cx.debug_bounds("comment-since-status").unwrap();
    let body = cx.debug_bounds("comment-messages-buried").unwrap();
    assert!(
        history.bottom() <= body.bottom() && badge.bottom() <= body.bottom(),
        "history {history:?}, badge {badge:?}, body {body:?}"
    );
    assert_thread_fits(
        cx,
        "comment-inline-buried",
        "comment-since-status",
        "comment-messages-buried",
        "comment-resolve-buried",
    );

    cx.simulate_resize(size(px(850.0), px(900.0)));
    draw(cx);
    advance_resize_clock(cx, 150);
    let panel = cx.debug_bounds("comment-inline-buried").unwrap();
    let badge = cx.debug_bounds("comment-since-status").unwrap();
    let body = cx.debug_bounds("comment-messages-buried").unwrap();
    let resolve = cx.debug_bounds("comment-resolve-buried").unwrap();
    assert_eq!(panel.size.height, px(INLINE_PANEL_MAX_HEIGHT));
    assert!(badge.bottom() > body.bottom());
    assert!(body.bottom() <= resolve.top() && resolve.bottom() <= panel.bottom());
}

#[gpui::test]
fn drawn_inline_and_section_panels_fit_without_extra_rows(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.set_comment_body("- First line\n- Second line\n\nA short paragraph.");
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(1050.0), px(900.0)));
    wait_for_review(cx, &review);

    for (section_view, panel, last_entry, body, resolve) in [
        (
            false,
            "comment-inline-visible",
            "comment-message-0",
            "comment-messages-visible",
            "comment-resolve-visible",
        ),
        (
            true,
            "comment-inline-buried",
            "comment-since-status",
            "comment-messages-buried",
            "comment-resolve-buried",
        ),
    ] {
        if section_view {
            click(cx, &review, "comments-buried-pill");
        } else {
            cx.update(|_, cx| review.update(cx, |review, cx| review.open_thread(3, cx)));
        }
        wait_for_review(cx, &review);
        draw(cx);
        assert_thread_fits(cx, panel, last_entry, body, resolve);
    }
}

#[gpui::test]
fn resizing_blocks_preserves_the_fractional_scroll_position(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);

    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        let view = view.clone();
        let block = |height| lievre_gpui::ui::diff::Block {
            after: 0,
            id: "resized-block".into(),
            height,
            side: BlockSide::Both,
            render: Rc::new(|_, _| div().into_any_element()),
        };
        let revision = review.read(cx).comments.block_revision + 1;
        view.set_blocks(revision, vec![block(2.0 * ROW)], cx);
        let scroll = view.scroll(cx).clone();
        let handle = scroll.0.borrow().base_handle.clone();
        handle.set_offset(point(px(-5.0), px(-4.0 * ROW - 7.0)));
        view.blocks().borrow_mut().width = Some(px(400.0));
        view.set_blocks(revision, vec![block(3.0 * ROW)], cx);
        assert_eq!(handle.offset(), point(px(-5.0), px(-5.0 * ROW - 7.0)));
        assert!(scroll.0.borrow().deferred_scroll_to_item.is_none());

        // Adding replies below the visible part of the same comment keeps the
        // offset inside that comment, even during refresh.
        handle.set_offset(point(px(-5.0), px(-ROW - 7.0)));
        view.blocks().borrow_mut().anchor_refresh_scroll = true;
        view.set_blocks(revision + 1, vec![block(5.0 * ROW)], cx);
        assert_eq!(handle.offset(), point(px(-5.0), px(-ROW - 7.0)));

        // If that comment disappears, preserve the next visible source row.
        let mut replacement = block(7.0 * ROW);
        replacement.id = "replacement".into();
        view.set_blocks(revision + 2, vec![replacement], cx);
        assert_eq!(handle.offset(), point(px(-5.0), px(-3.0 * ROW - 7.0)));
    });
}

#[gpui::test]
fn pending_comment_placement_keeps_the_scroll_anchor_until_blocks_can_be_rebuilt(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|window, cx| {
        review.update(cx, |review, cx| {
            let view = review.shown().unwrap();
            let placed = review.comments.placed.take().unwrap();
            review.comments.writing.drafts = None;
            review.invalidate_thread_controls();
            view.blocks().borrow_mut().anchor_refresh_scroll = true;
            review.sync_comment_blocks(window, cx);
            assert!(view.blocks().borrow().anchor_refresh_scroll);
            review.comments.placed = Some(placed);
            review.sync_comment_blocks(window, cx);
            assert!(!view.blocks().borrow().anchor_refresh_scroll);
        })
    });
}

#[gpui::test]
fn a_pending_reveal_uses_the_side_selected_after_the_file_loads(cx: &mut TestAppContext) {
    use super::super::{ColumnSide, Target};

    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    with_layout(cx, |window, cx| {
        review.update(cx, |review, cx| {
            let threads = Arc::make_mut(review.comments.threads.as_mut().unwrap());
            let anchor = threads.threads[3].anchor.as_mut().unwrap();
            anchor.side = Side::Left;
            anchor.start = Some((Side::Left, 1));
            let placed = review.comments.placed.as_mut().unwrap();
            placed.locations[3] = [ColumnSide::Old, ColumnSide::New]
                .map(|side| Target { file: 0, side })
                .into();
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            let mut shown = ready.files.insert(0, FileState::Loading).unwrap();
            review.timeline = None;
            review.invalidate_comment_targets();
            review.open_thread(3, cx);
            assert_eq!(
                review
                    .comments
                    .reveal
                    .as_ref()
                    .unwrap()
                    .target
                    .unwrap()
                    .side,
                ColumnSide::Old
            );
            review.finish_comment_reveal(cx);
            assert!(review.comments.reveal.as_ref().unwrap().pending);

            let FileState::Shown {
                view: DiffView::Unified(view, ..),
                normal,
                ..
            } = &mut shown
            else {
                unreachable!()
            };
            *normal = None;
            view.update(cx, |view, cx| {
                let mut diff = view.diff().clone();
                let end = diff.row_of_old(2).unwrap();
                diff.rows[end].old = None;
                view.set_diff(diff, cx);
            });
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.files.insert(0, shown);
            review.invalidate_comment_targets();
            assert_eq!(review.target(3, cx).unwrap().side, ColumnSide::New);
            review.sync_comment_blocks(window, cx);
            review.finish_comment_reveal(cx);
            let reveal = review.comments.reveal.as_ref().unwrap();
            assert_eq!(reveal.target.unwrap().side, ColumnSide::New);
            assert!(!reveal.pending);
            assert!(review.revealed_thread(cx).is_none());
            assert!(!review.in_comment_section());
        });
    });
}

#[gpui::test]
fn resizing_within_one_width_bucket_keeps_the_installed_blocks(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    draw(cx);

    let (window_size, width, measured, revision) = cx.update(|window, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        let width = view.scroll(cx).0.borrow().base_handle.bounds().size.width
            - px(super::super::super::GUTTER);
        let measured = view.blocks().borrow().installed_width.unwrap();
        assert!(!view.blocks().borrow().slots.is_empty());
        (
            window.viewport_size(),
            width,
            measured,
            review.comments.block_revision,
        )
    });
    assert!(measured <= width && width < measured + px(16.0));

    let centered = measured + px(4.0) - width + window_size.width;
    for (resize, installed) in [
        (px(0.0), measured),
        (px(5.0), measured),
        (px(16.0), measured + px(16.0)),
    ] {
        cx.simulate_resize(size(centered + resize, window_size.height));
        draw(cx);
        advance_resize_clock(cx, 150);
        cx.update(|_, cx| {
            let view = review.read(cx).shown().unwrap();
            let actual = view.scroll(cx).0.borrow().base_handle.bounds().size.width
                - px(super::super::super::GUTTER);
            assert_eq!(actual, measured + px(4.0) + resize);
            let blocks = view.blocks().borrow();
            assert_eq!(blocks.revision, Some(revision));
            assert_eq!(blocks.width, Some(installed));
            assert_eq!(blocks.installed_width, Some(installed));
        });
    }
}

#[gpui::test]
fn resizing_remeasures_after_the_last_width_change(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let paragraph = JAPANESE_PHRASE.repeat(6);
    fixture.set_comment_body(&[paragraph.as_str(); 3].join("\n\n"));
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(810.0), px(900.0)));
    wait_for_review(cx, &review);
    advance_resize_clock(cx, 150);
    let (view, initial, rows) = cx.update(|_, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        let initial = view.blocks().borrow().installed_width.unwrap();
        let rows = review
            .thread_block_rows(&view, &review.threads()[3])
            .unwrap();
        (view, initial, rows)
    });
    for width in [1050.0, 1130.0, 1133.0] {
        cx.simulate_resize(size(px(width), px(900.0)));
        draw(cx);
        advance_resize_clock(cx, 100);
        let blocks = view.blocks().borrow();
        assert_eq!(blocks.width, Some(initial));
        assert_eq!(blocks.installed_width, Some(initial));
    }
    let target = super::super::super::comment_measurement_width(
        view.blocks().borrow().observed_width.unwrap(),
    );
    assert!(target > initial);
    advance_resize_clock(cx, 49);
    assert_eq!(view.blocks().borrow().installed_width, Some(initial));
    advance_resize_clock(cx, 1);
    assert_eq!(view.blocks().borrow().installed_width, Some(target));
    cx.update(|_, cx| {
        let review = review.read(cx);
        let resized = review
            .thread_block_rows(&view, &review.threads()[3])
            .unwrap();
        assert!(resized.len() < rows.len());
    });
    advance_resize_clock(cx, 150);
    assert_eq!(view.blocks().borrow().installed_width, Some(target));
}

#[gpui::test]
fn returning_to_a_tab_applies_the_new_width_without_waiting(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    let paragraph = JAPANESE_PHRASE.repeat(6);
    fixture.set_comment_body(&[paragraph.as_str(); 3].join("\n\n"));
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(1450.0), px(900.0)));
    wait_for_review(cx, &review);
    advance_resize_clock(cx, 150);
    let (first, wide, rows) = cx.update(|_, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        let width = view.blocks().borrow().installed_width.unwrap();
        let rows = review
            .thread_block_rows(&view, &review.threads()[3])
            .unwrap();
        (view, width, rows)
    });

    cx.update(|_, cx| review.update(cx, |review, cx| review.open_file(1, cx)));
    wait_for_review(cx, &review);
    cx.simulate_resize(size(px(810.0), px(900.0)));
    draw(cx);
    advance_resize_clock(cx, 150);
    let narrow = cx.update(|_, cx| {
        let view = review.read(cx).shown().unwrap();
        view.blocks().borrow().width.unwrap()
    });
    assert!(narrow < wide);
    assert_eq!(first.blocks().borrow().installed_width, Some(wide));

    cx.update(|_, cx| review.update(cx, |review, cx| review.select_tab(TabId::Pr(0), cx)));
    draw(cx);
    draw(cx);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        assert!(Rc::ptr_eq(first.blocks(), view.blocks()));
        assert_eq!(view.blocks().borrow().installed_width, Some(narrow));
        assert!(view.blocks().borrow().resize_task.is_none());
        let resized = review
            .thread_block_rows(&view, &review.threads()[3])
            .unwrap();
        assert!(resized.len() > rows.len());
    });
    assert_thread_fits(
        cx,
        "comment-inline-visible",
        "comment-message-0",
        "comment-messages-visible",
        "comment-resolve-visible",
    );
}

#[gpui::test]
fn new_diff_views_reuse_the_last_width_for_their_mode(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    draw(cx);
    let unified_width = cx.update(|_, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        let width = view.blocks().borrow().width.unwrap();
        assert_eq!(
            review
                .new_diff_blocks(DiffMode::Unified, true)
                .borrow()
                .width,
            Some(width)
        );
        assert_eq!(
            review.new_diff_blocks(DiffMode::Split, true).borrow().width,
            None
        );
        width
    });
    cx.update(|_, cx| review.update(cx, |review, cx| review.set_mode(DiffMode::Split, cx)));
    wait_for_review(cx, &review);
    draw(cx);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let view = review.shown().unwrap();
        let split_width = view.blocks().borrow().width.unwrap();
        assert!(split_width < unified_width);
        assert_eq!(
            review.new_diff_blocks(DiffMode::Split, true).borrow().width,
            Some(split_width)
        );
        assert_eq!(
            review
                .new_diff_blocks(DiffMode::Unified, true)
                .borrow()
                .width,
            Some(unified_width)
        );
    });
}

#[gpui::test]
fn section_width_is_not_reused_when_opening_a_split_diff_file(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    crate::diff_mode::save(
        &fixture.session.dirs.state.join("diff-mode"),
        DiffMode::Split,
    )
    .unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    draw(cx);
    let split_width = cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(
            review
                .new_diff_blocks(DiffMode::Split, false)
                .borrow()
                .width,
            None
        );
        review.shown().unwrap().blocks().borrow().width.unwrap()
    });

    click(cx, &review, "comments-buried-pill");
    draw(cx);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let section = review.comments.section.as_ref().unwrap();
            let SectionView::Diff(view) = &section.content.as_ref().unwrap().view else {
                unreachable!()
            };
            let section_width = view.blocks().borrow().width.unwrap();
            assert!(section_width > split_width);
            assert_eq!(
                review
                    .new_diff_blocks(DiffMode::Split, false)
                    .borrow()
                    .width,
                Some(section_width)
            );
            review.back_from_comment(cx);
            assert_eq!(
                review.new_diff_blocks(DiffMode::Split, true).borrow().width,
                Some(split_width)
            );
            review.open_file(1, cx);
        });
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), Some(TabId::Pr(1)));
        assert_eq!(
            review.shown().unwrap().blocks().borrow().installed_width,
            Some(split_width)
        );
    });
}

#[test]
fn comment_measurement_width_has_a_sixteen_pixel_minimum() {
    use super::super::super::comment_measurement_width;

    for width in [0.0, 1.0, 15.9, 16.0, 31.9] {
        assert_eq!(comment_measurement_width(px(width)), px(16.0));
    }
    assert_eq!(comment_measurement_width(px(32.0)), px(32.0));
}

#[gpui::test]
fn pending_comment_reveal_waits_for_updated_placement_in_a_shown_file(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            let reveal = review.comments.reveal.as_ref().unwrap();
            assert!(reveal.pending);
            assert!(reveal.target.is_some());
            assert!(matches!(&review.state, State::Ready(ready)
                if matches!(ready.files.get(&0), Some(FileState::Shown { .. }))));

            let mut threads = review.comments.threads.as_deref().unwrap().clone();
            threads.threads[3].comments[0].body = "Edited on GitHub".into();
            review.refresh_comment_view(&threads, cx);
            review.comments.threads = Some(Arc::new(threads));
            review.invalidate_comment_placement();
            review.finish_comment_reveal(cx);
            assert!(!review.in_comment_section());
            assert!(review.comments.reveal.as_ref().unwrap().pending);
        });
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let reveal = review.comments.reveal.as_ref().unwrap();
        assert!(!reveal.pending);
        assert_eq!(reveal.thread.comments[0].body, "Edited on GitHub");
        assert!(!review.in_comment_section());
    });
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
}

#[gpui::test]
fn comment_blocks_keep_their_rows_and_revision_until_replacement(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let (view, old_revision, old_rows) = with_layout(cx, |window, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            review.finish_comment_reveal(cx);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            let view = view.clone();
            let old_revision = view.blocks().borrow().revision;
            let old_rows = review
                .thread_block_rows(&view, &review.threads()[3])
                .unwrap();
            let old_top = top_row(view.scroll(cx));

            let mut threads = review.comments.threads.as_deref().unwrap().clone();
            threads.threads[3].resolved = true;
            review.refresh_comment_view(&threads, cx);
            review.comments.threads = Some(Arc::new(threads));
            review.refresh_comment_placement();
            for placed in [true, false] {
                if !placed {
                    review.invalidate_comment_placement();
                }
                assert_eq!(review.comments.placed.is_some(), placed);
                review.sync_comment_blocks(window, cx);
                assert_eq!(view.blocks().borrow().revision, old_revision);
                assert_eq!(
                    review.installed_thread_block_rows(&view, &review.threads()[3]),
                    Some(old_rows.clone())
                );
                assert_eq!(top_row(view.scroll(cx)), old_top);
                assert!(review.revealed_thread(cx).is_none());
            }
            (view, old_revision, old_rows)
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let revision = view.blocks().borrow().revision;
        assert_ne!(revision, old_revision);
        assert_eq!(revision, Some(review.comments.block_revision));
        let rows = review
            .thread_block_rows(&view, &review.threads()[3])
            .unwrap();
        assert!(rows.len() < old_rows.len());
    });
    assert!(cx.debug_bounds("comment-expand-visible").is_some());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
}

#[gpui::test]
fn failed_placement_rebuilds_provisional_blocks_installed_for_writing(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    let git_dir = &fixture.opened.repo.git_dir;
    let moved = git_dir.with_extension("moved");
    fs::rename(git_dir, &moved).unwrap();
    cx.update(|window, cx| {
        review.update(cx, |this, cx| {
            let view = this.shown().unwrap();
            assert!(this.thread_block_rows(&view, &this.threads()[3]).is_some());
            this.refresh_comment_placement();
            let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
            let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
            this.comparison.fixture.pinned = Some((
                fixture.commented.clone(),
                Some(Arc::new(PreviousDiff {
                    head: fixture.commented.clone(),
                    layout: Layout::whole(b"file.txt", &old, &new),
                    old,
                    new,
                })),
            ));
            this.pin_version(&fixture.commented, cx);
            this.cycle_compare_from(cx);
            assert!(view.blocks().borrow().revision.is_none());
            this.sync_comment_blocks(window, cx);
            assert!(view.blocks_are_current(this.comments.block_revision));
            assert!(this.thread_block_rows(&view, &this.threads()[3]).is_none());
            this.sync_comment_placement(cx);
        });
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let this = review.read(cx);
        assert!(this.comment_placement_failed());
        assert!(
            this.thread_block_rows(&this.shown().unwrap(), &this.threads()[3])
                .is_some()
        );
    });
    fs::rename(moved, git_dir).unwrap();
}

#[gpui::test]
fn switching_versions_reads_comments_while_an_old_resolve_is_pending(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let opened = fixture
        .opened
        .at_version(&fixture.session, &fixture.commented)
        .unwrap();
    let page = fixture.temp.0.join("comments.json");
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let updated = fs::read_to_string(&page)
        .unwrap()
        .replace("First line", "Updated on GitHub");
    fs::write(&page, updated).unwrap();
    let generation = cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let generation = review.generation;
            review
                .comments
                .resolving
                .insert("visible".into(), (generation, Task::ready(())));
            let read_generation = review.comments.read_generation;
            review.read_comments(cx);
            assert!(review.comments.resolve_read_pending);
            assert_eq!(review.comments.read_generation, read_generation);

            review.show_version(Arc::new(opened), cx);
            assert_ne!(review.generation, generation);
            assert!(review.comments.resolving.contains_key("visible"));
            assert!(review.comments.read_task.is_some());
            assert_ne!(review.comments.read_generation, read_generation);
            assert!(!review.comments.resolve_read_pending);
            generation
        })
    });
    wait_for_review_work(cx, &review, false);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.comments.resolving.contains_key("visible"));
            assert!(
                review.threads()[3].comments[0]
                    .body
                    .starts_with("Updated on GitHub")
            );
            review.finish_resolve("visible", generation, true, Ok(true), cx);
            assert!(!review.threads()[3].resolved);
        });
    });
    wait_for_review(cx, &review);
}

#[gpui::test]
fn comment_badges_and_hidden_toggle_follow_the_thread_on_both_surfaces(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    for (file_only, index, panel) in [
        (false, 3, "comment-inline-visible"),
        (true, 0, "comment-thread-panel"),
    ] {
        let fixture = Fixture::with_file_comment(file_only);
        let (review, cx) = writing_window(cx, &fixture);
        cx.simulate_resize(size(px(900.0), px(900.0)));
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let thread =
                    &mut Arc::make_mut(review.comments.threads.as_mut().unwrap()).threads[index];
                thread.outdated = true;
                thread.can_reply = true;
                let comment = &mut thread.comments[0];
                comment.id = "node-comment".into();
                comment.database_id = Some(1);
                comment.minimized = true;
                comment.minimized_reason = Some("OFF_TOPIC".into());
                comment.edited = true;
                comment.body = "First paragraph\n\nSecond paragraph\n\nThird paragraph".into();
                review.invalidate_comment_targets();
                review.open_thread(index, cx);
            });
        });
        wait_for_review(cx, &review);
        let collapsed_height = cx.debug_bounds(panel).unwrap().size.height;
        assert!(cx.debug_bounds("thread-panel-comment-outdated-0").is_some());
        assert!(cx.debug_bounds("comment-detail-0").is_none());
        assert!(cx.debug_bounds("comment-edited-0").is_none());
        assert!(cx.debug_bounds("comment-reply-control").is_some());

        click(cx, &review, "comment-hidden-toggle-0");
        assert!(cx.debug_bounds("comment-detail-0").is_some());
        assert!(cx.debug_bounds("comment-edited-0").is_some());
        assert!(cx.debug_bounds(panel).unwrap().size.height > collapsed_height);
        click(cx, &review, "comment-hidden-toggle-0");
        assert!(cx.debug_bounds("comment-detail-0").is_none());
        assert_eq!(
            cx.debug_bounds(panel).unwrap().size.height,
            collapsed_height
        );

        for rootless in [Rootless::Rootless, Rootless::Unknown] {
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    let mut threads = (**review.comments.threads.as_ref().unwrap()).clone();
                    let thread = &mut threads.threads[index];
                    thread.rootless = rootless;
                    thread.outdated = false;
                    thread.comments[0].edited = false;
                    thread.comments[0].minimized = false;
                    review.update_comment_threads(threads, cx);
                });
            });
            wait_for_review(cx, &review);
            assert!(cx.debug_bounds("thread-panel-comment-outdated-0").is_none());
            assert!(cx.debug_bounds("comment-detail-0").is_some());
            assert!(cx.debug_bounds("comment-edited-0").is_none());
            assert!(cx.debug_bounds("comment-hidden-toggle-0").is_none());
            assert!(cx.debug_bounds("comment-reply-control").is_none());
        }
    }
}

#[test]
fn only_other_threads_are_kept_in_the_panel_height_cache_after_a_toggle() {
    let threads = ["one", "toggled", "two"].map(|id| Thread {
        id: id.into(),
        ..Thread::default()
    });
    let retained = other_thread_panel_keys(&threads, "toggled");
    assert_eq!(
        retained
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
}

#[gpui::test]
fn refreshing_threads_prunes_missing_visible_and_reordered_expansions(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (review, cx) = writing_window(cx, &fixture);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut before = (**review.comments.threads.as_ref().unwrap()).clone();
            let thread = &mut before.threads[0];
            let thread_id = thread.id.clone();
            let hidden = |id: &str| Comment {
                id: id.into(),
                minimized: true,
                ..Comment::default()
            };
            thread.comments = vec![
                hidden("stays-hidden"),
                hidden("shown-by-github"),
                hidden("deleted"),
                hidden(""),
            ];
            let removed_thread = &mut before.threads[1];
            let removed_thread_id = removed_thread.id.clone();
            removed_thread.comments = vec![hidden("removed-thread-comment")];
            review.update_comment_threads(before.clone(), cx);
            for (id, key) in [
                (&thread_id, HiddenCommentId::Node("stays-hidden".into())),
                (&thread_id, HiddenCommentId::Node("shown-by-github".into())),
                (&thread_id, HiddenCommentId::Node("deleted".into())),
                (&thread_id, HiddenCommentId::Position(3)),
                (
                    &removed_thread_id,
                    HiddenCommentId::Node("removed-thread-comment".into()),
                ),
            ] {
                review.toggle_hidden_comment((id.clone(), key), cx);
            }
            let review_id = cx.entity_id();
            assert_eq!(cx.global::<ExpandedHiddenComments>().0[&review_id].len(), 5);

            let mut after = before;
            after.threads.remove(1);
            let comments = &mut after.threads[0].comments;
            comments[1].minimized = false;
            comments.remove(2);
            comments.push(hidden(""));
            comments.swap(0, 2);
            review.update_comment_threads(after, cx);

            let expanded = &cx.global::<ExpandedHiddenComments>().0[&review_id];
            assert_eq!(expanded.len(), 1);
            assert!(expanded.contains(&(thread_id, HiddenCommentId::Node("stays-hidden".into()))));
        });
    });
}

#[test]
fn hidden_comment_labels_localize_known_reasons_and_preserve_unknown_ones() {
    for (wire, key) in [
        ("SPAM", "comments.hidden_reason.spam"),
        ("AbUsE", "comments.hidden_reason.abuse"),
        ("OFF_TOPIC", "comments.hidden_reason.off_topic"),
        ("Off-Topic", "comments.hidden_reason.off_topic"),
        ("OUTDATED", "comments.hidden_reason.outdated"),
        ("Duplicate", "comments.hidden_reason.duplicate"),
        ("LOW_QUALITY", "comments.hidden_reason.low_quality"),
        ("RESOLVED", "comments.hidden_reason.resolved"),
    ] {
        assert_eq!(minimized_reason(wire), t(key));
    }
    assert_eq!(minimized_reason("NEW_REASON"), "NEW_REASON");
    let mut comment = Comment {
        author: Some("reviewer".into()),
        minimized_reason: Some("OFF_TOPIC".into()),
        ..Default::default()
    };
    assert_eq!(
        hidden_label(&comment),
        t_args(
            "comments.hidden_with_reason",
            &[
                ("reason", &t("comments.hidden_reason.off_topic")),
                ("login", &"reviewer"),
            ],
        )
    );
    comment.minimized_reason = None;
    assert_eq!(
        hidden_label(&comment),
        t_args("comments.hidden", &[("login", &"reviewer")])
    );
    let ghost = t_args("comments.hidden", &[("login", &t("comments.ghost"))]);
    comment.author = Some("GhOsT".into());
    assert_eq!(hidden_label(&comment), ghost);
    comment.author = None;
    assert_eq!(hidden_label(&comment), ghost);
}

#[gpui::test]
fn thread_actions_require_the_permission_for_the_current_state(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    for (file_only, index, id, panel, expand, action) in [
        (
            false,
            3,
            "visible",
            "comment-inline-visible",
            "comment-expand-visible",
            "comment-resolve-visible",
        ),
        (
            true,
            0,
            "file",
            "comment-thread-panel",
            "comment-expand-file",
            "comment-resolve-file",
        ),
    ] {
        let fixture = Fixture::with_file_comment(file_only);
        let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
        wait_for_review(cx, &review);
        for (resolved, can_resolve, can_unresolve, visible) in [
            (false, false, true, false),
            (false, true, false, true),
            (true, true, false, false),
            (true, false, true, true),
        ] {
            cx.update(|_, cx| {
                review.update(cx, |review, cx| {
                    let threads = Arc::make_mut(review.comments.threads.as_mut().unwrap());
                    let thread = &mut threads.threads[index];
                    thread.resolved = resolved;
                    thread.can_resolve = can_resolve;
                    thread.can_unresolve = can_unresolve;
                    review.comments.expanded_resolved.remove(id);
                    review.invalidate_comment_targets();
                    review.open_thread(index, cx);
                    if !visible {
                        review.resolve_thread(id, !resolved, cx);
                        assert!(review.comments.resolving.is_empty());
                    }
                });
            });
            wait_for_review(cx, &review);
            if resolved {
                click(cx, &review, expand);
            }
            assert!(cx.debug_bounds(panel).is_some());
            assert_eq!(cx.debug_bounds(action).is_some(), visible);
        }
    }
}

#[gpui::test]
fn successful_resolution_swaps_permissions_even_if_the_readback_fails(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    let json = fs::read_to_string(&page).unwrap();
    fs::write(
        &page,
        json.replace(
            r#""viewerCanUnresolve":true"#,
            r#""viewerCanUnresolve":false"#,
        ),
    )
    .unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    fs::remove_file(page).unwrap();
    for resolved in [true, false] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let thread = &review.threads()[3];
                assert_ne!(thread.resolved, resolved);
                assert!(thread.can_toggle_resolution());
                review.finish_resolve("visible", review.generation, resolved, Ok(resolved), cx);
            })
        });
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            let review = review.read(cx);
            let thread = &review.threads()[3];
            assert_eq!(thread.resolved, resolved);
            assert_eq!(thread.can_resolve, !resolved);
            assert_eq!(thread.can_unresolve, resolved);
            assert!(review.comments.read_failed);
        });
        if resolved {
            click(cx, &review, "comment-expand-visible");
        }
        assert!(cx.debug_bounds("comment-resolve-visible").is_some());
    }
}

#[gpui::test]
fn a_stale_resolution_action_never_sends_the_opposite_mutation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            for resolved in [true, false] {
                let threads = Arc::make_mut(review.comments.threads.as_mut().unwrap());
                threads.threads[3].resolved = resolved;
                assert!(threads.threads[3].can_toggle_resolution());
                review.resolve_thread("visible", resolved, cx);
                assert!(review.comments.resolving.is_empty());
                assert!(review.comments.read_task.is_none());
            }
        });
    });
}

#[gpui::test]
fn resolve_button_updates_the_timeline_threads_progress_and_block(cx: &mut TestAppContext) {
    set_test_locale("en");
    let fixture = Fixture::new();
    let root = &fixture.temp.0;
    let page = fs::read_to_string(root.join("comments.json")).unwrap();
    let visible = page.rfind(r#""isResolved":false"#).unwrap();
    let mut resolved_page = page.clone();
    resolved_page.replace_range(
        visible..visible + r#""isResolved":false"#.len(),
        r#""isResolved":true"#,
    );
    fs::write(root.join("resolved.json"), resolved_page).unwrap();
    fs::write(root.join("deny"), "").unwrap();
    fs::write(
        &fixture.session.gh.program,
        r#"#!/bin/sh
set -eu
root="${0%/*}/.."
test "$1 $2 $3 $4 $5" = "api --hostname example.test graphql -f"
case "$6" in
  *'reviewThreads(first: 50, after: $cursor)'*)
    page="$root/comments.json"
    if [ -s "$root/resolved" ]; then
      IFS= read -r resolved < "$root/resolved"
      if [ "$resolved" = true ]; then page="$root/resolved.json"; fi
    fi
    while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$page"
    exit 0 ;;
  *'unresolveReviewThread(input: {threadId: $threadId})'*) field=unresolveReviewThread; value=false ;;
  *'resolveReviewThread(input: {threadId: $threadId})'*) field=resolveReviewThread; value=true ;;
  *) exit 2 ;;
esac
test "$#" = 8
test "$7 $8" = '-f threadId=visible'
printf '%s\n' "$field" >> "$root/mutations"
if [ -f "$root/deny" ]; then
  printf '%s\n' '{"errors":[{"message":"Denied ghp_resolve_token"}]}'
  exit 1
fi
printf '%s\n' "$value" > "$root/resolved"
if [ -f "$root/lose_reply" ]; then
  printf '{"data":{"%s":{"thread":{}}}}\n' "$field"
  exit 1
fi
printf '{"data":{"%s":{"thread":{"isResolved":%s}}}}\n' "$field" "$value"
"#,
    )
    .unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
    with_layout(cx, |window, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            let blocks = review.file_comment_blocks(0, view, window, cx);
            assert_eq!(blocks.len(), 2);
            assert!(blocks.iter().all(|block| block.side == BlockSide::Both));
        });
    });

    click(cx, &review, "comment-resolve-visible");
    assert!(cx.debug_bounds("comment-resolve-failed").is_some());
    assert!(cx.debug_bounds("comment-thread-3").is_some());
    assert!(cx.debug_bounds("comment-resolved-3").is_none());
    assert!(cx.update(|_, cx| {
        review
            .read(cx)
            .comment_progress_label()
            .unwrap()
            .starts_with("1/4")
    }));
    let log = fs::read_to_string(root.join("commands.log")).unwrap();
    assert!(log.contains("Denied ghp_"));
    assert!(!log.contains("ghp_resolve_token"));

    fs::remove_file(root.join("deny")).unwrap();
    click(cx, &review, "comment-resolve-visible");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-resolve-failed").is_none());
    assert!(cx.debug_bounds("comment-thread-3").is_none());
    assert!(cx.debug_bounds("comments-resolved-hidden").is_some());
    assert!(cx.debug_bounds("comment-resolved-3").is_some());
    assert!(cx.debug_bounds("comment-resolve-visible").is_none());
    assert!(cx.debug_bounds("comment-expand-visible").is_some());
    assert!(cx.update(|_, cx| {
        review
            .read(cx)
            .comment_progress_label()
            .unwrap()
            .starts_with("2/4")
    }));

    click(cx, &review, "comment-expand-visible");
    assert!(cx.debug_bounds("comment-resolve-visible").is_some());
    click(cx, &review, "comment-collapse-visible");
    assert!(cx.debug_bounds("comment-expand-visible").is_some());
    assert!(cx.debug_bounds("comment-collapse-visible").is_none());
    assert!(cx.debug_bounds("comment-resolve-visible").is_none());
    click(cx, &review, "comment-expand-visible");
    fs::write(root.join("deny"), "").unwrap();
    click(cx, &review, "comment-resolve-visible");
    assert!(cx.debug_bounds("comment-resolve-failed").is_some());
    assert_eq!(
        cx.update(|_, cx| review.read(cx).comments.resolve_failed),
        Some("comments.unresolve_failed")
    );
    assert!(cx.debug_bounds("comment-resolved-3").is_some());
    fs::remove_file(root.join("deny")).unwrap();
    click(cx, &review, "comment-resolve-visible");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-thread-3").is_some());
    assert!(cx.debug_bounds("comment-resolved-3").is_none());
    assert!(cx.update(|_, cx| {
        review
            .read(cx)
            .comment_progress_label()
            .unwrap()
            .starts_with("1/4")
    }));
    // The write reached GitHub, but gh exited without the new resolution state.
    fs::write(root.join("lose_reply"), "").unwrap();
    click(cx, &review, "comment-resolve-visible");
    assert!(cx.debug_bounds("comment-resolve-failed").is_some());
    assert!(cx.debug_bounds("comment-resolved-3").is_some());
    assert!(cx.debug_bounds("comment-expand-visible").is_some());
    assert!(cx.update(|_, cx| review.read(cx).threads()[3].resolved));
    assert_eq!(
        fs::read_to_string(root.join("mutations")).unwrap(),
        "resolveReviewThread\nresolveReviewThread\nunresolveReviewThread\nunresolveReviewThread\nresolveReviewThread\n"
    );
}

#[test]
fn snippet_aligns_the_last_new_line_before_trailing_deletions() {
    use hunk_review_core::comments::{Comment, CommentAnchor, Side};
    let thread = Thread {
        id: "left".into(),
        path: "file.txt".into(),
        anchor: Some(CommentAnchor {
            path: "file.txt".into(),
            start: None,
            side: Side::Left,
            end: 11,
        }),
        commit: None,
        resolved: false,
        can_resolve: false,
        can_unresolve: false,
        can_reply: false,
        comments: vec![Comment {
            database_id: None,
            author: None,
            body: String::new(),
            created_at: String::new(),
            original_commit: None,
            diff_hunk: "@@ -10,2 +10 @@\n same\n-removed".into(),
            reply_to: None,
            ..Default::default()
        }],
        ..Default::default()
    };
    let text = Text::new(format!("{}same\nnext\n", "other\n".repeat(9)).into_bytes());
    let fallback = comments::fallback_rows(&thread, &text);
    assert_eq!(fallback.right_line, 10);
    assert_eq!(fallback.rows.len(), 2);
    assert_eq!(fallback.reference_index(), Some(0));
    assert_eq!(snippet_offsets(&fallback), (9, 0));
}

#[gpui::test]
fn historical_columns_reuse_anchor_placement_and_cached_matches(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let log = fixture.temp.0.join("commands.log");
    fs::write(&log, "").unwrap();

    let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: fixture.commented.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comparison.fixture.pinned = Some((fixture.commented.clone(), Some(previous)));
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
        });
    });
    draw(cx);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(
            review.comment_comparison(),
            Some((0, fixture.commented.as_str()))
        );
        assert!(review.comments.historical_matches[&0][&fixture.commented][0]);
        assert!(review.comments.placed.as_ref().unwrap().placement.threads[0].buried);
    });
    let commands = fs::read_to_string(&log).unwrap();
    let commands: Vec<_> = commands
        .lines()
        .map(|line| line.split_once(' ').unwrap().1)
        .collect();
    assert_eq!(commands, ["git cat-file 0"]);

    cx.update(|_, cx| {
        review.update(cx, |review, cx| review.cycle_compare_from(cx));
    });
    draw(cx);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.compare_from, CompareFrom::Main);
            review.cycle_compare_from(cx);
            review.cycle_compare_from(cx);
        });
    });
    draw(cx);
    wait_for_review(cx, &review);
    assert_eq!(fs::read_to_string(log).unwrap().lines().count(), 1);
}

#[gpui::test]
fn section_reveals_the_block_for_an_anchor_taller_than_the_viewport(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    cx.simulate_resize(size(px(900.0), px(650.0)));
    wait_for_review(cx, &review);

    for (end, refreshing) in [(12, false), (60, true)] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let mut thread = review.threads()[0].clone();
                let anchor = thread.anchor.as_mut().unwrap();
                anchor.start = Some((Side::Right, 10));
                anchor.end = end;
                let mut section = if refreshing {
                    let mut latest = review.comments.threads.as_deref().unwrap().clone();
                    latest.threads[0] = thread;
                    review.refresh_comment_view(&latest, cx);
                    review.comments.section.take().unwrap()
                } else {
                    Section {
                        thread,
                        now: fixture.head.clone(),
                        content: None,
                        _task: Task::ready(()),
                    }
                };
                let old = Text::new("context\n".repeat(120).into_bytes());
                let new = Text::new(format!("changed\n{}", "context\n".repeat(119)).into_bytes());
                let diff = file_diff(&Layout::whole(b"file.txt", &old, &new), &old, &new);
                section.show(
                    LoadedView::Diff {
                        version: fixture.commented.clone(),
                        diff,
                        pr_diff: None,
                    },
                    History {
                        status: SinceStatus::Untouched,
                        target_path: b"file.txt".to_vec(),
                        commits: Vec::new(),
                        fallback: None,
                    },
                    review.new_diff_blocks(DiffMode::Split, false),
                    cx,
                );
                review.comments.section = Some(section);
                cx.notify();
            })
        });
        draw(cx);
        assert!(cx.debug_bounds("comment-inline-buried").is_some());
        cx.update(|_, cx| {
            let section = review.read(cx).comments.section.as_ref().unwrap();
            let SectionView::Diff(view) = &section.content.as_ref().unwrap().view else {
                unreachable!()
            };
            let line = if end == 12 { 10 } else { end };
            let row = view.diff(cx).row_of_old(line).unwrap();
            assert_eq!(top_row(view.scroll(cx)), view.drawn_row(row, cx).unwrap());
        });
    }
}

#[gpui::test]
fn base_and_historical_comments_use_the_visible_side_of_the_splice(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    crate::diff_mode::save(
        &fixture.session.dirs.state.join("diff-mode"),
        crate::diff_mode::DiffMode::Split,
    )
    .unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = review.comments.threads.as_ref().unwrap().as_ref().clone();
            for line in [2, 3] {
                let mut thread = threads.threads[0].clone();
                thread.id = format!("left-{line}");
                let anchor = thread.anchor.as_mut().unwrap();
                anchor.start = None;
                anchor.side = comments::Side::Left;
                anchor.end = line;
                threads.threads.push(thread);
            }
            threads.threads[0].anchor.as_mut().unwrap().start = None;
            review.comments.threads = Some(Arc::new(threads));
            review.invalidate_comment_placement();
            review.sync_comment_placement(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(matches!(
            review.target(4, cx).unwrap().side,
            super::super::ColumnSide::Old
        ));
        assert!(matches!(
            review.target(5, cx).unwrap().side,
            super::super::ColumnSide::Old
        ));
    });
    let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: fixture.commented.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comparison.fixture.pinned = Some((fixture.commented.clone(), Some(previous)));
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
        })
    });
    draw(cx);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(matches!(
            review.target(0, cx).unwrap().side,
            super::super::ColumnSide::Historical
        ));
        let left = review.target(4, cx).unwrap();
        assert!(matches!(left.side, super::super::ColumnSide::Old));
        assert!(!review.comment_targets(cx).threads[4].buried);
        let outside = review.target(5, cx).unwrap();
        assert!(matches!(outside.side, super::super::ColumnSide::Old));
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        assert_eq!(
            review.anchor_row(view, left, 2, cx),
            Some(view.diff(cx).hunks[0].rows.start)
        );
        let row = review.anchor_row(view, outside, 3, cx).unwrap();
        assert_eq!(view.diff(cx).rows[row].old, Some(3));
    });
    with_layout(cx, |window, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(4, cx);
            review.finish_comment_reveal(cx);
            assert!(
                review
                    .comments
                    .reveal
                    .as_ref()
                    .is_some_and(|reveal| !reveal.pending)
            );
            assert!(!review.in_comment_section());
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            let blocks = review.file_comment_blocks(0, view, window, cx);
            assert!(blocks.iter().any(|block| {
                block.side == BlockSide::Left
                    && Some(block.after) == review.comment_historical_row(0, 2)
            }));
            assert!(review.revealed_thread(cx).is_none());
            assert_eq!(
                view.scroll(cx)
                    .0
                    .borrow()
                    .deferred_scroll_to_item
                    .unwrap()
                    .item_index,
                view.drawn_row(view.diff(cx).hunks[0].rows.start, cx)
                    .unwrap()
            );
            review.reveal_hunk(0, 0, cx);
            review.open_buried(cx);
            assert_eq!(
                review.comments.section.as_ref().unwrap().thread.id,
                "unavailable"
            );
        })
    });
    wait_for_review(cx, &review);
}

#[gpui::test]
fn placement_retry_rebuilds_historical_matches(cx: &mut TestAppContext) {
    use crate::review::comments::ColumnSide;

    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
        })
    });
    wait_for_review(cx, &review);
    let old_generation = cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.target(0, cx).unwrap().side, ColumnSide::Historical);
            review.refresh_comment_placement();
            // Model the failed placement and the match cached from its retained anchors.
            review.comments.placement_failed = Some(review.comments.retry_epoch);
            let threads = review.threads().len();
            review
                .comments
                .historical_matches
                .entry(0)
                .or_default()
                .insert(fixture.commented.clone(), vec![false; threads]);
            assert!(review.target(0, cx).is_none());
            review.retry_comment_placement();
            review.sync_comment_placement(cx);
            review.comments.placement_generation
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(!review.comment_placement_failed());
        assert!(review.comments.placement_generation > old_generation);
        assert!(review.comments.historical_matches[&0][&fixture.commented][0]);
        assert_eq!(review.target(0, cx).unwrap().side, ColumnSide::Historical);
    });
}

#[gpui::test]
fn historical_reveal_survives_diff_and_placement_rebuilds(cx: &mut TestAppContext) {
    use super::super::ColumnSide;
    use crate::diff_mode::DiffMode;

    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);

    let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: fixture.commented.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comparison.fixture.pinned = Some((fixture.commented.clone(), Some(previous)));
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.target(0, cx).unwrap().side, ColumnSide::Historical);
            review.open_thread(0, cx);
            review.finish_comment_reveal(cx);
            assert!(!review.comments.reveal.as_ref().unwrap().pending);

            review.set_mode(DiffMode::Split, cx);
            review.sync_comparison(cx);
            assert!(!review.comparison_is_loading());
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert!(matches!(ready.files.get(&0), Some(FileState::Loading)));
            review.finish_comment_reveal(cx);
            assert_eq!(review.comments.reveal.as_ref().unwrap().thread.id, "buried");
            assert!(!review.in_comment_section());
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.target(0, cx).unwrap().side, ColumnSide::Historical);
            review.comparison.fixture.pinned = None;
            // Return to Pinned in one update so the comparison has to load from git.
            for _ in 0..3 {
                review.cycle_compare_from(cx);
            }
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert!(matches!(ready.files.get(&0), Some(FileState::Shown { .. })));
            assert!(review.comparison_is_loading());
            assert!(review.comment_comparison().is_none());
            review.finish_comment_reveal(cx);
            assert_eq!(review.comments.reveal.as_ref().unwrap().thread.id, "buried");
            assert!(!review.in_comment_section());
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(review.target(0, cx).unwrap().side, ColumnSide::Historical);
        let reveal = review.comments.reveal.as_ref().unwrap();
        assert_eq!(reveal.thread.id, "buried");
        assert!(!reveal.pending);
        assert!(!review.in_comment_section());
    });
    assert!(cx.debug_bounds("comment-inline-buried").is_some());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(!review.historical_reveal_is_loading(0));
            review.invalidate_comment_placement();
            assert!(review.comments.placed.is_none());
            assert!(review.comment_comparison().is_some());
            assert!(review.historical_reveal_is_loading(0));
            review.finish_comment_reveal(cx);
            assert!(!review.in_comment_section());
            let reveal = review.comments.reveal.as_ref().unwrap();
            assert_eq!(reveal.thread.id, "buried");
            assert!(!reveal.pending);
            assert!(review.revealed_thread(cx).is_none());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-buried").is_some());
    assert!(cx.debug_bounds("since-comment").is_none());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(0, cx);
            review.comments.historical_matches.clear();
            review.invalidate_comment_targets();
            review.sync_comment_placement(cx);
            review.finish_comment_reveal(cx);
            assert!(review.comments.reveal.as_ref().unwrap().pending);
            assert!(!review.in_comment_section());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-buried").is_some());
    assert!(cx.debug_bounds("since-comment").is_none());
}

#[gpui::test]
fn navigating_to_another_hunk_clears_the_historical_reveal(cx: &mut TestAppContext) {
    let fixture = Fixture::build(false, false, true);
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.reveal_hunk(0, 0, cx);
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
        })
    });
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-0");
    cx.update(|_, cx| {
        let review = review.read(cx);
        let reveal = review.comments.reveal.as_ref().unwrap();
        assert_eq!(reveal.comparison_hunk, Some(0));
        assert!(!reveal.pending);
    });
    cx.simulate_keystrokes("j");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(review.selected_comparison_hunk(cx), Some(1));
        assert!(review.comments.reveal.is_none());
        assert!(!review.in_comment_section());
    });
}

#[gpui::test]
fn disappearing_historical_column_opens_the_comment_section(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);

    let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: fixture.commented.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    for (finish_before_switch, unavailable) in [(false, false), (true, false), (true, true)] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.back_from_comment(cx);
                if review.compare_from == CompareFrom::Main {
                    review.cycle_compare_from(cx);
                }
                review.comparison.fixture.pinned =
                    Some((fixture.commented.clone(), Some(previous.clone())));
                if review.pinned.is_none() {
                    review.pin_version(&fixture.commented, cx);
                }
                review.cycle_compare_from(cx);
            })
        });
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                assert_eq!(
                    review.target(0, cx).unwrap().side,
                    super::super::ColumnSide::Historical
                );
                review.open_thread(0, cx);
                if finish_before_switch {
                    review.finish_comment_reveal(cx);
                    assert!(!review.comments.reveal.as_ref().unwrap().pending);
                    assert!(review.revealed_thread(cx).is_none());
                }
                review.cycle_compare_from(cx);
                if unavailable {
                    review.comparison.fixture.pinned = Some((fixture.commented.clone(), None));
                    review.cycle_compare_from(cx);
                    review.cycle_compare_from(cx);
                    assert!(!review.comparison_is_loading());
                    assert!(review.comment_comparison().is_none());
                }
                review.finish_comment_reveal(cx);
                assert!(review.comments.reveal.is_none());
                assert_eq!(
                    review.comments.section.as_ref().unwrap().thread.id,
                    "buried"
                );
            })
        });
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("since-comment").is_some());
    }
}

#[gpui::test]
fn losing_a_pin_preserves_an_open_reply_when_its_inline_block_disappears(cx: &mut TestAppContext) {
    for body in ["", "Keep this reply"] {
        let fixture = Fixture::new();
        let (review, cx) = writing_window(cx, &fixture);
        wait_for_review(cx, &review);
        let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
        let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
        let previous = Arc::new(PreviousDiff {
            head: fixture.commented.clone(),
            layout: Layout::whole(b"file.txt", &old, &new),
            old,
            new,
        });
        cx.update(|_, cx| {
            review.update(cx, |this, cx| {
                let threads = Arc::make_mut(this.comments.threads.as_mut().unwrap());
                threads.threads[0].can_reply = true;
                threads.threads[0].comments[0].database_id = Some(42);
                this.comparison.fixture.pinned = Some((fixture.commented.clone(), Some(previous)));
                this.pin_version(&fixture.commented, cx);
                this.cycle_compare_from(cx);
            });
        });
        wait_for_review(cx, &review);
        cx.update(|_, cx| review.update(cx, |this, cx| this.start_reply("buried", cx)));
        draw(cx);
        if !body.is_empty() {
            cx.simulate_input(body);
            cx.update(|_, cx| review.update(cx, |this, cx| this.cycle_compare_from(cx)));
            draw(cx);
            assert!(cx.debug_bounds("discard-panel").is_some());
            cx.simulate_keystrokes("escape");
        }
        let has_inline_composer = |this: &Review| {
            this.shown()
                .unwrap()
                .blocks()
                .borrow()
                .slots
                .iter()
                .any(|slot| slot.id == "comment-composer".into())
        };
        let input = cx.update(|_, cx| {
            review.update(cx, |this, cx| {
                assert!(has_inline_composer(this));
                let input = this
                    .comments
                    .writing
                    .compose
                    .as_ref()
                    .unwrap()
                    .input
                    .clone();
                this.comparison.fixture.entries = Some(Vec::new());
                this.build_timeline(cx);
                assert!(this.pinned.is_none());
                assert_eq!(this.compare_from, CompareFrom::Last);
                assert!(this.comment_comparison().is_none());
                input
            })
        });
        draw(cx);
        assert!(cx.debug_bounds("discard-panel").is_none());
        assert!(cx.debug_bounds("comment-composer").is_some());
        cx.update(|_, cx| {
            let this = review.read(cx);
            assert!(!has_inline_composer(this));
            let compose = this.comments.writing.compose.as_ref().unwrap();
            assert_eq!(compose.input, input);
            assert_eq!(compose.input.read(cx).text(), body);
        });
        if !body.is_empty() {
            submit_textarea(cx);
            cx.update(|_, cx| {
                assert!(matches!(
                    review.read(cx).drafts().next(),
                    Some(hunk_review_core::drafts::Draft::Reply { reply_to: 42, body: saved, .. })
                        if saved == body
                ));
            });
        }
    }
}

#[gpui::test]
fn a_left_thread_keeps_its_inline_block_when_comparison_replaces_the_end_row(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    let json = fs::read_to_string(&page).unwrap();
    fs::write(&page, json.replace(r#""RIGHT""#, r#""LEFT""#)).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);

    let base = &fixture.opened.merge_base;
    let old = Text::new(b"context\nbefore\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: base.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comparison.fixture.pinned = Some((base.clone(), Some(previous)));
            review.pin_version(base, cx);
            review.cycle_compare_from(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.historical_matches[&0][base][0]);
        assert!(review.comment_historical_row(0, 2).is_some());
        let location = &review.comment_targets(cx).threads[0];
        assert!(!location.buried);
        let destination = location.destination.unwrap();
        assert_eq!(destination.target.side, super::super::ColumnSide::Old);
        assert_eq!(destination.row, Some(0));
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        let FileState::Shown { view, .. } = &ready.files[&0] else {
            unreachable!()
        };
        assert!(view.diff(cx).row_of_old(2).is_none());
        assert_eq!(destination.after, Some(view.diff(cx).hunks[0].rows.start));
    });
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
    assert!(cx.debug_bounds("comment-inline-buried").is_some());
}

#[gpui::test]
fn failed_reload_and_failed_comment_refresh_keep_the_open_section_and_threads(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    fs::remove_file(fixture.temp.0.join("comments.json")).unwrap();

    let log = fixture.temp.0.join("commands.log");
    fs::write(&log, "").unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.reload(cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    assert!(cx.debug_bounds("comment-threads").is_some());
    assert!(cx.debug_bounds("comments-unavailable").is_none());
    assert!(!fs::read_to_string(&log).unwrap().contains("gh api graphql"));
    cx.update(|_, cx| assert!(review.read(cx).reload_error.is_some()));

    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_some());
    assert!(cx.debug_bounds("comment-threads").is_some());
    assert!(cx.debug_bounds("comments-unavailable").is_some());
}

#[gpui::test]
fn same_version_reload_retries_comments_and_reconciles_the_open_comment(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    let initial = fs::read_to_string(&page).unwrap();
    fs::remove_file(&page).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    fs::write(&page, &initial).unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| fixture.apply_successful_reload(review, cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_none());
    assert!(cx.debug_bounds("comment-threads").is_some());

    click(cx, &review, "timeline-comment-3");
    fs::write(&page, initial.replace("First line", "Edited line")).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(
                review.comments.reveal.as_ref().unwrap().thread.id,
                "visible"
            );
            fixture.apply_successful_reload(review, cx);
            assert_eq!(
                review.comments.reveal.as_ref().unwrap().thread.id,
                "visible"
            );
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let reveal = review.read(cx).comments.reveal.as_ref().unwrap();
        assert!(reveal.thread.comments[0].body.starts_with("Edited line"));
    });

    fs::write(&page, initial.replace("First line", "Latest line")).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(0, cx);
            assert!(review.comments.section.as_ref().unwrap().content.is_none());
            let previous = review.generation;
            fixture.apply_successful_reload(review, cx);
            assert_ne!(review.generation, previous);
            assert!(
                review.comments.section.as_ref().unwrap().thread.comments[0]
                    .body
                    .starts_with("Edited line")
            );
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        assert!(section.content.is_some());
        assert!(section.thread.comments[0].body.starts_with("Latest line"));
    });

    fs::write(&page, r#"{"data":{"viewer":{"login":"viewer"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            fixture.apply_successful_reload(review, cx);
            assert!(review.in_comment_section());
            assert!(review.comments.placed.is_some());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.threads().is_empty());
        assert!(review.comments.placed.is_some());
        assert!(review.comment_progress().is_none());
        assert_eq!(
            review.note.as_ref().unwrap().label.as_ref(),
            t("comments.thread_removed")
        );
    });
}

#[gpui::test]
fn changing_only_the_base_ref_invalidates_left_comment_placement_and_section(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    let json = fs::read_to_string(&page).unwrap();
    fs::write(&page, json.replace(r#""RIGHT""#, r#""LEFT""#)).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let new_base = cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let kept = review.threads()[1].clone();
            let new_base = kept.commit.clone().unwrap();
            assert_eq!(kept.anchor.as_ref().unwrap().side, Side::Left);
            review.open_comment_section(kept, cx);
            new_base
        })
    });
    wait_for_review(cx, &review);

    let mut opened = (*fixture.opened).clone();
    assert_ne!(opened.info.base_ref_oid, new_base);
    opened.info.base_ref_oid = new_base.clone();
    assert_eq!(opened.shown_head(), fixture.opened.shown_head());
    assert_eq!(opened.merge_base, fixture.opened.merge_base);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let section = review.comments.section.as_ref().unwrap();
            assert_eq!(
                section.content.as_ref().unwrap().version.as_deref(),
                Some(fixture.opened.info.base_ref_oid.as_str())
            );
            assert!(review.comments.placed.is_some());
            let opened = Arc::new(opened);
            review.cleanup_started = true;
            review.apply_loaded_review(opened.clone(), opened, None, cx);
            assert!(!review.in_comment_section());
            assert!(review.comments.placed.is_none());
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.comments.placed.is_some());
            review.open_comment_section(review.threads()[1].clone(), cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        assert_eq!(
            section.content.as_ref().unwrap().version.as_deref(),
            Some(new_base.as_str())
        );
    });
}

#[gpui::test]
fn buried_order_uses_path_and_line_instead_of_github_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = review.comments.threads.as_ref().unwrap().as_ref().clone();
            threads.threads.swap(0, 2);
            let later = threads.threads[0].anchor.as_mut().unwrap();
            later.start = None;
            later.end = 4;
            review.comments.threads = Some(Arc::new(threads));
            review.invalidate_comment_placement();
            review.sync_comment_placement(cx);
            review.reveal_hunk(0, 0, cx);
        })
    });
    wait_for_review(cx, &review);
    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        assert_eq!(
            review.read(cx).comments.section.as_ref().unwrap().thread.id,
            "buried"
        )
    });
}

#[test]
fn fallback_snippet_numbers_use_one_side_even_when_the_patch_contains_both() {
    use hunk_review_core::hunk::LineKind;

    for (kind, old, new) in [
        (LineKind::Context, Some(10), Some(12)),
        (LineKind::Del, Some(11), None),
        (LineKind::Add, None, Some(13)),
    ] {
        let row = FallbackRow {
            kind,
            old,
            new,
            text: String::new(),
        };
        assert_eq!(snippet_number(&row, Side::Left), old);
        assert_eq!(snippet_number(&row, Side::Right), new);
    }
}

#[gpui::test]
fn a_pending_reveal_recovers_from_placement_failure(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let git_dir = &fixture.opened.repo.git_dir;
    let moved = git_dir.with_extension("moved");
    fs::rename(git_dir, &moved).unwrap();
    for keep_placement in [true, false] {
        let revision = cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let State::Ready(ready) = &review.state else {
                    unreachable!()
                };
                let FileState::Shown { view, .. } = &ready.files[&0] else {
                    unreachable!()
                };
                let revision = view.blocks().borrow().revision;
                review.open_thread(3, cx);
                assert!(review.comments.reveal.as_ref().unwrap().pending);
                if keep_placement {
                    review.refresh_comment_placement();
                } else {
                    review.invalidate_comment_placement();
                }
                review.sync_comment_placement(cx);
                revision
            })
        });
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            let review = review.read(cx);
            assert!(review.comment_placement_failed());
            assert!(!review.comment_placement_is_loading());
            assert_eq!(review.in_comment_section(), !keep_placement);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            let FileState::Shown { view, .. } = &ready.files[&0] else {
                unreachable!()
            };
            if keep_placement {
                assert!(!review.comments.reveal.as_ref().unwrap().pending);
                assert_ne!(view.blocks().borrow().revision, revision);
            } else {
                assert!(review.comments.reveal.is_none());
                assert_eq!(view.blocks().borrow().revision, revision);
            }
        });
        assert!(cx.debug_bounds("comments-unavailable").is_some());
        assert_eq!(
            cx.debug_bounds("comment-inline-visible").is_some(),
            keep_placement
        );
    }
    fs::rename(moved, git_dir).unwrap();
}

#[gpui::test]
fn failed_placement_waits_for_a_new_attempt_and_failed_columns_are_not_cached(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let git_dir = &fixture.opened.repo.git_dir;
    let moved = git_dir.with_extension("moved");
    let log = fixture.temp.0.join("commands.log");
    fs::rename(git_dir, &moved).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.invalidate_comment_placement();
            review.sync_comment_placement(cx);
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    let commands = fs::read_to_string(&log).unwrap();
    assert!(commands.contains(t("comments.place_failed").split('{').next().unwrap()));
    assert!(cx.debug_bounds("comment-threads").is_some());
    assert!(cx.debug_bounds("comments-resolved-hidden").is_some());
    assert!(cx.debug_bounds("comment-buried-0").is_none());
    cx.update(|_, cx| assert!(review.read(cx).comment_progress().is_some()));
    draw(cx);
    wait_for_review(cx, &review);
    assert_eq!(fs::read_to_string(&log).unwrap(), commands);

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            let reveal = review.comments.reveal.as_ref().unwrap();
            assert!(reveal.pending && reveal.target.is_none());
            assert!(review.comments_warning(cx).is_none());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    assert!(cx.update(|_, cx| review.read(cx).comments.reveal.is_none()));

    let old = Text::new(b"context\nanchor\nkeep\ntrailing\n".to_vec());
    let new = Text::new(b"context\nafter\nkeep\ntrailing\n".to_vec());
    let previous = Arc::new(PreviousDiff {
        head: fixture.commented.clone(),
        layout: Layout::whole(b"file.txt", &old, &new),
        old,
        new,
    });
    fs::rename(&moved, git_dir).unwrap();
    let placement_attempt = cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.comparison.fixture.pinned = Some((fixture.commented.clone(), Some(previous)));
            review.pin_version(&fixture.commented, cx);
            review.cycle_compare_from(cx);
            review.comments.retry_epoch
        })
    });
    for comparing in [true, false] {
        draw(cx);
        wait_for_review(cx, &review);
        assert!(cx.debug_bounds("comments-unavailable").is_some());
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                assert_eq!(review.comment_comparison().is_some(), comparing);
                assert_eq!(review.comments.retry_epoch, placement_attempt);
                assert_eq!(review.comments.placement_failed, Some(placement_attempt));
                assert!(review.comments.placement_task.is_none());
                assert!(review.comments.placed.is_none());
                if comparing {
                    review.cycle_compare_from(cx);
                } else {
                    review.retry_comment_placement();
                }
            })
        });
    }
    draw(cx);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_none());
    assert!(cx.debug_bounds("comment-threads").is_some());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
    cx.update(|_, cx| review.update(cx, |review, cx| review.open_thread(3, cx)));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-visible").is_some());

    fs::rename(git_dir, &moved).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.cycle_compare_from(cx);
            review.cycle_compare_from(cx);
        })
    });
    draw(cx);
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.historical_failed.is_some());
        assert!(review.comments.historical_matches.is_empty());
    });
    assert!(cx.debug_bounds("comments-unavailable").is_some());
    let commands = fs::read_to_string(&log).unwrap();
    assert!(commands.contains(t("comments.historical_failed").split('{').next().unwrap()));
    draw(cx);
    wait_for_review(cx, &review);
    assert_eq!(fs::read_to_string(&log).unwrap(), commands);

    fs::rename(&moved, git_dir).unwrap();
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.cycle_compare_from(cx);
            review.cycle_compare_from(cx);
            review.cycle_compare_from(cx);
        })
    });
    draw(cx);
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-unavailable").is_none());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.historical_failed.is_none());
        assert!(review.comments.historical_matches[&0][&fixture.commented][0]);
    });
}

#[gpui::test]
fn open_buried_cycles_across_back_navigation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    for (expected, use_pill) in [("buried", true), ("unavailable", false), ("buried", true)] {
        if use_pill {
            click(cx, &review, "comments-buried-pill");
        } else {
            cx.simulate_keystrokes("o");
        }
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            assert_eq!(
                review.read(cx).comments.section.as_ref().unwrap().thread.id,
                expected
            );
        });
        cx.simulate_keystrokes("ctrl--");
        draw(cx);
        assert!(cx.debug_bounds("since-comment").is_none());
    }
}

#[gpui::test]
fn queued_reveal_requires_a_timeline_and_is_cancelled_by_navigation(cx: &mut TestAppContext) {
    use super::super::super::keys::{Command, Direction};

    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let timeline = cx.update(|_, cx| {
        review.update(cx, |review, _| {
            review.invalidate_comment_placement();
            review.timeline.take().unwrap()
        })
    });
    draw(cx);
    click(cx, &review, "comment-thread-0");
    assert!(cx.update(|_, cx| review.read(cx).comments.reveal.is_none()));

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.timeline = Some(timeline);
            for command in [
                Command::Hunk(Direction::Next),
                Command::Hunk(Direction::Previous),
                Command::File(Direction::Next),
                Command::File(Direction::Previous),
                Command::Unviewed,
                Command::Tab(Direction::Next),
            ] {
                review.open_thread(0, cx);
                assert!(review.comments.reveal.as_ref().unwrap().pending);
                review.run_command(command, cx);
                assert!(review.comments.reveal.is_none(), "{command:?}");
            }
            review.open_thread(0, cx);
            review.view_version(&fixture.commented, cx);
            assert!(review.comments.reveal.is_none());
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_none());
    assert!(cx.debug_bounds("comment-thread-panel").is_none());
}

#[gpui::test]
fn queued_reveal_only_uses_placement_from_its_generation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    for superseded in [true, false] {
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.invalidate_comment_placement();
                review.sync_comment_placement(cx);
                review.open_thread(3, cx);
                assert!(review.comments.reveal.as_ref().unwrap().pending);
                if superseded {
                    review.invalidate_comment_placement();
                    review.sync_comment_placement(cx);
                }
            })
        });
        wait_for_review(cx, &review);
        cx.update(|_, cx| {
            let reveal = &review.read(cx).comments.reveal;
            assert_eq!(
                reveal.as_ref().is_some_and(|reveal| !reveal.pending),
                !superseded
            );
        });
    }
}

#[gpui::test]
fn section_keeps_loaded_thread_and_diff_while_waiting_for_a_timeline(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    click(cx, &review, "comments-buried-pill");
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let section = review.comments.section.as_ref().unwrap();
            let SectionView::Diff(DiffView::Split(view, ..)) =
                &section.content.as_ref().unwrap().view
            else {
                unreachable!()
            };
            let old_view = view.clone();
            let old_thread = section.thread.clone();
            let mut threads = review.comments.threads.as_deref().unwrap().clone();
            let updated = &mut threads.threads[0];
            updated.anchor.as_mut().unwrap().end = 3;
            updated.comments[0].body = "edited during reload".into();
            review.timeline = None;
            review.refresh_comment_view(&threads, cx);
            let section = review.comments.section.as_ref().unwrap();
            assert_eq!(section.thread, old_thread);
            let SectionView::Diff(DiffView::Split(view, ..)) =
                &section.content.as_ref().unwrap().view
            else {
                unreachable!()
            };
            assert_eq!(view.entity_id(), old_view.entity_id());
        })
    });
}

#[gpui::test]
fn section_completes_its_original_load_when_timeline_rebuild_fails(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_comment_section(review.threads()[0].clone(), cx);
            assert!(review.comments.section.as_ref().unwrap().content.is_none());
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            Arc::make_mut(&mut ready.opened).info.base_ref_oid = "invalid".into();
            review.build_timeline(cx);
            assert!(review.timeline.is_none());

            let mut threads = review.comments.threads.as_deref().unwrap().clone();
            threads.threads[0].anchor.as_mut().unwrap().end = 3;
            review.refresh_comment_view(&threads, cx);
            review.comments.threads = Some(Arc::new(threads));
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert!(review.timeline_failed);
            assert!(review.timeline.is_none());
            let section = review.comments.section.as_ref().unwrap();
            assert_ne!(section.thread.anchor, review.threads()[0].anchor);
            assert!(matches!(
                section.content.as_ref().unwrap().view,
                SectionView::Diff(_)
            ));
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.opened = fixture.opened.clone();
            review.build_timeline(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let section = review.comments.section.as_ref().unwrap();
        assert!(review.timeline.is_some());
        assert_eq!(section.thread.anchor, review.threads()[0].anchor);
        assert!(section.content.is_some());
    });
}

#[gpui::test]
fn comment_section_shows_both_versions_after_a_rename(cx: &mut TestAppContext) {
    let mut fixture = Fixture::new();
    let root = &fixture.temp.0;
    git(root, &["mv", "file.txt", "moved.txt"]);
    let tree = git(root, &["write-tree"]);
    let renamed = git(
        root,
        &["commit-tree", &tree, "-p", &fixture.head, "-m", "rename"],
    );
    assert_eq!(
        git(
            root,
            &["diff", "--name-status", "-M", &fixture.head, &renamed]
        ),
        "R100\tfile.txt\tmoved.txt"
    );
    let mut opened = fixture
        .opened
        .at_version(&fixture.session, &renamed)
        .unwrap();
    opened.info.head_ref_oid = renamed;
    fixture.opened = Arc::new(opened);
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_comment_section(review.threads()[3].clone(), cx);
        })
    });
    wait_for_review(cx, &review);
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
        assert_eq!(content.history.target_path, b"moved.txt");
        assert_eq!(content.history.status, SinceStatus::Untouched);
        let SectionView::Diff(view) = &content.view else {
            unreachable!()
        };
        let diff = view.diff(cx);
        assert_eq!(diff.rows.len(), 4);
        assert_eq!(diff.row_of_old(2), diff.row_of_new(2));
        assert_eq!(diff.rows[diff.row_of_new(2).unwrap()].text, "after");
    });
    assert!(cx.debug_bounds("comment-now").is_some());
    assert!(cx.debug_bounds("comment-fallback").is_none());
}

#[gpui::test]
fn missing_original_also_shows_the_force_push_explanation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut thread = review.threads()[2].clone();
            thread.commit = Some("f".repeat(40));
            review.open_comment_section(thread, cx);
        })
    });
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-fallback").is_some());
    assert!(cx.debug_bounds("comment-force-pushed").is_some());
}

#[test]
fn binary_and_gitlink_sections_are_not_rendered_as_whole_file_deletions() {
    use hunk_review_core::comments::{GhSink, ReviewSink};

    let fixture = Fixture::new();
    let session = &fixture.session;
    let root = &fixture.temp.0;
    let sink = GhSink {
        runner: &session.runner,
        gh: &session.gh,
    };
    let threads = sink.threads(&fixture.opened.pr).unwrap();
    let thread = &threads.threads[3];
    let at_index = |message| {
        let tree = git(root, &["write-tree"]);
        let oid = git(
            root,
            &["commit-tree", &tree, "-p", &fixture.head, "-m", message],
        );
        fixture.opened.at_version(session, &oid).unwrap()
    };
    let fetch = |opened: &Opened| {
        let timeline = Timeline::build(
            &session.runner,
            &session.git,
            &opened.repo,
            &opened.info.base_ref_oid,
            opened.shown_head(),
            None,
        )
        .unwrap();
        fetch_section(session, opened, &timeline, thread).unwrap().0
    };

    fs::write(root.join("file.txt"), b"\0image").unwrap();
    git(root, &["add", "file.txt"]);
    let binary = at_index("text becomes binary");
    assert!(matches!(fetch(&binary), LoadedView::Binary { .. }));

    let index_entry = format!("160000,{},file.txt", fixture.head);
    git(
        root,
        &["update-index", "--add", "--cacheinfo", &index_entry],
    );
    let gitlink = at_index("text becomes a submodule");
    assert!(matches!(fetch(&gitlink), LoadedView::Binary { .. }));

    git(root, &["update-index", "--force-remove", "file.txt"]);
    let removed = at_index("path deleted");
    let LoadedView::Diff { diff, .. } = fetch(&removed) else {
        panic!("expected a deletion diff")
    };
    assert_eq!(diff.rows.len(), 4);
    assert!(diff.rows.iter().all(|row| row.kind == Kind::Del));
}

#[test]
fn thread_label_uses_one_based_line_for_an_empty_range() {
    let anchor = comments::CommentAnchor {
        path: "file.txt".into(),
        start: None,
        side: Side::Right,
        end: 0,
    };
    assert_eq!(super::super::comment_location_label(Some(&anchor)), "L1");
}

#[test]
fn thread_without_an_anchor_uses_the_file_label() {
    assert_eq!(
        super::super::comment_location_label(None),
        t("comments.file")
    );
}

#[gpui::test]
fn missing_timeline_disables_buried_actions_and_clears_a_pending_reveal(cx: &mut TestAppContext) {
    set_test_locale("en");
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-buried-pill").is_some());
    assert!(cx.debug_bounds("status-open-buried").is_some());
    let (timeline, shown) = cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.open_thread(3, cx);
            assert!(review.comments.reveal.as_ref().unwrap().pending);
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            let shown = ready
                .files
                .insert(0, FileState::Failed("read failed".into()))
                .unwrap();
            review.invalidate_comment_targets();
            let timeline = review.timeline.take().unwrap();
            // Exercise the click guard even if timeline rows are still available to draw.
            review.comparison.fixture.entries = Some(timeline.entries.clone());
            (timeline, shown)
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("comments-buried-pill").is_none());
    assert!(cx.debug_bounds("status-open-buried").is_none());
    assert!(cx.debug_bounds("comment-buried-0").is_some());
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.reveal.is_none());
        assert!(review.comments.placed.is_some());
    });
    for selector in ["timeline-comment-0", "comment-thread-0"] {
        click(cx, &review, selector);
        assert!(cx.debug_bounds("since-comment").is_none());
    }
    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("since-comment").is_none());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.files.insert(0, shown);
            review.invalidate_comment_targets();
            review.timeline = Some(timeline);
            review.comparison.fixture.entries = None;
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("comments-buried-pill").is_some());
    assert!(cx.debug_bounds("status-open-buried").is_some());
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("since-comment").is_some());
}

#[gpui::test]
fn visible_thread_can_be_opened_from_threads_without_a_timeline(cx: &mut TestAppContext) {
    let fixture = Fixture::with_file_comment(true);
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.timeline = None;
            cx.notify();
        })
    });
    draw(cx);
    click(cx, &review, "comment-thread-0");
    assert!(cx.debug_bounds("comment-thread-panel").is_some());
    assert!(cx.debug_bounds("since-comment").is_none());
    cx.update(|_, cx| {
        let reveal = review.read(cx).comments.reveal.as_ref().unwrap();
        assert!(!reveal.pending);
        assert_eq!(reveal.thread.id, "file");
    });
}

#[gpui::test]
fn navigation_preserves_reveal_until_the_file_changes(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    cx.simulate_keystrokes("j");
    draw(cx);
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    cx.simulate_keystrokes("v");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-visible").is_some());
    cx.simulate_keystrokes("]");
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comment-inline-visible").is_none());
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), Some(TabId::Pr(1)));
    });
}

#[gpui::test]
fn explicitly_selecting_the_current_file_hunk_or_version_closes_the_section(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);

    click(cx, &review, "comments-buried-pill");
    assert!(cx.debug_bounds("since-comment").is_some());
    cx.update(|_, cx| review.update(cx, |review, cx| review.select_tab(TabId::Pr(0), cx)));
    draw(cx);
    assert!(cx.debug_bounds("since-comment").is_none());

    click(cx, &review, "comments-buried-pill");
    assert!(cx.debug_bounds("since-comment").is_some());
    click(cx, &review, "catchup-hunk-0-0");
    assert!(cx.debug_bounds("since-comment").is_none());

    click(cx, &review, "comments-buried-pill");
    assert!(cx.debug_bounds("since-comment").is_some());
    click(cx, &review, "timeline-version-2");
    cx.update(|_, cx| {
        let State::Ready(ready) = &review.read(cx).state else {
            unreachable!()
        };
        assert_eq!(ready.opened.shown_head(), fixture.head);
    });
    assert!(cx.debug_bounds("since-comment").is_none());
}

#[gpui::test]
fn selecting_the_current_outside_tab_closes_the_section(cx: &mut TestAppContext) {
    use hunk_review_core::lsp::Target;
    use lievre_gpui::core::code::Position;

    use crate::lsp_worker::{Definition, DefinitionOutcome, Request, Worker};

    let fixture = Fixture::new();
    let path = std::path::PathBuf::from("outside.txt");
    fs::write(fixture.opened.worktree.join(&path), "outside the PR\n").unwrap();
    let (worker, requests) = Worker::fake_requests();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.worker = Some(worker);
            review.set_cursor(TabId::Pr(0), Some(Position::new(0, 0)), cx);
            review.definition_at_caret(cx);
        })
    });
    let Request::Definition {
        request_id, reply, ..
    } = requests.try_recv().unwrap()
    else {
        panic!("expected a definition request");
    };
    assert!(
        reply
            .try_send(Definition {
                request_id,
                outcome: DefinitionOutcome::Complete(Ok(vec![Target::InRepo {
                    path: path.clone(),
                    line: 0,
                    character: 0,
                }])),
            })
            .is_ok()
    );
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-0");
    assert!(cx.debug_bounds("since-comment").is_some());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let outside = TabId::Outside(path);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert_eq!(ready.active_tab().as_ref(), Some(&outside));
            review.select_tab(outside, cx);
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("since-comment").is_none());
}

#[gpui::test]
fn selecting_a_placed_thread_supersedes_deferred_hunk_navigation(cx: &mut TestAppContext) {
    use super::super::super::keys::{Command, Direction};

    let fixture = Fixture::with_second_file();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.scanning = true;
            review.reveal_hunk(0, 0, cx);
            let next = Command::Hunk(Direction::Next);
            review.run_command(next, cx);
            assert_eq!(review.deferred_navigation, Some(next));

            assert_eq!(review.target(3, cx).unwrap().file, 0);
            review.open_thread(3, cx);
            assert!(review.deferred_navigation.is_none());
            let State::Ready(ready) = &mut review.state else {
                unreachable!()
            };
            ready.scanning = false;
            review.resume_navigation(cx);
            review.finish_comment_reveal(cx);
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert_eq!(ready.active_tab(), Some(TabId::Pr(0)));
            assert!(!review.comments.reveal.as_ref().unwrap().pending);
        });
    });
}

#[gpui::test]
fn matching_blob_is_not_buried_when_file_line_counts_are_unavailable(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.target(3, cx).unwrap().file, 0);
            let placed = review.comments.placed.as_mut().unwrap();
            assert!(placed.file_lines.remove(&0).is_some());
            for file in [
                FileState::Loading,
                FileState::Failed("load failed".into()),
                FileState::Binary,
            ] {
                let State::Ready(ready) = &mut review.state else {
                    unreachable!()
                };
                ready.files.insert(0, file);
                review.invalidate_comment_targets();
                let location = &review.comment_targets(cx).threads[3];
                assert!(!location.buried);
                let resolved = location.destination.unwrap();
                assert_eq!(resolved.target.file, 0);
                assert!(resolved.row.is_none());
            }
        })
    });
}

#[gpui::test]
fn missing_anchor_in_a_loaded_diff_is_buried_without_file_line_counts(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            assert_eq!(review.target(3, cx).unwrap().file, 0);
            assert!(
                review
                    .comments
                    .placed
                    .as_mut()
                    .unwrap()
                    .file_lines
                    .remove(&0)
                    .is_some()
            );
            let threads = Arc::make_mut(review.comments.threads.as_mut().unwrap());
            let anchor = threads.threads[3].anchor.as_mut().unwrap();
            anchor.start = None;
            anchor.end = 40;
            review.invalidate_comment_targets();

            let targets = review.comment_targets(cx);
            assert!(targets.threads[3].buried);
            assert!(targets.threads[3].destination.is_none());
            assert!(targets.buried_by_file[&0].contains(&3));
        })
    });
}

#[gpui::test]
fn unopened_file_anchors_agree_with_the_whole_loaded_diff(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let mut threads = review.comments.threads.as_deref().unwrap().clone();
            for (id, line) in [("context", 4), ("missing-line", 40)] {
                let mut thread = threads.threads[3].clone();
                thread.id = id.into();
                thread.path = "other.txt".into();
                let anchor = thread.anchor.as_mut().unwrap();
                anchor.path = thread.path.clone();
                anchor.start = None;
                anchor.end = line;
                threads.threads.push(thread);
            }
            review.comments.threads = Some(Arc::new(threads));
            review.invalidate_comment_placement();
            review.sync_comment_placement(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let State::Ready(ready) = &review.state else {
                unreachable!()
            };
            assert!(!ready.files.contains_key(&1));
            assert_eq!(review.target(4, cx).unwrap().file, 1);
            assert!(review.target(5, cx).is_none());
            review.open_file(1, cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        assert!(matches!(ready.files.get(&1), Some(FileState::Shown { .. })));
        assert_eq!(review.target(4, cx).unwrap().file, 1);
        assert!(review.target(5, cx).is_none());
    });
}

#[gpui::test]
fn refreshed_reveal_moves_to_the_new_target_and_notices_removal(cx: &mut TestAppContext) {
    let fixture = Fixture::with_second_file();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    click(cx, &review, "timeline-comment-3");
    assert!(cx.debug_bounds("comment-inline-visible").is_some());

    let page = fixture.temp.0.join("comments.json");
    let text = fs::read_to_string(&page).unwrap();
    let index = text.rfind(r#""path":"file.txt""#).unwrap();
    let mut updated = text;
    updated.replace_range(
        index..index + r#""path":"file.txt""#.len(),
        r#""path":"other.txt""#,
    );
    fs::write(&page, updated).unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        let State::Ready(ready) = &review.state else {
            unreachable!()
        };
        assert_eq!(ready.active_tab(), Some(TabId::Pr(1)));
        assert_eq!(
            review.comments.reveal.as_ref().unwrap().thread.path,
            "other.txt"
        );
    });

    fs::write(&page, r#"{"data":{"viewer":{"login":"viewer"},"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#).unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let review = review.read(cx);
        assert!(review.comments.reveal.is_none());
        assert_eq!(
            review.note.as_ref().unwrap().label.as_ref(),
            t("comments.thread_removed")
        );
    });
}

#[gpui::test]
fn changed_timeline_rebuilds_the_open_comment_history(cx: &mut TestAppContext) {
    use hunk_review_core::timeline::TimelineEntry;

    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            review.timeline.as_mut().unwrap().entries.retain(|entry| {
            !matches!(entry, TimelineEntry::Commit(commit) if commit.sha == fixture.head)
        });
            review.open_comment_section(review.threads()[0].clone(), cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let content = review
                .comments
                .section
                .as_ref()
                .unwrap()
                .content
                .as_ref()
                .unwrap();
            assert!(content.history.commits.is_empty());
            review.build_timeline(cx);
        })
    });
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let section = review.read(cx).comments.section.as_ref().unwrap();
        assert_eq!(section.thread.id, "buried");
        let commits = &section.content.as_ref().unwrap().history.commits;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].sha, fixture.head);
    });
}

#[test]
fn kept_versions_follow_their_earliest_root_comment_time() {
    use super::super::extra_version_rows;
    use hunk_review_core::comments::{Comment, PlacedThread, Placement, TimelineRow};

    let (threads, rows): (Vec<_>, Vec<_>) = [
        (TimelineRow::Kept("a".into()), "2026-12-04T00:15:00Z"),
        (TimelineRow::Unavailable, "2026-12-04T00:01:00Z"),
        (TimelineRow::Kept("c".into()), "2026-12-04T00:10:00Z"),
        (TimelineRow::Kept("d".into()), "2026-12-04T00:45:00Z"),
        (TimelineRow::Kept("d".into()), "2026-12-04T01:05:00+01:00"),
    ]
    .into_iter()
    .map(|(row, time)| {
        (
            Thread {
                id: time.into(),
                path: "file.txt".into(),
                anchor: None,
                commit: None,
                resolved: false,
                can_resolve: false,
                can_unresolve: false,
                can_reply: false,
                comments: vec![Comment {
                    database_id: None,
                    author: None,
                    body: String::new(),
                    created_at: time.into(),
                    original_commit: None,
                    diff_hunk: String::new(),
                    reply_to: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            PlacedThread {
                row,
                anchor_version: None,
                columns: Vec::new(),
                buried: true,
            },
        )
    })
    .unzip();
    let placement = Placement {
        threads: rows,
        resolved: 0,
        unresolved: threads.len(),
    };
    assert_eq!(
        extra_version_rows(&threads, &placement),
        [
            TimelineRow::Kept("d".into()),
            TimelineRow::Kept("c".into()),
            TimelineRow::Kept("a".into()),
            TimelineRow::Unavailable
        ],
    );
}

#[test]
fn a_slow_comment_page_does_not_hold_the_attempted_lock() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new();
    let gh = &fixture.session.gh.program;
    fs::write(
        gh,
        r#"#!/bin/sh
set -eu
root="${0%/*}/.."
: > "$root/started"
while [ ! -f "$root/release" ]; do :; done
while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$root/comments.json"
"#,
    )
    .unwrap();
    let root = &fixture.temp.0;
    let opened = fixture.opened.clone();
    let session = fixture.session.clone();
    let reading = std::thread::spawn(move || {
        let sink = comments::GhSink {
            runner: &session.runner,
            gh: &session.gh,
        };
        super::super::fetch_review_comments(&sink, &opened, &session, false)
    });
    let start = Instant::now();
    while !root.join("started").is_file() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = root.join("started").is_file();
    let (send, receive) = mpsc::channel();
    let opened = fixture.opened.clone();
    let attempt = std::thread::spawn(move || {
        opened.with_attempted(|_| ());
        send.send(()).unwrap();
    });
    let available_during_read = receive.recv_timeout(Duration::from_secs(2)).is_ok();
    fs::write(root.join("release"), "").unwrap();
    assert!(reading.join().unwrap().is_ok());
    attempt.join().unwrap();
    assert!(started);
    assert!(available_during_read);
}

#[gpui::test]
fn gone_comment_version_badges_follow_local_objects(cx: &mut TestAppContext) {
    use hunk_review_core::timeline::{Commit, CommitState, TimelineEntry};

    let fixture = Fixture::new();
    let missing = "f".repeat(40);
    fixture
        .opened
        .with_attempted(|attempted| attempted.insert(missing.clone()));
    let page = fixture.temp.0.join("comments.json");
    let text = fs::read_to_string(&page).unwrap().replace(
        r#""originalCommit":null"#,
        &format!(r#""originalCommit":{{"oid":"{missing}"}}"#),
    );
    fs::write(page, text).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let kept = review.threads()[1].commit.clone().unwrap();
            assert_eq!(review.comment_version_available(&kept), Some(true));
            assert_eq!(review.comment_version_available(&missing), Some(false));
            let entry = |sha, available| {
                TimelineEntry::Commit(Commit {
                    sha,
                    subject: String::new(),
                    state: CommitState::Gone,
                    viewed: 1,
                    available,
                    rebased_onto_main: false,
                })
            };
            review.comparison.fixture.entries =
                Some(vec![entry(kept, false), entry(missing.clone(), false)]);
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("timeline-version-kept-0").is_some());
    assert!(cx.debug_bounds("timeline-version-unavailable-1").is_some());

    cx.update(|_, cx| {
        review.update(cx, |review, cx| {
            let TimelineEntry::Commit(commit) =
                &mut review.comparison.fixture.entries.as_mut().unwrap()[1]
            else {
                unreachable!()
            };
            commit.available = true;
            assert_eq!(review.comment_version_available(&missing), Some(false));
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("timeline-version-kept-1").is_some());
    assert!(cx.debug_bounds("timeline-version-unavailable-1").is_none());
}

#[gpui::test]
fn resolved_threads_are_only_openable_from_the_timeline(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    let text = fs::read_to_string(&page)
        .unwrap()
        .replace(r#""isResolved":false"#, r#""isResolved":true"#);
    fs::write(page, text).unwrap();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    assert!(cx.debug_bounds("comments-buried-pill").is_none());
    assert!(cx.debug_bounds("status-open-buried").is_none());
    assert!(cx.debug_bounds("comment-thread-0").is_none());
    cx.simulate_keystrokes("o");
    wait_for_review(cx, &review);
    assert!(!cx.update(|_, cx| review.read(cx).in_comment_section()));
    click(cx, &review, "timeline-comment-0");
    assert!(cx.debug_bounds("since-comment").is_some());
}

#[gpui::test]
fn unchanged_comment_reload_keeps_its_existing_placement(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let anchors = cx.update(|_, cx| {
        review
            .read(cx)
            .comments
            .placed
            .as_ref()
            .unwrap()
            .anchors
            .clone()
    });
    cx.update(|_, cx| review.update(cx, |review, cx| fixture.apply_successful_reload(review, cx)));
    wait_for_review(cx, &review);
    cx.update(|_, cx| {
        let placed = review.read(cx).comments.placed.as_ref().unwrap();
        assert!(Arc::ptr_eq(&anchors, &placed.anchors));
    });
    assert!(cx.debug_bounds("comments-buried-pill").is_some());
}

#[gpui::test]
fn resolution_only_reload_keeps_placement_and_updates_the_counts(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let page = fixture.temp.0.join("comments.json");
    cx.update(|cx| cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), Mode::Paper))));
    let (review, cx) = cx.add_window_view(|_, cx| fixture.review(cx));
    wait_for_review(cx, &review);
    let (generation, anchors) = cx.update(|_, cx| {
        let comments = &review.read(cx).comments;
        (
            comments.placement_generation,
            comments.placed.as_ref().unwrap().anchors.clone(),
        )
    });
    let mut json = fs::read_to_string(&page).unwrap();
    let previous = r#""isResolved":false,"viewerCanResolve":true,"viewerCanUnresolve":true"#;
    let visible = json.rfind(previous).unwrap();
    json.replace_range(
        visible..visible + previous.len(),
        r#""isResolved":true,"viewerCanResolve":false,"viewerCanUnresolve":true"#,
    );
    fs::write(page, json).unwrap();
    cx.update(|_, cx| review.update(cx, |review, cx| review.read_comments(cx)));
    wait_for_review(cx, &review);

    cx.update(|_, cx| {
        let review = review.read(cx);
        assert_eq!(review.comments.placement_generation, generation);
        let placed = review.comments.placed.as_ref().unwrap();
        assert!(Arc::ptr_eq(&anchors, &placed.anchors));
        assert_eq!(
            (placed.placement.resolved, placed.placement.unresolved),
            (2, 2)
        );
        let thread = &review.threads()[3];
        assert!(thread.resolved);
        assert!(!thread.can_resolve);
        assert!(thread.can_unresolve);
    });
    assert!(cx.debug_bounds("comment-resolved-3").is_some());
    assert!(cx.debug_bounds("comments-buried-pill").is_some());
}
