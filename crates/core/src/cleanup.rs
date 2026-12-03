//! 使用中の worktree を守り、使われなくなった worktree を掃除する。
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::{Cleanup, Dirs};
use crate::pr::{Gh, PrRef};
use crate::proc::Runner;
use crate::repo::{Git, Repo, lock_file};

const DAY: Duration = Duration::from_secs(86_400);
const HEARTBEAT: Duration = Duration::from_secs(600);
const OPEN_WAIT: Duration = Duration::from_secs(10);
const OPEN_INTERVAL: Duration = Duration::from_millis(200);
const MAX_STATE_QUERIES: usize = 20;

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

fn open_lock(path: &Path) -> Result<(File, bool)> {
    match lock_file(path, true) {
        Ok(file) => Ok((file, true)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Ok((lock_file(path, false)?, false))
        }
        Err(error) => Err(error.into()),
    }
}

fn try_lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// 開いた PR を掃除から守る。最後の参照が閉じるまで lock を握る。
#[derive(Debug)]
pub(crate) struct WorktreeLease {
    file: Arc<File>,
    heartbeat: OnceLock<Option<(Sender<()>, JoinHandle<()>)>>,
}

impl WorktreeLease {
    pub(crate) fn open(worktree: &Path) -> Result<Self> {
        let path = lock_path(worktree);
        fs::create_dir_all(path.parent().context("worktree の親が無い")?)?;
        let (file, _) = open_lock(&path)?;
        let deadline = Instant::now() + OPEN_WAIT;
        while !try_lock(&file)? {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("別の窓で開いている(または掃除中)");
            }
            thread::sleep(remaining.min(OPEN_INTERVAL));
        }
        Ok(Self {
            file: Arc::new(file),
            heartbeat: OnceLock::new(),
        })
    }

    pub(crate) fn opened(&self, runner: &Runner) {
        touch(&self.file, runner);
        self.heartbeat.get_or_init(|| {
            let (stop, stopped) = mpsc::channel();
            let file = self.file.clone();
            let worker_runner = runner.clone();
            match thread::Builder::new()
                .name("worktree-lease".into())
                .spawn(move || {
                    loop {
                        let timeout = matches!(
                            stopped.recv_timeout(HEARTBEAT),
                            Err(RecvTimeoutError::Timeout)
                        );
                        touch(&file, &worker_runner);
                        if !timeout {
                            break;
                        }
                    }
                }) {
                Ok(thread) => Some((stop, thread)),
                Err(error) => {
                    runner.warn(&format!("worktree の使用時刻を定期更新できない ({error})"));
                    None
                }
            }
        });
    }
}

impl Drop for WorktreeLease {
    fn drop(&mut self) {
        if let Some(Some((stop, thread))) = self.heartbeat.take() {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }
}

fn touch(file: &File, runner: &Runner) {
    if let Err(error) = file.set_modified(SystemTime::now()) {
        runner.warn(&format!("worktree の使用時刻を更新できない ({error})"));
    }
}

fn directories(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            children.push(entry.path());
        }
    }
    children.sort_unstable();
    Ok(children)
}

fn real_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn checked_worktree(root: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let relative = path.strip_prefix(root)?;
    let mut directory = root.to_owned();
    for part in relative.iter() {
        directory.push(part);
        if !real_directory(&directory)? {
            return Ok(None);
        }
    }
    let real = path.canonicalize()?;
    Ok((real == root.join(relative)).then_some(real))
}

fn pr_at(root: &Path, path: &Path) -> Option<PrRef> {
    let components: Vec<_> = path
        .strip_prefix(root)
        .ok()?
        .iter()
        .map(|p| p.to_str())
        .collect();
    let &[Some(host), Some(owner), Some(repo), Some(name)] = components.as_slice() else {
        return None;
    };
    let digits = name.strip_prefix("pr-")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed = PrRef::checked(host, owner, repo, digits).ok()?;
    (parsed.repo_arg() == format!("{host}/{owner}/{repo}")).then_some(parsed)
}

fn closed_state(runner: &Runner, gh: &Gh, pr: &PrRef) -> Result<Option<&'static str>> {
    #[derive(Deserialize)]
    struct State {
        state: String,
    }
    let output = runner.run(&gh.command("gh pr view").args([
        "pr",
        "view",
        &pr.number.to_string(),
        "-R",
        &pr.repo_arg(),
        "--json",
        "state",
    ]))?;
    let state: State = serde_json::from_slice(&output)?;
    Ok(match state.state.as_str() {
        "CLOSED" => Some("終了"),
        "MERGED" => Some("マージ済み"),
        _ => None,
    })
}

/// 候補の path と理由を通知する。dry-run では候補の確認だけ行う。
pub struct RunOptions {
    pub now: SystemTime,
    pub dry_run: bool,
}

