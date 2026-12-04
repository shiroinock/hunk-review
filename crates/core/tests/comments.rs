use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::comments::{
    Comment, CommentAnchor, GhSink, ReviewSink, Side, SinceStatus, Thread, Threads, TimelineRow,
    place, place_with_anchors, read, retain_commits, since,
};
use hunk_review_core::config::Dirs;
use hunk_review_core::hunk::LineKind;
use hunk_review_core::interdiff::Review;
use hunk_review_core::pr::{Gh, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{FetchVia, Git, Repo};
use hunk_review_core::timeline::Timeline;
use serde_json::{Value, json};

fn pr() -> PrRef {
    PrRef {
        host: "example.test".into(),
        owner: "owner".into(),
        repo: "repo".into(),
        number: 24,
    }
}

fn dirs(root: &Path) -> Dirs {
    Dirs {
        config: root.join("config"),
        cache: root.join("cache"),
        state: root.join("state"),
    }
}

fn response(nodes: &[Value], next: Option<&str>) -> Value {
    json!({"data": {
        "viewer": {"login": "viewer"},
        "repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
            "nodes": nodes,
        }}}
    }})
}

fn wire_comment(oid: &str, id: u64, author: Value, reply: Value) -> Value {
    json!({
        "databaseId": id,
        "author": author,
        "body": format!("body {id}"),
        "createdAt": format!("2026-12-04T00:00:{id:02}Z"),
        "originalCommit": {"oid": oid},
        "diffHunk": "@@ -2 +2 @@\n-old\n+anchor",
        "replyTo": reply,
    })
}

fn wire_thread(id: &str, subject: &str, line: Value, nodes: &[Value]) -> Value {
    json!({
        "id": id,
        "path": "file.txt",
        "diffSide": "RIGHT",
        "startDiffSide": "LEFT",
        "originalLine": line,
        "originalStartLine": 1,
        "isResolved": id == "FILE",
        "subjectType": subject,
        "comments": {"pageInfo": {"hasNextPage": id == "LINE"}, "nodes": nodes}
    })
}

#[test]
fn resolves_review_threads_with_literal_graphql_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let executable = root.join("gh");
    fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
test "$#" = 8
test "$1 $2 $3 $4 $5 $7" = "api --hostname example.test graphql -f -f"
test -z "${GH_HOST+x}${GH_REPO+x}"
test "$GH_PROMPT_DISABLED" = 1
case "$6" in
  *'unresolveReviewThread(input: {threadId: $threadId})'*) response=unresolved ;;
  *'resolveReviewThread(input: {threadId: $threadId})'*) response=resolved ;;
  *) exit 2 ;;
esac
case "$8" in
  'threadId=opaque; $(exit 42)') status=0 ;;
  'threadId=denied') response=denied; status=1 ;;
  'threadId=malformed') response=malformed; status=0 ;;
  'threadId=process-failure') printf '%s\n' 'failed ghp_process_token' >&2; exit 3 ;;
  *) exit 4 ;;
esac
while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "${0%/*}/$response"
exit "$status"
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    for (file, reply) in [
        (
            "resolved",
            json!({"data":{"resolveReviewThread":{"thread":{"isResolved":true}}}}),
        ),
        (
            "unresolved",
            json!({"data":{"unresolveReviewThread":{"thread":{"isResolved":false}}}}),
        ),
        (
            "denied",
            json!({"errors":[{"message":"Denied ghp_graphql_token"}]}),
        ),
        (
            "malformed",
            json!({"data":{"resolveReviewThread":{"thread":null}}}),
        ),
    ] {
        fs::write(root.join(file), reply.to_string()).unwrap();
    }
    let path = std::env::join_paths([root]).unwrap();
    let empty = dirs(root).empty();
    fs::create_dir_all(&empty).unwrap();
    let runner = Runner::with(Some(&path), &[], empty, None);
    let gh = Gh::new(&runner, &[]).unwrap();
    let sink = GhSink {
        runner: &runner,
        gh: &gh,
    };
    let id = "opaque; $(exit 42)";
    assert!(sink.resolve(&pr(), id, true).unwrap());
    assert!(!sink.resolve(&pr(), id, false).unwrap());
    for (id, expected, secret) in [
        ("denied", "Denied ghp_", "ghp_graphql_token"),
        ("process-failure", "failed ghp_", "ghp_process_token"),
    ] {
        let error = sink.resolve(&pr(), id, true).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains(secret), "{error}");
    }
    assert!(sink.resolve(&pr(), "malformed", true).is_err());
}

