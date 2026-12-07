use std::fs;
use std::io::Read;
use std::time::{Duration, SystemTime};

use hunk_review_core::comments::{Comment, CommentAnchor, ReviewEvent, Side, Thread, Threads};
use hunk_review_core::config::Dirs;
use hunk_review_core::drafts::{Draft, Drafts};
use hunk_review_core::pr::PrRef;
use serde_json::{Value, json};

#[test]
fn edits_both_kinds_and_preserves_unknown_fields_with_an_atomic_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = Dirs {
        config: temp.path().join("config"),
        cache: temp.path().join("cache"),
        state: temp.path().join("state"),
    };
    let pr = PrRef {
        host: "github.com".into(),
        owner: "o".into(),
        repo: "r".into(),
        number: 58,
    };
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let empty = Drafts::load(&dirs, &pr).unwrap();
    assert_eq!(empty.count(), 0);
    assert_eq!(empty.review_body(), None);
    assert!(!path.exists());
    drop(empty);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut document = json!({
        "version": 1,
        "pr": {"host":"github.com", "owner":"o", "repo":"r", "number":58, "future":1},
        "drafts": [
            {"kind":"comment","id":"first","commit":"abc","path":"app.rb","side":"RIGHT","line":22,
             "startSide":"LEFT","startLine":20,"body":"原文","createdAt":"2026-12-04T10:00:00Z","future":{"a":true}},
            {"kind":"reply","id":"second","replyTo":u64::MAX,"body":"返信","createdAt":"2026-12-04T10:00:01Z","future":null}
        ],
        "review":{"body":"まとめ","future":[1,2]},
        "future":["outside"]
    });
    let original = document.to_string();
    fs::write(&path, &original).unwrap();
    let mut old_file = fs::File::open(&path).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    assert_eq!(drafts.count(), 2);
    let by_commit = drafts.by_commit();
    assert_eq!(by_commit.len(), 1);
    assert!(matches!(by_commit["abc"][0], Draft::Comment { anchor, .. }
        if anchor.start == Some((Side::Left, 20)) && anchor.end == 22));
    assert!(matches!(
        drafts.iter().nth(1),
        Some(Draft::Reply {
            reply_to: u64::MAX,
            ..
        })
    ));
    assert!(drafts.edit("first", "変更"));
    assert!(drafts.edit("second", "返信を編集"));
    assert!(!drafts.edit("missing", ""));
    drafts.set_review_body("新しいまとめ");
    drafts.save().unwrap();
    let mut original_from_handle = String::new();
    old_file.read_to_string(&mut original_from_handle).unwrap();
    assert_eq!(original_from_handle, original);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
    document["drafts"][0]["body"] = json!("変更");
    document["drafts"][1]["body"] = json!("返信を編集");
    document["review"]["body"] = json!("新しいまとめ");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        document
    );

    assert!(drafts.remove("second"));
    assert!(!drafts.remove("second"));
    drafts.clear_review();
    let anchor = CommentAnchor {
        path: "app.rb".into(),
        start: None,
        side: Side::Right,
        end: 1,
    };
    let comment = Draft::comment("abc".into(), anchor, "追加".into()).unwrap();
    let reply = Draft::reply(42, "追加の返信".into()).unwrap();
    assert_ne!(comment.id(), reply.id());
    assert!(comment.id().starts_with("d-"));
    drafts.add(comment.clone()).unwrap();
    assert!(drafts.add(comment).is_err());
    drafts.add(reply).unwrap();
    drafts.save().unwrap();
    let persisted: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(persisted.get("review").is_none());
    assert_eq!(persisted["drafts"][1]["kind"], "comment");
    assert!(persisted["drafts"][1].get("startSide").is_none());
    assert!(persisted["drafts"][1].get("startLine").is_none());
    assert_eq!(persisted["drafts"][2]["kind"], "reply");
    assert_eq!(Drafts::load(&dirs, &pr).unwrap().count(), 3);
}

