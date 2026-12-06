//! The cache clone, the fetch, the diff and the rows, against real git: a repository made here
//! stands in for GitHub (`refs/pull/1/head` included), fetched over `file://`.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::cleanup::{RunOptions, run};
use hunk_review_core::config::{Cleanup, Dirs};
use hunk_review_core::hunk::{FileChange, Layout, LineKind, Status};
use hunk_review_core::interdiff::{Detection, Note, Review};
use hunk_review_core::marks::{MarkTarget, Marks, Progress, progress};
use hunk_review_core::pr::{Gh, PrInfo, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{FetchVia, Git, Repo, base_ref, head_ref};
use hunk_review_core::session::{FileView, load_file};
use hunk_review_core::timeline::{Commit, CommitState, Timeline, TimelineEntry};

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
    hunk_review_core::i18n::init("ja", &dirs);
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

fn review_pr(number: u64) -> PrRef {
    PrRef {
        host: "example.com".into(),
        owner: "o".into(),
        repo: "r".into(),
        number,
    }
}

fn git_snapshot(path: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn read(
        root: &Path,
        path: &Path,
        files: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let directory = entry.file_type().unwrap().is_dir();
            let value = (!directory).then(|| std::fs::read(&path).unwrap());
            files.insert(path.strip_prefix(root).unwrap().to_owned(), value);
            if directory {
                read(root, &path, files);
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    read(path, path, &mut files);
    files
}

#[test]
fn stage4_borrows_objects_without_writing_to_the_local_clone() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let pr = review_pr(1);
    let dir = f._tmp.path();
    let remote = dir.join("remote.git");
    fixture_git(
        dir,
        &[
            "clone",
            "--quiet",
            "--bare",
            "--no-local",
            f.origin.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    fixture_git(
        &remote,
        &["update-ref", "refs/pull/1/head", &f.info.head_ref_oid],
    );
    let url = url::Url::from_file_path(&remote).unwrap();
    let local = dir.join("local");
    fixture_git(
        dir,
        &[
            "clone",
            "--quiet",
            "--no-local",
            url.as_str(),
            local.to_str().unwrap(),
        ],
    );
    fixture_git(&local, &["fetch", "--quiet", "origin", "refs/pull/1/head"]);
    fixture_git(
        &local,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            "../linked",
            "HEAD",
        ],
    );
    fixture_git(
        &local,
        &["remote", "set-url", "origin", "git@EXAMPLE.com:O/R.git"],
    );
    let before = git_snapshot(&local.join(".git"));
    let repo = Repo::ensure(&runner, &git, &Repo::path(&f.dirs, &pr)).unwrap();
    let other = dir.join("other.git");
    fixture_git(dir, &["init", "--quiet", "--bare", other.to_str().unwrap()]);
    let foreign_row = format!("{}/objects\n", other.display());
    write(&repo.git_dir, "objects/info/alternates", &foreign_row);
    let path = repo.git_dir.join("objects/info/alternates");
    let worktree = Repo::worktree_path(&f.dirs, &pr);
    repo.configure_alternate(&runner, &git, &pr, Some(&dir.join("linked")), &worktree)
        .unwrap();
    let objects = local.join(".git/objects").canonicalize().unwrap();
    let expected = format!("{foreign_row}{}\n", objects.display());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    repo.fetch(&runner, &git, url.as_str(), 1, "main", FetchVia::Anonymous)
        .unwrap();
    repo.check_fetched(&runner, &git, &f.info).unwrap();
    let count = fixture_git(&repo.git_dir, &["count-objects", "-v"]);
    assert!(count.lines().any(|line| line == "count: 0"), "{count}");
    assert!(count.lines().any(|line| line == "in-pack: 0"), "{count}");
    assert_eq!(before, git_snapshot(&local.join(".git")));

    repo.configure_alternate(&runner, &git, &pr, None, &worktree)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    repo.configure_alternate(&runner, &git, &pr, Some(&local), &worktree)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    fixture_git(
        &remote,
        &["remote", "set-url", "origin", "https://example.com/o/r"],
    );
    repo.configure_alternate(&runner, &git, &pr, Some(&remote), &worktree)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!(
            "{expected}{}/objects\n",
            remote.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn stage4_unusable_clones_fall_back_to_fetch() {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let local = f.origin.join("not-a-clone");
    std::fs::create_dir(&local).unwrap();
    fixture_git(
        &f.origin,
        &[
            "remote",
            "add",
            "origin",
            "https://user:do-not-log@example.com/o/other.git",
        ],
    );
    let origin_url = url::Url::from_file_path(&f.origin).unwrap();
    let shallow = f._tmp.path().join("shallow");
    fixture_git(
        f._tmp.path(),
        &[
            "clone",
            "--quiet",
            "--depth=1",
            origin_url.as_str(),
            shallow.to_str().unwrap(),
        ],
    );
    fixture_git(
        &shallow,
        &["remote", "set-url", "origin", "https://example.com/o/r"],
    );
    let partial = f._tmp.path().join("partial");
    fixture_git(
        f._tmp.path(),
        &[
            "clone",
            "--quiet",
            origin_url.as_str(),
            partial.to_str().unwrap(),
        ],
    );
    fixture_git(
        &partial,
        &["remote", "set-url", "origin", "https://example.com/o/r"],
    );
    fixture_git(
        &partial,
        &["config", "remote.other.partialclonefilter", "blob:none"],
    );
    for (index, source) in [
        &f.origin,
        &local,
        &PathBuf::from("relative"),
        &shallow,
        &partial,
    ]
    .into_iter()
    .enumerate()
    {
        let repo = Repo::ensure(&runner, &git, &f.dirs.repos().join(index.to_string())).unwrap();
        let pr = review_pr(1);
        let worktree = Repo::worktree_path(&f.dirs, &pr);
        repo.configure_alternate(&runner, &git, &pr, Some(source), &worktree)
            .unwrap();
        assert!(!repo.git_dir.join("objects/info/alternates").exists());
        repo.fetch(
            &runner,
            &git,
            origin_url.as_str(),
            1,
            "main",
            FetchVia::Anonymous,
        )
        .unwrap();
        repo.check_fetched(&runner, &git, &f.info).unwrap();
    }
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert!(!log.contains("do-not-log"));
    assert!(log.contains("浅い clone は使えない"));
    assert!(log.contains("部分 clone は使えない"));
}

fn clone_session(f: &Fixture, pr: &PrRef) -> (hunk_review_core::session::Context, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    use hunk_review_core::config::{Config, FetchAuth};
    use hunk_review_core::session::Context;

    let runner = Runner::new(&f.dirs).unwrap();
    let real_git = Git::new(&runner).unwrap();
    let dir = f._tmp.path();
    let source = url::Url::from_file_path(&f.origin).unwrap();
    let local = dir.join("local");
    fixture_git(
        dir,
        &["clone", "--quiet", source.as_str(), local.to_str().unwrap()],
    );
    fixture_git(&local, &["remote", "set-url", "origin", &pr.https_url()]);
    let git = dir.join("fake-git");
    write(
        dir,
        "fake-git",
        format!(
            r#"#!/bin/sh
case " $* " in
  *" fetch "*) exec "{git}" -c "url.{source}.insteadOf={url}" "$@" ;;
  *) exec "{git}" "$@" ;;
esac
"#,
            git = real_git.program.display(),
            url = pr.https_url(),
        ),
    );
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gh = dir.join("fake-gh");
    write(
        dir,
        "fake-gh",
        format!(
            "#!/bin/sh\nwhile IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\"; done < \"{}/facts.json\"\n",
            dir.display(),
        ),
    );
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(
        dir,
        "facts.json",
        serde_json::json!({
            "number": 1, "title": "test", "url": "", "state": "OPEN",
            "baseRefName": "main", "baseRefOid": f.info.base_ref_oid,
            "headRefName": "feat", "headRefOid": f.info.head_ref_oid, "isCrossRepository": false,
        })
        .to_string(),
    );
    let mut config = Config::default();
    config.git.fetch_auth = FetchAuth::None;
    config.clones.insert(pr.repo_arg(), local.clone());
    let context = Context {
        dirs: f.dirs.clone(),
        config,
        runner,
        git: Git { program: git },
        gh: Gh {
            program: gh,
            wrapper: vec![],
        },
    };
    (context, local)
}

#[test]
fn stage4_cache_lock_leaves_gh_unlocked_and_checks_clone_once_on_retry() {
    use std::fs::{self, File};
    use std::time::{Duration, Instant};

    use hunk_review_core::session::open;

    let f = fixture();
    let pr = review_pr(1);
    let (context, local) = clone_session(&f, &pr);
    fixture_git(
        &local,
        &["remote", "set-url", "origin", "EXAMPLE.COM:O/R.git"],
    );
    let dir = f._tmp.path();
    let facts = fs::read_to_string(dir.join("facts.json")).unwrap();
    write(
        dir,
        "old-facts.json",
        facts.replace(&f.info.head_ref_oid, &f.info.base_ref_oid),
    );
    write(
        dir,
        "fake-gh",
        format!(
            r#"#!/bin/sh
cd "{}" || exit 1
if [ -f first-view ]; then
  turn=second
  facts=facts.json
else
  turn=first
  facts=old-facts.json
fi
: > "$turn-view"
i=0
while [ "$i" -lt 3000000 ]; do
  if [ -f "allow-$turn" ]; then
    while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$facts"
    exit 0
  fi
  i=$((i + 1))
done
exit 1
"#,
            dir.display(),
        ),
    );
    let git_dir = Repo::path(&f.dirs, &pr);
    let cache_lock = git_dir.with_extension("git.lock");
    let thread = std::thread::spawn(move || open(&context, &pr));
    for turn in ["first", "second"] {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join(format!("{turn}-view")).is_file() {
            assert!(Instant::now() < deadline, "{turn} gh pr view が来ない");
            std::thread::sleep(Duration::from_millis(10));
        }
        // gh の応答を待つ間、cache の lock は放してある。
        wait_unlocked(&File::open(&cache_lock).unwrap());
        write(dir, &format!("allow-{turn}"), b"");
    }
    let opened = thread.join().unwrap().unwrap();
    assert!(git_dir.join("objects/info/alternates").is_file());
    assert_eq!(opened.info.head_ref_oid, f.info.head_ref_oid);
    let log = fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert_eq!(log.matches(" git remote ").count(), 1);
    assert_eq!(log.matches(" git fetch ").count(), 2);
}

/// lease や cache の lock を放した直後でも(取れたら握ったまま返る)、別 thread が git を起動する fork から exec までの間は、
/// 子がロックの記述を持つ。その間だけ flock が残るので、取れるまで少し待つ。
/// (並列のテストで稀に起きる。lease 自体の解放漏れではない。単独実行では起きない。)
fn wait_unlocked(file: &std::fs::File) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while file.try_lock().is_err() {
        assert!(std::time::Instant::now() < deadline, "lock が解放されない");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn stage4_followup_cleanup_skips_a_busy_cache_until_next_run() {
    use std::fs::File;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime};

    use hunk_review_core::cleanup::{RunOptions, run};
    use hunk_review_core::session::open;

    let f = fixture();
    let pr = review_pr(1);
    let (context, _) = clone_session(&f, &pr);
    let opened = open(&context, &pr).unwrap();
    let worktree = opened.worktree.clone();
    let cache_lock = File::open(opened.repo.git_dir.with_extension("git.lock")).unwrap();
    let lease = File::open(worktree.with_extension("lock")).unwrap();
    drop(opened);
    let now = SystemTime::now();
    lease
        .set_modified(now - Duration::from_secs(31 * 86_400))
        .unwrap();
    wait_unlocked(&cache_lock);

    let clean = || {
        run(
            &context.dirs,
            &context.config.cleanup,
            &context.runner,
            &context.git,
            None,
            RunOptions {
                now,
                dry_run: false,
            },
            |_, _| {},
        )
    };
    std::thread::scope(|scope| {
        let (done, result) = mpsc::channel();
        scope.spawn(move || done.send(clean()).unwrap());
        let result = result.recv_timeout(Duration::from_secs(5));
        cache_lock.unlock().unwrap();
        result.expect("掃除が cache lock を待った").unwrap();
    });
    assert!(worktree.is_dir());
    wait_unlocked(&lease);
    lease.unlock().unwrap();
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert!(log.contains("worktree の掃除は次回に回す example.com/o/r/pr-1"));
    clean().unwrap();
    assert!(!worktree.exists());
}

#[test]
fn stage4_rejects_new_partial_clone_when_cache_already_borrows_objects() {
    use hunk_review_core::session::open;

    let f = fixture();
    let pr = review_pr(1);
    let (context, local) = clone_session(&f, &pr);
    let opened = open(&context, &pr).unwrap();
    let repo = opened.repo.git_dir.clone();
    let worktrees = opened.worktree.parent().unwrap().to_owned();
    drop(opened);
    let before = git_snapshot(&repo);
    assert!(before.contains_key(Path::new("objects/info/alternates")));
    let log_path = f.dirs.log().join("hunk-review.log");
    let before_log = std::fs::read_to_string(&log_path).unwrap();

    fixture_git(&local, &["config", "remote.origin.promisor", "true"]);
    let error = open(&context, &pr).unwrap_err().to_string();
    let after_log = std::fs::read_to_string(&log_path).unwrap();
    let added_log = after_log.strip_prefix(&before_log).unwrap();
    for message in [error.as_str(), added_log] {
        assert!(message.contains("部分 clone は使えない"), "{message}");
        assert!(message.contains("窓を閉じ"), "{message}");
        assert!(message.contains(repo.to_str().unwrap()), "{message}");
        assert!(message.contains(worktrees.to_str().unwrap()), "{message}");
    }
    assert!(!added_log.contains("git fetch"), "{added_log}");
    assert_eq!(git_snapshot(&repo), before);
    assert!(worktrees.join("pr-1").is_dir());
}

#[test]
fn stage4_rejects_partial_clone_on_a_different_alternates_row() {
    use hunk_review_core::session::open;

    let f = fixture();
    let pr = review_pr(1);
    let (mut context, local) = clone_session(&f, &pr);
    let opened = open(&context, &pr).unwrap();
    let repo = opened.repo.git_dir.clone();
    let worktrees = opened.worktree.parent().unwrap().to_owned();
    drop(opened);

    let earlier = f._tmp.path().join("other-clone");
    fixture_git(
        f._tmp.path(),
        &[
            "clone",
            "--quiet",
            f.origin.to_str().unwrap(),
            earlier.to_str().unwrap(),
        ],
    );
    fixture_git(&earlier, &["remote", "set-url", "origin", &pr.https_url()]);
    context.config.clones.insert(pr.repo_arg(), earlier.clone());
    drop(open(&context, &pr).unwrap());
    let rows = std::fs::read_to_string(repo.join("objects/info/alternates")).unwrap();
    let first = local.join(".git/objects").canonicalize().unwrap();
    let second = earlier.join(".git/objects").canonicalize().unwrap();
    assert_eq!(
        rows.lines().collect::<Vec<_>>(),
        [first.to_str().unwrap(), second.to_str().unwrap()]
    );

    fixture_git(
        &earlier,
        &["config", "remote.another.partialclonefilter", "blob:none"],
    );
    let before = git_snapshot(&repo);
    let log_path = f.dirs.log().join("hunk-review.log");
    let before_log = std::fs::read_to_string(&log_path).unwrap();
    context.config.clones.insert(pr.repo_arg(), local);
    for _ in 0..2 {
        let error = open(&context, &pr).unwrap_err().to_string();
        assert!(error.contains("部分 clone は使えない"), "{error}");
        assert!(error.contains(second.to_str().unwrap()), "{error}");
        assert!(error.contains(repo.to_str().unwrap()), "{error}");
        assert!(error.contains(worktrees.to_str().unwrap()), "{error}");
        context.config.clones.remove(&pr.repo_arg());
    }
    let log = std::fs::read_to_string(log_path).unwrap();
    let added_log = log.strip_prefix(&before_log).unwrap();
    assert!(added_log.contains("部分 clone は使えない"), "{added_log}");
    assert!(!added_log.contains("git fetch"), "{added_log}");
    assert_eq!(git_snapshot(&repo), before);
    assert!(worktrees.join("pr-1").is_dir());
}

#[test]
fn stage4_reports_missing_borrowed_objects_without_resetting_cache() {
    use hunk_review_core::i18n::t;
    use hunk_review_core::repo::MissingAlternate;
    use hunk_review_core::session::open;

    let f = fixture();
    let pr = review_pr(1);
    let (context, local) = clone_session(&f, &pr);
    let opened = open(&context, &pr).unwrap();
    let lock_path = opened.worktree.with_extension("lock");
    let other = std::fs::File::open(&lock_path).unwrap();
    assert!(matches!(
        other.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let change = opened
        .files
        .iter()
        .find(|file| file.path() == "src/a.ts")
        .unwrap();
    opened.load_file(&context, change).unwrap();
    let alternates = opened.repo.git_dir.join("objects/info/alternates");
    let rows = std::fs::read(&alternates).unwrap();
    std::fs::remove_dir_all(local.join(".git/objects")).unwrap();
    let error = opened.load_file(&context, change).unwrap_err();
    assert!(error.is::<MissingAlternate>(), "{error:#}");
    let message = t(MissingAlternate::MESSAGE_KEY);
    assert_eq!(error.to_string(), message);
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert!(log.contains(message));
    assert!(log.contains(opened.repo.git_dir.to_str().unwrap()));
    assert!(log.contains(opened.worktree.parent().unwrap().to_str().unwrap()));
    assert_eq!(std::fs::read(&alternates).unwrap(), rows);
    assert!(opened.worktree.join("src/a.ts").is_file());
    drop(opened);
    wait_unlocked(&other);
    assert!(lock_path.is_file());
}

#[test]
fn stage4_cleans_only_idle_worktrees() {
    use std::fs::{self, File};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{Duration, SystemTime};

    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let repo = Repo::ensure(&runner, &git, &Repo::path(&f.dirs, &review_pr(1))).unwrap();
    let url = url::Url::from_file_path(&f.origin).unwrap();
    repo.fetch(&runner, &git, url.as_str(), 1, "main", FetchVia::Anonymous)
        .unwrap();
    let mark_ref = viewed_ref(1, &f.info.head_ref_oid);
    Marks::load(&f.dirs, &review_pr(1))
        .unwrap()
        .set(
            &runner,
            &git,
            mark_target(),
            true,
            &f.info.head_ref_oid,
            &f.info.base_ref_oid,
        )
        .unwrap();
    fixture_git(
        &repo.git_dir,
        &["update-ref", &head_ref(3), &f.info.head_ref_oid],
    );
    let marks = mark_file(&f.dirs, 1);
    let now = SystemTime::now();
    let worktree = |n| Repo::worktree_path(&f.dirs, &review_pr(n));
    let one = worktree(1);
    repo.worktree(
        &runner,
        &git,
        &f.dirs.worktrees(),
        &one,
        &f.info.head_ref_oid,
    )
    .unwrap();
    // pr-1 は登録済み。残りは checkout が中断されたときと同じ未登録のディレクトリ。
    for (n, hours) in [
        (1, 31 * 24),
        (2, 31 * 24),
        (3, 48),
        (4, 1),
        (6, 48),
        (7, 31 * 24),
    ] {
        fs::create_dir_all(worktree(n)).unwrap();
        let path = if n == 7 {
            worktree(n)
        } else {
            worktree(n).with_extension("lock")
        };
        let file = if n == 7 {
            File::open(path).unwrap()
        } else {
            File::create(path).unwrap()
        };
        file.set_modified(now - Duration::from_secs(hours * 3_600))
            .unwrap();
    }
    let active = File::open(worktree(2).with_extension("lock")).unwrap();
    active.try_lock().unwrap();
    let another = File::open(worktree(2).with_extension("lock")).unwrap();
    assert!(matches!(
        another.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let legacy = worktree(1).with_extension("lock");
    let invalid = one.with_file_name("pr-12x");
    fs::create_dir(&invalid).unwrap();
    let outside = f._tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, worktree(5)).unwrap();
    let shim = f._tmp.path().join("fake-gh");
    fs::write(
        &shim,
        r#"#!/bin/sh
test "$1 $2 $4 $5 $6 $7" = "pr view -R example.com/o/r --json state,closedAt" || exit 1
case "$3" in
  3) echo '{"state":"CLOSED"}' ;;
  4) echo '{"state":"MERGED"}' ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let gh = Gh {
        program: shim,
        wrapper: vec![],
    };
    let clean = |dry_run| {
        let mut removed = Vec::new();
        hunk_review_core::cleanup::run(
            &f.dirs,
            &Cleanup::default(),
            &runner,
            &git,
            Some(&gh),
            hunk_review_core::cleanup::RunOptions { now, dry_run },
            |p, reason| {
                removed.push((
                    p.file_name().unwrap().to_str().unwrap().to_owned(),
                    reason.to_owned(),
                ))
            },
        )
        .unwrap();
        removed
    };
    let dry_run = clean(true);
    assert_eq!(
        dry_run,
        [
            ("pr-1".into(), "長期間未使用".into()),
            ("1".into(), "ref の掃除".into()),
            ("pr-2".into(), "長期間未使用".into()),
            ("pr-3".into(), "終了".into()),
            ("3".into(), "ref の掃除".into()),
        ]
    );
    assert!(one.exists() && worktree(3).exists() && legacy.exists());
    assert!(!worktree(7).with_extension("lock").exists());
    assert!(repo.rev_parse(&runner, &git, &head_ref(1)).is_some());
    assert!(repo.rev_parse(&runner, &git, &head_ref(3)).is_some());
    assert_eq!(clean(false), [&dry_run[..2], &dry_run[3..]].concat());
    assert!(!one.exists() && !worktree(3).exists() && legacy.exists());
    assert!(worktree(2).exists() && worktree(4).exists() && worktree(6).exists());
    assert!(worktree(7).exists());
    let initialized = fs::metadata(worktree(7).with_extension("lock"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(now.duration_since(initialized).unwrap_or_default() < Duration::from_secs(1));
    assert!(worktree(5).is_symlink() && outside.exists() && invalid.exists());
    assert!(repo.git_dir.is_dir() && marks.is_file());
    assert!(repo.rev_parse(&runner, &git, &head_ref(1)).is_none());
    assert!(repo.rev_parse(&runner, &git, &head_ref(3)).is_none());
    assert!(repo.rev_parse(&runner, &git, &base_ref("main")).is_some());
    assert!(repo.rev_parse(&runner, &git, &mark_ref).is_some());
}

fn mark_file(dirs: &Dirs, number: u64) -> PathBuf {
    dirs.state
        .join(format!("marks/example.com/o/r/pr-{number}.json"))
}

fn viewed_ref(number: u64, head: &str) -> String {
    format!("refs/hunk-review/marks/pr-{number}/{head}")
}

fn mark_target() -> MarkTarget {
    use hunk_review_core::hunk::{Layout, Text};

    let old = Text::new(b"old\n".to_vec());
    let new = Text::new(b"new\n".to_vec());
    let layout = Layout::whole(b"sample.txt", &old, &new);
    MarkTarget::new("sample.txt", &layout.hunks[0])
}

fn mark_fixture() -> (Fixture, Runner, Git, Repo) {
    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let repo = Repo::ensure(&runner, &git, &Repo::path(&f.dirs, &review_pr(1))).unwrap();
    let url = url::Url::from_file_path(&f.origin).unwrap();
    repo.fetch(&runner, &git, url.as_str(), 1, "main", FetchVia::Anonymous)
        .unwrap();
    (f, runner, git, repo)
}

#[test]
fn setting_the_same_viewed_mark_reuses_the_loose_ref_without_git() {
    let (f, runner, git, repo) = mark_fixture();
    let head = &f.info.head_ref_oid;
    let base = &f.info.base_ref_oid;
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    let log = f.dirs.log().join("hunk-review.log");
    let read = || std::fs::read_to_string(&log).unwrap();
    let git_calls = |text: &str| {
        text.lines()
            .filter(|line| {
                line.split_once(' ')
                    .is_some_and(|(_, rest)| rest.starts_with("git "))
            })
            .count()
    };
    let before = read();

    // Another test thread forking at the moment a call released the cache lock can keep it held
    // for an instant (the child shares the file description until it execs). The call then only
    // warns and skips the ref, so retry until the ref exists, then until a call logs nothing.
    let mut attempts = 0;
    while !repo.git_dir.join(viewed_ref(1, head)).is_file() {
        attempts += 1;
        assert!(attempts < 50, "the viewed ref was never written");
        marks
            .set(&runner, &git, mark_target(), true, head, base)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let after = read();
    assert_eq!(
        git_calls(&after) - git_calls(&before),
        1,
        "one git update-ref"
    );
    let last = after.lines().rfind(|line| line.contains(" git "));
    assert!(
        last.is_some_and(|line| line.ends_with("git update-ref 0")),
        "{last:?}"
    );

    let mut reused = false;
    for _ in 0..50 {
        let seen = read();
        marks
            .set(&runner, &git, mark_target(), true, head, base)
            .unwrap();
        let now = read();
        assert_eq!(git_calls(&now), git_calls(&after), "no further git call");
        if now == seen {
            reused = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(reused, "the loose ref was never reused without logging");
    assert!(marks.is_viewed(&mark_target()));
}

#[test]
fn viewed_ref_preserves_a_force_pushed_head_and_shares_the_cleanup_lock() {
    use std::fs::{self, File};
    use std::time::{Duration, Instant, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let head = &f.info.head_ref_oid;
    let base = repo
        .merge_base(&runner, &git, &f.info.base_ref_oid, head)
        .unwrap();
    let reference = viewed_ref(1, head);
    let path = mark_file(&f.dirs, 1);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    let clean = |dry_run| {
        let mut reported = Vec::new();
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed: false,
            },
            &runner,
            &git,
            None,
            RunOptions {
                now: SystemTime::now(),
                dry_run,
            },
            |path, _| reported.push(path.to_owned()),
        )
        .unwrap();
        reported
    };

    std::thread::scope(|scope| {
        let lock = File::create(path.with_extension("lock")).unwrap();
        lock.lock().unwrap();
        scope.spawn(|| {
            marks
                .set(&runner, &git, mark_target(), true, head, &base)
                .unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while repo.rev_parse(&runner, &git, &reference).is_none() {
            assert!(Instant::now() < deadline, "ref が作られない");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists());
        assert!(clean(false).is_empty());
        assert_eq!(
            repo.rev_parse(&runner, &git, &reference).as_deref(),
            Some(head.as_str())
        );
        drop(lock);
    });
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["marks"][0]["mergeBase"], base);

    fixture_git(
        &repo.git_dir,
        &["update-ref", &head_ref(1), &f.info.base_ref_oid],
    );
    fixture_git(
        &repo.git_dir,
        &["reflog", "expire", "--expire=now", "--all"],
    );
    assert_eq!(
        fixture_git(
            &repo.git_dir,
            &["for-each-ref", "--format=%(refname)", "--points-at", head]
        ),
        reference
    );
    fixture_git(&repo.git_dir, &["gc", "--prune=now"]);
    fixture_git(
        &repo.git_dir,
        &["cat-file", "-e", &format!("{head}^{{commit}}")],
    );
    assert!(clean(false).is_empty());

    // 別の PR の ref でも、指されている head は残す。
    let shared = viewed_ref(2, head);
    fixture_git(&repo.git_dir, &["update-ref", &shared, head]);
    let orphan = viewed_ref(1, &f.info.base_ref_oid);
    fixture_git(
        &repo.git_dir,
        &["update-ref", &orphan, &f.info.base_ref_oid],
    );
    let corrupt = mark_file(&f.dirs, 3);
    fs::write(&corrupt, "{").unwrap();
    assert!(clean(false).is_empty());
    assert!(repo.rev_parse(&runner, &git, &orphan).is_some());
    fs::remove_file(&corrupt).unwrap();

    assert_eq!(clean(true), [repo.git_dir.join(&orphan)]);
    assert!(repo.rev_parse(&runner, &git, &orphan).is_some());
    assert_eq!(clean(false), [repo.git_dir.join(&orphan)]);
    assert!(repo.rev_parse(&runner, &git, &orphan).is_none());
    assert!(repo.rev_parse(&runner, &git, &shared).is_some());

    marks
        .set(&runner, &git, mark_target(), false, head, &base)
        .unwrap();
    assert!(repo.rev_parse(&runner, &git, &reference).is_some());
    assert_eq!(clean(false).len(), 2);
    assert!(repo.rev_parse(&runner, &git, &reference).is_none());
}

#[test]
fn viewed_marks_are_saved_when_the_head_cannot_be_pinned() {
    let (f, runner, git, repo) = mark_fixture();
    let pr = review_pr(1);
    let head = "1234567890123456789012345678901234567890";
    let base = &f.info.base_ref_oid;
    let mut marks = Marks::load(&f.dirs, &pr).unwrap();
    marks
        .set(&runner, &git, mark_target(), true, head, base)
        .unwrap();
    assert!(
        repo.rev_parse(&runner, &git, &viewed_ref(1, head))
            .is_none()
    );

    std::fs::remove_dir_all(&repo.git_dir).unwrap();
    let cache_lock = repo.git_dir.with_extension("git.lock");
    std::fs::remove_file(&cache_lock).unwrap();
    marks
        .set(
            &runner,
            &git,
            mark_target(),
            true,
            &f.info.head_ref_oid,
            base,
        )
        .unwrap();
    assert!(Marks::load(&f.dirs, &pr).unwrap().is_viewed(&mark_target()));
    assert!(!repo.git_dir.exists());
    assert!(!cache_lock.exists());
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches("見た印の head をキャッシュに保持できない")
            .count(),
        2
    );
}

fn cleanup_gh(f: &Fixture, script: &str) -> Gh {
    use std::os::unix::fs::PermissionsExt;
    let path = f._tmp.path().join("cleanup-gh");
    std::fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Gh {
        program: path,
        wrapper: vec![],
    }
}

#[test]
fn cleanup_preserves_expired_marks_if_the_worktree_becomes_a_symlink() {
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let pr = review_pr(1);
    let head = &f.info.head_ref_oid;
    let mark = mark_file(&f.dirs, 1);
    let worktree = Repo::worktree_path(&f.dirs, &pr);
    let worktree_lock = worktree.with_extension("lock");
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600); // 2026-01-01
    let old = now - Duration::from_secs(2 * 86_400);
    Marks::load(&f.dirs, &pr)
        .unwrap()
        .set(
            &runner,
            &git,
            mark_target(),
            true,
            head,
            &f.info.base_ref_oid,
        )
        .unwrap();
    File::open(&mark).unwrap().set_modified(old).unwrap();
    fs::create_dir_all(&worktree).unwrap();
    File::create(&worktree_lock)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let outside = f._tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    // 候補の列挙後、状態を問い合わせている間に worktree を置き換える。
    let gh = cleanup_gh(
        &f,
        &format!(
            "rmdir '{}' && ln -s '{}' '{}' || exit 1\necho '{{\"state\":\"CLOSED\",\"closedAt\":\"2025-12-01T00:00:00Z\"}}'\n",
            worktree.display(),
            outside.display(),
            worktree.display(),
        ),
    );
    let mut reported = Vec::new();
    run(
        &f.dirs,
        &Cleanup {
            unused_days: 0,
            closed: true,
        },
        &runner,
        &git,
        Some(&gh),
        RunOptions {
            now,
            dry_run: false,
        },
        |path, _| reported.push(path.to_owned()),
    )
    .unwrap();
    assert!(worktree.is_symlink() && outside.is_dir() && reported.is_empty());
    assert!(mark.is_file() && mark.with_extension("lock").is_file() && worktree_lock.is_file());
    for reference in [viewed_ref(1, head), head_ref(1)] {
        assert!(repo.rev_parse(&runner, &git, &reference).is_some());
    }
}

#[test]
fn cleanup_skips_mark_only_candidates_if_the_worktrees_root_is_a_symlink() {
    use std::fs::{self, File};
    use std::os::unix::fs::symlink;
    use std::time::{Duration, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let pr = review_pr(1);
    let head = &f.info.head_ref_oid;
    let mark = mark_file(&f.dirs, 1);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600); // 2026-01-01
    Marks::load(&f.dirs, &pr)
        .unwrap()
        .set(
            &runner,
            &git,
            mark_target(),
            true,
            head,
            &f.info.base_ref_oid,
        )
        .unwrap();
    File::open(&mark)
        .unwrap()
        .set_modified(now - Duration::from_secs(2 * 86_400))
        .unwrap();

    let root = f.dirs.worktrees();
    let outside = f._tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &root).unwrap();
    let queries = f._tmp.path().join("queries");
    let gh = cleanup_gh(
        &f,
        &format!(
            "touch '{}'\necho '{{\"state\":\"CLOSED\",\"closedAt\":\"2025-12-01T00:00:00Z\"}}'\n",
            queries.display(),
        ),
    );
    run(
        &f.dirs,
        &Cleanup {
            unused_days: 0,
            closed: true,
        },
        &runner,
        &git,
        Some(&gh),
        RunOptions {
            now,
            dry_run: false,
        },
        |path, _| panic!("unexpected cleanup: {}", path.display()),
    )
    .unwrap();

    assert!(!queries.exists());
    assert!(root.is_symlink() && fs::read_dir(&outside).unwrap().next().is_none());
    assert!(mark.is_file());
    assert!(
        repo.rev_parse(&runner, &git, &viewed_ref(1, head))
            .is_some()
    );
}

#[test]
fn cleanup_retires_only_expired_idle_pull_requests() {
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600); // 2026-01-01
    let settings = Cleanup {
        unused_days: 0,
        closed: true,
    };
    let gh = cleanup_gh(
        &f,
        r#"
test "$1 $2 $4 $5 $6 $7" = "pr view -R example.com/o/r --json state,closedAt" || exit 1
case "$3" in
  1|5|6|7|8|9|10) echo '{"state":"MERGED","closedAt":"2025-12-02T02:00:00+02:00"}' ;;
  2) echo '{"state":"CLOSED","closedAt":"2025-12-03T00:00:00Z"}' ;;
  3|11) echo '{"state":"OPEN","closedAt":"2025-12-01T00:00:00Z"}' ;;
  4) echo '{"state":"MERGED","closedAt":null}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let head = &f.info.head_ref_oid;
    let base = &f.info.base_ref_oid;
    let worktree = |n| Repo::worktree_path(&f.dirs, &review_pr(n));
    let comment_ref = |n| format!("refs/hunk-review/comments/pr-{n}/{head}");
    for number in [1, 3, 7, 10, 11] {
        fixture_git(&repo.git_dir, &["update-ref", &comment_ref(number), head]);
    }
    fs::create_dir_all(worktree(1)).unwrap();
    let old = now - Duration::from_secs(2 * 86_400);
    for number in 1..=9 {
        let pr = review_pr(number);
        let mut marks = Marks::load(&f.dirs, &pr).unwrap();
        marks
            .set(&runner, &git, mark_target(), true, head, base)
            .unwrap();
        fixture_git(&repo.git_dir, &["update-ref", &head_ref(number), head]);
        File::open(mark_file(&f.dirs, number))
            .unwrap()
            .set_modified(if number == 8 { now } else { old })
            .unwrap();
        File::create(worktree(number).with_extension("lock"))
            .unwrap()
            .set_modified(if number == 9 { now } else { old })
            .unwrap();
    }
    // Both loose and packed comments refs qualify even without marks or a worktree.
    fixture_git(&repo.git_dir, &["pack-refs", "--all"]);
    // 5 は窓で使用中、6 は印の lock が使用中。7 は worktree が無い古い PR。
    // 8 は今日付けた印、9 は今日使った PR に残っている古い印。
    let busy = File::open(worktree(5).with_extension("lock")).unwrap();
    busy.lock().unwrap();
    let mark_busy = File::open(mark_file(&f.dirs, 6).with_extension("lock")).unwrap();
    mark_busy.lock().unwrap();
    let mark_paths = [1, 7].map(|n| mark_file(&f.dirs, n));
    let clean = |settings: &Cleanup, dry_run| {
        let mut paths = Vec::new();
        run(
            &f.dirs,
            settings,
            &runner,
            &git,
            Some(&gh),
            RunOptions { now, dry_run },
            |path, _| paths.push(path.to_owned()),
        )
        .unwrap();
        paths
    };
    assert!(
        clean(
            &Cleanup {
                closed: false,
                ..settings.clone()
            },
            false
        )
        .is_empty()
    );
    let mut planned = clean(&settings, true);
    assert!(
        mark_paths
            .iter()
            .all(|path| planned.contains(path) && path.exists())
    );
    assert!(worktree(1).is_dir());
    for number in [5, 6] {
        let mark = mark_file(&f.dirs, number);
        let skipped = [
            repo.git_dir.join(viewed_ref(number, head)),
            repo.git_dir.join(head_ref(number)),
            mark.clone(),
            mark.with_extension("lock"),
            fs::canonicalize(worktree(number).with_extension("lock")).unwrap(),
        ];
        for path in skipped {
            let position = planned
                .iter()
                .position(|candidate| *candidate == path)
                .unwrap();
            planned.remove(position);
        }
    }
    assert_eq!(clean(&settings, false), planned);
    assert!(!worktree(1).exists());
    for number in [1, 3, 7, 10, 11] {
        assert_eq!(
            repo.rev_parse(&runner, &git, &comment_ref(number))
                .is_none(),
            matches!(number, 1 | 7 | 10)
        );
    }
    for number in 1..=9 {
        let expires = matches!(number, 1 | 7);
        let file = mark_file(&f.dirs, number);
        assert_eq!(file.exists(), !expires);
        assert_eq!(file.with_extension("lock").exists(), !expires);
        assert_eq!(worktree(number).with_extension("lock").exists(), !expires);
        for reference in [viewed_ref(number, head), head_ref(number)] {
            assert_eq!(repo.rev_parse(&runner, &git, &reference).is_none(), expires);
        }
    }
}

#[test]
fn cleanup_reports_and_retires_drafts_without_marks_or_a_worktree() {
    use hunk_review_core::drafts::{Draft, Drafts};
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    let old = now - Duration::from_secs(2 * 86_400);
    let gh = cleanup_gh(
        &f,
        r#"
case "$3" in
  2) echo '{"state":"OPEN","closedAt":null}' ;;
  3) echo '{"state":"CLOSED","closedAt":"2025-12-03T00:00:00Z"}' ;;
  *) echo '{"state":"MERGED","closedAt":"2025-12-02T00:00:00Z"}' ;;
esac
"#,
    );
    let path = |number| {
        f.dirs
            .state
            .join(format!("drafts/example.com/o/r/pr-{number}.json"))
    };
    for number in 1..=5 {
        let mut drafts = Drafts::load(&f.dirs, &review_pr(number)).unwrap();
        drafts
            .add(Draft::reply(42, "reply".into()).unwrap())
            .unwrap();
        drafts.save().unwrap();
        File::open(path(number))
            .unwrap()
            .set_modified(if number == 4 { now } else { old })
            .unwrap();
    }
    let lock = Repo::worktree_path(&f.dirs, &review_pr(5)).with_extension("lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let busy = File::create(&lock).unwrap();
    busy.set_modified(old).unwrap();
    busy.lock().unwrap();
    let clean = |dry_run| {
        let mut reports = Vec::new();
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed: true,
            },
            &runner,
            &git,
            Some(&gh),
            RunOptions { now, dry_run },
            |path, _| reports.push(path.to_owned()),
        )
        .unwrap();
        reports
    };
    let draft_lock = path(1).with_extension("json.lock");
    let recent_draft_lock = path(4).with_extension("json.lock");
    fs::remove_file(&recent_draft_lock).unwrap();
    let mut open_drafts = Drafts::load(&f.dirs, &review_pr(1)).unwrap();
    open_drafts.begin_write().unwrap();
    assert!(open_drafts.writable());
    assert!(clean(false).is_empty());
    assert!(path(1).exists() && draft_lock.exists());
    let planned = [repo.git_dir.join(head_ref(1)), path(1), draft_lock.clone()];
    let busy_paths = [
        path(5),
        path(5).with_extension("json.lock"),
        fs::canonicalize(lock).unwrap(),
    ];
    assert_eq!(clean(true), [busy_paths.as_slice(), &planned].concat());
    assert!(path(1).exists());
    drop(open_drafts);
    assert_eq!(clean(false), planned);
    assert!(!path(1).exists());
    assert!(!draft_lock.exists());
    assert!(!recent_draft_lock.exists());
    assert!(repo.rev_parse(&runner, &git, &head_ref(1)).is_none());
    for number in 2..=5 {
        assert!(path(number).exists());
    }
}

