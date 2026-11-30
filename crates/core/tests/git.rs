//! The cache clone, the fetch, the diff and the rows, against real git: a repository made here
//! stands in for GitHub (`refs/pull/1/head` included), fetched over `file://`.
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::config::Dirs;
use hunk_review_core::hunk::{LineKind, Status};
use hunk_review_core::marks::{MarkTarget, Marks, Progress, progress};
use hunk_review_core::pr::PrInfo;
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{FetchVia, Git, Repo, base_ref, head_ref};
use hunk_review_core::session::{FileView, load_file};

/// git for making the fixture (not the code under test): no user settings, a fixed author.
fn fixture_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(["-c", "init.defaultBranch=main", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git が無い");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(dir: &Path, path: &str, content: impl AsRef<[u8]>) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn numbered(n: usize, change: impl Fn(usize) -> Option<String>) -> String {
    (1..=n)
        .map(|i| change(i).unwrap_or_else(|| format!("const line{i} = {i};")) + "\n")
        .collect()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    dirs: Dirs,
    origin: PathBuf,
    info: PrInfo,
}

fn fixture() -> Fixture {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    fixture_git(&origin, &["init", "--quiet"]);
    write(&origin, "src/a.ts", numbered(60, |_| None));
    write(&origin, "old.rb", "def a\n  1\nend\n\ndef b\n  2\nend\n");
    write(&origin, "del.txt", "gone\n");
    write(&origin, "bin.dat", b"\x00\x01\x02");
    write(&origin, "日本.txt", "一\n二\n三\n");
    write(&origin, "crlf.txt", "a\r\nb\r\nc\r\n");
    write(&origin, "no-eol.txt", "x\ny");
    symlink("src/a.ts", origin.join("link")).unwrap();
    symlink("src/a.ts", origin.join("same-content")).unwrap();
    write(&origin, "mode-only", "no content change\n");
    fixture_git(&origin, &["add", "-A"]);
    fixture_git(&origin, &["commit", "--quiet", "-m", "base"]);
    let fork = fixture_git(&origin, &["rev-parse", "HEAD"]);

    fixture_git(&origin, &["switch", "--quiet", "-c", "feat"]);
    write(
        &origin,
        "src/a.ts",
        numbered(60, |i| match i {
            5 => Some("const line5 = 'five';".into()),
            50 => Some("const line50 = 50;\nconst added = true;".into()),
            _ => None,
        }),
    );
    // The PR's attributes must not hide its change to src/a.ts, nor make crlf.txt binary.
    write(&origin, ".gitattributes", "*.ts -diff\ncrlf.txt binary\n");
    std::fs::remove_file(origin.join("old.rb")).unwrap();
    write(&origin, "new.rb", "def a\n  1\nend\n\ndef b\n  3\nend\n");
    std::fs::remove_file(origin.join("del.txt")).unwrap();
    write(&origin, "added.txt", "new\nfile\n");
    write(&origin, "bin.dat", b"\x00\x01\x03");
    write(&origin, "日本.txt", "一\n弐\n三\n");
    write(&origin, "crlf.txt", "a\r\nB\r\nc\r\n");
    write(&origin, "no-eol.txt", "x\ny\nz");
    std::fs::remove_file(origin.join("link")).unwrap();
    write(&origin, "link", "now a file\n");
    std::fs::remove_file(origin.join("same-content")).unwrap();
    write(&origin, "same-content", "src/a.ts");
    std::fs::set_permissions(
        origin.join("mode-only"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fixture_git(&origin, &["add", "-A"]);
    fixture_git(&origin, &["commit", "--quiet", "-m", "feat"]);
    let head = fixture_git(&origin, &["rev-parse", "HEAD"]);
    fixture_git(&origin, &["update-ref", "refs/pull/1/head", &head]);

    // main moves on after the fork: its change is not part of the PR.
    fixture_git(&origin, &["switch", "--quiet", "main"]);
    write(&origin, "main-only.txt", "later\n");
    fixture_git(&origin, &["add", "-A"]);
    fixture_git(&origin, &["commit", "--quiet", "-m", "later on main"]);
    let base = fixture_git(&origin, &["rev-parse", "HEAD"]);
    assert_ne!(base, fork);

    let dirs = Dirs {
        config: tmp.path().join("config"),
        cache: tmp.path().join("cache"),
        state: tmp.path().join("state"),
    };
    let info = PrInfo {
        number: 1,
        title: "t".into(),
        url: "u".into(),
        state: "OPEN".into(),
        base_ref_name: "main".into(),
        base_ref_oid: base,
        head_ref_name: "feat".into(),
        head_ref_oid: head,
        is_cross_repository: false,
    };
    Fixture {
        _tmp: tmp,
        dirs,
        origin,
        info,
    }
}

#[test]
fn fetches_diffs_and_lays_out_every_line() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let path = f.dirs.repos().join("example.com/o/r.git");
    let repo = Repo::ensure(&runner, &git, &path).unwrap();
    // No hooks from a template.
    assert!(!path.join("hooks").exists());
    let url = format!("file://{}", f.origin.display());
    repo.fetch(&runner, &git, &url, 1, "main", FetchVia::Anonymous)
        .unwrap();
    repo.check_fetched(&runner, &git, &f.info).unwrap();
    assert!(repo.contains(&runner, &git, &f.info.head_ref_oid, &head_ref(1)));
    assert!(!repo.contains(&runner, &git, &f.info.base_ref_oid, &head_ref(1)));
    assert!(repo.contains(&runner, &git, &f.info.base_ref_oid, &base_ref("main")));

    let mb = repo
        .merge_base(&runner, &git, &f.info.base_ref_oid, &f.info.head_ref_oid)
        .unwrap();
    assert_ne!(mb, f.info.base_ref_oid);
    let files = repo.diff(&runner, &git, &mb, &f.info.head_ref_oid).unwrap();
    let by_path = |p: &str| {
        files.iter().find(|c| c.path() == p).unwrap_or_else(|| {
            panic!(
                "{p} が無い: {:?}",
                files.iter().map(|c| c.path()).collect::<Vec<_>>()
            )
        })
    };
    assert!(files.iter().all(|c| c.path() != "main-only.txt"));
    assert!(matches!(by_path("new.rb").raw.status, Status::Renamed(_)));
    assert_eq!(by_path("new.rb").old_path(), "old.rb");
    assert_eq!(by_path("new.rb").hunks.len(), 1);
    assert_eq!(by_path("del.txt").raw.status, Status::Deleted);
    assert_eq!(by_path("added.txt").raw.status, Status::Added);
    assert_eq!(by_path("link").raw.status, Status::TypeChanged);
    assert_eq!(by_path("same-content").raw.status, Status::TypeChanged);
    assert_eq!(by_path("mode-only").raw.status, Status::Modified);
    assert!(by_path("bin.dat").binary);
    // .gitattributes from the PR is not read: a.ts has its two hunks, crlf.txt is text.
    assert_eq!(by_path("src/a.ts").hunks.len(), 2);
    assert!(!by_path("crlf.txt").binary);

    // Changed contents with no patch hunks still get one hunk covering both sides.
    let mut without_hunks = by_path("src/a.ts").clone();
    without_hunks.hunks.clear();
    let FileView::Text {
        old, new, layout, ..
    } = load_file(&runner, &git, &repo, &without_hunks).unwrap()
    else {
        panic!("expected text for src/a.ts");
    };
    assert_ne!(old.bytes, new.bytes);
    assert_eq!(layout.hunks.len(), 1);
    assert_eq!(layout.rows().len(), old.len() + new.len());

    for change in &files {
        let view = load_file(&runner, &git, &repo, change).unwrap();
        let FileView::Text {
            old, new, layout, ..
        } = view
        else {
            assert_eq!(change.path(), "bin.dat");
            continue;
        };
        let rows = layout.rows();
        let olds: Vec<u32> = rows.iter().filter_map(|r| r.old).collect();
        let news: Vec<u32> = rows.iter().filter_map(|r| r.new).collect();
        assert_eq!(
            olds,
            (0..old.len() as u32).collect::<Vec<_>>(),
            "{}",
            change.path()
        );
        assert_eq!(
            news,
            (0..new.len() as u32).collect::<Vec<_>>(),
            "{}",
            change.path()
        );
        // Context rows show the same text on both sides.
        for r in rows.iter().filter(|r| r.kind == LineKind::Context) {
            assert_eq!(
                old.raw(r.old.unwrap() as usize),
                new.raw(r.new.unwrap() as usize)
            );
        }
        if change.path() == "src/a.ts" {
            // 60 lines of base, line 5 added again changed, and one line added after 50.
            assert_eq!(rows.len(), 60 + 2);
            // Lines far from both hunks (20..40) are there, outside any hunk.
            let outside = rows.iter().filter(|r| r.hunk.is_none()).count();
            // The hunks cover 7 + 6 lines of base.
            assert_eq!(outside, 60 - 7 - 6);
            assert_eq!(layout.hunks[0].header, "@@ -2,7 +2,7 @@");
        }
        if change.path() == "日本.txt" {
            let del = rows.iter().find(|r| r.kind == LineKind::Del).unwrap();
            assert_eq!(old.line(del.old.unwrap() as usize), "二");
        }
        if change.path() == "no-eol.txt" {
            assert_eq!(new.line(new.len() - 1), "z");
        }
        if change.path() == "link" {
            assert_eq!(old.line(0), "src/a.ts");
            assert_eq!(layout.hunks.len(), 1);
        }
        if change.path() == "same-content" {
            assert_eq!(old.bytes, new.bytes);
            assert_eq!(layout.hunks.len(), 1);
        }
        if change.path() == "mode-only" {
            assert!(layout.hunks.is_empty());
        }
    }

    // The worktree: made once, moved on the second call.
    let wt = f.dirs.worktrees().join("example.com/o/r/pr-1");
    repo.worktree(
        &runner,
        &git,
        &f.dirs.worktrees(),
        &wt,
        &f.info.head_ref_oid,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(wt.join("added.txt")).unwrap(),
        "new\nfile\n"
    );
    // Checked out with no attributes: crlf.txt keeps its CRLF bytes.
    assert_eq!(
        std::fs::read(wt.join("crlf.txt")).unwrap(),
        b"a\r\nB\r\nc\r\n"
    );
    repo.worktree(&runner, &git, &f.dirs.worktrees(), &wt, &mb)
        .unwrap();
    assert!(wt.join("del.txt").exists());
    // A checkout cut off midway leaves a lock: the worktree is made again, not stuck.
    std::fs::write(path.join("worktrees/pr-1/index.lock"), "").unwrap();
    repo.worktree(&runner, &git, &f.dirs.worktrees(), &wt, &mb)
        .unwrap();
    // So does a first `worktree add` cut off: its registration is left `locked`.
    std::fs::write(path.join("worktrees/pr-1/locked"), "initializing").unwrap();
    std::fs::write(path.join("worktrees/pr-1/index.lock"), "").unwrap();
    std::fs::remove_file(wt.join("added.txt")).ok();
    repo.worktree(
        &runner,
        &git,
        &f.dirs.worktrees(),
        &wt,
        &f.info.head_ref_oid,
    )
    .unwrap();
    assert!(!wt.join("del.txt").exists());
    // The clone is cleared but the worktree is left: it is made again, not stuck.
    std::fs::remove_dir_all(f.dirs.repos()).unwrap();
    let repo = Repo::ensure(&runner, &git, &path).unwrap();
    repo.fetch(&runner, &git, &url, 1, "main", FetchVia::Anonymous)
        .unwrap();
    repo.worktree(
        &runner,
        &git,
        &f.dirs.worktrees(),
        &wt,
        &f.info.head_ref_oid,
    )
    .unwrap();
    assert!(!wt.join("del.txt").exists());
    // Bases that would nest as refs (`rel`, and later `rel/x` once `rel` is gone) both fetch.
    fixture_git(&f.origin, &["branch", "rel", "main"]);
    repo.fetch(&runner, &git, &url, 1, "rel", FetchVia::Anonymous)
        .unwrap();
    fixture_git(&f.origin, &["branch", "-D", "rel"]);
    fixture_git(&f.origin, &["branch", "rel/x", "main"]);
    repo.fetch(&runner, &git, &url, 1, "rel/x", FetchVia::Anonymous)
        .unwrap();
    assert!(
        repo.worktree(
            &runner,
            &git,
            &f.dirs.worktrees(),
            Path::new("/tmp/elsewhere"),
            &mb
        )
        .is_err()
    );
}

#[test]
fn a_moved_head_is_noticed() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let repo = Repo::ensure(&runner, &git, &f.dirs.repos().join("example.com/o/r.git")).unwrap();
    let url = format!("file://{}", f.origin.display());
    // The PR is force-pushed to another commit after gh answered.
    git_update(&f.origin, &f.info.base_ref_oid);
    repo.fetch(&runner, &git, &url, 1, "main", FetchVia::Anonymous)
        .unwrap();
    assert!(repo.check_fetched(&runner, &git, &f.info).is_err());
}

fn git_update(origin: &Path, oid: &str) {
    fixture_git(origin, &["update-ref", "refs/pull/1/head", oid]);
}

#[test]
fn a_fast_forward_push_is_noticed_too() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let repo = Repo::ensure(&runner, &git, &f.dirs.repos().join("example.com/o/r.git")).unwrap();
    let url = format!("file://{}", f.origin.display());
    fixture_git(&f.origin, &["switch", "--quiet", "feat"]);
    write(&f.origin, "more.txt", "pushed later\n");
    fixture_git(&f.origin, &["add", "-A"]);
    fixture_git(&f.origin, &["commit", "--quiet", "-m", "later"]);
    let later = fixture_git(&f.origin, &["rev-parse", "HEAD"]);
    git_update(&f.origin, &later);
    repo.fetch(&runner, &git, &url, 1, "main", FetchVia::Anonymous)
        .unwrap();
    assert!(repo.check_fetched(&runner, &git, &f.info).is_err());
}

