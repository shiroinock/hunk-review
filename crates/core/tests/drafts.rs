use std::fs;
use std::io::Read;

use hunk_review_core::comments::{CommentAnchor, Side};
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
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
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
