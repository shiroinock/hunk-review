//! The cache clone, the fetch, the diff and the rows, against real git: a repository made here
//! stands in for GitHub (`refs/pull/1/head` included), fetched over `file://`.
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::cleanup::{RunOptions, run};
use hunk_review_core::config::{Cleanup, Dirs};
use hunk_review_core::hunk::{LineKind, Status};
use hunk_review_core::marks::{MarkTarget, Marks, Progress, progress};
use hunk_review_core::pr::{Gh, PrInfo, PrRef};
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
    assert_eq!(error.to_string(), MissingAlternate::MESSAGE);
    let log = std::fs::read_to_string(f.dirs.log().join("hunk-review.log")).unwrap();
    assert!(log.contains(MissingAlternate::MESSAGE));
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
            ("pr-3".into(), "終了".into()),
            ("3".into(), "ref の掃除".into()),
        ]
    );
    assert!(one.exists() && worktree(3).exists() && legacy.exists());
    assert!(!worktree(7).with_extension("lock").exists());
    assert!(repo.rev_parse(&runner, &git, &head_ref(1)).is_some());
    assert!(repo.rev_parse(&runner, &git, &head_ref(3)).is_some());
    assert_eq!(clean(false), dry_run);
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
    let before = std::fs::read_to_string(&log).unwrap();

    marks
        .set(&runner, &git, mark_target(), true, head, base)
        .unwrap();
    assert!(repo.git_dir.join(viewed_ref(1, head)).is_file());
    let after = std::fs::read_to_string(&log).unwrap();
    let commands: Vec<_> = after[before.len()..]
        .lines()
        .map(|line| line.split_once(' ').unwrap().1)
        .collect();
    assert_eq!(commands, ["git update-ref 0"]);

    marks
        .set(&runner, &git, mark_target(), true, head, base)
        .unwrap();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), after);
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
  1|5|6|7|8|9) echo '{"state":"MERGED","closedAt":"2025-12-02T02:00:00+02:00"}' ;;
  2) echo '{"state":"CLOSED","closedAt":"2025-12-03T00:00:00Z"}' ;;
  3) echo '{"state":"OPEN","closedAt":"2025-12-01T00:00:00Z"}' ;;
  4) echo '{"state":"MERGED","closedAt":null}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let head = &f.info.head_ref_oid;
    let base = &f.info.base_ref_oid;
    let worktree = |n| Repo::worktree_path(&f.dirs, &review_pr(n));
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
    let planned = clean(&settings, true);
    assert!(
        mark_paths
            .iter()
            .all(|path| planned.contains(path) && path.exists())
    );
    assert!(worktree(1).is_dir());
    assert_eq!(clean(&settings, false), planned);
    assert!(!worktree(1).exists());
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
fn cleanup_queries_idle_worktrees_before_mark_only_pull_requests() {
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    let f = fixture();
    let runner = Runner::new(&f.dirs).unwrap();
    let git = Git::new(&runner).unwrap();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(21_000 * 86_400);
    let log = f._tmp.path().join("queries");
    let gh = cleanup_gh(
        &f,
        &format!(
            "printf '%s\\n' \"$3\" >> '{}'\necho '{{\"state\":\"OPEN\",\"closedAt\":null}}'\n",
            log.display()
        ),
    );
    for number in 1..=24 {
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
