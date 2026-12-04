//! Opening a PR from end to end, and loading one of its files.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, ensure};

use crate::cleanup::WorktreeLease;
use crate::config::{Config, Dirs, FetchAuth};
use crate::hunk::{FileChange, Layout, Text};
use crate::i18n::{t, t_args};
use crate::interdiff;
use crate::pr::{self, Gh, PrInfo, PrRef};
use crate::proc::{Command, Runner};
use crate::repo::{FetchVia, Git, Repo, missing_objects};

/// Lines longer than this are not colored (minified code); they are still shown in full.
pub const LONG_LINE: usize = 2000;

/// What every step needs: the places, the settings, and the programs, found once.
#[derive(Clone, Debug)]
pub struct Context {
    pub dirs: Dirs,
    pub config: Config,
    pub runner: Runner,
    pub git: Git,
    pub gh: Gh,
}

impl Context {
    pub fn new(dirs: Dirs, config: Config) -> Result<Self> {
        let runner = Runner::new(&dirs)?;
        let git = Git::new(&runner)?;
        let gh = Gh::new(&runner, &config.gh.wrapper)?;
        Ok(Self {
            dirs,
            config,
            runner,
            git,
            gh,
        })
    }

    /// Reads the PR to open from the command line. A bare number is a PR of the clone `cwd`
    /// is in (its `origin`).
    pub fn target(&self, target: &str, cwd: &Path) -> Result<PrRef> {
        pr::parse(target, || {
            // The user's own clone, read with the user's settings (`url.*.insteadOf`,
            // `safe.directory`): it is theirs, not a PR's.
            let out = self.runner.run(
                &Command::new("git remote", self.git.program.clone())
                    .env(Git::fetch_env())
                    .cwd(cwd)
                    .args(["remote", "get-url", "origin"]),
            )?;
            pr::parse_remote(&String::from_utf8_lossy(&out))
        })
    }
}

/// An opened PR.
#[derive(Clone, Debug)]
pub struct Opened {
    pub pr: PrRef,
    pub info: PrInfo,
    pub merge_base: String,
    pub files: Vec<FileChange>,
    pub repo: Repo,
    pub worktree: PathBuf,
    viewing: Option<String>,
    lease: Arc<WorktreeLease>,
    fetch_with_gh: bool,
    attempted: Arc<Mutex<HashSet<String>>>,
}

impl Opened {
    /// 窓の試験用:git に触れず、`lease_base` の隣の lock を握った `Opened` を作る。
    #[cfg(any(test, feature = "test-support"))]
    pub fn detached(
        pr: PrRef,
        info: PrInfo,
        merge_base: String,
        files: Vec<FileChange>,
        repo: Repo,
        worktree: PathBuf,
        lease_base: &Path,
    ) -> Result<Self> {
        let lease = Arc::new(WorktreeLease::open(lease_base)?);
        Ok(Self {
            pr,
            info,
            merge_base,
            files,
            repo,
            worktree,
            viewing: None,
            lease,
            fetch_with_gh: false,
            attempted: Arc::default(),
        })
    }

    pub fn shown_head(&self) -> &str {
        self.viewing.as_deref().unwrap_or(&self.info.head_ref_oid)
    }

    pub fn is_head(&self) -> bool {
        self.shown_head()
            .eq_ignore_ascii_case(&self.info.head_ref_oid)
    }

    /// Load a version from the cache clone while keeping the PR's head worktree.
    pub fn at_version(&self, cx: &Context, t_oid: &str) -> Result<Self> {
        ensure!(
            pr::is_oid(t_oid),
            t_args("pr.invalid_commit", &[("sha", &t_oid)])
        );
        if t_oid.eq_ignore_ascii_case(self.shown_head()) {
            return Ok(self.clone());
        }
        let oid = t_oid.to_ascii_lowercase();
        if self.repo.rev_parse(&cx.runner, &cx.git, &oid).is_none() {
            let available = self.with_attempted(|attempted| {
                self.repo.ensure_commit(
                    &cx.runner,
                    &cx.git,
                    &self.pr.https_url(),
                    self.pr.number,
                    &oid,
                    self.fetch_via(cx),
                    attempted,
                )
            });
            ensure!(available, t("review.version_unavailable"));
        }
        let merge_base =
            self.repo
                .merge_base(&cx.runner, &cx.git, &self.info.base_ref_oid, &oid)?;
        let files = self.repo.diff(&cx.runner, &cx.git, &merge_base, &oid)?;
        Ok(Self {
            pr: self.pr.clone(),
            info: self.info.clone(),
            viewing: (!oid.eq_ignore_ascii_case(&self.info.head_ref_oid)).then_some(oid),
            merge_base,
            files,
            repo: self.repo.clone(),
            worktree: self.worktree.clone(),
            lease: self.lease.clone(),
            fetch_with_gh: self.fetch_with_gh,
            attempted: self.attempted.clone(),
        })
    }

