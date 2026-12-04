//! The cache clone, the fetch, the worktree and the diff (docs/design.md「6. データ」).
//!
//! - One bare clone per repository (`$XDG_CACHE_HOME/hunk-review/repos/<host>/<owner>/<repo>.git`),
//!   not a partial clone: everything is fetched up front, so no later git command goes back to
//!   the network on its own.
//! - Every git but the fetch runs with the user's and the system's settings cut
//!   (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), with the attributes read from the
//!   empty tree (a PR's `.gitattributes` cannot turn a text change into "binary" or change how
//!   files are checked out), and with no hooks. The fetch keeps the user's settings (proxies,
//!   CAs) but not their credential helpers.
//! - The user's own clones are never touched.
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::config::Dirs;
use crate::hunk::{self, FileChange, Mode};
use crate::i18n::{t, t_args};
use crate::pr::{Gh, PrInfo, PrRef};
use crate::proc::{Command, CommandFailure, Env, Runner, redact};

/// git's empty tree (SHA-1): the attributes are read from here, so there are none.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The oldest git that reads `GIT_ATTR_SOURCE` (an older one would ignore it silently).
pub const MIN_GIT: (u32, u32) = (2, 42);

/// The settings every local git runs with, after the user's and the system's are cut.
const LOCAL_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.attributesFile=/dev/null",
    "core.fsmonitor=false",
    "core.quotePath=true",
    "diff.algorithm=myers",
    "diff.noprefix=false",
    "diff.mnemonicPrefix=false",
];

/// git, found once.
#[derive(Clone, Debug)]
pub struct Git {
    pub program: PathBuf,
}

impl Git {
    pub fn new(runner: &Runner) -> Result<Self> {
        let git = Self {
            program: runner.resolve("git")?,
        };
        let out = runner.run(&git.local("git version", None).arg("version"))?;
        let version = String::from_utf8_lossy(&out);
        match parse_version(&version) {
            Some(v) if v >= MIN_GIT => Ok(git),
            _ => bail!(t_args(
                "repo.git_version",
                &[
                    ("major", &MIN_GIT.0),
                    ("minor", &MIN_GIT.1),
                    ("version", &version.trim()),
                ],
            )),
        }
    }

    /// The environment of a local git: no `GIT_*` from outside, the settings cut, the
    /// attributes from the empty tree, no prompts.
    pub fn local_env() -> Env {
        Env {
            remove_prefixes: vec!["GIT_".into()],
            set: vec![
                ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_ATTR_SOURCE".into(), EMPTY_TREE.into()),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
                ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
                ("LC_ALL".into(), "C".into()),
            ],
            ..Default::default()
        }
    }

    /// The environment of the fetch: the user's settings stay, and of the `GIT_*` from outside
    /// only the TLS and proxy ones; none that point git at another repository.
    pub fn fetch_env() -> Env {
        Env {
            remove_prefixes: vec!["GIT_".into()],
            keep_prefixes: vec!["GIT_SSL_".into(), "GIT_PROXY_".into(), "GIT_HTTP_".into()],
            set: vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
            ..Default::default()
        }
    }

    /// A local git in `git_dir` (or in the working directory when `None`).
    pub fn local(&self, label: &str, git_dir: Option<&Path>) -> Command {
        let mut cmd = Command::new(label, self.program.clone()).env(Self::local_env());
        for c in LOCAL_CONFIG {
            cmd = cmd.arg("-c").arg(c);
        }
        if let Some(dir) = git_dir {
            cmd = cmd.arg(format!("--git-dir={}", dir.display()));
        }
        cmd
    }
}