#[test]
fn reads_graphql_pages_and_keeps_root_first() {
    let fixture = Fixture::new();
    let root = fixture._tmp.path();
    let mut first = wire_thread(
        "LINE",
        "LINE",
        json!(2),
        &[
            Value::Null,
            wire_comment(&fixture.base, 6, Value::Null, json!({"databaseId":2})),
            wire_comment(&fixture.head, 2, json!({"login":"author"}), Value::Null),
            wire_comment(
                &fixture.base,
                5,
                json!({"login":"reply"}),
                json!({"databaseId":2}),
            ),
        ],
    );
    first["viewerCanResolve"] = json!(true);
    first["viewerCanUnresolve"] = json!(false);
    let mut second = wire_thread(
        "FILE",
        "FILE",
        json!(4),
        &[wire_comment(&fixture.base, 3, Value::Null, Value::Null)],
    );
    second["viewerCanResolve"] = json!(false);
    second["viewerCanUnresolve"] = json!(true);
    let third = wire_thread("NO-LINE", "LINE", Value::Null, &[]);
    let unknown = wire_thread("UNKNOWN", "NEW_SUBJECT_TYPE", json!(3), &[]);
    let cursor = "opaque==";
    let repeated_error = "Partial GitHub reply ghp_example_token";
    let mut first_page = response(&[first], Some(cursor));
    first_page["errors"] = json!([{"message": repeated_error, "path": ["first"]}]);
    fs::write(root.join("page-one"), first_page.to_string()).unwrap();
    let mut missing = wire_thread("ghp_missing_connection_token", "FILE", Value::Null, &[]);
    missing["comments"] = Value::Null;
    let mut partial = response(&[second, Value::Null, third, missing, unknown], None);
    partial["errors"] = json!([
        {"message": repeated_error, "path": ["second"]},
        {"message": "Another partial error"},
    ]);
    fs::write(root.join("page-two"), partial.to_string()).unwrap();
    let executable = root.join("gh");
    fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
test -z "${GH_REPO+x}${GH_HOST+x}"
test "$1 $2 $3 $4 $5" = "api --hostname example.test graphql -f"
case "$6" in
  *'reviewThreads(first: 50, after: $cursor)'*'viewerCanResolve viewerCanUnresolve'*'comments(first: 100)'*'replyTo { databaseId }'*) ;;
  *) exit 2 ;;
esac
shift 6
test "$1 $3 $5 $6" = "-f -f -F number=24"
case "$2 $4" in
  'owner=owner name=repo'|'owner=2048 name=true'|'owner=true name=2048') ;;
  *) exit 4 ;;
esac
shift 6
case "$#" in
  0) page="${0%/*}/page-one"; status=0 ;;
  2) test "$1 $2" = "-f cursor=opaque=="; page="${0%/*}/page-two"; status=1 ;;
  *) exit 3 ;;
esac
while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$page"
exit "$status"
"#,
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths([root]).unwrap();
    let dirs = dirs(root);
    let log = dirs.log().join("hunk-review.log");
    let runner = Runner::with(Some(&path), &[], dirs.empty(), Some(log.clone()));
    let gh = Gh::new(&runner, &[]).unwrap();
    let sink = GhSink {
        runner: &runner,
        gh: &gh,
    };
    assert_eq!(sink.threads(&pr()).unwrap().threads.len(), 4);
    let first_log = fs::read_to_string(&log).unwrap();
    assert_eq!(
        first_log
            .matches("Partial GitHub reply ghp_\u{2026}")
            .count(),
        1
    );
    assert_eq!(first_log.matches("Another partial error").count(), 1);
    for (owner, repo) in [("2048", "true"), ("true", "2048")] {
        let pr = PrRef {
            owner: owner.into(),
            repo: repo.into(),
            ..pr()
        };
        assert_eq!(sink.threads(&pr).unwrap().threads.len(), 4);
    }
    let review = fixture.review(&fixture.head);
    let threads = read(&sink, &pr(), &review, &mut HashSet::new()).unwrap();
    assert_eq!(threads.viewer, "viewer");
    let line = &threads.threads[0];
    assert!(line.can_resolve);
    assert!(!line.can_unresolve);
    assert_eq!(line.anchor.as_ref().unwrap().start, Some((Side::Left, 1)));
    assert_eq!(line.commit.as_deref(), Some(fixture.head.as_str()));
    assert_eq!(
        line.comments
            .iter()
            .map(|comment| comment.database_id)
            .collect::<Vec<_>>(),
        [Some(2), Some(5), Some(6)]
    );
    assert_eq!(line.comments[2].author, None);
    assert_eq!(line.comments[2].reply_to, Some(2));
    assert!(threads.threads[1].resolved);
    assert!(!threads.threads[1].can_resolve);
    assert!(threads.threads[1].can_unresolve);
    assert_eq!(threads.threads[1].anchor, None);
    assert_eq!(threads.threads[2].anchor, None);
    assert!(!threads.threads[2].can_resolve);
    assert!(!threads.threads[2].can_unresolve);
    assert_eq!(threads.threads[3].id, "UNKNOWN");
    assert_eq!(threads.threads[3].anchor, None);
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("LINE"));
    assert_eq!(log.matches("Partial GitHub reply ghp_\u{2026}").count(), 4);
    assert!(!log.contains("example_token"));
    assert!(log.contains("Skipped a missing comment in thread LINE"));
    assert!(log.contains("Skipped a missing review thread"));
    assert!(log.contains("Skipped thread ghp_\u{2026} because its comments are missing"));
    assert!(!log.contains("missing_connection_token"));
    for commit in [&fixture.base, &fixture.head] {
        assert_eq!(
            fixture
                .repo
                .rev_parse(&fixture.runner, &fixture.git, &comment_ref(commit))
                .as_ref(),
            Some(commit)
        );
    }
}