#[test]
fn cleanup_removes_an_idle_worktree_while_preserving_a_locked_draft() {
    use hunk_review_core::drafts::Drafts;
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let pr = review_pr(1);
    let worktree = Repo::worktree_path(&f.dirs, &pr);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600);
    let old = now - Duration::from_secs(2 * 86_400);
    fs::create_dir_all(&worktree).unwrap();
    File::create(worktree.with_extension("lock"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let mut drafts = Drafts::load(&f.dirs, &pr).unwrap();
    drafts.set_review_body("Keep this summary");
    drafts.save().unwrap();
    let draft = f.dirs.state.join("drafts/example.com/o/r/pr-1.json");
    File::open(&draft).unwrap().set_modified(old).unwrap();
    let gh = cleanup_gh(
        &f,
        r#"echo '{"state":"CLOSED","closedAt":"2025-11-01T00:00:00Z"}'"#,
    );
    run(
        &f.dirs,
        &Cleanup {
            unused_days: 0,
            closed: true,
        },
        &runner,
        &git,
        Some(&gh),
        RunOptions {
            now,
            dry_run: false,
        },
        |_, _| {},
    )
    .unwrap();
    assert!(!worktree.exists());
    assert!(draft.is_file());
    let mut reader = Drafts::load(&f.dirs, &pr).unwrap();
    reader.begin_write().unwrap();
    assert!(!reader.writable());
}

#[test]
fn cleanup_removes_only_unlocked_draft_locks_without_drafts() {
    use hunk_review_core::drafts::Drafts;

    let (f, runner, git, _) = mark_fixture();
    let path = |number| {
        f.dirs
            .state
            .join(format!("drafts/example.com/o/r/pr-{number}.json.lock"))
    };
    let mut first = Drafts::load(&f.dirs, &review_pr(1)).unwrap();
    first.begin_write().unwrap();
    assert!(first.owns_lock());
    let mut second = Drafts::load(&f.dirs, &review_pr(2)).unwrap();
    second.begin_write().unwrap();
    assert!(second.owns_lock());
    let mut third = Drafts::load(&f.dirs, &review_pr(3)).unwrap();
    third.save().unwrap();
    drop(third);
    drop(first);
    let clean = |dry_run, closed| {
        let mut reports = Vec::new();
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed,
            },
            &runner,
            &git,
            None,
            RunOptions {
                now: std::time::SystemTime::now(),
                dry_run,
            },
            |path, reason| {
                if path.extension().is_some_and(|ext| ext == "lock") {
                    assert_eq!(
                        reason,
                        hunk_review_core::i18n::t("cleanup.unused_draft_lock")
                    );
                    if dry_run && path.ends_with("pr-1.json.lock") {
                        let file = std::fs::File::open(path).unwrap();
                        file.try_lock().unwrap();
                    }
                    if !dry_run {
                        assert!(!path.exists());
                    }
                    reports.push(path.to_owned());
                }
            },
        )
        .unwrap();
        reports.sort();
        reports
    };
    assert_eq!(clean(true, false), [path(1), path(2)]);
    assert_eq!(clean(true, true), [path(1), path(2)]);
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches(hunk_review_core::i18n::t("cleanup.dry_run"))
            .count(),
        2
    );
    assert!(path(1).exists());
    assert_eq!(clean(false, false), [path(1)]);
    assert!(!path(1).exists());
    assert!(path(2).exists());
    drop(second);
    assert_eq!(clean(false, true), [path(2)]);
    assert!(!path(2).exists());
    assert!(path(3).is_file());
    assert!(path(3).with_extension("").is_file());
}