    fn fetch_via<'a>(&self, cx: &'a Context) -> FetchVia<'a> {
        if self.fetch_with_gh {
            FetchVia::Gh(&cx.gh)
        } else {
            FetchVia::Anonymous
        }
    }

    pub fn interdiff<'a>(&'a self, cx: &'a Context, url: &'a str) -> interdiff::Review<'a> {
        interdiff::Review::new(
            &cx.runner,
            &cx.git,
            &self.repo,
            url,
            self.pr.number,
            self.fetch_via(cx),
            self.shown_head(),
            &self.merge_base,
        )
    }

    /// Share historical fetch attempts across classifications, versions, and reloads.
    /// The callback may wait for Git, so call this on a background thread.
    pub fn with_attempted<T>(&self, run: impl FnOnce(&mut HashSet<String>) -> T) -> T {
        let mut attempted = self
            .attempted
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        run(&mut attempted)
    }

    /// PR の lock を引き継いで、新しい head の差分を読み込む。
    pub fn reload_prepare(&self, cx: &Context) -> Result<Self> {
        let mut next = prepare(cx, &self.pr, self.worktree.clone(), self.lease.clone())?;
        next.attempted = self.attempted.clone();
        Ok(next)
    }

    /// 全文を読み込む。開いている作業ツリーはオブジェクトが欠けても残す。
    pub fn load_file(&self, cx: &Context, change: &FileChange) -> Result<FileView> {
        load_file(&cx.runner, &cx.git, &self.repo, change)
            .map_err(|error| self.repo.explain_missing(&cx.runner, &self.worktree, error))
    }
}

/// Asks gh about the PR, fetches it into the cache clone, takes the diff from the merge-base
/// to the head, and checks the head out in the PR's worktree.
pub fn open(cx: &Context, pr: &PrRef) -> Result<Opened> {
    let opened = open_prepare(cx, pr)?;
    open_checkout(cx, &opened)?;
    Ok(opened)
}

/// checkout の前に新しい head の差分を確定する。
pub fn open_prepare(cx: &Context, pr: &PrRef) -> Result<Opened> {
    let pr = pr.canonical()?;
    let worktree = Repo::worktree_path(&cx.dirs, &pr);
    let lease = Arc::new(WorktreeLease::open(&worktree)?);
    prepare(cx, &pr, worktree, lease)
}

fn prepare(
    cx: &Context,
    pr: &PrRef,
    worktree: PathBuf,
    lease: Arc<WorktreeLease>,
) -> Result<Opened> {
    let via = match cx.config.git.fetch_auth {
        FetchAuth::Gh => FetchVia::Gh(&cx.gh),
        FetchAuth::None => FetchVia::Anonymous,
        FetchAuth::Auto if cx.gh.is_private(&cx.runner, pr)? => FetchVia::Gh(&cx.gh),
        FetchAuth::Auto => FetchVia::Anonymous,
    };
    let path = Repo::path(&cx.dirs, pr);
    Repo::cache_exists(&cx.dirs, &path)?;
    let alternate = cx.config.clones.get(&pr.repo_arg()).map(PathBuf::as_path);
    let repo = {
        let _cache = Repo::cache_lock(&path)?;
        let repo = Repo::ensure(&cx.runner, &cx.git, &path)?;
        repo.configure_alternate(&cx.runner, &cx.git, pr, alternate, &worktree)?;
        repo
    };
    let fetch_with_gh = matches!(via, FetchVia::Gh(_));
    let (info, merge_base, files) = fetch_diff(cx, pr, &repo, via)
        .map_err(|error| repo.explain_missing(&cx.runner, &worktree, error))?;
    Ok(Opened {
        pr: pr.clone(),
        info,
        merge_base,
        files,
        repo,
        worktree,
        viewing: None,
        lease,
        fetch_with_gh,
        attempted: Arc::default(),
    })
}

fn fetch_diff(
    cx: &Context,
    pr: &PrRef,
    repo: &Repo,
    via: FetchVia<'_>,
) -> Result<(PrInfo, String, Vec<FileChange>)> {
    // A push between gh's answer and the fetch leaves the fetched head past gh's: ask again once.
    let mut info = cx.gh.pr_view(&cx.runner, pr)?;
    for attempt in 0..2 {
        {
            let _cache = Repo::cache_lock(&repo.git_dir)?;
            repo.fetch(
                &cx.runner,
                &cx.git,
                &pr.https_url(),
                pr.number,
                &info.base_ref_name,
                via.clone(),
            )?;
        }
        match repo.check_fetched(&cx.runner, &cx.git, &info) {
            Ok(()) => break,
            Err(e) if attempt == 1 || missing_objects(&e) => return Err(e),
            Err(_) => info = cx.gh.pr_view(&cx.runner, pr)?,
        }
    }
    let merge_base =
        repo.merge_base(&cx.runner, &cx.git, &info.base_ref_oid, &info.head_ref_oid)?;
    let files = repo.diff(&cx.runner, &cx.git, &merge_base, &info.head_ref_oid)?;
    Ok((info, merge_base, files))
}