#[test]
fn line_threads_follow_renames_and_only_count_content_changes() {
    let fixture = Fixture::new();
    let right = thread(&fixture.head, Side::Right);
    let check = |head: &str| {
        since(
            &right,
            &fixture.timeline(head),
            &fixture.review(head),
            &fixture.base,
        )
        .unwrap()
    };
    git(&fixture.source, &["mv", "file.txt", "moved.txt"]);
    git(&fixture.source, &["commit", "-m", "renamed"]);
    let renamed = git(&fixture.source, &["rev-parse", "HEAD"]);
    fixture.publish_head();
    let untouched = check(&renamed);
    assert_eq!(untouched.status, SinceStatus::Untouched);
    assert!(untouched.commits.is_empty());
    assert_eq!(untouched.target_path, b"moved.txt");
    let file = Thread {
        anchor: None,
        ..right.clone()
    };
    let file = since(
        &file,
        &fixture.timeline(&renamed),
        &fixture.review(&renamed),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(file.target_path, b"moved.txt");
    assert_eq!(file.status, SinceStatus::Untouched);
    assert!(file.commits.is_empty());

    git(&fixture.source, &["mv", "moved.txt", "final.txt"]);
    let renamed_and_changed = fixture.advance(
        "final.txt",
        "first\nedited\nthird\nfourth\n",
        "renamed and edited",
    );
    let changed_again =
        fixture.advance("final.txt", "first\nagain\nthird\nfourth\n", "edited again");
    let changed = check(&changed_again);
    assert_eq!(changed.status, SinceStatus::LinesChanged);
    assert_eq!(changed.target_path, b"final.txt");
    assert_eq!(
        changed
            .commits
            .iter()
            .map(|commit| &commit.sha)
            .collect::<Vec<_>>(),
        [&renamed_and_changed, &changed_again],
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    runner: Runner,
    git: Git,
    repo: Repo,
    url: url::Url,
    base: String,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let bare = tmp.path().join("origin.git");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-b", "main"]);
        git(tmp.path(), &["init", "--bare", bare.to_str().unwrap()]);
        let base = Self::commit(&source, "file.txt", "first\nold\nthird\nfourth\n", "base");
        git(&source, &["switch", "-c", "topic"]);
        let head = Self::commit(
            &source,
            "file.txt",
            "first\nanchor\nthird\nfourth\n",
            "comment",
        );
        let url = url::Url::from_file_path(bare).unwrap();
        git(
            &source,
            &["push", url.as_str(), "main", "HEAD:refs/pull/24/head"],
        );
        let dirs = dirs(tmp.path());
        let runner = Runner::new(&dirs).unwrap();
        let git = Git::new(&runner).unwrap();
        let repo = Repo::ensure(&runner, &git, &Repo::path(&dirs, &pr())).unwrap();
        let fixture = Self {
            _tmp: tmp,
            source,
            runner,
            git,
            repo,
            url,
            base,
            head,
        };
        fixture.fetch();
        fixture
    }

    fn commit(source: &Path, path: &str, text: &str, subject: &str) -> String {
        fs::write(source.join(path), text).unwrap();
        git(source, &["add", "--", path]);
        git(source, &["commit", "-m", subject]);
        git(source, &["rev-parse", "HEAD"])
    }

    fn fetch(&self) {
        self.repo
            .fetch(
                &self.runner,
                &self.git,
                self.url.as_str(),
                pr().number,
                "main",
                FetchVia::Anonymous,
            )
            .unwrap();
    }

    fn advance(&self, path: &str, text: &str, subject: &str) -> String {
        let sha = Self::commit(&self.source, path, text, subject);
        self.publish_head();
        sha
    }

    fn publish_head(&self) {
        git(
            &self.source,
            &["push", "-f", self.url.as_str(), "HEAD:refs/pull/24/head"],
        );
        self.fetch();
    }

    fn timeline(&self, head: &str) -> Timeline {
        Timeline::build(&self.runner, &self.git, &self.repo, &self.base, head, None).unwrap()
    }

    fn review<'a>(&'a self, head: &'a str) -> Review<'a> {
        Review::new(
            &self.runner,
            &self.git,
            &self.repo,
            self.url.as_str(),
            pr().number,
            FetchVia::Anonymous,
            head,
            &self.base,
        )
    }
}

fn comment_ref(commit: &str) -> String {
    format!("refs/hunk-review/comments/pr-24/{commit}")
}

fn thread(commit: &str, side: Side) -> Thread {
    Thread {
        id: "thread".into(),
        path: "file.txt".into(),
        anchor: Some(CommentAnchor {
            path: "file.txt".into(),
            start: None,
            side,
            end: 2,
        }),
        commit: Some(commit.into()),
        resolved: false,
        can_resolve: false,
        can_unresolve: false,
        comments: vec![Comment {
            database_id: Some(10),
            author: Some("author".into()),
            body: "This line".into(),
            created_at: "2026-12-04T00:00:00Z".into(),
            original_commit: Some(commit.into()),
            diff_hunk: "@@ -1,2 +1,2 @@\n first\n-old\n+anchor\n\\ No newline at end of file"
                .into(),
            reply_to: None,
        }],
    }
}

fn threads(threads: Vec<Thread>) -> Threads {
    Threads {
        viewer: "viewer".into(),
        threads,
    }
}

#[test]
fn places_by_blob_and_tracks_only_changes_to_the_mapped_lines() {
    let fixture = Fixture::new();
    let right = thread(&fixture.head, Side::Right);
    let mut left = thread(&fixture.head, Side::Left);
    left.resolved = true;
    let threads = threads(vec![right.clone(), left.clone()]);
    let unchanged = fixture.advance("unrelated.txt", "elsewhere\n", "other file");
    let placed = place(
        &threads,
        &fixture.timeline(&unchanged),
        &fixture.review(&unchanged),
        &fixture.base,
        &[
            (&fixture.base, b"file.txt"),
            (&unchanged, b"file.txt"),
            (&unchanged, b"missing\npath"),
        ],
    )
    .unwrap();
    assert_eq!((placed.unresolved, placed.resolved), (1, 1));
    assert_eq!(
        placed.threads[0].row,
        TimelineRow::Commit(fixture.head.clone())
    );
    assert_eq!(placed.threads[0].columns, [false, true, false]);
    assert_eq!(placed.threads[1].columns, [true, false, false]);
    assert_eq!(
        placed.threads[1].anchor_version.as_deref(),
        Some(fixture.base.as_str())
    );
    let left_since = since(
        &left,
        &fixture.timeline(&unchanged),
        &fixture.review(&unchanged),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(
        left_since.anchor_version.as_deref(),
        Some(fixture.base.as_str())
    );
    assert_eq!(left_since.status, SinceStatus::Untouched);
    assert!(left_since.commits.is_empty());

    let shifted = fixture.advance(
        "file.txt",
        "inserted\nfirst\nanchor\nthird\nchanged fourth\n",
        "other lines",
    );
    let result = since(
        &right,
        &fixture.timeline(&shifted),
        &fixture.review(&shifted),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(result.status, SinceStatus::Untouched);
    assert!(result.commits.is_empty());
    let changed = fixture.advance(
        "file.txt",
        "inserted\nfirst\nchanged anchor\nthird\nchanged fourth\n",
        "anchor change",
    );
    let replaced = since(
        &right,
        &fixture.timeline(&changed),
        &fixture.review(&changed.to_ascii_uppercase()),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(replaced.status, SinceStatus::LinesChanged);
    assert_eq!(replaced.commits.len(), 1);
    assert_eq!(replaced.commits[0].sha, changed);
    assert_eq!(replaced.commits[0].subject, "anchor change");
    let left_since = since(
        &left,
        &fixture.timeline(&changed),
        &fixture.review(&changed),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(left_since.status, SinceStatus::LinesChanged);
    assert_eq!(left_since.commits, replaced.commits);
    let placed = place(
        &threads,
        &fixture.timeline(&changed),
        &fixture.review(&changed),
        &fixture.base,
        &[(&fixture.base, b"file.txt"), (&changed, b"file.txt")],
    )
    .unwrap();
    assert!(placed.threads[0].buried);

    let deleted = fixture.advance(
        "file.txt",
        "inserted\nfirst\nthird\nchanged fourth\n",
        "anchor deletion",
    );
    let later = fixture.advance(
        "file.txt",
        "inserted\nfirst\nnew third\nchanged fourth\n",
        "after deletion",
    );
    let result = since(
        &right,
        &fixture.timeline(&later),
        &fixture.review(&later),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(result.status, SinceStatus::LinesChanged);
    assert_eq!(
        result
            .commits
            .iter()
            .map(|commit| commit.sha.as_str())
            .collect::<Vec<_>>(),
        [&changed, &deleted]
    );
}

#[test]
fn left_deletion_tracks_the_position_in_the_original_commit() {
    let fixture = Fixture::new();
    let original = fixture.advance("file.txt", "prefix\nfirst\nthird\nfourth\n", "deletion");
    let left = thread(&original, Side::Left);
    let later = fixture.advance(
        "file.txt",
        "prefix\nfirst\nthird\nchanged fourth\n",
        "other line",
    );
    let status_at = |head: &str| {
        since(
            &left,
            &fixture.timeline(head),
            &fixture.review(head),
            &fixture.base,
        )
        .unwrap()
    };
    assert_eq!(status_at(&original).status, SinceStatus::Untouched);
    let untouched = status_at(&later);
    assert_eq!(untouched.status, SinceStatus::Untouched);
    assert!(untouched.commits.is_empty());
    let inserted = fixture.advance(
        "file.txt",
        "prefix\nfirst\nnew\nthird\nchanged fourth\n",
        "insertion",
    );
    let changed = status_at(&inserted);
    assert_eq!(changed.status, SinceStatus::LinesChanged);
    assert_eq!(changed.commits.len(), 1);
    assert_eq!(changed.commits[0].sha, inserted);
}

#[test]
fn since_compares_when_the_viewed_version_predates_the_comment() {
    let fixture = Fixture::new();
    let commented = fixture.advance(
        "file.txt",
        "first\nanchor\nthird\nfourth\nadded line\n",
        "add the commented line",
    );
    let mut right = thread(&commented, Side::Right);
    right.anchor.as_mut().unwrap().end = 5;
    let timeline = fixture.timeline(&commented);
    let previous = fixture.review(&fixture.head);

    let result = since(&right, &timeline, &previous, &fixture.base).unwrap();
    assert_eq!(result.status, SinceStatus::CheckByComparing);
    assert!(result.commits.is_empty());
    assert_eq!(result.anchor_version.as_deref(), Some(commented.as_str()));
    assert!(result.fallback.is_none());

    let at_comment = fixture.review(&commented);
    let result = since(&right, &timeline, &at_comment, &fixture.base).unwrap();
    assert_eq!(result.status, SinceStatus::Untouched);
}

#[test]
fn line_threads_find_the_contiguous_anchor_after_a_rebase() {
    let fixture = Fixture::new();
    let mut right = thread(&fixture.head, Side::Right);
    let anchor = right.anchor.as_mut().unwrap();
    anchor.start = Some((Side::Right, 2));
    anchor.end = 3;

    git(&fixture.source, &["switch", "main"]);
    Fixture::commit(
        &fixture.source,
        "file.txt",
        "one\ntwo\nthree\nfirst\nold\nthird\nfourth\n",
        "insert three lines above",
    );
    git(&fixture.source, &["rebase", "main", "topic"]);
    let rebased = git(&fixture.source, &["rev-parse", "HEAD"]);
    git(&fixture.source, &["push", fixture.url.as_str(), "main"]);
    fixture.publish_head();
    assert!(
        !fixture
            .repo
            .contains(&fixture.runner, &fixture.git, &fixture.head, &rebased)
    );
    let check = |head: &str| {
        since(
            &right,
            &fixture.timeline(head),
            &fixture.review(head),
            &fixture.base,
        )
        .unwrap()
    };
    let untouched = check(&rebased);
    assert_eq!(untouched.status, SinceStatus::Untouched);
    assert!(untouched.commits.is_empty());
    assert_eq!(untouched.target_path, b"file.txt");

    let changed = fixture.advance(
        "file.txt",
        "one\ntwo\nthree\nfirst\nedited\nthird\nfourth\nanchor\n",
        "change the anchored lines",
    );
    assert_eq!(check(&changed).status, SinceStatus::LinesChanged);
}

#[test]
fn left_deletion_compares_neighboring_lines_after_a_force_push() {
    let fixture = Fixture::new();
    let original = fixture.advance("file.txt", "first\nthird\nfourth\n", "deleted line");
    let left = thread(&original, Side::Left);
    let check = |thread: &Thread, head: &str| {
        since(
            thread,
            &fixture.timeline(head),
            &fixture.review(head),
            &fixture.base,
        )
        .unwrap()
    };
    git(&fixture.source, &["reset", "--hard", &fixture.base]);
    let matching = fixture.advance(
        "file.txt",
        "one\ntwo\nthree\nfirst\nthird\nchanged fourth\n",
        "matching neighbors",
    );
    assert_eq!(check(&left, &matching).status, SinceStatus::Untouched);
    let changed = fixture.advance(
        "file.txt",
        "one\ntwo\nthree\nfirst\nchanged third\nfourth\n",
        "changed neighbor",
    );
    let result = check(&left, &changed);
    assert_eq!(result.status, SinceStatus::LinesChanged);
    assert!(result.commits.is_empty());

    git(&fixture.source, &["reset", "--hard", &original]);
    git(&fixture.source, &["rm", "file.txt"]);
    git(&fixture.source, &["commit", "-m", "deleted file"]);
    let deleted = git(&fixture.source, &["rev-parse", "HEAD"]);
    fixture.publish_head();
    git(&fixture.source, &["reset", "--hard", &fixture.base]);
    let empty = fixture.advance("file.txt", "", "empty file");
    let result = check(&thread(&deleted, Side::Left), &empty);
    assert_eq!(result.status, SinceStatus::CheckByComparing);
    assert!(result.fallback.is_some());
}

#[test]
fn file_threads_are_visible_at_matching_blobs() {
    let fixture = Fixture::new();
    let mut file = thread(&fixture.head, Side::Right);
    file.anchor = None;
    let threads = threads(vec![file]);
    let same = fixture.advance("copy.txt", "first\nanchor\nthird\nfourth\n", "copy added");
    let placed = place(
        &threads,
        &fixture.timeline(&same),
        &fixture.review(&same),
        &fixture.base,
        &[
            (&fixture.base, b"file.txt"),
            (&same, b"copy.txt"),
            (&same, b"file.txt"),
        ],
    )
    .unwrap();
    assert_eq!(placed.threads[0].columns, [false, false, true]);
    assert_eq!(
        placed.threads[0].anchor_version.as_deref(),
        Some(fixture.head.as_str())
    );
    assert!(!placed.threads[0].buried);

    let changed = fixture.advance("file.txt", "changed\n", "changed file");
    let placed = place(
        &threads,
        &fixture.timeline(&changed),
        &fixture.review(&changed),
        &fixture.base,
        &[(&fixture.base, b"file.txt"), (&changed, b"file.txt")],
    )
    .unwrap();
    assert!(placed.threads[0].buried);
}

#[test]
fn file_thread_on_a_deleted_path_uses_the_old_side() {
    let mut fixture = Fixture::new();
    git(&fixture.source, &["switch", "main"]);
    fixture.base = Fixture::commit(&fixture.source, "old.rs", "fn old() {}\n", "add old.rs");
    git(&fixture.source, &["push", fixture.url.as_str(), "main"]);
    git(&fixture.source, &["switch", "-c", "delete-old"]);
    git(&fixture.source, &["rm", "old.rs"]);
    git(&fixture.source, &["commit", "-m", "remove old.rs"]);
    let deleted = git(&fixture.source, &["rev-parse", "HEAD"]);
    fixture.publish_head();

    let file = Thread {
        path: "old.rs".into(),
        anchor: None,
        ..thread(&deleted, Side::Right)
    };
    let later = fixture.advance("other.rs", "fn other() {}\n", "unrelated");
    let review = fixture.review(&later);
    let timeline = fixture.timeline(&later);
    let (placed, anchors) = place_with_anchors(
        &threads(vec![file.clone()]),
        &timeline,
        &review,
        &fixture.base,
        &[(&fixture.base, b"old.rs"), (&later, b"old.rs")],
    )
    .unwrap();
    assert_eq!(placed.threads[0].columns, [true, false]);
    assert!(!placed.threads[0].buried);
    assert_eq!(
        anchors
            .column_matches(&review, &fixture.base, b"old.rs")
            .unwrap(),
        [true]
    );
    assert_eq!(
        anchors.column_matches(&review, &later, b"old.rs").unwrap(),
        [false]
    );
    assert_eq!(
        anchors
            .column_matches(&review, &later, b"other.rs")
            .unwrap(),
        [false]
    );
    assert_eq!(
        placed.threads[0].anchor_version.as_deref(),
        Some(fixture.base.as_str())
    );
    let result = since(&file, &timeline, &review, &fixture.base).unwrap();
    assert_eq!(result.status, SinceStatus::Untouched);
    assert!(result.commits.is_empty());

    let restored = fixture.advance("old.rs", "fn old() {}\n", "restore old.rs");
    let result = since(
        &file,
        &fixture.timeline(&restored),
        &fixture.review(&restored),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(result.status, SinceStatus::LinesChanged);
}

#[test]
fn file_threads_compare_blobs_and_list_commits_touching_the_path() {
    let fixture = Fixture::new();
    let mut thread = thread(&fixture.head, Side::Right);
    thread.anchor = None;
    let check = |thread: &Thread, head: &str| {
        since(
            thread,
            &fixture.timeline(head),
            &fixture.review(head),
            &fixture.base,
        )
        .unwrap()
    };
    let unrelated = fixture.advance("unrelated.txt", "other\n", "unrelated");
    let untouched = check(&thread, &unrelated);
    assert_eq!(untouched.status, SinceStatus::Untouched);
    assert!(untouched.commits.is_empty());
    let edit = fixture.advance("file.txt", "new\n", "edit");
    let changed = check(&thread, &edit);
    assert_eq!(changed.status, SinceStatus::LinesChanged);
    assert_eq!(changed.commits[0].sha, edit);
    assert_eq!(changed.commits.len(), 1);
    let restored = fixture.advance("file.txt", "first\nanchor\nthird\nfourth\n", "restored");
    assert_eq!(check(&thread, &restored).status, SinceStatus::Untouched);
    git(&fixture.source, &["rm", "file.txt"]);
    git(&fixture.source, &["commit", "-m", "removed"]);
    let removed = git(&fixture.source, &["rev-parse", "HEAD"]);
    fixture.publish_head();
    let deleted = check(&thread, &removed);
    assert_eq!(deleted.status, SinceStatus::LinesChanged);
    assert_eq!(
        deleted
            .commits
            .iter()
            .map(|commit| &commit.sha)
            .collect::<Vec<_>>(),
        [&edit, &restored, &removed],
    );
    thread.commit = Some("1".repeat(40));
    let unavailable = check(&thread, &removed);
    assert_eq!(unavailable.status, SinceStatus::CheckByComparing);
    assert!(unavailable.commits.is_empty());
}

#[test]
fn keeps_force_pushed_commits_and_falls_back_for_unavailable_ones() {
    let fixture = Fixture::new();
    let unreachable = "1".repeat(40);
    let right = thread(&fixture.head, Side::Right);
    let missing = thread(&unreachable, Side::Right);
    let threads = threads(vec![right.clone(), missing.clone()]);
    let mut attempted = HashSet::new();
    retain_commits(&threads, &fixture.review(&fixture.head), &mut attempted);
    assert_eq!(attempted, HashSet::from([unreachable.clone()]));
    git(&fixture.source, &["reset", "--hard", &fixture.base]);
    let rewritten = fixture.advance("file.txt", "first\nother\nanchor\nanchor\n", "rewritten");
    git(
        &fixture.repo.git_dir,
        &["reflog", "expire", "--expire=now", "--all"],
    );
    git(&fixture.repo.git_dir, &["gc", "--prune=now"]);
    let review = fixture.review(&rewritten);
    let timeline = fixture.timeline(&rewritten);
    assert!(
        fixture
            .repo
            .rev_parse(&fixture.runner, &fixture.git, &comment_ref(&fixture.head))
            .is_some()
    );
    let placed = place(
        &threads,
        &timeline,
        &review,
        &fixture.base,
        &[(&rewritten, b"file.txt")],
    )
    .unwrap();
    assert_eq!(
        placed.threads[0].row,
        TimelineRow::Kept(fixture.head.clone())
    );
    assert_eq!(placed.threads[1].row, TimelineRow::Unavailable);
    let result = since(&right, &timeline, &review, &fixture.base).unwrap();
    assert_eq!(result.status, SinceStatus::Untouched);
    assert!(result.commits.is_empty());

    let fallback = since(&missing, &timeline, &review, &fixture.base).unwrap();
    assert!(fallback.original_missing);
    assert_eq!(fallback.status, SinceStatus::CheckByComparing);
    let fallback = fallback.fallback.unwrap();
    assert_eq!(fallback.right_line, 3);
    assert_eq!(fallback.rows.len(), 3);
    assert_eq!(fallback.rows[1].kind, LineKind::Del);
    assert_eq!(
        (fallback.rows[1].old, fallback.rows[1].new),
        (Some(2), None)
    );
    assert_eq!(
        (fallback.rows[2].old, fallback.rows[2].new),
        (None, Some(2))
    );
    retain_commits(&threads, &review, &mut attempted);
    let log = fs::read_to_string(dirs(fixture._tmp.path()).log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches("Could not fetch the comment version").count(),
        1
    );

    let rewritten = fixture.advance("file.txt", "first\nanchor\nnew third\n", "same line");
    let result = since(
        &right,
        &fixture.timeline(&rewritten),
        &fixture.review(&rewritten),
        &fixture.base,
    )
    .unwrap();
    assert_eq!(result.status, SinceStatus::Untouched);
    assert!(result.commits.is_empty());
}

#[test]
fn a_failed_original_probe_still_returns_a_fallback() {
    let mut fixture = Fixture::new();
    let timeline = fixture.timeline(&fixture.head);
    let wrapper = fixture._tmp.path().join("probe-git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg do
  if [ "$arg" = '--batch-check=%(objecttype)' ]; then exit 2; fi
done
exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.git.program = wrapper;
    let unresolved = thread(&"f".repeat(40), Side::Right);
    let result = since(
        &unresolved,
        &timeline,
        &fixture.review(&fixture.head),
        &fixture.base,
    )
    .unwrap();
    assert!(!result.original_missing);
    assert_eq!(result.status, SinceStatus::CheckByComparing);
    assert!(result.fallback.is_some());
    let log = fs::read_to_string(dirs(fixture._tmp.path()).log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches("Could not check for the commented version")
            .count(),
        1
    );
}

#[test]
fn comment_commit_is_retained_after_a_short_cache_lock() {
    use std::sync::mpsc;
    use std::time::Duration;

    let fixture = Fixture::new();
    let lock_path = fixture.repo.git_dir.with_extension("git.lock");
    let threads = threads(vec![thread(&fixture.head, Side::Right)]);
    let review = fixture.review(&fixture.head);
    let (ready, locked) = mpsc::channel();
    let (start, waiting) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let lock = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)
                .unwrap();
            lock.lock().unwrap();
            ready.send(()).unwrap();
            waiting.recv().unwrap();
            std::thread::sleep(Duration::from_millis(250));
            lock.unlock().unwrap();
        });
        locked.recv().unwrap();
        start.send(()).unwrap();
        retain_commits(&threads, &review, &mut HashSet::new());
        assert_eq!(
            fixture
                .repo
                .rev_parse(&fixture.runner, &fixture.git, &comment_ref(&fixture.head)),
            Some(fixture.head.clone())
        );
    });
    let log = fs::read_to_string(dirs(fixture._tmp.path()).log().join("hunk-review.log")).unwrap();
    assert!(!log.contains("Cache busy. Comment version could not be kept"));
}

#[test]
fn comment_commit_fetch_waits_for_a_later_read_when_cache_is_busy() {
    let fixture = Fixture::new();
    let historical = Fixture::commit(&fixture.source, "file.txt", "historical\n", "historical");
    git(
        &fixture.source,
        &["push", fixture.url.as_str(), "HEAD:refs/heads/archive"],
    );
    let threads = threads(vec![
        thread(&historical, Side::Right),
        thread(&fixture.head, Side::Right),
    ]);
    let review = fixture.review(&fixture.head);
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(fixture.repo.git_dir.with_extension("git.lock"))
        .unwrap();
    lock.lock().unwrap();
    let mut attempted = HashSet::new();
    retain_commits(&threads, &review, &mut attempted);
    assert!(attempted.is_empty());
    let log = fs::read_to_string(dirs(fixture._tmp.path()).log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches("Cache busy. Comment version could not be kept")
            .count(),
        1
    );
    assert!(
        fixture
            .repo
            .rev_parse(&fixture.runner, &fixture.git, &historical)
            .is_none()
    );
    lock.unlock().unwrap();
    retain_commits(&threads, &review, &mut attempted);
    assert_eq!(attempted, HashSet::from([historical.clone()]));
    assert_eq!(
        fixture
            .repo
            .rev_parse(&fixture.runner, &fixture.git, &comment_ref(&historical)),
        Some(historical)
    );
}
