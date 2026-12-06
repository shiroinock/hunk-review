//! 使用中の worktree を守り、古い worktree・印・下書き・ref を掃除する。
use std::collections::{BTreeMap, HashSet};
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
use crate::drafts::Drafts;
use crate::i18n::{t, t_args, t_plural};
use crate::marks::Marks;
use crate::pr::{Gh, PrRef, is_oid};
use crate::proc::Runner;
use crate::repo::{COMMENT_REFS, Git, MARK_REFS, Repo, head_ref, lock_file, lock_matches};

const DAY: Duration = Duration::from_secs(86_400);
const MARK_RETENTION: Duration = DAY.saturating_mul(30);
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
        fs::create_dir_all(path.parent().with_context(|| t("cleanup.missing_parent"))?)?;
        let deadline = Instant::now() + OPEN_WAIT;
        let file = loop {
            match open_lock(&path) {
                Ok((file, _)) if try_lock(&file)? && lock_matches(&file, &path)? => break file,
                Ok(_) => (),
                Err(error) if missing(&error) => (),
                Err(error) => return Err(error),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(t("cleanup.worktree_busy"));
            }
            thread::sleep(remaining.min(OPEN_INTERVAL));
        };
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
                    runner.warn(&t_args("cleanup.heartbeat", &[("error", &error)]));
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
        // A child may still hold an inherited descriptor between fork and exec.
        let _ = self.file.unlock();
    }
}