/// 信頼を再判定してから、新しい head を作業ツリーに置く。
pub fn open_checkout(cx: &Context, opened: &Opened) -> Result<()> {
    let cache = Repo::cache_lock(&opened.repo.git_dir)?;
    opened
        .repo
        .worktree(
            &cx.runner,
            &cx.git,
            &cx.dirs.worktrees(),
            &opened.worktree,
            &opened.info.head_ref_oid,
        )
        .map_err(|error| {
            opened
                .repo
                .explain_missing(&cx.runner, &opened.worktree, error)
        })?;
    drop(cache);
    opened.lease.opened(&cx.runner);
    Ok(())
}

/// One file, ready to show.
#[derive(Clone, Debug)]
pub enum FileView {
    /// Shown as `2 進` only.
    Binary,
    Text {
        old: Text,
        new: Text,
        layout: Layout,
        /// A line is too long to color (minified code).
        long_lines: bool,
    },
}

/// Reads both sides of `change` in full and lays its hunks over them.
pub fn load_file(runner: &Runner, git: &Git, repo: &Repo, change: &FileChange) -> Result<FileView> {
    let raw = &change.raw;
    let read = |present: bool, oid: &str, mode| -> Result<Text> {
        Ok(Text::new(if present {
            repo.content(runner, git, oid, mode)?
        } else {
            Vec::new()
        }))
    };
    let old = read(raw.has_old(), &raw.old_oid, raw.old_mode)
        .with_context(|| t_args("session.read_base", &[("path", &change.old_path())]))?;
    let new = read(raw.has_new(), &raw.new_oid, raw.new_mode)
        .with_context(|| t_args("session.read_head", &[("path", &change.path())]))?;
    if change.binary || old.is_binary() || new.is_binary() {
        return Ok(FileView::Binary);
    }
    let layout = if change.needs_whole_hunk(|| old.bytes != new.bytes) {
        Layout::whole(raw.path(), &old, &new)
    } else {
        Layout::build(raw.path(), &old, &new, &change.hunks)
            .with_context(|| t_args("session.layout", &[("path", &change.path())]))?
    };
    let long_lines = old.longest_line().max(new.longest_line()) > LONG_LINE;
    Ok(FileView::Text {
        old,
        new,
        layout,
        long_lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn at_version_uses_its_own_merge_base_and_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let worktree = root.join("source");
        std::fs::create_dir(&worktree).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(&worktree)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        let commit = |path: &str| {
            std::fs::write(worktree.join(path), path).unwrap();
            git(&["add", path]);
            git(&["commit", "-m", path]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-b", "main"]);
        let fork = commit("common.txt");
        git(&["switch", "-c", "old"]);
        let old = commit("old.txt");
        git(&["switch", "main"]);
        let base = commit("base.txt");
        git(&["switch", "-c", "topic"]);
        let head = commit("new.txt");
        let dirs = Dirs {
            config: root.join("config"),
            cache: root.join("cache"),
            state: root.join("state"),
        };
        let cx = Context {
            runner: Runner::new(&dirs).unwrap(),
            git: Git {
                program: "git".into(),
            },
            gh: Gh {
                program: "gh".into(),
                wrapper: Vec::new(),
            },
            config: Config::default(),
            dirs,
        };
        let repo = Repo {
            git_dir: worktree.join(".git"),
        };
        let pr = pr::parse("owner/repo#1", || unreachable!()).unwrap();
        let files = repo.diff(&cx.runner, &cx.git, &base, &head).unwrap();
        let opened = Opened::detached(
            pr,
            PrInfo {
                number: 1,
                title: String::new(),
                url: String::new(),
                state: "OPEN".into(),
                base_ref_name: "main".into(),
                base_ref_oid: base.clone(),
                head_ref_name: "topic".into(),
                head_ref_oid: head.clone(),
                is_cross_repository: false,
            },
            base.clone(),
            files,
            repo,
            worktree.clone(),
            &root.join("lease"),
        )
        .unwrap();
        let historical = opened.at_version(&cx, &old).unwrap();
        assert_eq!(historical.shown_head(), old);
        assert!(!historical.is_head());
        assert_eq!(historical.merge_base, fork);
        assert_eq!(
            historical
                .files
                .iter()
                .map(FileChange::path)
                .collect::<Vec<_>>(),
            ["old.txt"]
        );
        assert_eq!(historical.info.head_ref_oid, head);
        assert_eq!(historical.worktree, worktree);
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert!(Arc::ptr_eq(&historical.lease, &opened.lease));

        let current = historical.at_version(&cx, &head).unwrap();
        assert!(current.is_head());
        assert_eq!(current.viewing, None);
        assert_eq!(current.merge_base, base);
        assert_eq!(
            current
                .files
                .iter()
                .map(FileChange::path)
                .collect::<Vec<_>>(),
            ["new.txt"]
        );
    }
}
