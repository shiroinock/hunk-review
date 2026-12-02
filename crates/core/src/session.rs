//! Opening a PR from end to end, and loading one of its files.
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::config::{Config, Dirs, FetchAuth};
use crate::hunk::{FileChange, Layout, Text};
use crate::pr::{self, Gh, PrInfo, PrRef};
use crate::proc::{Command, Runner};
use crate::repo::{FetchVia, Git, Repo};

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
    let via = match cx.config.git.fetch_auth {
        FetchAuth::Gh => FetchVia::Gh(&cx.gh),
        FetchAuth::None => FetchVia::Anonymous,
        FetchAuth::Auto => {
            if cx.gh.is_private(&cx.runner, pr)? {
                FetchVia::Gh(&cx.gh)
            } else {
                FetchVia::Anonymous
            }
        }
    };
    let repo = Repo::ensure(&cx.runner, &cx.git, &Repo::path(&cx.dirs, pr))?;
    // A push between gh's answer and the fetch leaves the fetched head past gh's: ask again once.
    let mut info = cx.gh.pr_view(&cx.runner, pr)?;
    for attempt in 0..2 {
        repo.fetch(
            &cx.runner,
            &cx.git,
            &pr.https_url(),
            pr.number,
            &info.base_ref_name,
            via.clone(),
        )?;
        match repo.check_fetched(&cx.runner, &cx.git, &info) {
            Ok(()) => break,
            Err(e) if attempt == 1 => return Err(e),
            Err(_) => info = cx.gh.pr_view(&cx.runner, pr)?,
        }
    }
    let merge_base =
        repo.merge_base(&cx.runner, &cx.git, &info.base_ref_oid, &info.head_ref_oid)?;
    let files = repo.diff(&cx.runner, &cx.git, &merge_base, &info.head_ref_oid)?;
    let worktree = Repo::worktree_path(&cx.dirs, pr);
    Ok(Opened {
        pr: pr.clone(),
        info,
        merge_base,
        files,
        repo,
        worktree,
    })
}

/// 信頼を再判定してから、新しい head を作業ツリーに置く。
pub fn open_checkout(cx: &Context, opened: &Opened) -> Result<()> {
    opened.repo.worktree(
        &cx.runner,
        &cx.git,
        &cx.dirs.worktrees(),
        &opened.worktree,
        &opened.info.head_ref_oid,
    )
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
        .with_context(|| format!("{} の base を読めない", change.old_path()))?;
    let new = read(raw.has_new(), &raw.new_oid, raw.new_mode)
        .with_context(|| format!("{} の head を読めない", change.path()))?;
    if change.binary || old.is_binary() || new.is_binary() {
        return Ok(FileView::Binary);
    }
    let layout = if change.needs_whole_hunk(|| old.bytes != new.bytes) {
        Layout::whole(raw.path(), &old, &new)
    } else {
        Layout::build(raw.path(), &old, &new, &change.hunks)
            .with_context(|| format!("{} の差分を組めない", change.path()))?
    };
    let long_lines = old.longest_line().max(new.longest_line()) > LONG_LINE;
    Ok(FileView::Text {
        old,
        new,
        layout,
        long_lines,
    })
}