fn touch(file: &File, runner: &Runner) {
    if let Err(error) = file.set_modified(SystemTime::now()) {
        runner.warn(&t_args("cleanup.touch", &[("error", &error)]));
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

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn pr_in_repo(root: &Path, path: &Path, suffix: &str, digits: &str) -> Option<PrRef> {
    let mut parts = path.strip_prefix(root).ok()?.iter();
    let host = parts.next()?.to_str()?;
    let owner = parts.next()?.to_str()?;
    let repo = parts.next()?.to_str()?.strip_suffix(suffix)?;
    let pr = PrRef::checked(host, owner, repo, digits).ok()?;
    (parts.next().is_none()
        && pr.number.to_string() == digits
        && pr.host == host
        && pr.owner == owner
        && pr.repo == repo)
        .then_some(pr)
}

fn pr_at(root: &Path, path: &Path, suffix: &str) -> Option<PrRef> {
    let digits = path
        .file_name()?
        .to_str()?
        .strip_suffix(suffix)?
        .strip_prefix("pr-")?;
    pr_in_repo(root, path.parent()?, "", digits)
}

fn repository_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut level = if real_directory(root)? {
        vec![root.to_owned()]
    } else {
        Vec::new()
    };
    for _ in 0..3 {
        let mut next = Vec::new();
        for directory in level {
            next.extend(directories(&directory)?);
        }
        level = next;
    }
    Ok(level)
}

enum DirectoryState {
    Present,
    Missing,
    NotDirectory,
}

// root から下の、実在する途中のディレクトリも確かめる。
fn directory_state(root: &Path, path: &Path) -> Result<DirectoryState> {
    let mut directory = root.to_owned();
    for part in std::iter::once(None).chain(path.strip_prefix(root)?.iter().map(Some)) {
        if let Some(part) = part {
            directory.push(part);
        }
        match directory.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => return Ok(DirectoryState::NotDirectory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(DirectoryState::Missing);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(DirectoryState::Present)
}

fn state_files(root: &Path, repo: &Path) -> Result<Vec<(PathBuf, PrRef)>> {
    match directory_state(root, repo)? {
        DirectoryState::Present => (),
        DirectoryState::Missing => return Ok(Vec::new()),
        DirectoryState::NotDirectory => bail!(t("cleanup.not_directory")),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(repo)? {
        let path = entry?.path();
        if let Some(pr) = pr_at(root, &path, ".json") {
            files.push((path, pr));
        }
    }
    Ok(files)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn modified(path: &Path) -> Result<Option<SystemTime>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some(meta.modified()?)),
        Ok(_) => bail!(t("cleanup.not_file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct Closed {
    reason_key: &'static str,
    at: Option<SystemTime>,
}

fn closed_state(runner: &Runner, gh: &Gh, pr: &PrRef) -> Result<Option<Closed>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct State {
        state: String,
        closed_at: Option<String>,
    }
    let output = runner.run(&gh.command("gh pr view").args([
        "pr",
        "view",
        &pr.number.to_string(),
        "-R",
        &pr.repo_arg(),
        "--json",
        "state,closedAt",
    ]))?;
    let state: State = serde_json::from_slice(&output)?;
    let reason_key = match state.state.as_str() {
        "CLOSED" => "cleanup.closed",
        "MERGED" => "cleanup.merged",
        _ => return Ok(None),
    };
    let at = state
        .closed_at
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
        .map(SystemTime::from);
    Ok(Some(Closed { reason_key, at }))
}

/// 候補の path と理由を通知する。dry-run では候補の確認だけ行う。
pub struct RunOptions {
    pub now: SystemTime,
    pub dry_run: bool,
}

struct Candidate {
    pr: PrRef,
    worktree: Option<PathBuf>,
    mark: Option<PathBuf>,
    draft: Option<SystemTime>,
    comments: bool,
    modified: Option<SystemTime>,
}

fn candidates(
    cleaner: &Cleaner<'_>,
    root: &Path,
    include_closed: bool,
    now: SystemTime,
    error: &mut Option<anyhow::Error>,
) -> Result<Vec<Candidate>> {
    let mut candidates = BTreeMap::new();
    for repo in repository_dirs(root)? {
        for path in directories(&repo)? {
            if let Some(pr) = pr_at(root, &path, "") {
                candidates.insert(
                    (pr.repo_arg(), pr.number),
                    Candidate {
                        modified: modified(&lock_path(&path)).unwrap_or(None),
                        pr,
                        worktree: Some(path),
                        mark: None,
                        draft: None,
                        comments: false,
                    },
                );
            }
        }
    }
    if include_closed {
        let marks_root = Marks::root(cleaner.dirs);
        for repo in repository_dirs(&marks_root)? {
            for (path, pr) in state_files(&marks_root, &repo)? {
                let stamp = modified(&path).unwrap_or(None);
                if stamp.is_some() {
                    candidates
                        .entry((pr.repo_arg(), pr.number))
                        .and_modify(|candidate| candidate.mark = Some(path.clone()))
                        .or_insert(Candidate {
                            pr,
                            worktree: None,
                            mark: Some(path),
                            draft: None,
                            comments: false,
                            modified: stamp,
                        });
                }
            }
        }
        let drafts_root = Drafts::root(cleaner.dirs);
        for repo in repository_dirs(&drafts_root)? {
            for (path, pr) in state_files(&drafts_root, &repo)? {
                if let Some(stamp) = modified(&path).unwrap_or(None) {
                    let candidate =
                        candidates
                            .entry((pr.repo_arg(), pr.number))
                            .or_insert(Candidate {
                                pr,
                                worktree: None,
                                mark: None,
                                draft: None,
                                comments: false,
                                modified: Some(stamp),
                            });
                    candidate.draft = Some(stamp);
                }
            }
        }
        let repos = cleaner.dirs.repos();
        for repo in repository_dirs(&repos)? {
            let Some(pr) = pr_in_repo(&repos, &repo, ".git", "1") else {
                continue;
            };
            let refs = match (|| {
                let Some(_cache) = cleaner.checked_cache_lock(&repo)? else {
                    return Ok(Vec::new());
                };
                cleaner.refs(&repo, COMMENT_REFS)
            })() {
                Ok(refs) => refs,
                Err(failure) => {
                    error.get_or_insert_with(|| failure.context(pr.repo_arg()));
                    continue;
                }
            };
            for reference in refs {
                let Some((number, _)) = reference
                    .strip_prefix(COMMENT_REFS)
                    .and_then(|relative| relative.strip_prefix("pr-"))
                    .and_then(|relative| relative.split_once('/'))
                else {
                    continue;
                };
                let Some(pr) = pr_in_repo(&repos, &repo, ".git", number) else {
                    continue;
                };
                let key = (pr.repo_arg(), pr.number);
                if let Some(candidate) = candidates.get_mut(&key) {
                    candidate.comments = true;
                    continue;
                }
                let lock = lock_path(&Repo::worktree_path(cleaner.dirs, &pr));
                let stamp = modified(&lock).ok().flatten();
                candidates.insert(
                    key,
                    Candidate {
                        pr,
                        worktree: None,
                        mark: None,
                        draft: None,
                        comments: true,
                        modified: stamp,
                    },
                );
            }
        }
    }
    let mut candidates: Vec<_> = candidates.into_values().collect();
    candidates.retain(|candidate| {
        candidate.worktree.is_some()
            || candidate.modified.map_or(candidate.comments, |stamp| {
                now.duration_since(stamp).is_ok_and(|age| age >= DAY)
            })
    });
    candidates.sort_by_key(|candidate| {
        (
            candidate.worktree.is_none(),
            candidate.worktree.is_none() && candidate.mark.is_none() && candidate.draft.is_none(),
            candidate.modified,
        )
    });
    let first_without_worktree =
        candidates.partition_point(|candidate| candidate.worktree.is_some());
    let without_worktree = &mut candidates[first_without_worktree..];
    let first_comment_only = without_worktree
        .partition_point(|candidate| candidate.mark.is_some() || candidate.draft.is_some());
    let (mark_only, comment_only) = without_worktree.split_at_mut(first_comment_only);
    let day = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / DAY.as_secs();
    for group in [mark_only, comment_only] {
        if !group.is_empty() {
            let offset = (day % group.len() as u64) as usize;
            group.rotate_left(offset);
        }
    }
    Ok(candidates)
}

/// 古い worktree と印を調べ、消した path と理由を通知する。
pub fn run(
    dirs: &Dirs,
    settings: &Cleanup,
    runner: &Runner,
    git: &Git,
    gh: Option<&Gh>,
    options: RunOptions,
    mut report: impl FnMut(&Path, &str),
) -> Result<()> {
    if options.dry_run {
        runner.warn(t("cleanup.dry_run"));
    }
    let root = dirs.worktrees();
    let root = if real_directory(&root)? {
        root.canonicalize()?
    } else {
        root
    };
    let mut cleaner = Cleaner {
        dirs,
        settings,
        runner,
        git,
        gh,
        now: options.now,
        dry_run: options.dry_run,
        queries: 0,
        removed_worktrees: 0,
        removed_marks: 0,
        removed_drafts: 0,
        removed_refs: 0,
    };
    let mut error = None;
    if settings.unused_days != 0 || settings.closed {
        for candidate in candidates(
            &cleaner,
            &root,
            settings.closed && gh.is_some(),
            options.now,
            &mut error,
        )? {
            if let Err(failure) = cleaner.inspect(&root, &candidate, &mut report)
                && error.is_none()
            {
                error = Some(failure.context(candidate.pr.short()));
            }
        }
    }
    if settings.closed
        && let Err(failure) = cleaner.orphan_draft_locks(&mut report)
        && error.is_none()
    {
        error = Some(failure);
    }
    let repos = dirs.repos();
    for repo in repository_dirs(&repos)? {
        let Some(pr) = pr_in_repo(&repos, &repo, ".git", "1") else {
            continue;
        };
        if let Err(failure) = cleaner.orphans(&pr, &mut report)
            && error.is_none()
        {
            error = Some(failure.context(pr.repo_arg()));
        }
    }
    if !options.dry_run {
        runner.note(&t_plural(
            "cleanup.summary",
            cleaner.removed_worktrees as u64,
            &[
                ("marks", &cleaner.removed_marks),
                ("drafts", &cleaner.removed_drafts),
                ("refs", &cleaner.removed_refs),
            ],
        ));
    }
    error.map_or(Ok(()), Err)
}

struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        // Closing this descriptor alone does not release a flock also inherited
        // by another thread's child before exec.
        let _ = self.0.unlock();
    }
}

enum CleanupLock {
    Held { _file: HeldLock },
    Absent,
    Busy,
}

struct SweepLock {
    lock: CleanupLock,
    existing: bool,
    temporary_path: Option<PathBuf>,
}

impl SweepLock {
    fn absent() -> Self {
        Self {
            lock: CleanupLock::Absent,
            existing: false,
            temporary_path: None,
        }
    }
}

impl Drop for SweepLock {
    fn drop(&mut self) {
        if let (
            Some(path),
            CleanupLock::Held {
                _file: HeldLock(file),
            },
        ) = (&self.temporary_path, &self.lock)
            && lock_matches(file, path).unwrap_or(false)
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn try_existing_lock(path: &Path) -> Result<CleanupLock> {
    match lock_file(path, false) {
        Ok(file) if try_lock(&file)? && lock_matches(&file, path)? => Ok(CleanupLock::Held {
            _file: HeldLock(file),
        }),
        Ok(_) => Ok(CleanupLock::Busy),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CleanupLock::Absent),
        Err(error) => Err(error.into()),
    }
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
    removed_worktrees: usize,
    removed_marks: usize,
    removed_drafts: usize,
    removed_refs: usize,
}

impl Cleaner<'_> {
    fn inspect(
        &mut self,
        root: &Path,
        candidate: &Candidate,
        report: &mut impl FnMut(&Path, &str),
    ) -> Result<()> {
        let Candidate {
            pr, worktree, mark, ..
        } = candidate;
        let path = match worktree {
            Some(path) => {
                if checked_worktree(root, path)?.is_none() {
                    return Ok(());
                }
                path.clone()
            }
            None => {
                let path = root
                    .join(&pr.host)
                    .join(&pr.owner)
                    .join(&pr.repo)
                    .join(format!("pr-{}", pr.number));
                // 印だけの候補でも、worktree 側の親を symlink 経由で作らない。
                if matches!(
                    directory_state(root, path.parent().unwrap())?,
                    DirectoryState::NotDirectory
                ) || present(&path)?
                {
                    return Ok(());
                }
                path
            }
        };
        let lock_name = lock_path(&path);
        let (lock, created) = if self.dry_run {
            (None, false)
        } else {
            match lock_file(&lock_name, false) {
                Ok(file) => (Some(file), false),
                Err(e) if e.kind() == io::ErrorKind::NotFound && worktree.is_some() => {
                    let (file, created) = open_lock(&lock_name)?;
                    (Some(file), created)
                }
                // 印だけの PR は問い合わせで対象と分かってから lock を作る。
                Err(e) if e.kind() == io::ErrorKind::NotFound => (None, false),
                Err(e) => return Err(e.into()),
            }
        };
        if let Some(file) = &lock
            && (!try_lock(file)? || !lock_matches(file, &lock_name)?)
        {
            return Ok(());
        }
        let lock = lock.map(HeldLock);
        if created {
            lock.as_ref().unwrap().0.set_modified(self.now)?;
        }
        let lock_stamp = if self.dry_run {
            modified(&lock_name)?
        } else {
            lock.as_ref()
                .map(|HeldLock(file)| file.metadata()?.modified())
                .transpose()?
        };
        let age = lock_stamp
            .and_then(|stamp| self.now.duration_since(stamp).ok())
            .unwrap_or_default();
        let unused = worktree.is_some()
            && age >= DAY
            && self.settings.unused_days != 0
            && age.as_secs() / DAY.as_secs() >= self.settings.unused_days;
        let closed = if self.settings.closed
            && (worktree.is_none() || age >= DAY)
            && ((!created && lock_stamp.is_some())
                || mark.is_some()
                || candidate.draft.is_some()
                || candidate.comments)
            && self.queries < MAX_STATE_QUERIES
            && let Some(gh) = self.gh
        {
            self.queries += 1;
            // gh の応答を待つ間は、開く側を止めない。
            if let Some(HeldLock(file)) = &lock {
                file.unlock()?;
            }
            let state = closed_state(self.runner, gh, pr).ok().flatten();
            if let Some(HeldLock(file)) = &lock
                && (!try_lock(file)?
                    || !lock_matches(file, &lock_name)?
                    || Some(file.metadata()?.modified()?) != lock_stamp)
            {
                return Ok(());
            }
            state
        } else {
            None
        };
        let reason_key = if unused {
            Some("cleanup.unused")
        } else if worktree.is_some() && age >= DAY {
            closed.as_ref().map(|state| state.reason_key)
        } else {
            None
        };
        let expired = (lock_stamp.is_none() || age >= DAY)
            && closed.and_then(|state| state.at).is_some_and(|at| {
                self.now
                    .duration_since(at)
                    .is_ok_and(|age| age >= MARK_RETENTION)
            });
        if reason_key.is_none() && !expired {
            return Ok(());
        }
        let _new_lock = if lock.is_some() || self.dry_run {
            SweepLock::absent()
        } else {
            fs::create_dir_all(lock_name.parent().unwrap())?;
            let (file, created) = open_lock(&lock_name)?;
            if !created || !try_lock(&file)? || !lock_matches(&file, &lock_name)? {
                return Ok(());
            }
            SweepLock {
                lock: CleanupLock::Held {
                    _file: HeldLock(file),
                },
                existing: false,
                temporary_path: Some(lock_name.clone()),
            }
        };
        if worktree.is_none() && present(&path)? {
            return Ok(());
        }
        let git_dir = Repo::path(self.dirs, pr);
        let has_clone = Repo::cache_exists(self.dirs, &git_dir)?;
        // 印の削除も、印付けと同じ順 (cache、印の lock) で握る。
        let cache = if has_clone || expired {
            self.cache_lock(&git_dir)?
        } else {
            CleanupLock::Absent
        };
        if matches!(cache, CleanupLock::Busy) {
            if let Some(worktree) = worktree {
                self.runner.note(&t_args(
                    "cleanup.cache_busy",
                    &[("path", &worktree.strip_prefix(root)?.display())],
                ));
            }
            return Ok(());
        }
        let has_clone = !matches!(cache, CleanupLock::Absent) || self.dry_run;
        let has_clone = has_clone && Repo::cache_exists(self.dirs, &git_dir)?;
        if worktree.is_none()
            && let Some(mark) = mark
            && modified(mark)? != candidate.modified
        {
            return Ok(());
        }
        let real = if worktree.is_some() {
            let Some(real) = checked_worktree(root, &path)? else {
                return Ok(());
            };
            Some(real)
        } else {
            None
        };
        if let (Some(reason_key), Some(real)) = (reason_key, real) {
            if !self.dry_run {
                if has_clone {
                    Repo {
                        git_dir: git_dir.clone(),
                    }
                    .remove_worktree(self.runner, self.git, &real)?;
                } else {
                    fs::remove_dir_all(&real)?;
                }
                self.removed_worktrees += 1;
                self.runner.note(&t_args(
                    "cleanup.removed_worktree",
                    &[("path", &path.strip_prefix(root)?.display())],
                ));
            }
            report(&real, t(reason_key));
            if has_clone {
                self.remove_head_ref(pr, &git_dir, report)?;
            }
        }
        if expired {
            self.expired(
                candidate,
                (&lock_name, lock_stamp.is_some()),
                &git_dir,
                has_clone,
                report,
            )?;
        }
        Ok(())
    }

    fn expiry_draft_lock(
        &self,
        pr: &PrRef,
        expected_stamp: Option<SystemTime>,
    ) -> Result<SweepLock> {
        let draft = Drafts::path(self.dirs, pr);
        if !matches!(
            directory_state(&Drafts::root(self.dirs), draft.parent().unwrap())?,
            DirectoryState::Present
        ) || !modified(&draft)?.is_some_and(|stamp| {
            expected_stamp == Some(stamp)
                && self.now.duration_since(stamp).unwrap_or_default() >= DAY
        }) {
            return Ok(SweepLock::absent());
        }
        let path = draft.with_extension("json.lock");
        if self.dry_run {
            return Ok(SweepLock {
                lock: CleanupLock::Absent,
                existing: modified(&path)?.is_some(),
                temporary_path: None,
            });
        }
        let (file, created) = open_lock(&path)?;
        if !try_lock(&file)? || !lock_matches(&file, &path)? {
            return Ok(SweepLock {
                lock: CleanupLock::Busy,
                existing: !created,
                temporary_path: None,
            });
        }
        Ok(SweepLock {
            lock: CleanupLock::Held {
                _file: HeldLock(file),
            },
            existing: !created,
            temporary_path: created.then_some(path),
        })
    }

    fn orphan_draft_locks(&self, report: &mut impl FnMut(&Path, &str)) -> Result<()> {
        let root = Drafts::root(self.dirs);
        let mut error = None;
        for repo in repository_dirs(&root)? {
            let entries = (|| -> Result<_> {
                match directory_state(&root, &repo)? {
                    DirectoryState::Present => Ok(Some(fs::read_dir(&repo)?)),
                    _ => Ok(None),
                }
            })();
            let entries = match entries {
                Ok(Some(entries)) => entries,
                Ok(None) => continue,
                Err(failure) => {
                    error.get_or_insert_with(|| failure.context(repo.display().to_string()));
                    continue;
                }
            };
            for entry in entries {
                let result = (|| -> Result<()> {
                    let entry = entry?;
                    let path = entry.path();
                    if pr_at(&root, &path, ".json.lock").is_some() && entry.file_type()?.is_file() {
                        self.orphan_draft_lock(&path, report)
                            .with_context(|| path.display().to_string())?;
                    }
                    Ok(())
                })();
                if let Err(failure) = result {
                    error.get_or_insert(failure);
                }
            }
        }
        error.map_or(Ok(()), Err)
    }

    fn orphan_draft_lock(&self, path: &Path, report: &mut impl FnMut(&Path, &str)) -> Result<()> {
        let draft_path = path.with_extension("");
        if present(&draft_path)? {
            return Ok(());
        }
        if !self.dry_run {
            let lock = try_existing_lock(path)?;
            if !matches!(lock, CleanupLock::Held { .. }) || present(&draft_path)? {
                return Ok(());
            }
            fs::remove_file(path)?;
            drop(lock);
        }
        report(path, t("cleanup.unused_draft_lock"));
        Ok(())
    }

    fn cache_lock(&self, git_dir: &Path) -> Result<CleanupLock> {
        if self.dry_run {
            return Ok(CleanupLock::Absent);
        }
        Ok(match Repo::try_cache_lock(git_dir)? {
            Some(file) => CleanupLock::Held {
                _file: HeldLock(file),
            },
            None => CleanupLock::Busy,
        })
    }

    fn marked_heads(&self, pr: &PrRef) -> Result<HashSet<String>> {
        let root = Marks::root(self.dirs);
        let path = Marks::path(self.dirs, pr);
        let mut heads = HashSet::new();
        for (path, pr) in state_files(&root, path.parent().unwrap())? {
            if modified(&path)?.is_some() {
                heads.extend(Marks::load(self.dirs, &pr)?.heads().map(str::to_owned));
            }
        }
        Ok(heads)
    }

    fn refs(&self, git_dir: &Path, prefix: &str) -> Result<Vec<String>> {
        let output = self
            .runner
            .run(&self.git.local("git for-each-ref", Some(git_dir)).args([
                "for-each-ref",
                "--format=%(refname)",
                prefix,
            ]))?;
        Ok(String::from_utf8(output)?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn checked_cache_lock(&self, git_dir: &Path) -> Result<Option<CleanupLock>> {
        if !Repo::cache_exists(self.dirs, git_dir)? {
            return Ok(None);
        }
        let cache = self.cache_lock(git_dir)?;
        if matches!(cache, CleanupLock::Busy)
            || !Repo::cache_exists(self.dirs, git_dir)?
            || !git_dir.join("HEAD").is_file()
        {
            return Ok(None);
        }
        Ok(Some(cache))
    }

    fn orphans(&mut self, pr: &PrRef, report: &mut impl FnMut(&Path, &str)) -> Result<()> {
        let git_dir = Repo::path(self.dirs, pr);
        let Some(_cache) = self.checked_cache_lock(&git_dir)? else {
            return Ok(());
        };
        let heads = match self.marked_heads(pr) {
            Ok(heads) => heads,
            Err(_) => {
                self.runner.warn(t("cleanup.defer_refs"));
                return Ok(());
            }
        };
        for reference in self.refs(&git_dir, MARK_REFS)? {
            if let Some((number, head)) = reference
                .strip_prefix(MARK_REFS)
                .and_then(|name| name.strip_prefix("pr-"))
                .and_then(|name| name.split_once('/'))
                && number
                    .parse::<u64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == number)
                && is_oid(head)
                && !heads.contains(head)
            {
                self.remove_ref(&git_dir, &reference, report)?;
            }
        }
        Ok(())
    }

    fn expired(
        &mut self,
        candidate: &Candidate,
        (worktree_lock, had_worktree_lock): (&Path, bool),
        git_dir: &Path,
        has_clone: bool,
        report: &mut impl FnMut(&Path, &str),
    ) -> Result<()> {
        let pr = &candidate.pr;
        let mark = Marks::path(self.dirs, pr);
        let draft = Drafts::path(self.dirs, pr);
        let draft_stamp = if matches!(
            directory_state(&Drafts::root(self.dirs), draft.parent().unwrap())?,
            DirectoryState::Present
        ) {
            modified(&draft)?
        } else {
            None
        };
        if draft_stamp.is_some_and(|stamp| {
            self.now.duration_since(stamp).unwrap_or_default() < DAY
                || candidate.draft != Some(stamp)
        }) {
            return Ok(());
        }
        if self.marked_heads(pr).is_err() {
            self.runner.warn(t("cleanup.defer_closed"));
            return Ok(());
        }
        // worktree の lock とは置き場所が違う。
        let mark_lock = lock_path(&mark);
        let marks_lock = if self.dry_run {
            CleanupLock::Absent
        } else if modified(&mark)?.is_some() {
            let (file, _) = open_lock(&mark_lock)?;
            if !try_lock(&file)? || !lock_matches(&file, &mark_lock)? {
                return Ok(());
            }
            CleanupLock::Held {
                _file: HeldLock(file),
            }
        } else {
            try_existing_lock(&mark_lock)?
        };
        // cache の lock を取れなかった印付けも、印の lock を取ってから書く。
        if matches!(marks_lock, CleanupLock::Busy)
            || modified(&mark)?
                .is_some_and(|stamp| self.now.duration_since(stamp).unwrap_or_default() < DAY)
        {
            return Ok(());
        }
        let draft_lock_path = draft.with_extension("json.lock");
        let draft_lock = self.expiry_draft_lock(pr, draft_stamp)?;
        if draft_stamp.is_some()
            && ((!self.dry_run && !matches!(draft_lock.lock, CleanupLock::Held { .. }))
                || modified(&draft)? != draft_stamp)
        {
            return Ok(());
        }
        if has_clone && Repo::cache_exists(self.dirs, git_dir)? {
            for namespace in [MARK_REFS, COMMENT_REFS] {
                let prefix = format!("{namespace}pr-{}/", pr.number);
                for reference in self.refs(git_dir, &prefix)? {
                    self.remove_ref(git_dir, &reference, report)?;
                }
            }
            if candidate.worktree.is_none() {
                self.remove_head_ref(pr, git_dir, report)?;
            }
        }
        if draft_stamp.is_some() {
            if !self.dry_run {
                fs::remove_file(&draft)?;
                self.removed_drafts += 1;
                fs::remove_file(&draft_lock_path)?;
            }
            report(&draft, t("cleanup.expired"));
            if draft_lock.existing {
                report(&draft_lock_path, t("cleanup.expired"));
            }
        }
        for path in [mark.as_path(), mark_lock.as_path(), worktree_lock] {
            if modified(path)?.is_some() {
                if !self.dry_run {
                    fs::remove_file(path)?;
                    if path == mark.as_path() {
                        self.removed_marks += 1;
                    }
                }
                // A lock created just for this cleanup was not present in the dry run.
                if path != worktree_lock || had_worktree_lock {
                    report(path, t("cleanup.expired"));
                }
            }
        }
        Ok(())
    }

    fn remove_head_ref(
        &mut self,
        pr: &PrRef,
        git_dir: &Path,
        report: &mut impl FnMut(&Path, &str),
    ) -> Result<()> {
        let head = head_ref(pr.number);
        if self.refs(git_dir, &head)?.contains(&head) {
            self.remove_ref(git_dir, &head, report)?;
        }
        Ok(())
    }

    fn remove_ref(
        &mut self,
        git_dir: &Path,
        reference: &str,
        report: &mut impl FnMut(&Path, &str),
    ) -> Result<()> {
        if !self.dry_run {
            self.runner
                .run(&self.git.local("git update-ref", Some(git_dir)).args([
                    "update-ref",
                    "--no-deref",
                    "-d",
                    reference,
                ]))?;
            self.removed_refs += 1;
        }
        report(&git_dir.join(reference), t("cleanup.remove_ref"));
        Ok(())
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
                cx.runner.warn(&t_args(
                    "cleanup.failed",
                    &[("error", &format_args!("{error:#}"))],
                ));
            }
        });
    if let Err(error) = thread {
        runner.warn(&t_args("cleanup.start_failed", &[("error", &error)]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_cleanup_lock_releases_even_if_a_child_inherited_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo.git.lock");
        drop(lock_file(&path, true).unwrap());
        let held = try_existing_lock(&path).unwrap();
        let CleanupLock::Held {
            _file: HeldLock(file),
        } = &held
        else {
            panic!("expected an acquired lock");
        };
        let inherited = file.try_clone().unwrap();
        assert!(matches!(
            try_existing_lock(&path).unwrap(),
            CleanupLock::Busy
        ));
        drop(held);
        assert!(matches!(
            try_existing_lock(&path).unwrap(),
            CleanupLock::Held { .. }
        ));
        drop(inherited);
    }

    #[test]
    fn dropping_worktree_lease_releases_even_if_a_child_inherited_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("pr-1");
        let lease = WorktreeLease::open(&worktree).unwrap();
        let inherited = lease.file.try_clone().unwrap();
        let path = lock_path(&worktree);
        assert!(matches!(
            try_existing_lock(&path).unwrap(),
            CleanupLock::Busy
        ));
        drop(lease);
        assert!(matches!(
            try_existing_lock(&path).unwrap(),
            CleanupLock::Held { .. }
        ));
        drop(inherited);
    }
}