#[test]
fn carries_only_matching_marks_across_push_and_rebase() {
    let mut f = fixture();
    let path = "review.txt";
    let contents = |review: bool, pushed: bool, rebased: bool, duplicated: bool| {
        numbered(100, |i| {
            let line = match i {
                2 if pushed => "const line2 = 2;\ninserted above the first marked hunk",
                11 if rebased => "context changed on main",
                12 if review => "stable edit",
                21 if duplicated => "repeat edited",
                30 | 45 if review => "repeat edited",
                21 | 30 | 45 => "repeat original",
                58 if pushed => "changed again",
                58 if review => "first change",
                72 | 84 if review => "another edit",
                78 if pushed => "joins two hunks",
                97 if pushed => "brand new hunk",
                _ => return None,
            };
            Some(line.into())
        })
    };
    let commit = |text, message| {
        write(&f.origin, path, text);
        fixture_git(&f.origin, &["add", "--", path]);
        fixture_git(&f.origin, &["commit", "--quiet", "-m", message]);
        fixture_git(&f.origin, &["rev-parse", "HEAD"])
    };
    f.info.base_ref_oid = commit(contents(false, false, false, false), "base for review");
    fixture_git(&f.origin, &["switch", "--quiet", "-c", "review"]);
    f.info.head_ref_oid = commit(contents(true, false, false, false), "initial review");
    git_update(&f.origin, &f.info.head_ref_oid);

    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let pr = hunk_review_core::pr::parse("example.com/o/r#1", || unreachable!()).unwrap();
    let repo = Repo::ensure(&runner, &git, &Repo::path(&f.dirs, &pr)).unwrap();
    let url = format!("file://{}", f.origin.display());
    let open = |info: &PrInfo| {
        repo.fetch(&runner, &git, &url, 1, "main", FetchVia::Anonymous)
            .unwrap();
        repo.check_fetched(&runner, &git, info).unwrap();
        let base = repo
            .merge_base(&runner, &git, &info.base_ref_oid, &info.head_ref_oid)
            .unwrap();
        let files = repo.diff(&runner, &git, &base, &info.head_ref_oid).unwrap();
        let change = files.iter().find(|file| file.path() == path).unwrap();
        let FileView::Text { old, layout, .. } = load_file(&runner, &git, &repo, change).unwrap()
        else {
            panic!("{path} が 2 進");
        };
        (old, layout.hunks)
    };
    let (_, first) = open(&f.info);
    assert_eq!(first.len(), 6);
    assert_eq!(first[1].key, first[2].key);
    assert_eq!((first[1].occurrence, first[2].occurrence), (0, 1));
    let mut marks = Marks::load(&f.dirs, &pr).unwrap();
    for (i, span) in first.iter().enumerate() {
        if i != 2 {
            marks
                .set(MarkTarget::new(path, span), true, &f.info.head_ref_oid)
                .unwrap();
        }
    }
    let marks = Marks::load(&f.dirs, &pr).unwrap();
    assert_eq!(
        progress(&marks, path, &first),
        Progress {
            viewed: 5,
            total: 6
        }
    );

    let pushed = commit(contents(true, true, false, false), "push");
    git_update(&f.origin, &pushed);
    f.info.head_ref_oid = pushed.clone();
    let (_, changed) = open(&f.info);
    assert_eq!(changed.len(), 7);
    assert_eq!(changed[1].key, first[0].key);
    assert_eq!(changed[1].old_start, first[0].old_start);
    assert_eq!(changed[1].new_start, first[0].new_start + 1);
    assert_ne!(changed[4].key, first[3].key);
    assert_ne!(changed[5].key, first[4].key);
    assert_ne!(changed[5].key, first[5].key);
    assert!(changed[5].old_len > first[4].old_len + first[5].old_len);
    let viewed = |hunks: &[hunk_review_core::hunk::HunkSpan]| {
        let marks = Marks::load(&f.dirs, &pr).unwrap();
        hunks
            .iter()
            .map(|span| marks.is_viewed(&MarkTarget::new(path, span)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        viewed(&changed),
        [false, true, true, false, false, false, false]
    );
    // A mark for a replaced or merged hunk stays on disk.
    let marks = Marks::load(&f.dirs, &pr).unwrap();
    for i in [3, 4, 5] {
        assert!(marks.is_viewed(&MarkTarget::new(path, &first[i])));
    }

    fixture_git(&f.origin, &["switch", "--quiet", "main"]);
    f.info.base_ref_oid = commit(contents(false, false, true, false), "new context on main");
    fixture_git(&f.origin, &["switch", "--quiet", "-c", "rebased"]);
    f.info.head_ref_oid = commit(contents(true, true, true, false), "rebased review");
    git_update(&f.origin, &f.info.head_ref_oid);
    let (old, rebased) = open(&f.info);
    assert!(!repo.contains(&runner, &git, &pushed, &head_ref(1)));
    assert_eq!(old.line(10), "context changed on main");
    assert_eq!(rebased[1].key, changed[1].key);
    assert_eq!(viewed(&rebased), viewed(&changed));

    f.info.head_ref_oid = commit(contents(true, true, true, true), "add an earlier duplicate");
    git_update(&f.origin, &f.info.head_ref_oid);
    let (_, duplicated) = open(&f.info);
    let marks = Marks::load(&f.dirs, &pr).unwrap();
    let duplicates: Vec<_> = duplicated
        .iter()
        .filter(|span| span.key == first[1].key)
        .collect();
    assert!(duplicates[0].old_start < first[1].old_start);
    assert_eq!(
        duplicates
            .iter()
            .map(|span| (span.occurrence, span.count))
            .collect::<Vec<_>>(),
        [(0, 3), (1, 3), (2, 3)]
    );
    assert!(
        duplicates
            .iter()
            .all(|span| !marks.is_viewed(&MarkTarget::new(path, span)))
    );
    assert!(marks.is_viewed(&MarkTarget::new(path, &first[1])));
    assert_eq!(
        viewed(&duplicated),
        [false, true, false, false, false, false, false, false]
    );
}

#[test]
fn a_bad_branch_name_never_reaches_git() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let repo = Repo::ensure(&runner, &git, &f.dirs.repos().join("example.com/o/r.git")).unwrap();
    let url = format!("file://{}", f.origin.display());
    assert!(
        repo.fetch(
            &runner,
            &git,
            &url,
            1,
            "main:refs/heads/x",
            FetchVia::Anonymous
        )
        .is_err()
    );
}