fn parse_version(out: &str) -> Option<(u32, u32)> {
    let v = out.trim().strip_prefix("git version ")?;
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// How the fetch authenticates.
#[derive(Clone, Debug)]
pub enum FetchVia<'a> {
    /// Anonymous HTTPS (a public repository).
    Anonymous,
    /// gh's credential (`gh auth git-credential`), the whole git under gh's wrapper so the
    /// token only ever lives in the children's environment.
    Gh(&'a Gh),
}

/// The cache clone of one repository.
#[derive(Clone, Debug)]
pub struct Repo {
    pub git_dir: PathBuf,
}

/// SSH と HTTPS の origin をリポジトリ名で照合する。
pub fn remote_matches(url: &str, host: &str, owner: &str, repo: &str) -> bool {
    let url = url.trim();
    let parsed;
    let (remote_host, path) = if url.contains("://") {
        let Ok(value) = url::Url::parse(url) else {
            return false;
        };
        parsed = value;
        if !matches!(parsed.scheme(), "https" | "ssh")
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return false;
        }
        (
            parsed.host_str().unwrap_or_default(),
            parsed.path().trim_start_matches('/'),
        )
    } else if let Some((remote_host, path)) = url.split_once(':') {
        if remote_host.contains('/') {
            return false;
        }
        (
            remote_host
                .rsplit_once('@')
                .map_or(remote_host, |(_, host)| host),
            path.trim_start_matches('/'),
        )
    } else {
        return false;
    };
    let Some((remote_owner, remote_repo)) = path.trim_end_matches('/').split_once('/') else {
        return false;
    };
    remote_host.eq_ignore_ascii_case(host)
        && remote_owner.eq_ignore_ascii_case(owner)
        && (remote_repo.eq_ignore_ascii_case(repo)
            || remote_repo.eq_ignore_ascii_case(&format!("{repo}.git")))
}

fn clone_objects(runner: &Runner, git: &Git, path: &Path, pr: &PrRef) -> Result<PathBuf> {
    ensure!(path.is_absolute(), t("repo.relative_path"));
    let path = path
        .canonicalize()
        .with_context(|| t("repo.open_directory"))?;
    let mut discover = git.local("git rev-parse", None).cwd(&path);
    if let Some(parent) = path.parent() {
        // Git に path の親のリポジトリを拾わせない。
        let mut ceiling = OsStr::new(":").to_os_string();
        ceiling.push(parent);
        if !parent.as_os_str().as_bytes().contains(&b':') {
            let mut env = Git::local_env();
            env.set.push(("GIT_CEILING_DIRECTORIES".into(), ceiling));
            discover = discover.env(env);
        } else {
            ensure!(
                path.join(".git").exists() || path.join("HEAD").is_file(),
                t("repo.clone_root")
            );
        }
    }
    let common = runner
        .run(
            &discover
                .clone()
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        )
        .map_err(|_| anyhow::anyhow!(t("repo.open_git")))?;
    let common = common.strip_suffix(b"\n").unwrap_or(&common);
    ensure!(!common.contains(&0), t("repo.invalid_common_dir"));
    let common = Path::new(OsStr::from_bytes(common));
    ensure!(common.is_absolute(), t("repo.relative_common_dir"));
    ensure_complete_clone(runner, git, common)?;
    let origin = runner
        .run(
            &git.local("git remote", None)
                .cwd(&path)
                .args(["remote", "get-url", "origin"]),
        )
        .map_err(|_| anyhow::anyhow!(t("repo.invalid_origin")))?;
    // URL は userinfo を含む場合があるので表示しない。
    ensure!(
        remote_matches(
            &String::from_utf8_lossy(&origin),
            &pr.host,
            &pr.owner,
            &pr.repo
        ),
        t_args("repo.origin_mismatch", &[("repo", &pr.repo_arg())])
    );
    let objects = common
        .join("objects")
        .canonicalize()
        .with_context(|| t("repo.open_objects"))?;
    ensure!(objects.is_dir(), t("repo.objects_not_directory"));
    ensure!(
        !objects
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|&byte| matches!(byte, 0 | b'\n' | b'\r')),
        t("repo.invalid_objects_path")
    );
    Ok(objects)
}