#[test]
fn orphan_draft_cleanup_keeps_scanning_after_an_unremovable_lock() {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let (f, runner, git, _) = mark_fixture();
    let root = f.dirs.state.join("drafts/example.com/o");
    let blocked_repo = root.join("a");
    let other_repo = root.join("z");
    for repo in [&blocked_repo, &other_repo] {
        fs::create_dir_all(repo).unwrap();
        File::create(repo.join("pr-1.json.lock")).unwrap();
    }
    fs::set_permissions(&blocked_repo, Permissions::from_mode(0o500)).unwrap();
    let result = run(
        &f.dirs,
        &Cleanup {
            unused_days: 0,
            closed: true,
        },
        &runner,
        &git,
        None,
        RunOptions {
            now: std::time::SystemTime::now(),
            dry_run: false,
        },
        |_, _| {},
    );
    fs::set_permissions(&blocked_repo, Permissions::from_mode(0o700)).unwrap();
    assert!(!other_repo.join("pr-1.json.lock").exists());
    if blocked_repo.join("pr-1.json.lock").exists() {
        let error = result.unwrap_err();
        assert!(error.to_string().contains("pr-1.json.lock"));
    } else {
        // A privileged test runner can unlink from a read-only directory.
        result.unwrap();
    }
}

#[test]
fn cleanup_does_not_scan_a_cache_clone_while_it_is_being_created() {
    use std::fs::{self, File};
    use std::time::SystemTime;

    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let gh = cleanup_gh(&f, "exit 1");
    let dir = Repo::path(&f.dirs, &review_pr(1));
    fs::create_dir_all(&dir).unwrap();
    let lock = File::create(dir.with_extension("git.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let clean = || {
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed: true,
            },
            &runner,
            &git,
            Some(&gh),
            RunOptions {
                now: SystemTime::now(),
                dry_run: false,
            },
            |_, _| panic!("Incomplete clone"),
        )
        .unwrap();
    };
    clean();
    fs::remove_file(dir.join("HEAD")).unwrap();
    lock.unlock().unwrap();
    clean();
}

