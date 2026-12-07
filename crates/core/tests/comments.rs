use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::comments::{
    Comment, CommentAnchor, CompareStatus, Etags, GhSink, HeadCheck, NewComment, Preflight,
    ReviewEvent, ReviewSink, Rootless, SendError, Side, SinceStatus, Thread, ThreadChanges,
    Threads, TimelineRow, compare_threads, parse_page, place, place_with_anchors, read,
    retain_commits, since,
};
use hunk_review_core::config::{Config, Dirs};
use hunk_review_core::drafts::{CommentBaseline, Draft, Drafts};
use hunk_review_core::hunk::LineKind;
use hunk_review_core::interdiff::Review;
use hunk_review_core::pr::{Gh, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{FetchVia, Git, Repo};
use hunk_review_core::send::{Blocked, SendSelection, Step, Stopped, plan_send, send};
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
        "id": format!("node-{id}"),
        "fullDatabaseId": id.to_string(),
        "state": "SUBMITTED",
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
fn pending_review_without_comments_and_ghost_pr_author() {
    let mut page = response(&[], None);
    for author in [Value::Null, json!({"login":"ghost"})] {
        page["data"]["repository"]["pullRequest"]["author"] = author;
        page["data"]["repository"]["pullRequest"]["reviews"] = json!({"totalCount":1});
        let result = parse_page(&serde_json::to_vec(&page).unwrap()).unwrap();
        assert!(result.threads.threads.is_empty());
        assert!(result.threads.pending_review);
        assert_eq!(result.threads.author, None);
    }
}

struct FakeGh {
    temp: tempfile::TempDir,
    runner: Runner,
    gh: Gh,
}

impl FakeGh {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let executable = root.join("gh");
        fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
# The Nix build sandbox has /bin/sh but no cat.
copy() { while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done; }
root=${0%/*}
at=0
if [ -f "$root/count" ]; then read -r at < "$root/count"; fi
at=$((at+1))
printf '%s\n' "$at" > "$root/count"
printf '%s\n' "$@" > "$root/$at.args"
if [ -f "$root/drafts-path" ]; then
    read -r drafts < "$root/drafts-path"
    copy < "$drafts" > "$root/$at.drafts"
fi
if [ "$4" = "-X" ] && [ -f "$root/expected-ref" ]; then
    read -r ref < "$root/expected-ref"
    copy < "$ref" > "$root/$at.ref"
fi
if [ "$4" = "-X" ]; then copy > "$root/$at.input"; fi
if [ -f "$root/$at.out" ]; then copy < "$root/$at.out"; fi
if [ -f "$root/$at.err" ]; then copy < "$root/$at.err" >&2; fi
read -r status < "$root/$at.status"
exit "$status"
"#,
        )
        .unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        let runner = Runner::with(Some(root.as_os_str()), &[], root.into(), None);
        let gh = Gh::new(&runner, &[]).unwrap();
        Self { temp, runner, gh }
    }

    fn sink(&self) -> GhSink<'_> {
        GhSink {
            runner: &self.runner,
            gh: &self.gh,
        }
    }

    fn put(&self, name: &str, value: impl AsRef<[u8]>) {
        fs::write(self.temp.path().join(name), value).unwrap();
    }

    fn get(&self, name: &str) -> String {
        fs::read_to_string(self.temp.path().join(name)).unwrap()
    }

    fn input(&self, at: usize) -> Value {
        serde_json::from_str(&self.get(&format!("{at}.input"))).unwrap()
    }

    fn response(&self, at: usize, status: u8, stdout: Value, stderr: &str) {
        self.raw_response(at, status, &stdout.to_string(), stderr);
    }

    fn raw_response(&self, at: usize, status: u8, stdout: &str, stderr: &str) {
        self.put(&format!("{at}.status"), format!("{status}\n"));
        self.put(&format!("{at}.out"), stdout);
        self.put(&format!("{at}.err"), stderr);
    }

    fn preflight(&self, at: usize, head: &str, pending: bool) {
        self.response(
            at,
            0,
            json!({"data":{"repository":{"pullRequest":{
                "headRefOid":head, "reviews":{"totalCount":u32::from(pending)}
            }}}}),
            "",
        );
    }

    fn ok(&self, at: usize) {
        self.response(at, 0, json!({}), "");
    }
}

const OLD: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";

#[test]
fn gh_reads_pending_comments_and_keeps_legacy_threads_filtered() {
    let fake = FakeGh::new();
    let mut root = wire_comment(HEAD, 3, Value::Null, Value::Null);
    root["pullRequestReview"] = json!({"fullDatabaseId":"87"});
    root["viewerCanUpdate"] = json!(true);
    root["viewerCanDelete"] = json!(true);
    root["lastEditedAt"] = json!("2026-12-04T00:05:00Z");
    root["isMinimized"] = json!(true);
    root["minimizedReason"] = json!("OFF_TOPIC");
    let mut pending_reply = wire_comment(OLD, 1, Value::Null, json!({"fullDatabaseId":"3"}));
    pending_reply["state"] = json!("PENDING");
    let mut pending_root = wire_comment(OLD, 4, Value::Null, Value::Null);
    pending_root["state"] = json!("PENDING");
    let mut rooted = wire_thread("LINE", "LINE", json!(1), &[pending_reply.clone(), root]);
    rooted["isOutdated"] = json!(true);
    let data = response(
        &[
            rooted,
            wire_thread("PENDING", "LINE", json!(1), &[pending_root]),
        ],
        None,
    );
    fake.response(1, 0, data.clone(), "");
    fake.response(2, 0, data, "");
    let result = fake.sink().threads_with_pending(&pr()).unwrap();
    assert!(result.pending_review);
    assert!(result.complete);
    assert_eq!(result.threads.len(), 2);
    let rooted = &result.threads[0];
    assert_eq!(rooted.rootless, Rootless::Rooted);
    assert!(rooted.outdated);
    assert!(rooted.truncated);
    assert_eq!(rooted.commit.as_deref(), Some(HEAD));
    let root = &rooted.comments[0];
    assert_eq!(root.id, "node-3");
    assert_eq!(root.review_database_id, Some(87));
    assert!(root.can_edit && root.can_delete && root.edited && root.minimized);
    assert_eq!(root.minimized_reason.as_deref(), Some("OFF_TOPIC"));
    assert!(!root.pending && !root.is_reply);
    let reply = &rooted.comments[1];
    assert!(reply.pending && reply.is_reply);
    assert_eq!(reply.reply_to, Some(3));
    assert!(result.threads[1].comments[0].pending);

    let filtered = fake.sink().threads(&pr()).unwrap();
    assert!(filtered.pending_review && filtered.complete);
    assert_eq!(filtered.threads.len(), 1);
    assert_eq!(
        filtered.threads[0].comments.as_slice(),
        std::slice::from_ref(root)
    );
    let args = fake.get("1.args");
    for field in [
        "id fullDatabaseId",
        "viewerCanUpdate",
        "viewerCanDelete",
        "lastEditedAt",
        "isMinimized",
        "minimizedReason",
        "isOutdated",
        "pageInfo { hasNextPage }",
        "pullRequestReview { fullDatabaseId }",
    ] {
        assert!(args.contains(field), "{field}");
    }
}

#[test]
fn gh_legacy_read_drops_empty_threads_even_when_the_root_is_unknown() {
    let fake = FakeGh::new();
    let mut pending_reply = wire_comment(HEAD, 1, Value::Null, json!({"fullDatabaseId":"2"}));
    pending_reply["state"] = json!("PENDING");
    let data = response(
        &[
            wire_thread(
                "ONLY-PENDING",
                "LINE",
                json!(1),
                &[Value::Null, pending_reply],
            ),
            wire_thread("EMPTY", "LINE", json!(1), &[]),
        ],
        None,
    );
    fake.response(1, 0, data.clone(), "");
    fake.response(2, 0, data, "");
    let unfiltered = fake.sink().threads_with_pending(&pr()).unwrap();
    assert_eq!(unfiltered.threads[0].rootless, Rootless::Unknown);
    assert!(unfiltered.threads[0].comments[0].pending);
    assert_eq!(unfiltered.threads.len(), 1);
    assert!(unfiltered.threads[0].root_pending());
    assert_eq!(unfiltered.resolution_counts(), (0, 0));
    let filtered = fake.sink().threads(&pr()).unwrap();
    assert!(filtered.pending_review);
    assert!(!filtered.complete);
    assert!(filtered.threads.is_empty());
}

#[test]
fn gh_unknown_root_uses_the_pending_non_reply_even_behind_a_submitted_reply() {
    let fake = FakeGh::new();
    let mut root = wire_comment(HEAD, 1, Value::Null, Value::Null);
    root["state"] = json!("PENDING");
    let reply = wire_comment(HEAD, 2, Value::Null, json!({"fullDatabaseId":"1"}));
    let thread = wire_thread("UNKNOWN", "LINE", json!(1), &[root, Value::Null, reply]);
    let data = response(&[thread], None);
    fake.response(1, 0, data.clone(), "");
    fake.response(2, 0, data, "");

    let unfiltered = fake.sink().threads_with_pending(&pr()).unwrap();
    let thread = &unfiltered.threads[0];
    assert_eq!(thread.rootless, Rootless::Unknown);
    assert!(thread.comments[0].is_reply && !thread.comments[0].pending);
    assert_eq!(thread.root().unwrap().id, "node-1");
    assert!(thread.root_pending());
    assert!(fake.sink().threads(&pr()).unwrap().threads.is_empty());
}

#[test]
fn gh_read_with_pending_omits_empty_and_unreadable_threads_on_all_pages() {
    let fake = FakeGh::new();
    let mut empty = wire_thread("EMPTY", "LINE", json!(1), &[]);
    let mut unreadable = wire_thread("UNREADABLE", "LINE", json!(1), &[Value::Null]);
    let root = wire_comment(HEAD, 1, Value::Null, Value::Null);
    let mut valid = wire_thread("VALID", "LINE", json!(1), &[root]);
    for thread in [&mut empty, &mut unreadable, &mut valid] {
        thread["comments"]["pageInfo"]["hasNextPage"] = json!(true);
    }
    let first_page = response(&[empty], Some("next"));
    let second_page = response(&[unreadable, valid], None);
    let first = parse_page(first_page.to_string().as_bytes()).unwrap();
    assert!(first.truncated.is_empty());
    assert!(first.threads.complete);
    let second = parse_page(second_page.to_string().as_bytes()).unwrap();
    assert_eq!(second.truncated, ["VALID"]);
    assert!(!second.threads.complete);
    assert!(second.threads.unread_thread_comments.contains("UNREADABLE"));
    assert!(second.threads.comments_may_be_missing("UNREADABLE"));
    fake.response(1, 0, first_page, "");
    fake.response(2, 0, second_page, "");

    let result = fake.sink().threads_with_pending(&pr()).unwrap();
    assert!(!result.complete);
    assert_eq!(result.threads.len(), 1);
    assert_eq!(result.threads[0].id, "VALID");
    assert!(result.unread_thread_comments.contains("UNREADABLE"));
}

#[test]
fn gh_selects_substitutes_and_combines_page_completeness() {
    let fake = FakeGh::new();
    let mut pending = wire_comment(OLD, 1, Value::Null, json!({"fullDatabaseId":"legacy"}));
    pending["state"] = json!("PENDING");
    let oldest = wire_comment(HEAD, 2, Value::Null, json!({"fullDatabaseId":null}));
    let latest = wire_comment(OLD, 3, Value::Null, json!({"fullDatabaseId":"legacy"}));
    let complete = wire_thread(
        "ROOTLESS",
        "LINE",
        json!(1),
        &[latest.clone(), pending.clone(), oldest.clone()],
    );
    let unknown = wire_thread(
        "UNKNOWN",
        "LINE",
        json!(1),
        &[latest, Value::Null, pending, oldest],
    );
    let mut missing = wire_thread("MISSING", "LINE", json!(1), &[]);
    missing["comments"] = Value::Null;
    let mut errors = response(&[], None);
    errors["errors"] = json!([{"message":"Partial response"}]);
    for page in [
        response(std::slice::from_ref(&unknown), None),
        response(&[Value::Null], None),
        response(std::slice::from_ref(&missing), None),
        errors,
    ] {
        assert!(
            !parse_page(page.to_string().as_bytes())
                .unwrap()
                .threads
                .complete
        );
    }
    fake.response(
        1,
        0,
        response(std::slice::from_ref(&complete), Some("next")),
        "",
    );
    fake.response(
        2,
        0,
        response(&[unknown, missing, Value::Null], Some("last")),
        "",
    );
    fake.response(3, 0, response(&[complete], None), "");

    let result = fake.sink().threads_with_pending(&pr()).unwrap();
    assert!(!result.complete);
    assert!(result.missing_threads);
    assert_eq!(result.unread_thread_comments, ["MISSING".to_owned()].into());
    assert!(result.pending_review);
    assert_eq!(result.threads[0].rootless, Rootless::Rootless);
    assert_eq!(result.threads[1].rootless, Rootless::Unknown);
    for thread in &result.threads[..2] {
        assert_eq!(thread.commit.as_deref(), Some(HEAD));
        assert_eq!(thread.comments[0].id, "node-2");
        assert!(thread.comments[0].is_reply);
        assert_eq!(thread.comments[0].reply_to, None);
        assert!(thread.comments[1].pending);
    }
    assert!(fake.get("2.args").contains("cursor=next"));
    assert!(fake.get("3.args").contains("cursor=last"));
}

#[test]
fn gh_reads_a_comment_by_id_and_uses_the_http_status_line() {
    let fake = FakeGh::new();
    fake.raw_response(
        1,
        0,
        "HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"body\":\"exact\\r\\nbody\"}",
        "",
    );
    fake.raw_response(2, 1, "HTTP/1.1 404 Not Found\r\n\r\n", "gh: HTTP 404");
    fake.raw_response(3, 1, "HTTP/2.0 503 Unavailable\n\n", "gh: HTTP 404");
    fake.raw_response(4, 1, "", "gh: HTTP 404");
    fake.raw_response(5, 0, "HTTP/2.0 200 OK\n\n{}", "");
    let sink = fake.sink();
    assert_eq!(
        sink.comment(&pr(), 42).unwrap().as_deref(),
        Some("exact\r\nbody")
    );
    assert_eq!(sink.comment(&pr(), 42).unwrap(), None);
    for _ in 0..3 {
        assert!(sink.comment(&pr(), 42).is_err());
    }
    assert_eq!(
        fake.get("1.args").lines().collect::<Vec<_>>(),
        [
            "api",
            "--hostname",
            "example.test",
            "-i",
            "repos/owner/repo/pulls/comments/42"
        ]
    );
}

#[test]
fn gh_edits_and_deletes_by_comment_id_with_the_send_error_classification() {
    let fake = FakeGh::new();
    let sink = fake.sink();
    fake.ok(1);
    fake.ok(2);
    fake.response(3, 1, json!({}), "gh: Not Found (HTTP 404)");
    fake.response(4, 1, json!({}), "gh: HTTP 503");
    let body = "日本語\n'--field=value'";
    sink.edit(&pr(), u64::MAX, body).unwrap();
    sink.delete(&pr(), 42).unwrap();
    assert_eq!(
        fake.get("1.args"),
        format!(
            "api\n--hostname\nexample.test\n-X\nPATCH\nrepos/owner/repo/pulls/comments/{}\n--input\n-\n",
            u64::MAX
        )
    );
    assert_eq!(fake.input(1), json!({"body":body}));
    assert_eq!(
        fake.get("2.args"),
        "api\n--hostname\nexample.test\n-X\nDELETE\nrepos/owner/repo/pulls/comments/42\n"
    );
    assert_eq!(fake.get("2.input"), "");
    assert!(matches!(
        sink.delete(&pr(), 42),
        Err(SendError::Rejected { status: 404, .. })
    ));
    assert!(matches!(
        sink.edit(&pr(), 42, body),
        Err(SendError::Unknown { .. })
    ));
    assert!(matches!(
        sink.edit(
            &PrRef {
                owner: "../bad".into(),
                ..pr()
            },
            42,
            body
        ),
        Err(SendError::Other(_))
    ));
}

#[test]
fn gh_checks_head_and_each_comment_page_with_its_own_etag() {
    let fake = FakeGh::new();
    fake.raw_response(1, 1, "HTTP/2.0 304 Not Modified\n\n", "gh: HTTP 304");
    fake.raw_response(2, 1, "HTTP/1.1 304\r\n\r\n", "");
    fake.raw_response(3, 0, "HTTP/2.0 200 OK\r\neTaG: W/\"empty\"\r\n\r\n[]", "");
    fake.raw_response(4, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    fake.raw_response(5, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    fake.raw_response(6, 0, "HTTP/2.0 200 OK\nETag: \"grown\"\n\n[{}]", "");
    fake.raw_response(
        7,
        0,
        &format!("HTTP/2.0 200 OK\nEtag: \"head-next\"\n\n{{\"head\":{{\"sha\":\"{HEAD}\"}}}}"),
        "",
    );
    fake.raw_response(8, 0, "HTTP/2.0 200 OK\nEtag: \"shrank\"\n\n[]", "");

    let sink = fake.sink();
    let mut etags = Etags {
        head: Some("\"head\"".into()),
        known_comment_pages: Some(1),
        comment_pages: [(1, "\"page-1\"".into()), (2, "\"page-2\"".into())].into(),
    };
    let check = sink.changed(&pr(), &etags);
    assert_eq!(check.head.unwrap(), HeadCheck::NotModified);
    let comments = check.comments.unwrap();
    assert!(!comments.needs_threads);
    assert_eq!(comments.pages.len(), 2);
    assert_eq!(comments.pages[0].number, 1);
    assert_eq!(comments.pages[0].etag.as_deref(), Some("\"page-1\""));
    assert!(comments.pages[0].not_modified && comments.pages[0].has_comments);
    assert_eq!(comments.pages[1].number, 2);
    assert_eq!(comments.pages[1].etag.as_deref(), Some("W/\"empty\""));
    assert!(!comments.pages[1].has_comments && !comments.pages[1].not_modified);
    assert_eq!(
        fake.get("1.args"),
        "api\n--hostname\nexample.test\n-i\n-H\nIf-None-Match: \"head\"\nrepos/owner/repo/pulls/24\n"
    );
    for (at, number) in [(2, 1), (3, 2)] {
        assert_eq!(
            fake.get(&format!("{at}.args")),
            format!(
                "api\n--hostname\nexample.test\n-i\n-H\nIf-None-Match: \"page-{number}\"\nrepos/owner/repo/pulls/24/comments?per_page=100&page={number}\n"
            )
        );
    }

    etags.comment_pages.insert(2, "W/\"empty\"".into());
    let grown = sink.changed(&pr(), &etags).comments.unwrap();
    assert!(grown.needs_threads && grown.pages[1].has_comments);
    let shrank = sink.changed(&pr(), &etags);
    assert_eq!(
        shrank.head.unwrap(),
        HeadCheck::Updated {
            oid: HEAD.into(),
            etag: Some("\"head-next\"".into())
        }
    );
    let shrank = shrank.comments.unwrap();
    assert!(shrank.needs_threads && !shrank.pages[0].has_comments);
    assert_eq!(shrank.pages.len(), 1);
    assert_eq!(fake.get("count"), "8\n");
}

#[test]
fn gh_preserves_comment_pages_when_an_etag_is_blank() {
    let fake = FakeGh::new();
    fake.raw_response(1, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    let full_page = json!(vec![json!({}); 100]);
    fake.raw_response(
        2,
        0,
        &format!("HTTP/2.0 200 OK\r\nETag: \t\r\n\r\n{full_page}"),
        "",
    );
    fake.raw_response(3, 0, "HTTP/2.0 200 OK\nETag: \"next\"\n\n[{}]", "");
    let etags = Etags {
        head: Some("\"head\"".into()),
        known_comment_pages: Some(1),
        comment_pages: [(1, "\"previous\"".into())].into(),
    };
    let check = fake.sink().changed(&pr(), &etags);
    assert_eq!(check.head.unwrap(), HeadCheck::NotModified);
    let pages = check.comments.unwrap().pages;
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].etag, None);
    assert!(pages[0].has_comments && !pages[0].not_modified);
    assert_eq!(pages[1].etag.as_deref(), Some("\"next\""));
}

#[test]
fn gh_marks_later_known_pages_empty_after_short_response() {
    let fake = FakeGh::new();
    fake.raw_response(1, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    fake.raw_response(2, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    fake.raw_response(3, 0, "HTTP/2.0 200 OK\nETag: \"short\"\n\n[{}]", "");
    let etags = Etags {
        head: Some("\"head\"".into()),
        known_comment_pages: Some(4),
        comment_pages: (1..=5)
            .map(|number| (number, format!("\"page-{number}\"")))
            .collect(),
    };
    let comments = fake.sink().changed(&pr(), &etags).comments.unwrap();
    assert!(comments.needs_threads);
    assert_eq!(comments.pages.len(), 4);
    assert!(comments.pages[0].has_comments && comments.pages[0].not_modified);
    assert!(comments.pages[1].has_comments && !comments.pages[1].not_modified);
    assert_eq!(comments.pages[1].etag.as_deref(), Some("\"short\""));
    for (number, page) in (3..=4).zip(&comments.pages[2..]) {
        assert_eq!(page.number, number);
        assert!(!page.has_comments && !page.not_modified);
        assert_eq!(page.etag, None);
    }
    assert_eq!(fake.get("count"), "3\n");
}

#[test]
fn gh_bootstraps_and_rechecks_comment_pages_after_clearing_etags() {
    let fake = FakeGh::new();
    fake.raw_response(1, 1, "HTTP/2.0 503\n\n", "gh: HTTP 304");
    let full_page = json!(vec![json!({}); 100]);
    fake.raw_response(
        2,
        0,
        &format!("HTTP/2.0 200 OK\nETag: \"first\"\n\n{full_page}"),
        "",
    );
    fake.raw_response(
        3,
        0,
        &format!("HTTP/2.0 200 OK\nETag: \"second\"\n\n{full_page}"),
        "",
    );
    fake.raw_response(4, 0, "HTTP/2.0 200 OK\nETag: \"short\"\n\n[{}]", "");
    let head_reply = format!("HTTP/2.0 200 OK\n\n{{\"head\":{{\"sha\":\"{HEAD}\"}}}}");
    fake.raw_response(5, 0, &head_reply, "");
    fake.raw_response(6, 0, "HTTP/2.0 200 OK\n\n[]", "");
    fake.raw_response(7, 0, &head_reply, "");
    fake.raw_response(8, 1, "HTTP/2.0 304\n\n", "gh: HTTP 304");
    fake.raw_response(9, 0, &head_reply, "");

    let sink = fake.sink();
    let check = sink.changed(&pr(), &Etags::default());
    assert!(check.head.is_err());
    let comments = check.comments.unwrap();
    assert!(comments.needs_threads);
    assert_eq!(
        comments
            .pages
            .iter()
            .map(|page| (page.number, page.has_comments))
            .collect::<Vec<_>>(),
        [(1, true), (2, true), (3, true)]
    );
    for number in 1..=3 {
        let args = fake.get(&format!("{}.args", number + 1));
        assert!(!args.contains("If-None-Match"));
        assert!(args.ends_with(&format!("comments?per_page=100&page={number}\n")));
    }

    let cleared = Etags {
        known_comment_pages: Some(0),
        ..Etags::default()
    };
    let check = sink.changed(&pr(), &cleared).comments.unwrap();
    assert_eq!(check.pages.len(), 1);
    assert!(check.needs_threads && !check.pages[0].has_comments);
    let unsolicited_304 = sink.changed(&pr(), &cleared);
    assert!(unsolicited_304.head.is_ok());
    assert!(unsolicited_304.comments.is_err());

    assert_eq!(
        sink.head(&pr(), None).unwrap(),
        HeadCheck::Updated {
            oid: HEAD.into(),
            etag: None
        }
    );
    assert_eq!(
        fake.get("9.args"),
        "api\n--hostname\nexample.test\n-i\nrepos/owner/repo/pulls/24\n"
    );
    assert_eq!(fake.get("count"), "9\n");
}

#[test]
fn gh_caps_full_comment_pages_and_returns_the_pages_it_read() {
    let fake = FakeGh::new();
    fake.raw_response(
        1,
        0,
        &format!("HTTP/2.0 200 OK\n\n{{\"head\":{{\"sha\":\"{HEAD}\"}}}}"),
        "",
    );
    let full_page = json!(vec![json!({}); 100]);
    let reply = format!("HTTP/2.0 200 OK\nETag: \"full\"\n\n{full_page}");
    for at in 2..=101 {
        fake.raw_response(at, 0, &reply, "");
    }
    let check = fake.sink().changed(&pr(), &Etags::default());
    let comments = check.comments.unwrap();
    assert!(comments.needs_threads);
    assert_eq!(comments.pages.len(), 100);
    assert!(comments.pages.iter().all(|page| page.has_comments));
    assert_eq!(comments.pages[99].number, 100);
    assert_eq!(comments.pages[99].etag.as_deref(), Some("\"full\""));
    assert_eq!(fake.get("count"), "101\n");
    assert!(
        fake.get("101.args")
            .ends_with("comments?per_page=100&page=100\n")
    );
}

#[test]
fn comparison_reports_restored_threads_as_updated_after_an_incomplete_read() {
    let known = wire_comment(HEAD, 1, Value::Null, Value::Null);
    let restored = wire_comment(HEAD, 2, Value::Null, Value::Null);
    let mut known_thread = wire_thread("KNOWN", "LINE", json!(1), &[known]);
    let restored_thread = wire_thread("RESTORED", "LINE", json!(2), &[restored]);
    let before = response(&[known_thread.clone(), Value::Null], None);
    let before = parse_page(before.to_string().as_bytes()).unwrap().threads;
    assert!(!before.complete);

    let after = response(&[known_thread.clone(), restored_thread.clone()], None);
    let after = parse_page(after.to_string().as_bytes()).unwrap().threads;
    assert_eq!(
        compare_threads(&before, &after),
        ThreadChanges {
            new_comments: 0,
            updated: true,
        }
    );

    known_thread["comments"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(wire_comment(
            HEAD,
            3,
            Value::Null,
            json!({"fullDatabaseId":"1"}),
        ));
    let after = response(&[known_thread, restored_thread], None);
    let after = parse_page(after.to_string().as_bytes()).unwrap().threads;
    assert_eq!(
        compare_threads(&before, &after),
        ThreadChanges {
            new_comments: 1,
            updated: true,
        }
    );
}

#[test]
fn comparison_reports_restored_comments_in_unknown_threads_as_updated() {
    let root = wire_comment(HEAD, 1, Value::Null, Value::Null);
    let reply = wire_comment(HEAD, 2, Value::Null, json!({"fullDatabaseId":"1"}));
    let partial = wire_thread("UNKNOWN", "LINE", json!(1), &[root.clone(), Value::Null]);
    let complete = wire_thread("UNKNOWN", "LINE", json!(1), &[root, reply]);
    let before = parse_page(response(&[partial], None).to_string().as_bytes())
        .unwrap()
        .threads;
    let after = parse_page(response(&[complete], None).to_string().as_bytes())
        .unwrap()
        .threads;
    assert!(!before.complete);
    assert_eq!(before.threads[0].rootless, Rootless::Unknown);
    assert!(after.complete);
    assert_eq!(
        compare_threads(&before, &after),
        ThreadChanges {
            new_comments: 0,
            updated: true,
        }
    );
}

#[test]
fn compares_comments_by_node_id_and_only_banners_visible_changes() {
    let published = Comment {
        id: "published".into(),
        database_id: Some(10),
        ..Comment::default()
    };
    let pending = Comment {
        id: "pending".into(),
        pending: true,
        ..Comment::default()
    };
    let mut before = threads(vec![Thread {
        id: "thread".into(),
        comments: vec![published.clone(), pending.clone()],
        ..Thread::default()
    }]);
    before.pending_review = true;
    let unchanged = ThreadChanges::default();
    let updated = ThreadChanges {
        updated: true,
        ..unchanged
    };
    let new = ThreadChanges {
        new_comments: 1,
        ..unchanged
    };

    let mut after = before.clone();
    let thread = &mut after.threads[0];
    thread.outdated = true;
    thread.can_reply = true;
    thread.anchor = Some(CommentAnchor {
        path: "renamed.txt".into(),
        start: None,
        side: Side::Right,
        end: 21,
    });
    thread.comments[0].edited = true;
    thread.comments[0].can_edit = true;
    thread.comments[0].can_delete = true;
    thread.comments[0].database_id = None;
    thread.comments[1].body = "Changed pending body".into();
    thread.comments.push(Comment {
        id: "extra pending".into(),
        ..pending.clone()
    });
    thread.comments.reverse();
    assert_eq!(compare_threads(&before, &after), unchanged);

    let mut after = before.clone();
    after.threads[0].comments.push(Comment {
        id: "new reply".into(),
        is_reply: true,
        author: Some(before.viewer.clone()),
        ..published.clone()
    });
    assert_eq!(compare_threads(&before, &after), new);
    after.threads[0].truncated = true;
    assert_eq!(compare_threads(&before, &after), unchanged);

    let mut after = before.clone();
    after.threads[0].comments[1].pending = false;
    assert_eq!(compare_threads(&before, &after), new);

    for edit in ["body", "minimized", "reason", "resolved", "pending review"] {
        let mut after = before.clone();
        let thread = &mut after.threads[0];
        match edit {
            "body" => thread.comments[0].body = "New body".into(),
            "minimized" => thread.comments[0].minimized = true,
            "reason" => thread.comments[0].minimized_reason = Some("spam".into()),
            "resolved" => thread.resolved = true,
            "pending review" => after.pending_review = false,
            _ => unreachable!(),
        }
        assert_eq!(compare_threads(&before, &after), updated, "{edit}");
    }
    for removal in ["published", "pending", "thread"] {
        let mut after = before.clone();
        if removal == "thread" {
            after.threads.clear();
        } else {
            after.threads[0]
                .comments
                .retain(|comment| comment.id != removal);
        }
        assert_eq!(compare_threads(&before, &after), updated, "{removal}");
        after.complete = false;
        assert_eq!(compare_threads(&before, &after), unchanged, "{removal}");
        after.complete = true;
        let mut truncated = before.clone();
        truncated.threads[0].truncated = true;
        assert_eq!(compare_threads(&truncated, &after), unchanged, "{removal}");
    }
}

#[test]
fn config_checks_comment_refresh_minutes() {
    for input in ["", "[comments]"] {
        assert_eq!(Config::parse(input).unwrap().comments.refresh_minutes, 3);
    }
    for minutes in [0, 12, 1440] {
        let config = Config::parse(&format!("[comments]\nrefresh_minutes = {minutes}")).unwrap();
        assert_eq!(config.comments.refresh_minutes, minutes);
    }
    for invalid in ["-1", "1441", "1.5", "\"3\""] {
        assert!(Config::parse(&format!("[comments]\nrefresh_minutes = {invalid}")).is_err());
    }
}

#[test]
fn gh_posts_review_and_reply_bodies_only_on_stdin() {
    let fake = FakeGh::new();
    let sink = fake.sink();
    let comments = [
        NewComment {
            path: "file.txt".into(),
            side: Side::Right,
            line: 3,
            start: Some((Side::Right, 3)),
            body: "本文\nfirst".into(),
        },
        NewComment {
            path: "other.txt".into(),
            side: Side::Right,
            line: 9,
            start: Some((Side::Left, 9)),
            body: "range".into(),
        },
    ];
    for (at, event, expected) in [
        (1, ReviewEvent::Comment, "COMMENT"),
        (2, ReviewEvent::Approve, "APPROVE"),
        (3, ReviewEvent::RequestChanges, "REQUEST_CHANGES"),
    ] {
        fake.response(at, 0, json!({"id": at}), "");
        assert_eq!(
            sink.submit(&pr(), HEAD, event, "まとめ", &comments)
                .unwrap(),
            Some(at as u64)
        );
        assert_eq!(
            fake.get(&format!("{at}.args")).lines().collect::<Vec<_>>(),
            [
                "api",
                "--hostname",
                "example.test",
                "-X",
                "POST",
                "repos/owner/repo/pulls/24/reviews",
                "--input",
                "-"
            ]
        );
        assert_eq!(
            fake.input(at),
            json!({
                "commit_id":HEAD, "event":expected, "body":"まとめ",
                "comments":[
                    {"path":"file.txt","side":"RIGHT","line":3,"body":"本文\nfirst"},
                    {"path":"other.txt","side":"RIGHT","line":9,"start_side":"LEFT","start_line":9,"body":"range"}
                ]
            })
        );
    }
    fake.response(4, 0, json!({"node_id": "posted-reply"}), "");
    assert_eq!(
        sink.reply(&pr(), u64::MAX, "返信").unwrap().as_deref(),
        Some("posted-reply")
    );
    assert_eq!(
        fake.get("4.args").lines().collect::<Vec<_>>(),
        [
            "api",
            "--hostname",
            "example.test",
            "-X",
            "POST",
            "repos/owner/repo/pulls/24/comments/18446744073709551615/replies",
            "--input",
            "-"
        ]
    );
    assert_eq!(fake.input(4), json!({"body":"返信"}));
}

#[test]
fn gh_preflight_and_compare_decode_remote_state() {
    let fake = FakeGh::new();
    let sink = fake.sink();
    fake.preflight(1, HEAD, true);
    assert_eq!(
        sink.preflight(&pr()).unwrap(),
        Preflight {
            head: HEAD.into(),
            pending_review: true
        }
    );
    let args = fake.get("1.args");
    assert!(args.starts_with("api\n--hostname\nexample.test\ngraphql\n-f\nquery="));
    assert!(args.contains("headRefOid"));
    assert!(args.contains("reviews(states: PENDING, first: 1) { totalCount }"));
    assert!(args.ends_with("-f\nowner=owner\n-f\nname=repo\n-F\nnumber=24\n"));
    for (at, state, expected) in [
        (2, "ahead", CompareStatus::Descendant),
        (3, "identical", CompareStatus::Descendant),
        (4, "behind", CompareStatus::NotDescendant),
        (5, "diverged", CompareStatus::NotDescendant),
    ] {
        fake.response(at, 0, json!({"status":state}), "");
        assert_eq!(sink.compare(&pr(), OLD, HEAD).unwrap(), expected);
        assert_eq!(
            fake.get(&format!("{at}.args")),
            format!("api\n--hostname\nexample.test\nrepos/owner/repo/compare/{OLD}...{HEAD}\n")
        );
    }
    fake.response(6, 0, json!({"status":"unknown"}), "");
    assert!(sink.compare(&pr(), OLD, HEAD).is_err());
    fake.response(7, 1, json!({}), "gh: connection failure");
    assert!(sink.compare(&pr(), OLD, HEAD).is_err());
}

#[test]
fn gh_classifies_and_redacts_rejection_uncertain_delivery_and_missing_program() {
    let fake = FakeGh::new();
    let sink = fake.sink();
    for (at, diagnostic) in [
        (1, "gh: validation failed ghp_private777 (HTTP 422)"),
        (2, "gh: server error ghp_private777 (HTTP 503)"),
        (3, "gh: request timed out: ghp_private777"),
        (4, "gh: connection reset ghp_private777"),
        (5, "gh: unknown failure near fake HTTP 422 ghp_private777"),
    ] {
        fake.response(at, 1, json!({}), diagnostic);
        let error = sink.reply(&pr(), 1, "reply").unwrap_err();
        assert!(error.to_string().contains("ghp_…"));
        assert!(!error.to_string().contains("private777"));
        if at == 1 {
            assert!(matches!(error, SendError::Rejected { status: 422, .. }));
        } else {
            assert!(matches!(error, SendError::Unknown { .. }));
        }
    }
    fs::remove_file(&fake.gh.program).unwrap();
    assert!(matches!(
        sink.reply(&pr(), 1, "reply"),
        Err(SendError::Other(_))
    ));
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
    let root_id = "18446744073709551615";
    let mut root_comment = wire_comment(&fixture.head, 2, json!({"login":"author"}), Value::Null);
    root_comment["fullDatabaseId"] = json!(root_id);
    let reply_to = json!({"fullDatabaseId":root_id});
    let mut pending_reply = wire_comment(&fixture.head, 7, Value::Null, reply_to.clone());
    pending_reply["state"] = json!("PENDING");
    let mut first = wire_thread(
        "LINE",
        "LINE",
        json!(2),
        &[
            Value::Null,
            wire_comment(&fixture.base, 6, Value::Null, reply_to.clone()),
            root_comment,
            wire_comment(&fixture.base, 5, json!({"login":"reply"}), reply_to),
            pending_reply,
        ],
    );
    first["viewerCanResolve"] = json!(true);
    first["viewerCanUnresolve"] = json!(false);
    first["viewerCanReply"] = json!(true);
    let mut second = wire_thread(
        "FILE",
        "FILE",
        json!(4),
        &[wire_comment(&fixture.base, 3, Value::Null, Value::Null)],
    );
    second["viewerCanResolve"] = json!(false);
    second["viewerCanUnresolve"] = json!(true);
    let third = wire_thread(
        "NO-LINE",
        "LINE",
        Value::Null,
        &[wire_comment(&fixture.head, 9, Value::Null, Value::Null)],
    );
    let unknown = wire_thread(
        "UNKNOWN",
        "NEW_SUBJECT_TYPE",
        json!(3),
        &[wire_comment(&fixture.head, 10, Value::Null, Value::Null)],
    );
    let cursor = "opaque==";
    let repeated_error = "Partial GitHub reply ghp_example_token";
    let mut first_page = response(&[first], Some(cursor));
    first_page["data"]["repository"]["pullRequest"]["author"] = json!({"login":"pr-author"});
    first_page["data"]["repository"]["pullRequest"]["reviews"] = json!({"totalCount": 0});
    first_page["errors"] = json!([{"message": repeated_error, "path": ["first"]}]);
    fs::write(root.join("page-one"), first_page.to_string()).unwrap();
    let mut missing = wire_thread("ghp_missing_connection_token", "FILE", Value::Null, &[]);
    missing["comments"] = Value::Null;
    let mut pending_root = wire_comment(&fixture.head, 8, Value::Null, Value::Null);
    pending_root["state"] = json!("PENDING");
    let pending_thread = wire_thread("PENDING", "LINE", json!(1), &[pending_root]);
    let mut partial = response(
        &[second, Value::Null, third, missing, unknown, pending_thread],
        None,
    );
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
  *'reviewThreads(first: 50, after: $cursor)'*'viewerCanResolve viewerCanUnresolve viewerCanReply'*'comments(first: 100)'*'fullDatabaseId state'*'replyTo { fullDatabaseId }'*) ;;
  *) exit 2 ;;
esac
case "$#:$6" in
  12:*'author { login } reviews(states: PENDING, first: 1) { totalCount }'*) ;;
  14:*'reviews(states: PENDING'*) exit 9 ;;
  14:*) ;;
  *) exit 9 ;;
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
    assert_eq!(threads.author.as_deref(), Some("pr-author"));
    assert!(threads.pending_review);
    let line = &threads.threads[0];
    assert!(line.can_resolve);
    assert!(line.can_reply);
    assert!(!line.can_unresolve);
    assert_eq!(line.anchor.as_ref().unwrap().start, Some((Side::Left, 1)));
    assert_eq!(line.commit.as_deref(), Some(fixture.head.as_str()));
    assert_eq!(
        line.comments
            .iter()
            .map(|comment| comment.database_id)
            .collect::<Vec<_>>(),
        [Some(u64::MAX), Some(5), Some(6)]
    );
    assert_eq!(line.comments[2].author, None);
    assert_eq!(line.comments[2].reply_to, Some(u64::MAX));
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

fn draft_comment(id: &str, commit: &str, line: u32) -> Draft {
    Draft::Comment {
        id: id.into(),
        commit: commit.into(),
        body: id.into(),
        created_at: String::new(),
        anchor: CommentAnchor {
            path: "file.txt".into(),
            start: None,
            side: Side::Right,
            end: line,
        },
    }
}

fn draft_reply(id: &str, reply_to: u64) -> Draft {
    Draft::Reply {
        id: id.into(),
        reply_to,
        body: id.into(),
        created_at: String::new(),
    }
}

#[test]
fn plans_replies_then_oldest_reviews_and_places_summary_last() {
    let temp = tempfile::tempdir().unwrap();
    let mut drafts = Drafts::load(&dirs(temp.path()), &pr()).unwrap();
    for draft in [
        draft_comment("head", HEAD, 2),
        draft_reply("first reply", 42),
        draft_comment("old", OLD, 1),
        draft_comment("gone", "gone", 2),
        draft_reply("missing root", 99),
        draft_comment("outside", HEAD, 3),
        draft_reply("second reply", 42),
    ] {
        drafts.add(draft).unwrap();
    }
    let versions = [OLD.into(), HEAD.into()];
    let mut selection = SendSelection {
        event: ReviewEvent::Approve,
        summary: "summary",
        loaded_head: HEAD,
        versions: &versions,
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, anchor| anchor.end <= 2,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    let preflight = Preflight {
        head: HEAD.into(),
        pending_review: false,
    };
    let plan = plan_send(&drafts, &selection, &preflight).unwrap();
    assert_eq!(plan.unsendable, ["gone", "missing root", "outside"]);
    assert!(matches!(
        plan.steps.as_slice(),
        [
            Step::Reply { id: first, .. }, Step::Reply { id: second, .. },
            Step::Review { commit: old, event: ReviewEvent::Comment, body: empty, ids: old_ids, carries_summary: false, .. },
            Step::Review { commit: head, event: ReviewEvent::Approve, body: summary, ids: head_ids, carries_summary: true, .. },
        ] if first == "first reply" && second == "second reply" && old == OLD && head == HEAD
            && empty.is_empty() && summary == "summary" && old_ids == &["old"] && head_ids == &["head"]
    ));
    selection.event = ReviewEvent::Comment;
    selection.empty_comment_fallback = true;
    let plan = plan_send(&drafts, &selection, &preflight).unwrap();
    assert!(matches!(
        &plan.steps[2..], [
            Step::Review { body: fallback, event: ReviewEvent::Comment, .. },
            Step::Review { body: summary, event: ReviewEvent::Comment, carries_summary: true, .. }
        ] if fallback == "Comments on 1111111" && summary == "summary"
    ));
    drafts.remove("head");
    drafts.remove("old");
    let live = Preflight {
        head: OLD.into(),
        pending_review: false,
    };
    let plan = plan_send(&drafts, &selection, &live).unwrap();
    assert!(matches!(plan.steps.last(), Some(Step::Review {
        commit, event: ReviewEvent::Comment, body, comments, ids, carries_summary: true
    }) if commit == OLD && body == "summary" && comments.is_empty() && ids.is_empty()));
    selection.summary = "";
    let plan = plan_send(&drafts, &selection, &live).unwrap();
    assert_eq!(plan.steps.len(), 2);
    assert!(
        plan.steps
            .iter()
            .all(|step| matches!(step, Step::Reply { .. }))
    );
    selection.event = ReviewEvent::RequestChanges;
    assert!(plan_send(&drafts, &selection, &preflight).is_ok());
    selection.summary = "summary";
    let plan = plan_send(&drafts, &selection, &preflight).unwrap();
    assert!(matches!(plan.steps.last(), Some(Step::Review {
        commit, event: ReviewEvent::RequestChanges, comments, ..
    }) if commit == HEAD && comments.is_empty()));
}

#[test]
fn send_blocks_pending_moved_approvals_and_unconfirmed_comment_ancestry() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let versions = [fixture.head.clone()];
    let mut selection = SendSelection {
        event: ReviewEvent::Comment,
        summary: "summary",
        loaded_head: &fixture.head,
        versions: &versions,
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    for (event, live, pending, compare, expected) in [
        (
            ReviewEvent::Comment,
            fixture.head.as_str(),
            true,
            None,
            Some(Blocked::PendingReview),
        ),
        (
            ReviewEvent::Approve,
            OLD,
            false,
            None,
            Some(Blocked::HeadMoved),
        ),
        (
            ReviewEvent::RequestChanges,
            OLD,
            false,
            None,
            Some(Blocked::HeadMoved),
        ),
        (
            ReviewEvent::Comment,
            OLD,
            false,
            Some((0, "diverged")),
            Some(Blocked::HeadMoved),
        ),
        (
            ReviewEvent::RequestChanges,
            fixture.head.as_str(),
            false,
            None,
            Some(Blocked::EmptySummary),
        ),
        (ReviewEvent::Comment, OLD, false, Some((0, "ahead")), None),
    ] {
        let fake = FakeGh::new();
        let dirs = dirs(fake.temp.path());
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        drafts
            .add(draft_comment("draft", &fixture.head, 2))
            .unwrap();
        drafts.save().unwrap();
        fake.preflight(1, live, pending);
        if let Some((exit, status)) = compare {
            fake.response(2, exit, json!({"status":status}), "");
        }
        fake.ok(3);
        selection.event = event;
        selection.summary = if expected == Some(Blocked::EmptySummary) {
            "  "
        } else {
            "summary"
        };
        let result = send(
            &fake.sink(),
            &mut drafts,
            &selection,
            &review,
            &mut HashSet::new(),
        );
        if let Some(expected) = expected {
            assert!(matches!(result.stopped, Some(Stopped::Blocked(actual)) if actual == expected));
            assert_eq!(
                fake.get("count").trim(),
                if compare.is_some() { "2" } else { "1" }
            );
            assert_eq!(result.sent, 0);
            let persisted = Drafts::load(&dirs, &pr()).unwrap();
            assert_eq!(persisted.count(), 1);
            assert_eq!(persisted.review_body(), None);
        } else {
            assert!(result.stopped.is_none(), "{result:?}");
            assert_eq!(result.sent, 1);
            assert_eq!(fake.get("count").trim(), "3");
            assert_eq!(fake.input(3)["commit_id"], fixture.head);
            assert_eq!(Drafts::load(&dirs, &pr()).unwrap().count(), 0);
        }
    }
}

#[test]
fn send_reports_a_failed_ancestry_lookup_as_a_failure_not_a_push() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let versions = [fixture.head.clone()];
    let selection = SendSelection {
        event: ReviewEvent::Comment,
        summary: "summary",
        loaded_head: &fixture.head,
        versions: &versions,
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    let fake = FakeGh::new();
    let dirs = dirs(fake.temp.path());
    let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
    drafts
        .add(draft_comment("draft", &fixture.head, 2))
        .unwrap();
    drafts.save().unwrap();
    fake.preflight(1, OLD, false);
    fake.response(2, 1, json!({"status":"unavailable"}), "");
    fake.ok(3);
    let result = send(
        &fake.sink(),
        &mut drafts,
        &selection,
        &review,
        &mut HashSet::new(),
    );
    assert!(matches!(
        result.stopped,
        Some(Stopped::Send(SendError::Other(_)))
    ));
    assert_eq!(result.sent, 0);
    assert_eq!(fake.get("count").trim(), "2");
    assert_eq!(Drafts::load(&dirs, &pr()).unwrap().count(), 1);
}

#[test]
fn send_saves_each_acknowledged_step_and_stops_before_the_next_review() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let versions = [fixture.base.clone(), fixture.head.clone()];
    let selection = SendSelection {
        event: ReviewEvent::Approve,
        summary: "summary",
        loaded_head: &fixture.head,
        versions: &versions,
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    for scenario in [
        "moved",
        "failure",
        "cleared summary",
        "rejected",
        "pending after 422",
        "success",
    ] {
        let fake = FakeGh::new();
        let dirs = dirs(fake.temp.path());
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        let summary = if scenario == "cleared summary" {
            drafts.set_review_body("old summary");
            ""
        } else {
            "summary"
        };
        let selection = SendSelection {
            summary,
            ..selection
        };
        for draft in [
            draft_comment("head", &fixture.head, 2),
            draft_reply("reply", 42),
            draft_comment("old", &fixture.base, 2),
        ] {
            drafts.add(draft).unwrap();
        }
        drafts.save().unwrap();
        fake.put(
            "drafts-path",
            format!(
                "{}\n",
                dirs.state
                    .join("drafts/example.test/owner/repo/pr-24.json")
                    .display()
            ),
        );
        fake.put(
            "expected-ref",
            format!(
                "{}\n",
                fixture
                    .repo
                    .git_dir
                    .join(comment_ref(&fixture.base))
                    .display()
            ),
        );
        fake.preflight(1, &fixture.head, false);
        fake.ok(2);
        match scenario {
            "failure" | "cleared summary" => fake.response(3, 1, json!({}), "gh: lost connection"),
            "rejected" | "pending after 422" => {
                fake.response(3, 1, json!({}), "gh: validation failed (HTTP 422)");
                fake.preflight(4, &fixture.head, scenario == "pending after 422");
            }
            _ => {
                fake.ok(3);
                fake.preflight(
                    4,
                    if scenario == "moved" {
                        HEAD
                    } else {
                        &fixture.head
                    },
                    false,
                );
                fake.ok(5);
            }
        }
        let result = send(
            &fake.sink(),
            &mut drafts,
            &selection,
            &review,
            &mut HashSet::new(),
        );
        let prior = |at| serde_json::from_str::<Value>(&fake.get(&format!("{at}.drafts"))).unwrap();
        assert_eq!(fake.input(2), json!({"body":"reply"}));
        assert_eq!(fake.get("2.ref").trim(), fixture.base);
        assert_eq!(prior(2)["drafts"].as_array().unwrap().len(), 3);
        assert_eq!(prior(2)["review"]["body"], summary);
        assert_eq!(prior(2)["review"]["event"], "APPROVE");
        assert_eq!(
            prior(3)["drafts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|draft| draft["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["head", "old"]
        );
        assert_eq!(fake.input(3)["commit_id"], fixture.base);
        assert_eq!(fake.input(3)["event"], "COMMENT");
        assert_eq!(fake.input(3)["body"], "");
        let persisted = Drafts::load(&dirs, &pr()).unwrap();
        match scenario {
            "moved" => {
                assert!(matches!(
                    result.stopped,
                    Some(Stopped::Blocked(Blocked::HeadMoved))
                ));
                assert_eq!(result.sent, 2);
                assert_eq!(fake.get("count").trim(), "4");
                assert_eq!(persisted.count(), 1);
            }
            "failure" | "cleared summary" => {
                assert!(matches!(
                    result.stopped,
                    Some(Stopped::Send(SendError::Unknown { .. }))
                ));
                assert_eq!(result.sent, 1);
                assert_eq!(fake.get("count").trim(), "3");
                assert_eq!(persisted.count(), 2);
                assert!(persisted.unconfirmed("old").is_some());
                assert!(persisted.unconfirmed("head").is_none());
                assert_eq!(persisted.review_event(), Some(ReviewEvent::Approve));
                let live = Preflight {
                    head: fixture.head.clone(),
                    pending_review: false,
                };
                assert_eq!(
                    plan_send(&persisted, &selection, &live),
                    Err(Blocked::UnconfirmedDrafts),
                );
                let comment = SendSelection {
                    event: ReviewEvent::Comment,
                    ..selection
                };
                let plan = plan_send(&persisted, &comment, &live).unwrap();
                assert_eq!(plan.unsendable, ["old"]);
            }
            "rejected" | "pending after 422" => {
                assert_eq!(
                    result.rejected_commit.as_deref(),
                    Some(fixture.base.as_str())
                );
                assert_eq!(fake.get("count").trim(), "4");
                if scenario == "rejected" {
                    assert!(matches!(
                        result.stopped,
                        Some(Stopped::Send(SendError::Rejected { status: 422, .. }))
                    ));
                } else {
                    assert!(matches!(
                        result.stopped,
                        Some(Stopped::Blocked(Blocked::PendingReview))
                    ));
                }
                assert_eq!(result.sent, 1);
                assert_eq!(persisted.count(), 2);
            }
            _ => {
                assert!(result.stopped.is_none(), "{result:?}");
                assert_eq!(result.sent, 3);
                assert_eq!(result.reviews_sent, 2);
                assert_eq!(fake.get("count").trim(), "5");
                assert_eq!(prior(5)["drafts"].as_array().unwrap().len(), 1);
                assert_eq!(fake.input(5)["event"], "APPROVE");
                assert_eq!(fake.input(5)["body"], "summary");
                assert_eq!(persisted.count(), 0);
            }
        }
        assert_eq!(
            persisted.review_body(),
            (scenario != "success").then_some(summary)
        );
    }
}

#[test]
fn uncertain_reply_is_saved_and_excluded_from_the_next_send_plan() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let fake = FakeGh::new();
    let dirs = dirs(fake.temp.path());
    let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
    drafts.add(draft_reply("uncertain", 42)).unwrap();
    drafts.add(draft_reply("unattempted", 42)).unwrap();
    fake.preflight(1, &fixture.head, false);
    fake.response(2, 1, json!({}), "gh: lost connection");
    let selection = SendSelection {
        event: ReviewEvent::Comment,
        summary: "",
        loaded_head: &fixture.head,
        versions: &[],
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    let result = send(
        &fake.sink(),
        &mut drafts,
        &selection,
        &review,
        &mut HashSet::new(),
    );
    assert!(matches!(
        result.stopped,
        Some(Stopped::Send(SendError::Unknown { .. }))
    ));
    drop(drafts);
    let persisted = Drafts::load(&dirs, &pr()).unwrap();
    assert!(persisted.unconfirmed("uncertain").is_some());
    assert!(persisted.unconfirmed("unattempted").is_none());
    let plan = plan_send(
        &persisted,
        &selection,
        &Preflight {
            head: fixture.head.clone(),
            pending_review: false,
        },
    )
    .unwrap();
    assert_eq!(plan.unsendable, ["uncertain"]);
    assert!(matches!(plan.steps.as_slice(), [Step::Reply { id, .. }] if id == "unattempted"));
}

#[test]
fn identical_replies_do_not_reuse_acknowledged_or_already_matched_comments() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    for (first_acknowledged, receipt, first_posted, last_posted, remaining) in [
        (true, None, 1, 1, 1),
        (true, Some("reply-1"), 1, 1, 1),
        (true, Some("reply-1"), 2, 2, 0),
        (false, None, 1, 1, 1),
        (false, None, 1, 2, 0),
    ] {
        let fake = FakeGh::new();
        let dirs = dirs(fake.temp.path());
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        for id in ["first", "second"] {
            drafts.add(draft_reply(id, 42)).unwrap();
            assert!(drafts.edit(id, "same body"));
        }
        fake.preflight(1, &fixture.head, false);
        if first_acknowledged {
            fake.response(2, 0, json!({"node_id": receipt}), "");
            fake.response(3, 1, json!({}), "gh: lost connection");
        } else {
            fake.response(2, 1, json!({}), "gh: lost connection");
            fake.preflight(3, &fixture.head, false);
            fake.response(4, 1, json!({}), "gh: lost connection");
        }
        let selection = SendSelection {
            event: ReviewEvent::Comment,
            summary: "",
            loaded_head: &fixture.head,
            versions: &[],
            reply_roots: &HashSet::from([42]),
            in_hunk: &|_, _| true,
            comment_baseline: None,
            empty_comment_fallback: false,
        };
        for _ in 0..if first_acknowledged { 1 } else { 2 } {
            let result = send(
                &fake.sink(),
                &mut drafts,
                &selection,
                &review,
                &mut HashSet::new(),
            );
            assert!(matches!(
                result.stopped,
                Some(Stopped::Send(SendError::Unknown { .. }))
            ));
        }
        drop(drafts);
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        let posted = threads(vec![Thread {
            comments: (first_posted..=last_posted)
                .rev()
                .map(|number| Comment {
                    id: format!("reply-{number}"),
                    database_id: Some(number),
                    author: Some("viewer".into()),
                    body: "same body".into(),
                    created_at: "2026-12-04T08:00:00Z".into(),
                    reply_to: Some(42),
                    is_reply: true,
                    ..Comment::default()
                })
                .collect(),
            ..Thread::default()
        }]);
        drafts.reconcile_at(&posted, std::time::SystemTime::UNIX_EPOCH);
        assert_eq!(drafts.count(), remaining);
        if remaining > 0 {
            drafts.save().unwrap();
            drop(drafts);
            let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
            assert!(!drafts.reconcile_at(&posted, std::time::SystemTime::UNIX_EPOCH));
            assert_eq!(drafts.count(), 1);
        }
    }
}

#[test]
fn a_review_receipt_excludes_its_comments_from_the_unknown_review() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let fake = FakeGh::new();
    let dirs = dirs(fake.temp.path());
    let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
    drafts
        .add(draft_comment("prior", &fixture.base, 2))
        .unwrap();
    drafts
        .add(draft_comment("uncertain", &fixture.head, 2))
        .unwrap();
    drafts.edit("prior", "same body");
    drafts.edit("uncertain", "same body");
    fake.preflight(1, &fixture.head, false);
    fake.response(2, 0, json!({"id": 55}), "");
    fake.response(3, 1, json!({}), "gh: lost connection");
    let versions = [fixture.base.clone(), fixture.head.clone()];
    let selection = SendSelection {
        event: ReviewEvent::Comment,
        summary: "",
        loaded_head: &fixture.head,
        versions: &versions,
        reply_roots: &HashSet::new(),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    let result = send(
        &fake.sink(),
        &mut drafts,
        &selection,
        &review,
        &mut HashSet::new(),
    );
    assert_eq!(result.reviews_sent, 1);
    assert!(matches!(
        result.stopped,
        Some(Stopped::Send(SendError::Unknown { .. }))
    ));
    drop(drafts);
    let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
    let Draft::Comment { anchor, .. } = drafts.iter().next().unwrap() else {
        panic!("expected a comment");
    };
    let posted = |review_id| Comment {
        id: format!("comment-{review_id}"),
        review_database_id: Some(review_id),
        author: Some("viewer".into()),
        body: "same body".into(),
        created_at: "2026-12-04T08:00:00Z".into(),
        original_commit: Some(fixture.head.clone()),
        ..Comment::default()
    };
    let mut observed = threads(vec![Thread {
        anchor: Some(anchor.clone()),
        comments: vec![posted(55)],
        ..Thread::default()
    }]);
    assert!(!drafts.reconcile_at(&observed, std::time::SystemTime::UNIX_EPOCH));
    assert!(drafts.unconfirmed("uncertain").is_some());
    observed.threads[0].comments = vec![posted(56)];
    assert!(drafts.reconcile_at(&observed, std::time::SystemTime::UNIX_EPOCH));
    assert_eq!(drafts.count(), 0);
}

#[test]
fn uncertain_review_blocks_the_summary_and_event_until_rewritten_or_confirmed() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    for (comment_count, complete_baseline) in [
        (0, None),
        (1, None),
        (2, None),
        (1, Some(true)),
        (1, Some(false)),
    ] {
        let incomplete_baseline = complete_baseline == Some(false);
        let baseline = complete_baseline.map(|complete| {
            let mut snapshot = threads(if complete {
                vec![Thread {
                    comments: vec![Comment {
                        id: "existing".into(),
                        created_at: "2000-01-01T00:00:00Z".into(),
                        ..Comment::default()
                    }],
                    ..Thread::default()
                }]
            } else {
                Vec::new()
            });
            snapshot.complete = complete;
            CommentBaseline::from_threads(&snapshot)
        });
        let fake = FakeGh::new();
        let dirs = dirs(fake.temp.path());
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        if comment_count > 0 {
            drafts
                .add(draft_comment("linked", &fixture.head, 2))
                .unwrap();
        }
        if comment_count > 1 {
            drafts
                .add(draft_comment("linked-not-visible", &fixture.head, 3))
                .unwrap();
        }
        fake.preflight(1, &fixture.head, false);
        fake.preflight(2, &fixture.head, false);
        fake.response(3, 1, json!({}), "gh: lost connection");
        let selection = SendSelection {
            event: ReviewEvent::Approve,
            summary: "Summary",
            loaded_head: &fixture.head,
            versions: std::slice::from_ref(&fixture.head),
            reply_roots: &HashSet::new(),
            in_hunk: &|_, _| true,
            comment_baseline: baseline.as_ref(),
            empty_comment_fallback: false,
        };
        let result = send(
            &fake.sink(),
            &mut drafts,
            &selection,
            &review,
            &mut HashSet::new(),
        );
        assert!(matches!(
            result.stopped,
            Some(Stopped::Send(SendError::Unknown { .. }))
        ));
        drop(drafts);
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        assert!(drafts.review_is_unconfirmed());
        assert_eq!(drafts.review_body(), Some("Summary"));
        assert_eq!(drafts.review_event(), Some(ReviewEvent::Approve));
        let live = Preflight {
            head: fixture.head.clone(),
            pending_review: false,
        };
        if comment_count > 0 {
            for event in [ReviewEvent::Approve, ReviewEvent::RequestChanges] {
                assert_eq!(
                    plan_send(&drafts, &SendSelection { event, ..selection }, &live),
                    Err(Blocked::UnconfirmedDrafts)
                );
            }
        }
        let comment = SendSelection {
            event: ReviewEvent::Comment,
            ..selection
        };
        let plan = plan_send(&drafts, &comment, &live).unwrap();
        assert!(plan.steps.is_empty());
        let mut posted = threads(Vec::new());
        if comment_count > 0 {
            let started =
                chrono::DateTime::parse_from_rfc3339(drafts.unconfirmed("linked").unwrap())
                    .unwrap()
                    .to_utc();
            let mut missing = drafts.clone();
            assert!(
                !missing.reconcile_at(&posted, (started + chrono::TimeDelta::seconds(119)).into())
            );
            assert!(missing.review_is_unconfirmed());
            assert_eq!(
                missing.reconcile_at(&posted, (started + chrono::TimeDelta::minutes(2)).into()),
                !incomplete_baseline
            );
            assert_eq!(missing.unconfirmed("linked").is_some(), incomplete_baseline);
            assert_eq!(missing.review_is_unconfirmed(), incomplete_baseline);
            assert_eq!(missing.review_body(), Some("Summary"));
            assert_eq!(missing.review_event(), Some(ReviewEvent::Approve));
            assert_eq!(missing.count(), comment_count);
            if incomplete_baseline {
                assert_eq!(
                    plan_send(&missing, &selection, &live),
                    Err(Blocked::UnconfirmedDrafts)
                );
                assert!(
                    plan_send(&missing, &comment, &live)
                        .unwrap()
                        .steps
                        .is_empty()
                );
            } else {
                assert!(
                    !plan_send(&missing, &selection, &live)
                        .unwrap()
                        .steps
                        .is_empty()
                );
            }
            let mut deleted = drafts.clone();
            assert!(deleted.remove("linked"));
            assert_eq!(deleted.remove("linked-not-visible"), comment_count > 1);
            assert!(
                deleted.reconcile_at(&posted, (started + chrono::TimeDelta::minutes(2)).into())
            );
            assert!(deleted.review_is_unconfirmed());
            assert_eq!(deleted.review_body(), Some("Summary"));
            assert_eq!(deleted.review_event(), Some(ReviewEvent::Approve));
            let draft = drafts.iter().next().unwrap();
            let Draft::Comment {
                commit,
                anchor,
                body,
                ..
            } = draft
            else {
                panic!("expected a comment");
            };
            posted.threads.push(Thread {
                path: anchor.path.clone(),
                anchor: Some(anchor.clone()),
                comments: vec![Comment {
                    author: Some(posted.viewer.clone()),
                    original_commit: Some(commit.clone()),
                    body: body.clone(),
                    created_at: drafts.unconfirmed("linked").unwrap().into(),
                    ..Comment::default()
                }],
                ..Thread::default()
            });
            posted.complete = false;
            assert!(
                !drafts.reconcile_at(&posted, (started + chrono::TimeDelta::minutes(3)).into())
            );
            posted.complete = true;
            assert!(drafts.reconcile_at(&posted, std::time::SystemTime::UNIX_EPOCH));
            assert_eq!(drafts.count(), 0);
            assert_eq!(drafts.review_body(), None);
            assert_eq!(drafts.review_event(), None);
        } else {
            assert!(!drafts.reconcile_at(
                &posted,
                std::time::SystemTime::now() + std::time::Duration::from_secs(600)
            ));
            drafts.set_review("Rewritten", ReviewEvent::Comment);
            assert!(!drafts.review_is_unconfirmed());
            assert_eq!(drafts.review_body(), Some("Rewritten"));
        }
    }
}

#[test]
fn an_unknown_comment_only_review_confirms_its_entire_group() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    for commit in [&fixture.head, &fixture.base] {
        let fake = FakeGh::new();
        let dirs = dirs(fake.temp.path());
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        drafts.add(draft_comment("visible", commit, 2)).unwrap();
        drafts.add(draft_comment("also-sent", commit, 3)).unwrap();
        fake.preflight(1, &fixture.head, false);
        fake.response(2, 1, json!({}), "gh: lost connection");
        let selection = SendSelection {
            event: if commit == &fixture.head {
                ReviewEvent::Comment
            } else {
                ReviewEvent::Approve
            },
            summary: "",
            loaded_head: &fixture.head,
            versions: std::slice::from_ref(commit),
            reply_roots: &HashSet::new(),
            in_hunk: &|_, _| true,
            comment_baseline: None,
            empty_comment_fallback: false,
        };
        let result = send(
            &fake.sink(),
            &mut drafts,
            &selection,
            &review,
            &mut HashSet::new(),
        );
        assert!(matches!(
            result.stopped,
            Some(Stopped::Send(SendError::Unknown { .. }))
        ));
        drop(drafts);
        let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
        assert!(!drafts.review_is_unconfirmed());
        let Draft::Comment { anchor, body, .. } = drafts.iter().next().unwrap() else {
            panic!("expected a line comment");
        };
        let after = threads(vec![Thread {
            path: anchor.path.clone(),
            anchor: Some(anchor.clone()),
            comments: vec![Comment {
                author: Some("viewer".into()),
                original_commit: Some(commit.clone()),
                body: body.clone(),
                created_at: drafts.unconfirmed("visible").unwrap().into(),
                ..Comment::default()
            }],
            ..Thread::default()
        }]);
        if commit == &fixture.base {
            assert_eq!(fake.input(2)["event"], "COMMENT");
            assert_eq!(fake.input(2)["body"], "");
            let started =
                chrono::DateTime::parse_from_rfc3339(drafts.unconfirmed("visible").unwrap())
                    .unwrap()
                    .to_utc();
            let late = (started + chrono::TimeDelta::minutes(3)).into();
            let mut returned = drafts.clone();
            assert!(returned.reconcile_at(&threads(Vec::new()), late));
            assert!(!returned.has_unconfirmed());
            assert_eq!(returned.count(), 2);
            returned.save().unwrap();
            drop(returned);
            let mut returned = Drafts::load(&dirs, &pr()).unwrap();
            let mut edited = returned.clone();
            assert!(edited.edit("also-sent", "Edited after the grace period"));
            assert!(returned.reconcile_at(&after, late));
            assert_eq!(returned.count(), 0);
            assert!(edited.reconcile_at(&after, late));
            assert_eq!(edited.count(), 1);
            assert!(matches!(
                edited.iter().next(),
                Some(Draft::Comment { id, body, .. }) if id == "also-sent" && body == "Edited after the grace period",
            ));
        }
        assert!(drafts.reconcile_at(&after, std::time::SystemTime::UNIX_EPOCH));
        assert_eq!(drafts.count(), 0);
        assert_eq!(
            drafts.review_event(),
            (commit == &fixture.base).then_some(ReviewEvent::Approve)
        );
    }
}

#[test]
fn sending_an_empty_comment_summary_clears_a_previous_review_draft() {
    let fixture = Fixture::new();
    let review = fixture.review(&fixture.head);
    let fake = FakeGh::new();
    let dirs = dirs(fake.temp.path());
    let mut drafts = Drafts::load(&dirs, &pr()).unwrap();
    drafts.set_review("old summary", ReviewEvent::Approve);
    drafts.add(draft_reply("reply", 42)).unwrap();
    drafts.save().unwrap();
    fake.preflight(1, &fixture.head, false);
    fake.ok(2);
    let selection = SendSelection {
        event: ReviewEvent::Comment,
        summary: "",
        loaded_head: &fixture.head,
        versions: &[],
        reply_roots: &HashSet::from([42]),
        in_hunk: &|_, _| true,
        comment_baseline: None,
        empty_comment_fallback: false,
    };
    let result = send(
        &fake.sink(),
        &mut drafts,
        &selection,
        &review,
        &mut HashSet::new(),
    );
    assert!(result.stopped.is_none());
    let persisted = Drafts::load(&dirs, &pr()).unwrap();
    assert_eq!(persisted.review_body(), None);
    assert_eq!(persisted.review_event(), None);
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
        can_reply: false,
        comments: vec![Comment {
            database_id: Some(10),
            author: Some("author".into()),
            body: "This line".into(),
            created_at: "2026-12-04T00:00:00Z".into(),
            original_commit: Some(commit.into()),
            diff_hunk: "@@ -1,2 +1,2 @@\n first\n-old\n+anchor\n\\ No newline at end of file"
                .into(),
            reply_to: None,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn threads(threads: Vec<Thread>) -> Threads {
    Threads {
        viewer: "viewer".into(),
        author: None,
        pending_review: false,
        complete: true,
        missing_threads: false,
        unread_thread_comments: Default::default(),
        threads,
    }
}

#[test]
fn placement_keeps_pending_root_indices_but_excludes_them_from_counts() {
    let fixture = Fixture::new();
    let submitted = thread(&fixture.head, Side::Right);
    let mut pending = submitted.clone();
    pending.comments[0].pending = true;
    pending.can_resolve = true;
    assert!(!pending.can_toggle_resolution());
    let mut resolved = submitted.clone();
    resolved.resolved = true;
    let threads = threads(vec![pending, submitted, resolved]);
    let placed = place(
        &threads,
        &fixture.timeline(&fixture.head),
        &fixture.review(&fixture.head),
        &fixture.base,
        &[(&fixture.head, b"file.txt")],
    )
    .unwrap();
    assert_eq!(placed.threads.len(), 3);
    assert_eq!(placed.threads[0].columns, [true]);
    assert_eq!((placed.unresolved, placed.resolved), (1, 1));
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