fn fixture() -> (tempfile::TempDir, Dirs, PrRef) {
    let temp = tempfile::tempdir().unwrap();
    let dirs = Dirs {
        config: temp.path().join("config"),
        cache: temp.path().join("cache"),
        state: temp.path().join("state"),
    };
    let pr = PrRef {
        host: "github.com".into(),
        owner: "o".into(),
        repo: "r".into(),
        number: 58,
    };
    (temp, dirs, pr)
}

#[test]
fn malformed_optional_review_fields_are_ignored_without_losing_drafts() {
    let (_temp, dirs, pr) = fixture();
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut document = json!({
        "version": 1,
        "pr": pr,
        "drafts": [
            {"kind":"reply","id":"reply","replyTo":42,"body":"reply",
             "createdAt":"2026-12-04T10:00:00Z","unconfirmedGroup": {}}
        ],
        "review": {
            "body": "summary", "event": 42, "unconfirmedGroup": false,
            "unconfirmedDrafts": ["reply", 42], "future": true
        }
    });
    fs::write(&path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    assert_eq!(drafts.count(), 1);
    assert_eq!(drafts.review_body(), Some("summary"));
    assert_eq!(drafts.review_event(), None);
    drafts.save().unwrap();
    document["drafts"][0]
        .as_object_mut()
        .unwrap()
        .remove("unconfirmedGroup");
    let review = document["review"].as_object_mut().unwrap();
    for key in ["event", "unconfirmedGroup", "unconfirmedDrafts"] {
        review.remove(key);
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
        document
    );
}

#[test]
fn draft_lock_is_nonblocking_and_shared_by_writer_clones() {
    let (_temp, dirs, pr) = fixture();
    let mut writer = Drafts::load(&dirs, &pr).unwrap();
    writer.set_review("summary", ReviewEvent::RequestChanges);
    writer.save().unwrap();
    let mut reader = Drafts::load(&dirs, &pr).unwrap();
    assert!(writer.writable());
    assert!(reader.writable());
    assert!(!reader.owns_lock());
    reader.begin_write().unwrap();
    assert!(!reader.writable());
    assert!(reader.lock_error().is_none());
    assert_eq!(reader.review_event(), Some(ReviewEvent::RequestChanges));
    reader.set_review("stale", ReviewEvent::Approve);
    assert!(reader.save().is_err());
    let clone = writer.clone();
    drop(writer);
    reader.begin_write().unwrap();
    assert!(!reader.writable());
    drop(clone);
    let mut reopened = Drafts::load(&dirs, &pr).unwrap();
    assert!(reopened.writable());
    assert_eq!(reopened.review_body(), Some("summary"));
    reopened.clear_review();
    reopened.save().unwrap();
    assert_eq!(Drafts::load(&dirs, &pr).unwrap().review_event(), None);
}

#[test]
fn an_empty_read_creates_nothing_and_the_first_writer_claims_the_lock() {
    let (_temp, dirs, pr) = fixture();
    let mut first = Drafts::load(&dirs, &pr).unwrap();
    let mut second = Drafts::load(&dirs, &pr).unwrap();
    assert!(first.writable() && second.writable());
    assert!(!dirs.state.exists());
    first.begin_write().unwrap();
    assert!(first.owns_lock());
    second.begin_write().unwrap();
    assert!(!second.writable());
    first.set_review("latest", ReviewEvent::Comment);
    first.save().unwrap();
    drop(first);
    assert!(second.begin_write().unwrap());
    assert!(second.owns_lock());
    assert_eq!(second.review_body(), Some("latest"));
    drop(second);
    let reopened = Drafts::load(&dirs, &pr).unwrap();
    assert!(!reopened.owns_lock());
    let mut next = Drafts::load(&dirs, &pr).unwrap();
    next.begin_write().unwrap();
    assert!(next.owns_lock());
    assert_eq!(reopened.review_body(), Some("latest"));
}

#[test]
fn a_stale_unlocked_snapshot_cannot_overwrite_a_newer_save() {
    let (_temp, dirs, pr) = fixture();
    let mut stale = Drafts::load(&dirs, &pr).unwrap();
    let mut writer = Drafts::load(&dirs, &pr).unwrap();
    writer.set_review_body("new");
    writer.save().unwrap();
    drop(writer);
    stale.set_review_body("stale");
    assert!(stale.save().is_err());
    stale.begin_write().unwrap();
    assert_eq!(stale.review_body(), Some("new"));
}

#[test]
fn a_lock_open_error_still_loads_readable_drafts() {
    let (_temp, dirs, pr) = fixture();
    let mut writer = Drafts::load(&dirs, &pr).unwrap();
    writer.set_review_body("saved");
    writer.save().unwrap();
    drop(writer);
    let lock = dirs.state.join("drafts/github.com/o/r/pr-58.json.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let mut reader = Drafts::load(&dirs, &pr).unwrap();
    assert_eq!(reader.review_body(), Some("saved"));
    assert!(reader.writable());
    assert!(reader.lock_error().is_none());
    assert!(reader.begin_write().is_err());
    assert!(!reader.writable());
    assert!(reader.lock_error().is_some());
    assert!(reader.save().is_err());
    fs::remove_dir(lock).unwrap();
    let mut writer = Drafts::load(&dirs, &pr).unwrap();
    writer.begin_write().unwrap();
    assert!(!reader.begin_write().unwrap());
    assert!(!reader.writable());
    assert!(reader.lock_error().is_none());
}

#[test]
fn a_replaced_writer_lock_does_not_let_a_stale_window_save() {
    let (_temp, dirs, pr) = fixture();
    let mut first = Drafts::load(&dirs, &pr).unwrap();
    first.set_review_body("first");
    first.save().unwrap();
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json.lock");
    fs::remove_file(path).unwrap();
    assert!(first.owns_lock());

    let mut next = Drafts::load(&dirs, &pr).unwrap();
    next.set_review_body("next");
    next.save().unwrap();
    assert!(first.save().is_err());
    assert!(!first.writable());
    assert!(first.lock_error().is_some());
    drop(next);

    assert!(first.begin_write().unwrap());
    assert!(first.owns_lock());
    assert_eq!(first.review_body(), Some("next"));
}

#[test]
fn an_error_reading_lock_metadata_preserves_the_held_lock() {
    let (_temp, dirs, pr) = fixture();
    let parent = dirs.state.join("drafts/github.com/o/r");
    let backup = parent.with_extension("backup");
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    drafts.begin_write().unwrap();
    fs::rename(&parent, &backup).unwrap();
    fs::write(&parent, "not a directory").unwrap();
    drafts.check_writer_lock();
    assert!(drafts.owns_lock());
    assert!(!drafts.writable());
    assert!(drafts.begin_write_now().is_err());
    let error = drafts.lock_error().unwrap();
    assert!(error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotADirectory)
    }));
    assert!(drafts.owns_lock());
    fs::remove_file(&parent).unwrap();
    fs::rename(backup, parent).unwrap();
    let mut other = Drafts::load(&dirs, &pr).unwrap();
    other.begin_write_now().unwrap();
    assert!(!other.owns_lock());
    assert!(!drafts.begin_write_now().unwrap());
    assert!(drafts.writable());
}