#[test]
fn cleanup_queries_idle_worktrees_before_mark_only_pull_requests() {
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let (f, runner, git, repo) = mark_fixture();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(21_000 * 86_400);
    let log = f._tmp.path().join("queries");
    let gh = cleanup_gh(
        &f,
        &format!(
            "printf '%s\\n' \"$3\" >> '{}'\necho '{{\"state\":\"OPEN\",\"closedAt\":null}}'\n",
            log.display()
        ),
    );
    // Comment-only OPEN PRs without a worktree lock must not use the mark query budget.
    let head = &f.info.head_ref_oid;
    for number in 25..=45 {
        let reference = format!("refs/hunk-review/comments/pr-{number}/{head}");
        fixture_git(&repo.git_dir, &["update-ref", &reference, head]);
    }
    // The oldest worktree (24) has no mark and still goes before worktree 23.
    for number in 1..=23 {
        write(
            &f.dirs.state,
            &format!("marks/example.com/o/r/pr-{number}.json"),
            "",
        );
        File::open(mark_file(&f.dirs, number))
            .unwrap()
            .set_modified(now - Duration::from_secs(3 * 86_400 + number))
            .unwrap();
    }
    // 21 件の印だけの候補は、どの worktree 候補よりも古い。
    for (number, age) in [(22, 3_600), (23, 86_400), (24, 2 * 86_400)] {
        let worktree = Repo::worktree_path(&f.dirs, &review_pr(number));
        fs::create_dir_all(&worktree).unwrap();
        File::create(worktree.with_extension("lock"))
            .unwrap()
            .set_modified(now - Duration::from_secs(age))
            .unwrap();
    }
    run(
        &f.dirs,
        &Cleanup {
            unused_days: 0,
            closed: true,
        },
        &runner,
        &git,
        Some(&gh),
        RunOptions { now, dry_run: true },
        |_, _| panic!("OPEN"),
    )
    .unwrap();
    let numbers: Vec<_> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| line.parse::<u64>().unwrap())
        .collect();
    let expected: Vec<_> = [24, 23].into_iter().chain((4..=21).rev()).collect();
    assert_eq!(numbers, expected);
}

