use std::fs;
use std::path::Path;

use hunk_review_core::config::Dirs;
use hunk_review_core::i18n::{init, t, t_args, t_plural};
use hunk_review_core::interdiff::Note;

#[test]
fn configured_locale_and_overrides_apply_to_public_lookups() {
    let root = tempfile::tempdir().unwrap();
    let dirs = Dirs {
        config: root.path().join("config"),
        state: root.path().join("state"),
        cache: root.path().join("cache"),
    };
    let locales = dirs.config.join("locales");
    fs::create_dir_all(&locales).unwrap();
    fs::write(
        locales.join("ja.json"),
        r#"{
            "cleanup.closed": "クローズ済み",
            "pr.invalid_host": "{host} は不正",
            "proc.timeout": "{wrong} が時間切れ"
        }"#,
    )
    .unwrap();

    assert_eq!(t("cleanup.closed"), "Closed");
    assert_eq!(t("comments.file"), "file");
    let summary = |n| {
        t_plural(
            "cleanup.summary",
            n,
            &[("marks", &0), ("drafts", &1), ("refs", &2)],
        )
    };
    assert_eq!(summary(1), "Cleaned 1 worktree, marks 0, drafts 1, refs 2");
    assert_eq!(summary(2), "Cleaned 2 worktrees, marks 0, drafts 1, refs 2");
    init("ja_JP.UTF-8", &dirs);
    init("en", &dirs);

    assert_eq!(t("cleanup.closed"), "クローズ済み");
    assert_eq!(t("cleanup.merged"), "マージ済み");
    assert_eq!(t("comments.file"), "ファイル");
    assert_eq!(
        t(Note::PreviousVersionUnavailable.message_key()),
        "前回の版なし"
    );
    assert_eq!(
        t_args("pr.invalid_host", &[("host", &"host.test")]),
        "host.test は不正"
    );
    assert_eq!(
        t_args("proc.timeout", &[("command", &"git")]),
        "git が時間切れ"
    );
    assert_eq!(
        summary(1),
        "掃除 worktree 1 件、印 0 件、下書き 1 件、ref 2 件"
    );
}

#[test]
fn messages_live_in_catalogs() {
    fn visit(dir: &Path, excluded: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, excluded);
            } else if path.as_path() != excluded && path.extension().is_some_and(|ext| ext == "rs")
            {
                let source = fs::read_to_string(&path).unwrap();
                let mut in_block_comment = false;
                for (line_no, line) in source.lines().enumerate() {
                    let line = line.trim();
                    if line.starts_with("/*") {
                        in_block_comment = true;
                    }
                    if in_block_comment {
                        in_block_comment = !line.contains("*/");
                        continue;
                    }
                    // Ignore line comments, but keep // inside quoted messages (e.g. URLs).
                    let code = line.split_once("//").map_or(line, |(prefix, _)| {
                        if prefix.matches('"').count() % 2 == 0 {
                            prefix
                        } else {
                            line
                        }
                    });
                    assert!(
                        !code.chars().any(|ch| matches!(ch,
                            '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
                        )),
                        "{}:{}: {code}",
                        path.display(),
                        line_no + 1
                    );
                }
            }
        }
    }
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let excluded = core.join("src/i18n.rs");
    visit(&core.join("src"), &excluded);
    visit(&core.join("../app/src"), &excluded);
}