#[test]
fn malformed_document_during_writer_reload_reports_a_load_error() {
    use hunk_review_core::i18n::t_args;

    let (_temp, dirs, pr) = fixture();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{").unwrap();

    let expected = t_args("drafts.load", &[("path", &path.display())]);
    let error = drafts.begin_write().unwrap_err();
    assert!(error.to_string().starts_with(&expected));
    assert_eq!(drafts.lock_error().unwrap().to_string(), expected);
    assert!(!drafts.owns_lock());
}

#[test]
fn an_overdue_summary_only_needs_a_startup_read_if_it_has_linked_drafts() {
    let (_temp, dirs, pr) = fixture();
    let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let reply = Draft::reply(42, "reply".into()).unwrap();
    let id = reply.id().to_owned();
    drafts.add(reply).unwrap();
    drafts.set_review("summary", ReviewEvent::Approve);
    drafts
        .mark_unconfirmed(std::slice::from_ref(&id), started)
        .unwrap();
    drafts.save().unwrap();
    drop(drafts);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["review"]["unconfirmed"] = document["drafts"][0]["unconfirmed"].clone();
    document["drafts"][0]["unconfirmed"] = json!("2099-01-01T00:00:00Z");
    fs::write(&path, document.to_string()).unwrap();
    let deadline = started + Duration::from_secs(120);
    let drafts = Drafts::load(&dirs, &pr).unwrap();
    assert!(!drafts.has_overdue_confirmation(deadline));
    document["review"]["unconfirmedDrafts"] = json!([id]);
    fs::write(&path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    assert!(drafts.has_overdue_confirmation(deadline));
    assert!(drafts.remove(&id));
    assert!(!drafts.has_overdue_confirmation(deadline));
}

#[test]
fn writer_reload_validates_the_stored_pr_against_the_canonical_pr() {
    let (_temp, dirs, pr) = fixture();
    let mut writer = Drafts::load(&dirs, &pr).unwrap();
    writer.set_review_body("first version");
    writer.save().unwrap();
    drop(writer);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["pr"]["owner"] = json!("O");
    fs::write(&path, document.to_string()).unwrap();
    let mut reader = Drafts::load(&dirs, &pr).unwrap();
    document["review"]["body"] = json!("second version");
    fs::write(&path, document.to_string()).unwrap();

    assert!(reader.begin_write().unwrap());
    assert!(reader.owns_lock());
    assert_eq!(reader.pr(), &pr);
    assert_eq!(reader.review_body(), Some("second version"));
}

#[test]
fn a_waiting_summary_stays_unconfirmed_after_its_draft_was_deleted() {
    let (_temp, dirs, pr) = fixture();
    let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let draft = Draft::reply(42, "reply".into()).unwrap();
    let id = draft.id().to_owned();
    drafts.add(draft).unwrap();
    drafts.set_review("summary", ReviewEvent::Approve);
    drafts.save().unwrap();
    drop(drafts);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["review"]["unconfirmed"] =
        json!(chrono::DateTime::<chrono::Utc>::from(started).to_rfc3339());
    document["review"]["unconfirmedDrafts"] = json!([id]);
    fs::write(path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    assert!(drafts.remove(&id));
    assert!(drafts.needs_confirmation_read(started + Duration::from_secs(119)));
    assert!(!drafts.needs_confirmation_read(started + Duration::from_secs(120)));
    assert!(drafts.reconcile_at(
        &Threads {
            viewer: "viewer".into(),
            author: None,
            pending_review: false,
            complete: true,
            missing_threads: false,
            unread_thread_comments: Default::default(),
            threads: Vec::new(),
        },
        started + Duration::from_secs(120),
    ));
    assert!(drafts.review_is_unconfirmed());
    assert_eq!(drafts.review_body(), Some("summary"));
    assert_eq!(drafts.review_event(), Some(ReviewEvent::Approve));
}

#[test]
fn reconciles_unconfirmed_drafts_against_fresh_comments_once_each() {
    let (_temp, dirs, pr) = fixture();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let started = chrono::DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
        .unwrap()
        .timestamp();
    let started = SystemTime::UNIX_EPOCH + Duration::from_secs(started.try_into().unwrap());
    let anchor = CommentAnchor {
        path: "app.rb".into(),
        side: Side::Right,
        start: None,
        end: 22,
    };
    let mut ids = Vec::new();
    for draft in [
        Draft::comment(
            "ABC".into(),
            anchor.clone(),
            "Line 1\r\nLine 2  \r\n".into(),
        )
        .unwrap(),
        Draft::comment("ABC".into(), anchor.clone(), "Line 1\nLine 2".into()).unwrap(),
        Draft::reply(42, "reply".into()).unwrap(),
        Draft::reply(42, "cutoff".into()).unwrap(),
        Draft::reply(42, "too old".into()).unwrap(),
        Draft::reply(42, "pending".into()).unwrap(),
        Draft::reply(42, "different author".into()).unwrap(),
        Draft::reply(99, "different root".into()).unwrap(),
        Draft::comment("DEF".into(), anchor.clone(), "Line 1\nLine 2".into()).unwrap(),
        Draft::comment(
            "ABC".into(),
            CommentAnchor {
                side: Side::Left,
                ..anchor.clone()
            },
            "Line 1\nLine 2".into(),
        )
        .unwrap(),
    ] {
        ids.push(draft.id().to_owned());
        drafts.add(draft).unwrap();
    }
    drafts.mark_unconfirmed(&ids, started).unwrap();
    drafts.save().unwrap();
    drop(drafts);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut legacy = Drafts::load(&dirs, &pr).unwrap();
    for draft in document["drafts"].as_array_mut().unwrap() {
        draft["unconfirmedAfter"] = json!("2026-12-04T08:00:00Z");
    }
    fs::write(path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    assert_eq!(
        Drafts::load(&dirs, &pr).unwrap().unconfirmed(&ids[0]),
        Some("2026-12-04T10:00:00Z")
    );
    let posted = Comment {
        author: Some("Viewer".into()),
        created_at: "2026-12-04T08:00:01Z".into(),
        original_commit: Some("abc".into()),
        body: "Line 1\nLine 2\n".into(),
        ..Comment::default()
    };
    let reply = |body: &str| Comment {
        body: body.into(),
        reply_to: Some(42),
        is_reply: true,
        ..posted.clone()
    };
    let mut threads = Threads {
        viewer: "viewer".into(),
        author: None,
        complete: false,
        missing_threads: false,
        unread_thread_comments: Default::default(),
        pending_review: false,
        threads: vec![Thread {
            anchor: Some(anchor),
            comments: vec![
                posted.clone(),
                reply("reply"),
                Comment {
                    created_at: "2026-12-04T08:00:00Z".into(),
                    ..reply("cutoff")
                },
                Comment {
                    created_at: "2026-12-04T07:59:59Z".into(),
                    ..reply("too old")
                },
                Comment {
                    pending: true,
                    ..reply("pending")
                },
                Comment {
                    author: Some("other".into()),
                    ..reply("different author")
                },
                reply("different root"),
            ],
            ..Thread::default()
        }],
    };
    assert!(!drafts.reconcile_at(&threads, std::time::SystemTime::UNIX_EPOCH));
    threads.complete = true;
    threads.pending_review = true;
    assert!(!drafts.reconcile_at(&threads, std::time::SystemTime::UNIX_EPOCH));
    assert!(drafts.has_unconfirmed());
    threads.pending_review = false;
    assert!(legacy.reconcile_at(&threads, started + Duration::from_secs(120)));
    assert!(!legacy.iter().any(|draft| draft.id() == ids[3]));
    assert!(drafts.reconcile_at(&threads, started + Duration::from_secs(120)));
    assert_eq!(
        drafts.iter().map(Draft::id).collect::<Vec<_>>(),
        ids.iter()
            .enumerate()
            .filter(|(index, _)| ![0, 2].contains(index))
            .map(|(_, id)| id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(!drafts.has_unconfirmed());
    assert!(!drafts.reconcile_at(&threads, std::time::SystemTime::UNIX_EPOCH));
}

#[test]
fn reconciliation_ignores_known_replies_but_can_match_a_new_reply_in_the_same_second() {
    let (_temp, dirs, pr) = fixture();
    let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let draft = Draft::reply(42, "same body".into()).unwrap();
    let id = draft.id().to_owned();
    drafts.add(draft).unwrap();
    drafts
        .mark_unconfirmed(std::slice::from_ref(&id), started)
        .unwrap();
    drafts.save().unwrap();
    drop(drafts);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["drafts"][0]["unconfirmedAfter"] = json!("2026-12-04T08:00:00Z");
    fs::write(&path, document.to_string()).unwrap();
    let mut legacy = Drafts::load(&dirs, &pr).unwrap();
    document["drafts"][0]["unconfirmedAfterIds"] = json!(["old-reply"]);
    fs::write(&path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();

    let reply = |node: &str| Comment {
        id: node.into(),
        author: Some("viewer".into()),
        created_at: "2026-12-04T08:00:00Z".into(),
        body: "same body".into(),
        reply_to: Some(42),
        is_reply: true,
        ..Comment::default()
    };
    let mut threads = Threads {
        viewer: "viewer".into(),
        author: None,
        pending_review: false,
        complete: true,
        missing_threads: false,
        unread_thread_comments: Default::default(),
        threads: vec![Thread {
            comments: vec![reply("old-reply")],
            ..Thread::default()
        }],
    };
    assert!(!drafts.reconcile_at(&threads, started));
    assert!(drafts.unconfirmed(&id).is_some());
    threads.threads[0].comments.push(reply("new-reply"));
    assert!(!legacy.reconcile_at(&threads, started));
    assert!(legacy.unconfirmed(&id).is_some());
    assert!(drafts.reconcile_at(&threads, started));
    assert_eq!(drafts.count(), 0);
}

#[test]
fn reconciliation_waits_for_full_threads_and_the_two_minute_grace_period() {
    let (_temp, dirs, pr) = fixture();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    let anchor = CommentAnchor {
        path: "file".into(),
        start: None,
        side: Side::Right,
        end: 2,
    };
    let mut ids = Vec::new();
    for draft in [
        Draft::comment("abc".into(), anchor.clone(), "comment".into()).unwrap(),
        Draft::reply(1, "reply".into()).unwrap(),
        Draft::reply(2, "missing".into()).unwrap(),
        Draft::reply(3, "invalid marker".into()).unwrap(),
    ] {
        ids.push(draft.id().to_owned());
        drafts.add(draft).unwrap();
    }
    drafts.mark_unconfirmed(&ids, started).unwrap();
    drafts.save().unwrap();
    drop(drafts);
    let path = dirs.state.join("drafts/github.com/o/r/pr-58.json");
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    document["drafts"][3]["unconfirmed"] = json!(12345);
    fs::write(&path, document.to_string()).unwrap();
    let mut drafts = Drafts::load(&dirs, &pr).unwrap();
    let mut threads = Threads {
        viewer: "viewer".into(),
        author: None,
        pending_review: false,
        complete: true,
        missing_threads: false,
        unread_thread_comments: Default::default(),
        threads: vec![Thread {
            path: anchor.path.clone(),
            anchor: Some(anchor),
            truncated: true,
            comments: vec![Comment {
                database_id: Some(1),
                ..Comment::default()
            }],
            ..Thread::default()
        }],
    };
    assert!(drafts.reconcile_at(&threads, started + Duration::from_secs(119)));
    for id in &ids[..3] {
        assert!(drafts.unconfirmed(id).is_some());
    }
    assert!(drafts.unconfirmed(&ids[3]).is_none());
    let grace_elapsed = started + Duration::from_secs(120);
    assert!(drafts.reconcile_at(&threads, grace_elapsed));
    assert!(drafts.unconfirmed(&ids[0]).is_none());
    assert!(drafts.unconfirmed(&ids[1]).is_some());
    assert!(drafts.unconfirmed(&ids[2]).is_none());
    assert!(drafts.needs_confirmation_read(started + Duration::from_secs(119)));
    assert!(!drafts.needs_confirmation_read(grace_elapsed));
    threads.threads[0].comments.push(Comment {
        body: "reply".into(),
        author: Some("viewer".into()),
        reply_to: Some(1),
        is_reply: true,
        created_at: drafts.unconfirmed(&ids[1]).unwrap().into(),
        ..Comment::default()
    });
    assert!(drafts.reconcile_at(&threads, grace_elapsed));
    assert!(!drafts.iter().any(|draft| draft.id() == ids[1]));
    assert!(!drafts.has_unconfirmed());
    assert_eq!(drafts.count(), 3);
}