#[test]
fn cleanup_rotates_mark_only_state_queries_by_day() {
    use std::collections::BTreeSet;
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let day = Duration::from_secs(86_400);
    let hour = Duration::from_secs(3_600);
    // 21 件の候補のうち、初日は 3 番目から問い合わせる。
    let midnight = SystemTime::UNIX_EPOCH + day * 21_002;
    let now = midnight + hour * 2;
    let log = f._tmp.path().join("queries");
    let gh = cleanup_gh(
        &f,
        &format!(
            "printf '%s\\n' \"$3\" >> '{}'\necho '{{\"state\":\"OPEN\",\"closedAt\":null}}'\n",
            log.display()
        ),
    );
    for number in 1..=22 {
        write(
            &f.dirs.state,
            &format!("marks/example.com/o/r/pr-{number}.json"),
            "",
        );
        let modified = if number == 22 {
            midnight + hour
        } else {
            now - day * 2 + Duration::from_secs(number)
        };
        File::open(mark_file(&f.dirs, number))
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let queried = |now| -> Vec<u64> {
        fs::write(&log, "").unwrap();
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed: true,
            },
            &runner,
            &git,
            Some(&gh),
            RunOptions { now, dry_run: true },
            |_, _| panic!("OPEN"),
        )
        .unwrap();
        fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    };
    let first = queried(now);
    assert_eq!(first, (3..=21).chain([1]).collect::<Vec<u64>>());
    assert_eq!(queried(now + hour), first);
    let second = queried(midnight + day);
    assert_eq!(second, (4..=21).chain([1, 2]).collect::<Vec<u64>>());
    let all: BTreeSet<_> = first.into_iter().chain(second).collect();
    assert_eq!(all, (1..=21).collect::<BTreeSet<u64>>());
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
    let base = repo
        .merge_base(&runner, &git, &f.info.base_ref_oid, &f.info.head_ref_oid)
        .unwrap();
    assert_eq!(first.len(), 6);
    assert_eq!(first[1].key, first[2].key);
    assert_eq!((first[1].occurrence, first[2].occurrence), (0, 1));
    let mut marks = Marks::load(&f.dirs, &pr).unwrap();
    for (i, span) in first.iter().enumerate() {
        if i != 2 {
            marks
                .set(
                    &runner,
                    &git,
                    MarkTarget::new(path, span),
                    true,
                    &f.info.head_ref_oid,
                    &base,
                )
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

struct InterdiffFixture {
    tmp: tempfile::TempDir,
    source: PathBuf,
    origin: PathBuf,
    url: String,
    dirs: Dirs,
    runner: Runner,
    git: Git,
    repo: Repo,
}

impl InterdiffFixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let origin = tmp.path().join("origin.git");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&origin).unwrap();
        fixture_git(&source, &["init", "--quiet"]);
        fixture_git(&origin, &["init", "--bare", "--quiet"]);
        let url = url::Url::from_file_path(&origin).unwrap().to_string();
        let dirs = Dirs {
            config: tmp.path().join("config"),
            cache: tmp.path().join("cache"),
            state: tmp.path().join("state"),
        };
        hunk_review_core::i18n::init("ja", &dirs);
        let runner = Runner::new(&dirs).unwrap();
        let git = Git::new(&runner).unwrap();
        let repo = Repo::ensure(&runner, &git, &Repo::path(&dirs, &review_pr(1))).unwrap();
        Self {
            tmp,
            source,
            origin,
            url,
            dirs,
            runner,
            git,
            repo,
        }
    }

    fn commit(&self, message: &str) -> String {
        fixture_git(&self.source, &["add", "-A"]);
        fixture_git(&self.source, &["commit", "--quiet", "-m", message]);
        fixture_git(&self.source, &["rev-parse", "HEAD"])
    }

    fn push(&self, origin: &Path, oid: &str, reference: &str) {
        fixture_git(
            &self.source,
            &[
                "push",
                "--quiet",
                origin.to_str().unwrap(),
                &format!("+{oid}:{reference}"),
            ],
        );
    }

    fn snapshot(&self, base: &str, head: &str) {
        self.push(&self.origin, base, "refs/heads/main");
        self.push(&self.origin, head, "refs/pull/1/head");
        self.fetch(&self.repo, &self.url);
    }

    fn fetch(&self, repo: &Repo, url: &str) {
        repo.fetch(&self.runner, &self.git, url, 1, "main", FetchVia::Anonymous)
            .unwrap();
    }

    fn review<'a>(&'a self, base: &'a str, head: &'a str) -> Review<'a> {
        Review::new(
            &self.runner,
            &self.git,
            &self.repo,
            &self.url,
            1,
            FetchVia::Anonymous,
            head,
            base,
        )
    }
}

fn interdiff_file(review: &Review<'_>, path: &str) -> (FileChange, Layout) {
    let file = review
        .repo
        .diff(review.runner, review.git, review.merge_base, review.head)
        .unwrap()
        .into_iter()
        .find(|file| file.path() == path)
        .unwrap();
    let layout = match load_file(review.runner, review.git, review.repo, &file).unwrap() {
        FileView::Text { layout, .. } => layout,
        FileView::Binary => Layout::default(),
    };
    (file, layout)
}

fn detect_interdiff(
    review: &Review<'_>,
    path: &str,
    marks: &Marks,
    attempted: &mut HashSet<String>,
) -> Detection {
    let (file, layout) = interdiff_file(review, path);
    review.detect(&file, &layout, marks, attempted).unwrap()
}