/// 古い worktree を調べ、消した path と理由を通知する。
pub fn run(
    dirs: &Dirs,
    settings: &Cleanup,
    runner: &Runner,
    git: &Git,
    gh: Option<&Gh>,
    options: RunOptions,
    mut report: impl FnMut(&Path, &str),
) -> Result<()> {
    let root = dirs.worktrees();
    if !real_directory(&root)? || (settings.unused_days == 0 && !settings.closed) {
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut level = vec![root.clone()];
    for _ in 0..4 {
        let mut next = Vec::new();
        for directory in level {
            if real_directory(&directory)? {
                next.extend(directories(&directory)?);
            }
        }
        level = next;
    }
    let mut cleaner = Cleaner {
        dirs,
        settings,
        runner,
        git,
        gh,
        now: options.now,
        dry_run: options.dry_run,
        queries: 0,
        removed: 0,
    };
    let mut error = None;
    for candidate in level {
        if let Some(pr) = pr_at(&root, &candidate)
            && let Err(failure) = cleaner.inspect(&root, &candidate, &pr, &mut report)
            && error.is_none()
        {
            error = Some(failure.context(format!("{candidate:?}")));
        }
    }
    if !options.dry_run {
        runner.note(&format!("worktree の掃除 {} 件", cleaner.removed));
    }
    error.map_or(Ok(()), Err)
}

struct Cleaner<'a> {
    dirs: &'a Dirs,
    settings: &'a Cleanup,
    runner: &'a Runner,
    git: &'a Git,
    gh: Option<&'a Gh>,
    now: SystemTime,
    dry_run: bool,
    queries: usize,
    removed: usize,
}

impl Cleaner<'_> {
    fn inspect(
        &mut self,
        root: &Path,
        path: &Path,
        pr: &PrRef,
        report: &mut impl FnMut(&Path, &str),
    ) -> Result<()> {
        if checked_worktree(root, path)?.is_none() {
            return Ok(());
        }
        let lock_name = lock_path(path);
        let (lock, created) = if self.dry_run {
            match lock_file(&lock_name, false) {
                Ok(file) => (file, false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        } else {
            open_lock(&lock_name)?
        };
        if !try_lock(&lock)? {
            return Ok(());
        }
        if created {
            lock.set_modified(self.now)?;
            return Ok(());
        }
        let modified = lock.metadata()?.modified()?;
        let age = self.now.duration_since(modified).unwrap_or_default();
        if age < DAY {
            return Ok(());
        }
        let reason = if self.settings.unused_days != 0
            && age.as_secs() / DAY.as_secs() >= self.settings.unused_days
        {
            "長期間未使用"
        } else if self.settings.closed
            && self.queries < MAX_STATE_QUERIES
            && let Some(gh) = self.gh
        {
            self.queries += 1;
            // gh の応答を待つ間は、開く側を止めない。
            lock.unlock()?;
            let state = closed_state(self.runner, gh, pr);
            if !try_lock(&lock)? || lock.metadata()?.modified()? != modified {
                return Ok(());
            }
            match state {
                Ok(Some(reason)) => reason,
                _ => return Ok(()),
            }
        } else {
            return Ok(());
        };
        let Some(real) = checked_worktree(root, path)? else {
            return Ok(());
        };
        if self.dry_run {
            report(&real, reason);
            return Ok(());
        }
        let git_dir = Repo::path(self.dirs, pr);
        // キャッシュの clone の代わりに symlink の先のリポジトリを操作しない。
        let has_clone = Repo::cache_exists(self.dirs, &git_dir)?;
        let result = if has_clone {
            let Some(_cache) = Repo::try_cache_lock(&git_dir)? else {
                self.runner.note(&format!(
                    "キャッシュの clone は使用中。worktree の掃除は次回に回す {}",
                    path.strip_prefix(root)?.display()
                ));
                return Ok(());
            };
            Repo { git_dir }.remove_worktree(self.runner, self.git, &real)
        } else {
            fs::remove_dir_all(&real).map_err(Into::into)
        };
        if matches!(real.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            self.removed += 1;
            self.runner.note(&format!(
                "worktree を削除 {}",
                path.strip_prefix(root)?.display()
            ));
            report(&real, reason);
        }
        result
    }
}

/// GUI の PR 読み込みが終わったあと、専用のスレッドで一度だけ掃除する。
pub fn start(cx: std::sync::Arc<crate::session::Context>) {
    let runner = cx.runner.clone();
    let thread = thread::Builder::new()
        .name("worktree-cleanup".into())
        .spawn(move || {
            if let Err(error) = run(
                &cx.dirs,
                &cx.config.cleanup,
                &cx.runner,
                &cx.git,
                Some(&cx.gh),
                RunOptions {
                    now: SystemTime::now(),
                    dry_run: false,
                },
                |_, _| {},
            ) {
                cx.runner
                    .warn(&format!("worktree の掃除に失敗 ({error:#})"));
            }
        });
    if let Err(error) = thread {
        runner.warn(&format!("worktree の掃除を開始できない ({error})"));
    }
}