fn ensure_complete_clone(runner: &Runner, git: &Git, common: &Path) -> Result<()> {
    let command = |label| git.local(label, None).arg("--git-dir").arg(common);
    let shallow = runner
        .run(&command("git rev-parse").args(["rev-parse", "--is-shallow-repository"]))
        .map_err(|_| anyhow::anyhow!(t("repo.check_shallow")))?;
    ensure!(shallow == b"false\n", t("repo.shallow"));
    for args in [
        ["config", "--get", "extensions.partialclone"],
        [
            "config",
            "--get-regexp",
            r"^remote\..*\.(promisor|partialclonefilter)$",
        ],
    ] {
        match runner.run(&command("git config").args(args)) {
            Ok(_) => bail!(t("repo.partial")),
            Err(error)
                if error
                    .downcast_ref::<CommandFailure>()
                    .is_some_and(|e| e.code == Some(1)) => {}
            Err(_) => bail!(t("repo.check_partial")),
        }
    }
    Ok(())
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| t("repo.missing_temp_parent"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.persist(path)?;
    Ok(())
}

pub(crate) fn lock_file(path: &Path, create_new: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create_new)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(t("repo.lock_not_file")));
    }
    Ok(file)
}

// 削除された lock の inode を待っていた側は、現在の名前を取り直す。
pub(crate) fn lock_matches(file: &File, path: &Path) -> io::Result<bool> {
    let held = file.metadata()?;
    match path.symlink_metadata() {
        Ok(named) => Ok(held.dev() == named.dev() && held.ino() == named.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Git がオブジェクトを読めなくなったときの診断だけで判定する。
/// リモート ref が無い場合や、認証・接続の失敗とは区別する。
pub(crate) fn missing_objects(error: &anyhow::Error) -> bool {
    error.chain().any(|err| {
        let message = err.to_string().to_ascii_lowercase();
        [
            "bad object ",
            "missing blob ",
            "missing tree ",
            "missing commit ",
            "unable to read tree ",
            "unable to read object ",
            "unable to read sha1 file of ",
            "could not get object info",
            "not a valid object name ",
            "does not have all necessary objects",
            "did not send all necessary objects",
        ]
        .iter()
        .any(|text| message.contains(text))
            || message
                .lines()
                .any(|line| line.contains("git cat-file ") && line.ends_with(": bad file"))
            || message.lines().any(|line| {
                ["unable to read ", "could not read "].iter().any(|prefix| {
                    line.split_once(prefix)
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                        .is_some_and(crate::pr::is_oid)
                })
            })
    })
}

/// alternates のあるキャッシュで、Git がオブジェクトを読めなかった。
#[derive(Debug)]
pub struct MissingAlternate;

impl MissingAlternate {
    pub const MESSAGE_KEY: &str = "repo.missing_alternate";
}

impl std::fmt::Display for MissingAlternate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(t(Self::MESSAGE_KEY))
    }
}

impl std::error::Error for MissingAlternate {}

/// Where the PR's base and head are kept, so gc never drops them.
pub fn base_ref(branch: &str) -> String {
    // A digest of the name: two branches never nest (`release` and `release/1.2` cannot both
    // be refs), and the ref is 64 characters however long the name (a file name is 255 bytes).
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(branch.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("refs/hunk-review/base/{hex}")
}

pub fn head_ref(number: u64) -> String {
    format!("refs/hunk-review/pr/{number}")
}

pub(crate) const MARK_REFS: &str = "refs/hunk-review/marks/";
pub(crate) const COMMENT_REFS: &str = "refs/hunk-review/comments/";

pub(crate) fn mark_ref(number: u64, head: &str) -> String {
    format!("{MARK_REFS}pr-{number}/{head}")
}

impl Repo {
    pub fn path(dirs: &Dirs, pr: &PrRef) -> PathBuf {
        dirs.repos()
            .join(&pr.host)
            .join(&pr.owner)
            .join(format!("{}.git", pr.repo))
    }

    pub fn worktree_path(dirs: &Dirs, pr: &PrRef) -> PathBuf {
        dirs.worktrees()
            .join(&pr.host)
            .join(&pr.owner)
            .join(&pr.repo)
            .join(format!("pr-{}", pr.number))
    }

    /// cache clone の作成、alternates の更新、worktree の変更を直列にする。
    pub(crate) fn cache_lock(path: &Path) -> Result<File> {
        let file = Self::open_cache_lock(path)?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn try_cache_lock(path: &Path) -> Result<Option<File>> {
        Self::try_cache_lock_for(path, Duration::ZERO)
    }

    pub(crate) fn try_cache_lock_for(path: &Path, timeout: Duration) -> Result<Option<File>> {
        const RETRY_INTERVAL: Duration = Duration::from_millis(100);

        let deadline = Instant::now() + timeout;
        let file = Self::open_cache_lock(path)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                    std::thread::sleep(remaining.min(RETRY_INTERVAL));
                }
            }
        }
    }

    pub(crate) fn cache_lock_path(path: &Path) -> Result<PathBuf> {
        let parent = path
            .parent()
            .with_context(|| t("repo.missing_cache_parent"))?;
        let mut name = path
            .file_name()
            .with_context(|| t("repo.missing_cache_name"))?
            .to_os_string();
        name.push(".lock");
        Ok(parent.join(name))
    }

    fn open_cache_lock(path: &Path) -> Result<File> {
        let lock = Self::cache_lock_path(path)?;
        fs::create_dir_all(lock.parent().unwrap())?;
        Ok(match lock_file(&lock, true) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => lock_file(&lock, false)?,
            result => result?,
        })
    }

    pub(crate) fn cache_exists(dirs: &Dirs, git_dir: &Path) -> Result<bool> {
        let mut path = dirs.cache.clone();
        for part in git_dir.strip_prefix(&path)?.iter() {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(meta) => ensure!(meta.is_dir(), t("repo.cache_not_directory")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(true)
    }

    fn alternates(&self) -> PathBuf {
        self.git_dir.join("objects/info/alternates")
    }

    fn has_alternates(&self) -> bool {
        self.alternates()
            .metadata()
            .is_ok_and(|metadata| metadata.len() > 0)
    }

    fn alternate_repair(&self, worktree: &Path) -> String {
        t_args(
            "repo.alternate_repair",
            &[
                ("cache", &format_args!("{:?}", self.git_dir)),
                (
                    "worktrees",
                    &format_args!("{:?}", worktree.parent().unwrap_or(worktree)),
                ),
            ],
        )
    }

    fn reject_alternate(&self, runner: &Runner, worktree: &Path, reason: &str) -> anyhow::Error {
        let message = t_args(
            "repo.with_repair",
            &[
                ("reason", &reason),
                ("repair", &self.alternate_repair(worktree)),
            ],
        );
        runner.warn(&message);
        anyhow::anyhow!("{message}")
    }

    pub(crate) fn explain_missing(
        &self,
        runner: &Runner,
        worktree: &Path,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if missing_objects(&error) && self.has_alternates() {
            runner.warn(&t_args(
                "repo.with_repair",
                &[
                    ("reason", &t(MissingAlternate::MESSAGE_KEY)),
                    ("repair", &self.alternate_repair(worktree)),
                ],
            ));
            return MissingAlternate.into();
        }
        error
    }

    /// 手元の clone を確かめてから、無ければ alternates にその行を足す。
    /// 呼び出し側で cache clone の変更を直列にする。
    pub fn configure_alternate(
        &self,
        runner: &Runner,
        git: &Git,
        pr: &PrRef,
        path: Option<&Path>,
        worktree: &Path,
    ) -> Result<()> {
        let alternates = self.alternates();
        let mut lines = read_optional(&alternates)?.unwrap_or_default();
        let existing = lines
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty() && !line.starts_with(b"#"));
        for line in existing.clone() {
            // 相対の行は Git と同じくキャッシュの objects から解決する。
            let objects = self.git_dir.join("objects").join(OsStr::from_bytes(line));
            let checked = (|| {
                let objects = objects
                    .canonicalize()
                    .with_context(|| t("repo.open_alternate_objects"))?;
                ensure!(
                    objects.file_name() == Some(OsStr::new("objects")) && objects.is_dir(),
                    t("repo.open_alternate_objects")
                );
                let common = objects
                    .parent()
                    .with_context(|| t("repo.missing_alternate_common_dir"))?;
                ensure_complete_clone(runner, git, common)
            })();
            if let Err(error) = checked {
                let reason = t_args(
                    "repo.alternate_unusable",
                    &[("path", &format_args!("{objects:?}")), ("error", &error)],
                );
                return Err(self.reject_alternate(runner, worktree, &reason));
            }
        }
        let Some(path) = path else { return Ok(()) };
        let result = clone_objects(runner, git, path, pr).and_then(|objects| {
            ensure!(
                !objects.starts_with(self.git_dir.canonicalize()?),
                t("repo.alternate_is_cache")
            );
            Ok(objects)
        });
        let objects = match result {
            Ok(objects) => objects,
            Err(error) => {
                let reason = t_args(
                    "repo.alternate_unusable",
                    &[("path", &format_args!("{path:?}")), ("error", &error)],
                );
                if existing.clone().next().is_some() {
                    return Err(self.reject_alternate(runner, worktree, &reason));
                }
                runner.warn(&reason);
                return Ok(());
            }
        };
        let line = objects.as_os_str().as_bytes();
        if lines
            .split(|&b| b == b'\n')
            .any(|existing| existing == line)
        {
            return Ok(());
        }
        if !lines.is_empty() && !lines.ends_with(b"\n") {
            lines.push(b'\n');
        }
        lines.extend_from_slice(line);
        lines.push(b'\n');
        atomic_write(&alternates, &lines)
    }

    /// Opens the bare clone at `git_dir`, making an empty one (no template, so no hooks) when
    /// there is none.
    pub fn ensure(runner: &Runner, git: &Git, git_dir: &Path) -> Result<Self> {
        if !git_dir.join("HEAD").is_file() {
            std::fs::create_dir_all(git_dir)
                .with_context(|| t_args("repo.create_dir", &[("path", &git_dir.display())]))?;
            runner.run(
                &git.local("git init", None)
                    .args(["init", "--bare", "--quiet", "--template="])
                    .arg(git_dir),
            )?;
        }
        Ok(Self {
            git_dir: git_dir.to_path_buf(),
        })
    }

    /// Fetches the base branch and the PR's head into refs of our own
    /// (`refs/hunk-review/base/<branch>`, `refs/hunk-review/pr/<n>`); a fork's PR comes too,
    /// through `refs/pull/<n>/head`.
    pub fn fetch(
        &self,
        runner: &Runner,
        git: &Git,
        url: &str,
        number: u64,
        base: &str,
        via: FetchVia,
    ) -> Result<()> {
        ensure!(
            crate::pr::is_branch(base),
            t_args("repo.invalid_base", &[("base", &base)])
        );
        self.fetch_refs(
            runner,
            git,
            url,
            via,
            [
                format!("+refs/heads/{base}:{}", base_ref(base)),
                format!("+refs/pull/{number}/head:{}", head_ref(number)),
            ],
        )
    }

    fn fetch_refs(
        &self,
        runner: &Runner,
        git: &Git,
        url: &str,
        via: FetchVia<'_>,
        refspecs: impl IntoIterator<Item = String>,
    ) -> Result<()> {
        let mut cmd = Command::new("git fetch", git.program.clone())
            .env(Git::fetch_env())
            .args(["-c", "credential.helper="]);
        let wrapper = match via {
            FetchVia::Anonymous => Vec::new(),
            FetchVia::Gh(gh) => {
                let program = gh.program.to_string_lossy();
                ensure!(!program.contains('\''), t("repo.invalid_gh_path"));
                cmd = cmd.arg("-c").arg(format!(
                    "credential.helper=!'{program}' auth git-credential"
                ));
                gh.wrapper.clone()
            }
        };
        cmd = cmd
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.askPass=",
                "-c",
                "fetch.recurseSubmodules=false",
            ])
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
            ])
            .arg(url)
            .args(refspecs);
        // 回復の判定には Git の英語の診断を使う。
        let mut env = Git::fetch_env();
        env.set.push(("LC_ALL".into(), "C".into()));
        cmd = cmd.env(env);
        runner.run(&cmd.wrapped(&wrapper)).map(|_| ())
    }

    /// Finds or fetches a viewed head, keeping it under this PR's mark ref when possible.
    /// Only actual fetch attempts are recorded in the caller's process-wide set.
    /// Takes a blocking cache lock and may fetch over the network. Call off the UI thread
    /// and without holding the cache lock.
    #[allow(clippy::too_many_arguments)] // fetch と同じ引数(url・number・via)に head と記録を足したもの
    pub fn ensure_commit(
        &self,
        runner: &Runner,
        git: &Git,
        url: &str,
        number: u64,
        head: &str,
        via: FetchVia<'_>,
        attempted: &mut HashSet<String>,
    ) -> bool {
        if !crate::pr::is_oid(head) {
            runner.warn(t("repo.invalid_mark_head"));
            return false;
        }
        let _cache = match Self::cache_lock(&self.git_dir) {
            Ok(lock) => lock,
            Err(error) => {
                runner.warn(&redact(&t_args(
                    "repo.retain_mark_head",
                    &[("error", &format_args!("{error:#}"))],
                )));
                return self.probe_commit(runner, git, head).is_ok();
            }
        };
        self.retain_commit_locked(
            runner,
            git,
            url,
            head,
            via,
            attempted,
            &mark_ref(number, head),
            false,
        )
    }

    /// The caller holds the cache lock across the batch.
    #[allow(clippy::too_many_arguments)] // Same fetch context as ensure_commit.
    pub(crate) fn retain_comment_commit_locked(
        &self,
        runner: &Runner,
        git: &Git,
        url: &str,
        number: u64,
        head: &str,
        via: FetchVia<'_>,
        attempted: &mut HashSet<String>,
    ) {
        if !crate::pr::is_oid(head) {
            runner.warn(t("comments.invalid_commit"));
            return;
        }
        let head = head.to_ascii_lowercase();
        let reference = format!("{COMMENT_REFS}pr-{number}/{head}");
        self.retain_commit_locked(runner, git, url, &head, via, attempted, &reference, true);
    }

    fn probe_commit(&self, runner: &Runner, git: &Git, head: &str) -> Result<()> {
        runner
            .run(&self.git(git, "git cat-file").args([
                "cat-file",
                "-e",
                &format!("{head}^{{commit}}"),
            ]))
            .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    fn retain_commit_locked(
        &self,
        runner: &Runner,
        git: &Git,
        url: &str,
        head: &str,
        via: FetchVia<'_>,
        attempted: &mut HashSet<String>,
        reference: &str,
        comment: bool,
    ) -> bool {
        let (retain_key, fetch_key) = if comment {
            ("comments.retain_commit", "comments.fetch_commit")
        } else {
            ("repo.retain_mark_head", "repo.fetch_mark_head")
        };
        if self.probe_commit(runner, git, head).is_ok() {
            if !fs::read_to_string(self.git_dir.join(reference))
                .is_ok_and(|contents| contents.trim_end() == head)
                && let Err(error) = runner.run(&self.git(git, "git update-ref").args([
                    "update-ref",
                    "--no-deref",
                    reference,
                    head,
                ]))
            {
                runner.warn(&redact(&t_args(
                    retain_key,
                    &[("error", &format_args!("{error:#}"))],
                )));
            }
            return true;
        }
        if !attempted.insert(head.to_ascii_lowercase()) {
            return false;
        }
        let fetched = self
            .fetch_refs(runner, git, url, via, [format!("+{head}:{reference}")])
            .and_then(|()| self.probe_commit(runner, git, head));
        match fetched {
            Ok(()) => true,
            Err(error) => {
                runner.warn(&redact(&t_args(
                    fetch_key,
                    &[("error", &format_args!("{error:#}"))],
                )));
                false
            }
        }
    }

    pub(crate) fn git(&self, git: &Git, label: &str) -> Command {
        git.local(label, Some(&self.git_dir))
    }

    pub(crate) fn remove_worktree(&self, runner: &Runner, git: &Git, path: &Path) -> Result<()> {
        if runner
            .run(
                &self
                    .git(git, "git worktree")
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(path),
            )
            .is_err()
        {
            match fs::remove_dir_all(path) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        runner.run(&self.git(git, "git worktree").args(["worktree", "prune"]))?;
        Ok(())
    }

    /// Whether `oid` is a commit that `reference` contains.
    pub fn contains(&self, runner: &Runner, git: &Git, oid: &str, reference: &str) -> bool {
        runner
            .run(&self.git(git, "git merge-base").args([
                "merge-base",
                "--is-ancestor",
                oid,
                reference,
            ]))
            .is_ok()
    }

    /// The commit `reference` points at.
    pub fn rev_parse(&self, runner: &Runner, git: &Git, reference: &str) -> Option<String> {
        let out = runner
            .run(&self.git(git, "git rev-parse").args([
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ]))
            .ok()?;
        Some(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Checks the fetched refs hold the commits gh named.
    pub fn check_fetched(&self, runner: &Runner, git: &Git, info: &PrInfo) -> Result<()> {
        for reference in [head_ref(info.number), base_ref(&info.base_ref_name)] {
            // rev_parse と contains は真偽だけを返すため、先にオブジェクトの欠損を拾う。
            runner.run(
                &self
                    .git(git, "git cat-file")
                    .args(["cat-file", "-t", &reference]),
            )?;
        }
        // The head must be exactly gh's: a push after gh answered (even a fast-forward) means
        // the facts are stale, and the caller asks gh again.
        ensure!(
            self.rev_parse(runner, git, &head_ref(info.number))
                .as_deref()
                == Some(&info.head_ref_oid[..]),
            t_args("repo.unexpected_head", &[("sha", &&info.head_ref_oid[..7])])
        );
        ensure!(
            self.contains(
                runner,
                git,
                &info.base_ref_oid,
                &base_ref(&info.base_ref_name)
            ),
            t_args("repo.missing_base", &[("sha", &&info.base_ref_oid[..7])])
        );
        Ok(())
    }

    pub fn merge_base(&self, runner: &Runner, git: &Git, a: &str, b: &str) -> Result<String> {
        let out = runner.run(&self.git(git, "git merge-base").args(["merge-base", a, b]))?;
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        ensure!(crate::pr::is_oid(&oid), t("repo.invalid_merge_base"));
        Ok(oid)
    }

    /// The PR's files and their `-U3` hunks, from `base` to `head`: one `--raw` list and one
    /// patch over the whole range (a pathspec would turn a rename into one whole-file hunk).
    pub fn diff(
        &self,
        runner: &Runner,
        git: &Git,
        base: &str,
        head: &str,
    ) -> Result<Vec<FileChange>> {
        const COMMON: &[&str] = &[
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "--ignore-submodules=none",
        ];
        let raw = runner.run(
            &self
                .git(git, "git diff")
                .args(["diff", "--raw", "-z", "--no-abbrev"])
                .args(COMMON)
                .args([base, head]),
        )?;
        let patch = runner.run(
            &self
                .git(git, "git diff")
                .args([
                    "diff",
                    "-U3",
                    "--diff-algorithm=myers",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                ])
                .args(COMMON)
                .args([base, head]),
        )?;
        hunk::attach(hunk::parse_raw(&raw)?, hunk::parse_patch(&patch)?)
    }

    /// The content of one side of a file. A submodule is the line git's patch shows for it.
    pub fn content(&self, runner: &Runner, git: &Git, oid: &str, mode: Mode) -> Result<Vec<u8>> {
        if mode.is_gitlink() {
            return Ok(format!("Subproject commit {oid}\n").into_bytes());
        }
        ensure!(
            crate::pr::is_oid(oid),
            t_args("repo.invalid_blob", &[("sha", &oid)])
        );
        runner.run(
            &self
                .git(git, "git cat-file")
                .args(["cat-file", "blob", oid]),
        )
    }

    /// The PR's worktree at `path`, detached at `head`. Made when missing; moved to `head` when
    /// it is already there (after a push).
    pub fn worktree(
        &self,
        runner: &Runner,
        git: &Git,
        root: &Path,
        path: &Path,
        head: &str,
    ) -> Result<()> {
        ensure!(path.starts_with(root), t("repo.worktree_outside_cache"));
        // A worktree whose clone is gone (the cache cleared in part) is made again.
        if path.join(".git").exists() {
            let checkout = runner.run(
                &git.local("git checkout", None)
                    .cwd(path)
                    .args(["checkout", "--quiet", "--force", "--detach", head]),
            );
            match checkout {
                Ok(_) => return Ok(()),
                // オブジェクトが欠けている場合は既存の worktree を残す。
                Err(error) if missing_objects(&error) && self.has_alternates() => {
                    return Err(error);
                }
                Err(_) => (),
            }
        }
        // The directory goes first, so prune drops its registration (with a lock left by a
        // checkout that was cut off) and `worktree add` is not refused.
        if path.exists() {
            std::fs::remove_dir_all(path)
                .with_context(|| t_args("repo.remove_worktree", &[("path", &path.display())]))?;
        }
        runner.run(&self.git(git, "git worktree").args(["worktree", "prune"]))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        runner.run(
            &self
                .git(git, "git worktree")
                // Twice: also over a registration left locked by an add that was cut off
                // (prune keeps those), which would refuse this add for good.
                .args([
                    "worktree", "add", "--quiet", "--force", "--force", "--detach",
                ])
                .arg(path)
                .arg(head),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage4_scp_origin_rejects_slash_before_colon() {
        for url in [
            "/srv/mirrors/alice@github.com:o/r",
            "mirrors/alice@github.com:o/r",
        ] {
            assert!(!remote_matches(url, "github.com", "o", "r"), "{url}");
        }
        assert!(remote_matches(
            "alice@github.com:/o/r",
            "github.com",
            "o",
            "r"
        ));
    }

    #[test]
    fn stage4_followup_scp_origin_strips_user_and_leading_slash() {
        for url in [
            "git@github.com:/o/r",
            "alice@GitHub.COM:O/R.git",
            "alice@work@github.com:/o/r",
            "github.com:/o/r",
        ] {
            assert!(remote_matches(url, "github.com", "o", "r"), "{url}");
        }
        assert!(!remote_matches(
            "alice@work-github:o/r",
            "github.com",
            "o",
            "r"
        ));
    }

    #[test]
    fn base_refs_never_nest_and_stay_short() {
        let long = "\u{65e5}\u{672c}\u{8a9e}".repeat(30);
        assert_eq!(base_ref(&long).len(), base_ref("main").len());
        assert!(!base_ref("release/1.2").starts_with(&base_ref("release")));
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("git version 2.56.1\n"), Some((2, 56)));
        assert_eq!(
            parse_version("git version 2.39.5 (Apple Git-154)"),
            Some((2, 39))
        );
        assert!(parse_version("git version 2.39.5").unwrap() < MIN_GIT);
        assert_eq!(parse_version("nope"), None);
    }

    #[test]
    fn stage4_matches_origin_and_detects_missing_objects() {
        for url in [
            "https://EXAMPLE.com/O/R",
            "https://user:token@example.com/o/R.GIT",
            "git@EXAMPLE.COM:o/r.git",
            "ssh://git@EXAMPLE.COM/O/R.git",
        ] {
            assert!(remote_matches(url, "example.com", "o", "r"), "{url}");
        }
        for url in [
            "git@example.com:wrong/r",
            "https://example.com/o/other.git",
            "https://example.com@other.com/o/r",
            "ssh://git@example.com",
            "/example.com/o/r",
        ] {
            assert!(!remote_matches(url, "example.com", "o", "r"), "{url}");
        }
        for message in [
            "fatal: bad object abc",
            "fatal: unable to read tree abc",
            "fatal: git cat-file: could not get object info",
            "missing tree abc",
            "error: unable to read sha1 file of src/a.ts (0123456789abcdef0123456789abcdef01234567)",
        ] {
            assert!(missing_objects(&anyhow::anyhow!("{message}")), "{message}");
        }
        for message in [
            "couldn't find remote ref refs/pull/3/head",
            "Authentication failed",
            "unable to read askpass response",
        ] {
            assert!(!missing_objects(&anyhow::anyhow!("{message}")), "{message}");
        }
    }
}