fn mark_for_interdiff(review: &Review<'_>, marks: &mut Marks, path: &str, index: usize) {
    let (_, layout) = interdiff_file(review, path);
    marks
        .set(
            review.runner,
            review.git,
            MarkTarget::new(path, &layout.hunks[index]),
            true,
            review.head,
            review.merge_base,
        )
        .unwrap();
}

fn set_interdiff_mark_times(f: &InterdiffFixture, marks: &mut Marks, latest: &str) {
    let saved = mark_file(&f.dirs, 1);
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    for mark in doc["marks"].as_array_mut().unwrap() {
        mark["viewedAt"] = serde_json::json!(if mark["head"].as_str() == Some(latest) {
            "2026-11-30T10:00:00Z"
        } else {
            "2026-11-29T10:00:00Z"
        });
    }
    std::fs::write(saved, serde_json::to_vec(&doc).unwrap()).unwrap();
    marks.reload().unwrap();
}

#[test]
fn marks_keep_the_same_hunk_at_multiple_versions() {
    let f = InterdiffFixture::new();
    let path = "review.txt";
    write(&f.source, path, "old\n");
    let base = f.commit("base");
    write(&f.source, path, "new\n");
    let t1 = f.commit("T1");
    write(&f.source, "second.txt", "second\n");
    let t2 = f.commit("T2");
    write(&f.source, "third.txt", "third\n");
    let t3 = f.commit("T3");
    f.snapshot(&base, &t3);

    let pr = review_pr(1);
    let mut marks = Marks::load(&f.dirs, &pr).unwrap();
    let target = |sha: &str| {
        let (_, layout) = interdiff_file(&f.review(&base, sha), path);
        MarkTarget::new(path, &layout.hunks[0])
    };
    assert_eq!(target(&t1), target(&t3));
    let save = |marks: &mut Marks, sha: &str, viewed| {
        marks
            .set(&f.runner, &f.git, target(sha), viewed, sha, &base)
            .unwrap();
    };
    save(&mut marks, &t1, true);
    save(&mut marks, &t3, true);

    let saved = mark_file(&f.dirs, 1);
    let read = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap()
    };
    let mut doc = read();
    assert_eq!(doc["version"], 1);
    let rows = doc["marks"].as_array_mut().unwrap();
    assert_eq!(rows.len(), 2);
    let t1_row = rows
        .iter_mut()
        .find(|mark| mark["head"].as_str() == Some(t1.as_str()))
        .unwrap();
    t1_row["viewedAt"] = serde_json::json!("2026-11-29T10:00:00Z");
    t1_row["future"] = serde_json::json!({"kept": true});
    let original = doc.clone();
    let duplicate = doc["marks"][0].clone();
    doc["marks"].as_array_mut().unwrap().push(duplicate);
    std::fs::write(&saved, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(Marks::load(&f.dirs, &pr).is_err());
    std::fs::write(&saved, serde_json::to_vec(&original).unwrap()).unwrap();

    let mut marks = Marks::load(&f.dirs, &pr).unwrap();
    assert_eq!(marks.count_at(&t1), 1);
    assert_eq!(marks.count_at(&t3), 1);
    assert_eq!(marks.marks_at(&t1).next().unwrap().path(), path);
    let saved_heads: HashSet<_> = marks
        .viewed_heads(&target(&t2))
        .into_iter()
        .map(|(sha, _)| sha)
        .collect();
    assert_eq!(saved_heads, HashSet::from([t1.as_str(), t3.as_str()]));
    let (_, layout) = interdiff_file(&f.review(&base, &t2), path);
    assert!(marks.uncarried(path, &layout.hunks).is_empty());
    let mut changed_count = layout.hunks[0].clone();
    changed_count.count += 1;
    let uncarried: HashSet<_> = marks
        .uncarried(path, &[changed_count])
        .into_iter()
        .map(|mark| mark.head)
        .collect();
    assert_eq!(uncarried, saved_heads);
    let timeline = Timeline::build(&f.runner, &f.git, &f.repo, &base, &t3, &marks).unwrap();
    assert_eq!(
        timeline.entries[0],
        TimelineEntry::Base {
            merge_base: base.clone()
        }
    );
    let commits: Vec<_> = timeline.entries[1..]
        .iter()
        .map(|entry| match entry {
            TimelineEntry::Commit(commit) => {
                assert_eq!(commit.state, CommitState::Current);
                assert!(commit.available && !commit.rebased_onto_main);
                (commit.sha.as_str(), commit.subject.as_str(), commit.viewed)
            }
            TimelineEntry::Base { .. } => unreachable!(),
        })
        .collect();
    assert_eq!(
        commits,
        [
            (t1.as_str(), "T1", 1),
            (t2.as_str(), "T2", 0),
            (t3.as_str(), "T3", 1)
        ]
    );
    let viewed_at = |sha: &str| {
        let ancestors = timeline.ancestors_of(sha);
        marks
            .viewed_heads(&target(sha))
            .into_iter()
            .filter_map(|(head, _)| ancestors.contains(head).then_some(head))
            .collect::<HashSet<_>>()
    };
    assert_eq!(viewed_at(&t2), HashSet::from([t1.as_str()]));
    assert_eq!(viewed_at(&t3), HashSet::from([t1.as_str(), t3.as_str()]));

    save(&mut marks, &t1, true);
    let replaced = read();
    let row = |doc: &serde_json::Value, sha: &str| {
        doc["marks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|mark| mark["head"].as_str() == Some(sha))
            .unwrap()
            .clone()
    };
    assert_eq!(replaced["marks"].as_array().unwrap().len(), 2);
    assert_eq!(row(&replaced, &t3), row(&original, &t3));
    let replaced_t1 = row(&replaced, &t1);
    assert_ne!(replaced_t1["viewedAt"], row(&original, &t1)["viewedAt"]);
    assert_eq!(replaced_t1["future"], serde_json::json!({"kept": true}));

    let clean = || {
        let mut removed = Vec::new();
        run(
            &f.dirs,
            &Cleanup {
                unused_days: 0,
                closed: false,
            },
            &f.runner,
            &f.git,
            None,
            RunOptions {
                now: std::time::SystemTime::now(),
                dry_run: false,
            },
            |path, _| removed.push(path.to_owned()),
        )
        .unwrap();
        removed
    };
    let ref_t1 = viewed_ref(1, &t1);
    let ref_t3 = viewed_ref(1, &t3);
    assert!(clean().is_empty());
    assert!(f.repo.rev_parse(&f.runner, &f.git, &ref_t1).is_some());
    assert!(f.repo.rev_parse(&f.runner, &f.git, &ref_t3).is_some());
    save(&mut marks, &t2, false);
    let marks = Marks::load(&f.dirs, &pr).unwrap();
    assert_eq!(marks.count_at(&t1), 0);
    assert_eq!(marks.count_at(&t3), 0);
    assert!(!marks.is_viewed(&target(&t2)));
    assert_eq!(
        clean().into_iter().collect::<HashSet<_>>(),
        HashSet::from([f.repo.git_dir.join(&ref_t1), f.repo.git_dir.join(&ref_t3)])
    );
    assert!(f.repo.rev_parse(&f.runner, &f.git, &ref_t1).is_none());
    assert!(f.repo.rev_parse(&f.runner, &f.git, &ref_t3).is_none());
}

#[test]
fn timeline_keeps_force_pushed_marks_and_recognizes_a_rebase() {
    let f = InterdiffFixture::new();
    let path = "review.txt";
    write(&f.source, path, numbered(60, |_| None));
    let base = f.commit("base");
    write(&f.source, "first.txt", "first\n");
    let t1 = f.commit("T1");
    write(
        &f.source,
        path,
        numbered(60, |line| {
            matches!(line, 5 | 45).then(|| format!("edit {line}"))
        }),
    );
    let t2 = f.commit("T2");
    f.snapshot(&base, &t2);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    let review = f.review(&base, &t2);
    mark_for_interdiff(&review, &mut marks, path, 0);
    mark_for_interdiff(&review, &mut marks, path, 1);

    write(&f.source, "unfetched.txt", "not fetched\n");
    let missing = f.commit("unfetched");
    let (_, layout) = interdiff_file(&review, path);
    marks
        .set(
            &f.runner,
            &f.git,
            MarkTarget::new(path, &layout.hunks[0]),
            true,
            &missing,
            &base,
        )
        .unwrap();
    set_interdiff_mark_times(&f, &mut marks, &t2);

    fixture_git(&f.source, &["reset", "--hard", &t1]);
    write(&f.source, "replacement.txt", "replacement\n");
    let replacement = f.commit("replacement");
    f.snapshot(&base, &replacement);
    let build = |base: &str, head: &str| {
        Timeline::build(&f.runner, &f.git, &f.repo, base, head, &marks).unwrap()
    };
    let timeline = build(&base, &replacement);
    let gone = |sha: &str, subject: &str, viewed, available, rebased_onto_main| {
        TimelineEntry::Commit(Commit {
            sha: sha.into(),
            subject: subject.into(),
            state: CommitState::Gone,
            viewed,
            available,
            rebased_onto_main,
        })
    };
    assert_eq!(
        timeline.entries[3..],
        [
            gone(&missing, "", 1, false, false),
            gone(&t2, "T2", 2, true, false),
        ]
    );
    assert_eq!(
        timeline.ancestors_of(&missing),
        HashSet::from([missing.as_str()])
    );
    assert_eq!(
        timeline.ancestors_of(&t2),
        HashSet::from([t1.as_str(), t2.as_str()])
    );
    assert!(f.repo.rev_parse(&f.runner, &f.git, &missing).is_none());

    fixture_git(&f.source, &["switch", "--detach", &base]);
    write(&f.source, "main.txt", "new main\n");
    let new_base = f.commit("new base");
    fixture_git(&f.source, &["switch", "main"]);
    fixture_git(&f.source, &["rebase", &new_base]);
    let rebased = fixture_git(&f.source, &["rev-parse", "HEAD"]);
    f.snapshot(&new_base, &rebased);
    let timeline = build(&new_base, &rebased);
    assert_eq!(
        timeline.entries[0],
        TimelineEntry::Base {
            merge_base: new_base.clone()
        }
    );
    assert_eq!(
        timeline.entries[3..],
        [
            gone(&missing, "", 1, false, true),
            gone(&t2, "T2", 2, true, true),
        ]
    );
}

#[test]
fn interdiff_keeps_only_changed_unviewed_hunks_and_their_previous_patch_indices() {
    let f = InterdiffFixture::new();
    let path = "review.txt";
    let contents = |stage: u32| {
        numbered(95, |line| {
            Some(match line {
                2 if stage == 2 => "two new lines\nbefore the mark".into(),
                20 if stage == 1 => "viewed version".into(),
                20 if stage == 2 => "changed after viewing".into(),
                40 if stage == 2 => "unmarked edit".into(),
                60 if stage >= 1 => "edited duplicate".into(),
                80 if stage == 2 => "edited duplicate".into(),
                60 | 80 => "original duplicate".into(),
                _ => return None,
            })
        })
    };
    write(&f.source, ".gitattributes", "review.txt -diff\n");
    write(&f.source, path, contents(0));
    let base = f.commit("base");
    write(&f.source, path, contents(1));
    let old = f.commit("viewed");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    let before = f.review(&base, &old);
    mark_for_interdiff(&before, &mut marks, path, 0);
    mark_for_interdiff(&before, &mut marks, path, 1);

    write(&f.source, path, contents(2));
    let head = f.commit("pushed");
    f.snapshot(&base, &head);
    let review = f.review(&base, &head);
    let (file, layout) = interdiff_file(&review, path);
    assert_eq!(marks.uncarried(path, &layout.hunks).len(), 2);
    assert_eq!(layout.hunks[3].count, 2);
    let result = review
        .detect(&file, &layout, &marks, &mut HashSet::new())
        .unwrap();
    assert_eq!(result.note, None);
    assert!(!result.base_moved);
    let [changed] = result.changed.as_slice() else {
        panic!("{result:?}")
    };
    assert_eq!(changed.hunk, 1);
    assert_eq!(changed.previous.head, old);
    assert_eq!(changed.interdiff_hunks, [1]);
    assert!(changed.current_ranges[0].contains(&20));
    let edits: Vec<_> = changed
        .previous
        .layout
        .rows()
        .into_iter()
        .filter(|row| row.hunk == Some(1) && row.kind != LineKind::Context)
        .map(|row| match row.new {
            Some(i) => changed.previous.new.line(i as usize),
            None => changed.previous.old.line(row.old.unwrap() as usize),
        })
        .collect();
    assert_eq!(edits, ["viewed version", "changed after viewing"]);
}

#[test]
fn interdiff_uses_the_latest_mark_when_hunks_join_after_a_push() {
    let f = InterdiffFixture::new();
    let path = "joined.txt";
    let contents = |edits: &[(usize, &str)]| {
        numbered(38, |i| {
            edits
                .iter()
                .find(|(line, _)| *line == i)
                .map(|(_, s)| (*s).into())
        })
    };
    write(&f.source, path, contents(&[]));
    let base = f.commit("base");
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    write(&f.source, path, contents(&[(10, "early change")]));
    let early_head = f.commit("first edit");
    f.snapshot(&base, &early_head);
    mark_for_interdiff(&f.review(&base, &early_head), &mut marks, path, 0);
    write(
        &f.source,
        path,
        contents(&[(10, "early change"), (22, "later change")]),
    );
    let late_head = f.commit("separate hunks");
    f.snapshot(&base, &late_head);
    mark_for_interdiff(&f.review(&base, &late_head), &mut marks, path, 1);
    set_interdiff_mark_times(&f, &mut marks, &early_head);

    write(
        &f.source,
        path,
        contents(&[(10, "again"), (16, "joins"), (22, "again")]),
    );
    let head = f.commit("joined hunk");
    f.snapshot(&base, &head);
    let result = detect_interdiff(&f.review(&base, &head), path, &marks, &mut HashSet::new());
    let [changed] = result.changed.as_slice() else {
        panic!("{result:?}")
    };
    assert_eq!(changed.hunk, 0);
    assert_eq!(changed.previous.head, early_head);

    let saved = mark_file(&f.dirs, 1);
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    let missing_oid = "1111111111111111111111111111111111111111";

    let mut doc = original.clone();
    let older = doc["marks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|mark| mark["head"].as_str() == Some(late_head.as_str()))
        .unwrap();
    older["head"] = serde_json::json!(missing_oid);
    std::fs::write(&saved, serde_json::to_vec(&doc).unwrap()).unwrap();
    marks.reload().unwrap();
    let mut attempted = HashSet::new();
    let result = detect_interdiff(&f.review(&base, &head), path, &marks, &mut attempted);
    assert!(attempted.is_empty());
    assert_eq!(result.note, None);
    assert_eq!(result.changed.len(), 1);
    assert_eq!(result.changed[0].previous.head, early_head);

    for (field, value, note) in [
        ("mergeBase", None, None),
        ("mergeBase", Some(missing_oid), None),
        (
            "head",
            Some(missing_oid),
            Some(Note::PreviousVersionUnavailable),
        ),
    ] {
        let mut doc = original.clone();
        let latest = doc["marks"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|mark| mark["head"].as_str() == Some(early_head.as_str()))
            .unwrap();
        if let Some(value) = value {
            latest[field] = serde_json::json!(value);
        } else {
            latest.as_object_mut().unwrap().remove(field);
        }
        std::fs::write(&saved, serde_json::to_vec(&doc).unwrap()).unwrap();
        marks.reload().unwrap();
        let result = detect_interdiff(&f.review(&base, &head), path, &marks, &mut HashSet::new());
        assert_eq!(result.note, note, "missing {field}");
        assert!(result.changed.is_empty(), "missing {field}");
    }
}

#[test]
fn interdiff_keeps_the_first_change_when_the_second_mark_probe_fails() {
    use std::os::unix::fs::PermissionsExt;

    let f = InterdiffFixture::new();
    let path = "separate.txt";
    let contents = |first: &str, second: &str| {
        numbered(40, |line| match line {
            10 => Some(first.into()),
            30 => Some(second.into()),
            _ => None,
        })
    };
    write(
        &f.source,
        path,
        contents("original first", "original second"),
    );
    let base = f.commit("base");
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    write(&f.source, path, contents("original first", "viewed second"));
    let older = f.commit("second hunk");
    f.snapshot(&base, &older);
    mark_for_interdiff(&f.review(&base, &older), &mut marks, path, 0);
    write(&f.source, path, contents("viewed first", "viewed second"));
    let latest = f.commit("first hunk");
    f.snapshot(&base, &latest);
    mark_for_interdiff(&f.review(&base, &latest), &mut marks, path, 0);
    set_interdiff_mark_times(&f, &mut marks, &latest);
    write(&f.source, path, contents("pushed first", "pushed second"));
    let head = f.commit("pushed");
    f.snapshot(&base, &head);

    let shim = f.tmp.path().join("git-fail-probe");
    let real_git = f.git.program.display();
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" cat-file --batch-check=%(objecttype) -z "*)
    object=$(tr -d '\000')
    if [ "$object" = "{older}:{path}" ]; then
      echo 'injected probe failure ghp_syntheticProbe' >&2
      exit 23
    fi
    printf '%s\000' "$object" | "{real_git}" "$@"
    exit $?
    ;;
esac
exec "{real_git}" "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git = Git { program: shim };
    let review = Review::new(
        &f.runner,
        &git,
        &f.repo,
        &f.url,
        1,
        FetchVia::Anonymous,
        &head,
        &base,
    );
    let result = detect_interdiff(&review, path, &marks, &mut HashSet::new());
    let [changed] = result.changed.as_slice() else {
        panic!("{result:?}")
    };
    assert_eq!(changed.hunk, 0);
    assert_eq!(changed.previous.head, latest);
    assert_eq!(result.note, None);
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert!(log.contains("injected probe failure ghp_…"));
    assert!(!log.contains("syntheticProbe"));
}

#[test]
fn interdiff_does_not_use_an_older_mark_when_the_latest_only_changed_count() {
    let f = InterdiffFixture::new();
    let path = "duplicates.txt";
    let contents = |first: &str, second: &str| {
        numbered(50, |line| match line {
            10 => Some(first.into()),
            30 => Some(second.into()),
            _ => None,
        })
    };
    write(&f.source, path, contents("original", "original"));
    let base = f.commit("base");
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    write(&f.source, path, contents("earlier", "original"));
    let earlier = f.commit("first edit");
    f.snapshot(&base, &earlier);
    mark_for_interdiff(&f.review(&base, &earlier), &mut marks, path, 0);
    write(&f.source, path, contents("viewed", "original"));
    let latest = f.commit("second edit");
    f.snapshot(&base, &latest);
    mark_for_interdiff(&f.review(&base, &latest), &mut marks, path, 0);
    set_interdiff_mark_times(&f, &mut marks, &latest);

    write(&f.source, path, contents("viewed", "viewed"));
    let head = f.commit("duplicate the last viewed edit");
    f.snapshot(&base, &head);
    let result = detect_interdiff(&f.review(&base, &head), path, &marks, &mut HashSet::new());
    assert!(result.changed.is_empty());
    assert_eq!(result.note, None);
}

#[test]
fn interdiff_maps_deletion_anchors_at_touching_lines_and_eof() {
    let f = InterdiffFixture::new();
    let path = "delete-lines.txt";
    let contents = |stage: u32| -> String {
        (1..=40)
            .filter_map(|line| match (stage, line) {
                (1 | 2, 10 | 40) | (2, 39) => None,
                (2, 11) => Some("edited at the deletion's edge\n".into()),
                (2, 25) => Some("unrelated\n".into()),
                _ => Some(format!("line {line}\n")),
            })
            .collect()
    };
    write(&f.source, path, contents(0));
    let base = f.commit("base");
    write(&f.source, path, contents(1));
    let old = f.commit("delete a middle line and the last line");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    let before = f.review(&base, &old);
    mark_for_interdiff(&before, &mut marks, path, 0);
    mark_for_interdiff(&before, &mut marks, path, 1);

    write(&f.source, path, contents(2));
    let head = f.commit("edit at middle deletion and extend EOF deletion");
    f.snapshot(&base, &head);
    let result = detect_interdiff(&f.review(&base, &head), path, &marks, &mut HashSet::new());
    assert_eq!(result.note, None);
    assert_eq!(
        result
            .changed
            .iter()
            .map(|h| (h.hunk, h.interdiff_hunks.as_slice()))
            .collect::<Vec<_>>(),
        [(0, &[0][..]), (2, &[2][..])]
    );
    let eof = &result.changed[1].previous;
    assert!(eof.layout.rows().iter().any(|row| {
        row.hunk == Some(2)
            && row.kind == LineKind::Del
            && eof.old.line(row.old.unwrap() as usize) == "line 39"
    }));

    // After the old head becomes the base, the EOF deletion is no longer in the
    // PR patch. Its old anchor still touches the right edge of the last hunk.
    fixture_git(&f.source, &["switch", "--quiet", "--detach", &old]);
    let last_line_edited = contents(1).replace("line 39\n", "edited last line\n");
    write(&f.source, path, last_line_edited);
    let head = f.commit("edit the last surviving line");
    f.snapshot(&old, &head);
    let result = detect_interdiff(&f.review(&old, &head), path, &marks, &mut HashSet::new());
    let [changed] = result.changed.as_slice() else {
        panic!("{result:?}")
    };
    assert_eq!(changed.hunk, 0);
    assert_eq!(changed.interdiff_hunks, [0]);
    assert_eq!(
        changed.current_ranges[0].end,
        changed.previous.new.len() as u32
    );
    assert!(result.base_moved);
}

#[test]
fn interdiff_finds_a_force_pushed_head_by_ref_object_or_one_fetch() {
    let f = InterdiffFixture::new();
    let path = "force.txt";
    write(&f.source, path, "base\n");
    let base = f.commit("base");
    write(&f.source, path, "previous\n");
    let old = f.commit("previous history");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    mark_for_interdiff(&f.review(&base, &old), &mut marks, path, 0);
    let saved = std::fs::read(mark_file(&f.dirs, 1)).unwrap();
    fixture_git(&f.source, &["switch", "--quiet", "--detach", &base]);
    write(&f.source, path, "current\n");
    let head = f.commit("rewritten history");
    f.snapshot(&base, &head);

    let mut attempted = HashSet::new();
    let reference = viewed_ref(1, &old);
    fixture_git(&f.repo.git_dir, &["gc", "--prune=now"]);
    assert_eq!(
        detect_interdiff(&f.review(&base, &head), path, &marks, &mut attempted)
            .changed
            .len(),
        1
    );
    fixture_git(&f.repo.git_dir, &["update-ref", "-d", &reference]);
    assert_eq!(
        detect_interdiff(&f.review(&base, &head), path, &marks, &mut attempted)
            .changed
            .len(),
        1
    );
    assert!(attempted.is_empty());
    assert_eq!(
        f.repo.rev_parse(&f.runner, &f.git, &reference).as_deref(),
        Some(old.as_str())
    );

    let fresh_origin = f.tmp.path().join("current-only.git");
    std::fs::create_dir(&fresh_origin).unwrap();
    fixture_git(&fresh_origin, &["init", "--bare", "--quiet"]);
    f.push(&fresh_origin, &base, "refs/heads/main");
    f.push(&fresh_origin, &head, "refs/pull/1/head");
    let url = url::Url::from_file_path(&fresh_origin).unwrap().to_string();
    let repo = Repo::ensure(&f.runner, &f.git, &f.tmp.path().join("fresh.git")).unwrap();
    f.fetch(&repo, &url);
    let review = || {
        Review::new(
            &f.runner,
            &f.git,
            &repo,
            &url,
            1,
            FetchVia::Anonymous,
            &head,
            &base,
        )
    };
    let open_review = review();
    let missing = |attempted: &mut HashSet<String>| {
        let result = detect_interdiff(&open_review, path, &marks, attempted);
        assert_eq!(result.note, Some(Note::PreviousVersionUnavailable));
        assert!(result.changed.is_empty());
    };
    missing(&mut attempted);
    assert_eq!(attempted, HashSet::from([old.clone()]));
    f.push(&fresh_origin, &old, "refs/heads/old-review");
    missing(&mut attempted);
    assert!(repo.rev_parse(&f.runner, &f.git, &reference).is_none());

    let fresh_process = detect_interdiff(&review(), path, &marks, &mut HashSet::new());
    assert_eq!(fresh_process.changed.len(), 1);
    assert_eq!(
        repo.rev_parse(&f.runner, &f.git, &reference).as_deref(),
        Some(old.as_str())
    );
    assert_eq!(std::fs::read(mark_file(&f.dirs, 1)).unwrap(), saved);
}

#[test]
fn ensure_commit_warns_when_pinning_fails_and_masks_git_diagnostics() {
    use std::os::unix::fs::PermissionsExt;

    let f = InterdiffFixture::new();
    write(&f.source, "file.txt", "base\n");
    let base = f.commit("base");
    f.snapshot(&base, &base);

    let shim = f.tmp.path().join("git-fail-update-ref");
    let real_git = f.git.program.display();
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" update-ref "*) echo 'injected ref failure github_pat_syntheticRef' >&2; exit 23 ;;
esac
exec "{real_git}" "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git = Git { program: shim };
    let mut attempted = HashSet::new();
    let mut ensure = |git| {
        f.repo.ensure_commit(
            &f.runner,
            git,
            &f.url,
            1,
            &base,
            FetchVia::Anonymous,
            &mut attempted,
        )
    };
    assert!(ensure(&git));

    let lock = f.repo.git_dir.with_extension("git.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    assert!(ensure(&f.git));

    assert!(attempted.is_empty());
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert_eq!(
        log.matches("見た印の head をキャッシュに保持できない")
            .count(),
        2
    );
    assert!(log.contains("injected ref failure github_pat_…"));
    assert!(!log.contains("syntheticRef"));
}

#[test]
fn interdiff_handles_missing_paths_a_vanished_hunk_binary_and_legacy_marks() {
    let f = InterdiffFixture::new();
    let paths = [
        "gone.txt",
        "restored.txt",
        "vanished.txt",
        "binary.dat",
        "legacy.txt",
    ];
    for path in paths {
        write(&f.source, path, numbered(40, |_| None));
    }
    let base = f.commit("base");
    std::fs::remove_file(f.source.join("restored.txt")).unwrap();
    for path in ["gone.txt", "vanished.txt", "binary.dat", "legacy.txt"] {
        write(
            &f.source,
            path,
            numbered(40, |i| {
                (i == 10).then(|| {
                    if path == "vanished.txt" {
                        "const line10 = 10;\nprevious insertion".into()
                    } else {
                        "previous edit".into()
                    }
                })
            }),
        );
    }
    let old = f.commit("marked changes");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    for path in paths {
        mark_for_interdiff(&f.review(&base, &old), &mut marks, path, 0);
    }
    let saved = mark_file(&f.dirs, 1);
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    let legacy = doc["marks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|mark| mark["path"].as_str() == Some("legacy.txt"))
        .unwrap();
    legacy.as_object_mut().unwrap().remove("mergeBase");
    std::fs::write(saved, serde_json::to_vec(&doc).unwrap()).unwrap();
    marks.reload().unwrap();

    std::fs::remove_file(f.source.join("gone.txt")).unwrap();
    for path in ["restored.txt", "vanished.txt", "legacy.txt"] {
        write(
            &f.source,
            path,
            numbered(40, |i| (i == 30).then(|| "new edit".into())),
        );
    }
    write(&f.source, "binary.dat", b"now binary\0");
    let head = f.commit("pushed");
    f.snapshot(&base, &head);
    let review = f.review(&base, &head);
    for (path, expected) in [
        ("gone.txt", Some(Note::MarkedHunkGone)),
        ("restored.txt", None),
        ("vanished.txt", Some(Note::MarkedHunkGone)),
        ("binary.dat", None),
        ("legacy.txt", None),
    ] {
        let result = detect_interdiff(&review, path, &marks, &mut HashSet::new());
        assert_eq!(result.note, expected, "{path}");
        assert!(result.changed.is_empty(), "{path}");
    }
}

#[test]
fn interdiff_reports_a_moved_merge_base_and_a_path_missing_in_both_heads() {
    let f = InterdiffFixture::new();
    write(&f.source, "moved.txt", "base\n");
    write(&f.source, "removed.txt", "delete me\n");
    let base = f.commit("base");
    write(&f.source, "moved.txt", "previous\n");
    std::fs::remove_file(f.source.join("removed.txt")).unwrap();
    let old = f.commit("viewed");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    mark_for_interdiff(&f.review(&base, &old), &mut marks, "moved.txt", 0);
    mark_for_interdiff(&f.review(&base, &old), &mut marks, "removed.txt", 0);

    fixture_git(&f.source, &["switch", "--quiet", "--detach", &base]);
    write(&f.source, "removed.txt", "now delete this version\n");
    let new_base = f.commit("base moved");
    write(&f.source, "moved.txt", "current\n");
    std::fs::remove_file(f.source.join("removed.txt")).unwrap();
    let head = f.commit("rebased changes");
    f.snapshot(&new_base, &head);
    let merge_base = f
        .repo
        .merge_base(&f.runner, &f.git, &new_base, &head)
        .unwrap();
    assert_eq!(merge_base, new_base);
    let review = f.review(&merge_base, &head);
    let changed = detect_interdiff(&review, "moved.txt", &marks, &mut HashSet::new());
    assert_eq!(changed.changed.len(), 1);
    assert!(changed.base_moved);
    let deleted = detect_interdiff(&review, "removed.txt", &marks, &mut HashSet::new());
    assert_eq!(deleted.note, Some(Note::MarkedHunkGone));
    assert!(deleted.changed.is_empty());
}

#[test]
fn interdiff_reports_a_moved_base_without_a_change_between_heads() {
    let f = InterdiffFixture::new();
    let path = "rebased.txt";
    write(&f.source, path, "old base\n");
    let base = f.commit("old base");
    write(&f.source, path, "viewed\n");
    let old = f.commit("viewed change");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    mark_for_interdiff(&f.review(&base, &old), &mut marks, path, 0);

    fixture_git(&f.source, &["switch", "--quiet", "--detach", &base]);
    write(&f.source, path, "new base\n");
    let new_base = f.commit("new base");
    write(&f.source, path, "viewed\n");
    let head = f.commit("same change after rebase");
    f.snapshot(&new_base, &head);
    let review = f.review(&new_base, &head);
    let (file, layout) = interdiff_file(&review, path);
    assert_eq!(marks.uncarried(path, &layout.hunks).len(), 1);
    let result = review
        .detect(&file, &layout, &marks, &mut HashSet::new())
        .unwrap();
    assert!(result.base_moved);
    assert!(result.changed.is_empty());
    assert_eq!(result.note, None);
}

#[test]
fn interdiff_treats_a_directory_at_the_file_path_as_a_missing_blob() {
    let f = InterdiffFixture::new();
    write(&f.source, "became-dir", "base\n");
    write(&f.source, "became-file", "base\n");
    let base = f.commit("two files");
    write(&f.source, "became-dir", "viewed\n");
    std::fs::remove_file(f.source.join("became-file")).unwrap();
    write(&f.source, "became-file/child", "old directory entry\n");
    let old = f.commit("viewed");
    f.snapshot(&base, &old);
    let mut marks = Marks::load(&f.dirs, &review_pr(1)).unwrap();
    for path in ["became-dir", "became-file"] {
        mark_for_interdiff(&f.review(&base, &old), &mut marks, path, 0);
    }

    std::fs::remove_file(f.source.join("became-dir")).unwrap();
    write(&f.source, "became-dir/child", "new directory entry\n");
    std::fs::remove_dir_all(f.source.join("became-file")).unwrap();
    write(&f.source, "became-file", "current\n");
    let head = f.commit("swap file and directory");
    f.snapshot(&base, &head);
    let review = f.review(&base, &head);
    for (path, note) in [
        ("became-dir", Some(Note::MarkedHunkGone)),
        ("became-file", None),
    ] {
        let result = detect_interdiff(&review, path, &marks, &mut HashSet::new());
        assert_eq!(result.note, note, "{path}");
        assert!(result.changed.is_empty(), "{path}");
    }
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
