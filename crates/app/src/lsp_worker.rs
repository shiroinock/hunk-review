//! LSP の要求と checkout を作業スレッドで直列に扱う。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use hunk_review_core::config::Config;
use hunk_review_core::hunk::Status as Change;
use hunk_review_core::lsp::trust_store::{Source, TrustStore, trusted_repos};
use hunk_review_core::lsp::{
    FileChangeType, FileEvent, Language, LspManager, Reason, Status, Target, Trust, decide,
    file_uri, with_pr_input,
};
use hunk_review_core::session::{self, Context, Opened};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

const JOIN_LIMIT: Duration = Duration::from_secs(10);

pub struct Definition {
    pub request_id: u64,
    pub targets: Result<Vec<Target>>,
}

impl Definition {
    pub fn is_current(&self, request_id: u64) -> bool {
        self.request_id == request_id
    }
}

pub enum Request {
    Definition {
        path: PathBuf,
        line: u32,
        utf16_col: u32,
        request_id: u64,
        reply: async_channel::Sender<Definition>,
    },
    DidOpen(PathBuf),
    DidClose(PathBuf),
    Retrust {
        next: Box<Opened>,
        reply: async_channel::Sender<Result<Opened>>,
    },
    WatchedFiles(Vec<FileEvent>),
    SetTrust {
        allow: bool,
        selected: Option<PathBuf>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct Snapshot {
    statuses: [Status; 2],
    starting: Option<Language>,
    pub trust: Trust,
    pub source: Option<Source>,
}

impl Snapshot {
    pub fn status(&self, language: Language) -> &Status {
        match language {
            Language::Ruby => &self.statuses[0],
            Language::TypeScript => &self.statuses[1],
        }
    }

    pub fn label(&self, language: Language) -> &'static str {
        if self.starting == Some(language) {
            match language {
                Language::Ruby => "ruby-lsp …",
                Language::TypeScript => "ts-ls …",
            }
        } else {
            self.status(language).label(language)
        }
    }
}

struct Thread {
    tx: mpsc::Sender<Request>,
    stopping: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Thread {
    fn shutdown(&self) -> bool {
        if !self.stopping.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Request::Shutdown);
            true
        } else {
            false
        }
    }

    fn join_until(&self, deadline: Instant) -> bool {
        loop {
            {
                let mut join = self.join.lock().unwrap();
                match join.as_ref() {
                    None => return true,
                    Some(worker) if worker.is_finished() => {
                        let _ = join.take().unwrap().join();
                        return true;
                    }
                    _ => {}
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            thread::sleep(left.min(Duration::from_millis(5)));
        }
    }
}

#[derive(Default)]
struct Registry {
    threads: Vec<Weak<Thread>>,
    stopping: bool,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    threads: Vec::new(),
    stopping: false,
});

fn spawn(
    run: impl FnOnce(mpsc::Receiver<Request>, Arc<AtomicBool>) + Send + 'static,
) -> Result<Arc<Thread>> {
    let mut registry = REGISTRY.lock().unwrap();
    anyhow::ensure!(!registry.stopping, "LSP は終了中");
    let (tx, rx) = mpsc::channel();
    let stopping = Arc::new(AtomicBool::new(false));
    let worker_stopping = stopping.clone();
    let join = thread::Builder::new()
        .name("hunk-review-lsp".into())
        .spawn(move || run(rx, worker_stopping))?;
    let worker = Arc::new(Thread {
        tx,
        stopping,
        join: Mutex::new(Some(join)),
    });
    registry.threads.retain(|entry| entry.strong_count() != 0);
    registry.threads.push(Arc::downgrade(&worker));
    Ok(worker)
}

pub fn install_signals() -> Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    thread::Builder::new()
        .name("hunk-review-signals".into())
        .spawn(move || {
            if let Some(signal) = signals.forever().next() {
                std::process::exit(stop_for_signal(&REGISTRY, signal, JOIN_LIMIT));
            }
        })?;
    Ok(())
}

fn stop_for_signal(registry: &Mutex<Registry>, signal: i32, limit: Duration) -> i32 {
    stop_all(registry, limit);
    128 + signal
}

pub fn shutdown_all() {
    stop_all(&REGISTRY, JOIN_LIMIT);
}

fn stop_all(registry: &Mutex<Registry>, limit: Duration) {
    let deadline = Instant::now() + limit;
    let workers: Vec<_> = {
        let mut registry = registry.lock().unwrap();
        registry.stopping = true;
        registry.threads.iter().filter_map(Weak::upgrade).collect()
    };
    for worker in &workers {
        worker.shutdown();
    }
    for worker in workers {
        worker.join_until(deadline);
    }
}

pub struct Worker {
    thread: Arc<Thread>,
    snapshot: Arc<Mutex<Option<Snapshot>>>,
}

impl Worker {
    pub fn new(
        session: Arc<Context>,
        opened: Arc<Opened>,
    ) -> Result<(Self, async_channel::Receiver<()>)> {
        let snapshot = Arc::new(Mutex::new(None));
        let (changed, updates) = async_channel::bounded(1);
        let shared = snapshot.clone();
        let thread = spawn(move |rx, stopping| {
            let session = Arc::new(Context {
                runner: session.runner.with_stop(stopping.clone()),
                ..(*session).clone()
            });
            let mut backend = Backend::new(session, opened, shared, changed);
            receive(rx, &stopping, |request| backend.handle(request));
        })?;
        Ok((Self { thread, snapshot }, updates))
    }

    pub fn sender(&self) -> mpsc::Sender<Request> {
        self.thread.tx.clone()
    }

    pub fn send(&self, request: Request) {
        let _ = self.thread.tx.send(request);
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.snapshot.lock().unwrap().clone()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.thread.shutdown() {
            self.thread.join_until(Instant::now() + JOIN_LIMIT);
        }
    }
}

fn receive(rx: mpsc::Receiver<Request>, stopping: &AtomicBool, mut handle: impl FnMut(Request)) {
    while !stopping.load(Ordering::Acquire)
        && let Ok(request) = rx.recv()
    {
        if stopping.load(Ordering::Acquire) || matches!(request, Request::Shutdown) {
            break;
        }
        handle(request);
    }
}

struct Backend {
    session: Arc<Context>,
    opened: Arc<Opened>,
    config: Config,
    source: Option<Source>,
    manager: Result<LspManager>,
    snapshot: Arc<Mutex<Option<Snapshot>>>,
    changed: async_channel::Sender<()>,
}

impl Backend {
    fn new(
        session: Arc<Context>,
        opened: Arc<Opened>,
        snapshot: Arc<Mutex<Option<Snapshot>>>,
        changed: async_channel::Sender<()>,
    ) -> Self {
        let (config, source) = trust_config(&session, &opened);
        let manager = make_manager(&session, &opened, &config);
        let backend = Self {
            session,
            opened,
            config,
            source,
            manager,
            snapshot,
            changed,
        };
        backend.publish(None);
        backend
    }

    fn publish(&self, starting: Option<Language>) {
        let trust = match &self.manager {
            Ok(manager) => manager.trust().clone(),
            Err(_) => with_pr_input(
                &self.opened.pr,
                &self.opened.info,
                &self.opened.files,
                &self.config,
                decide,
            ),
        };
        // フォークや依存変更は、控えを足しても許可できない。
        let trust = if trust == Trust::Untrusted(Reason::NotConfigured) {
            with_pr_input(
                &self.opened.pr,
                &self.opened.info,
                &self.opened.files,
                &self.config,
                |input| {
                    let repos = [repo_name(&self.opened)];
                    match decide(&hunk_review_core::lsp::TrustInput {
                        trusted_repos: &repos,
                        ..input.clone()
                    }) {
                        Trust::Trusted => trust.clone(),
                        blocked => blocked,
                    }
                },
            )
        } else {
            trust
        };
        let status = |language| match &self.manager {
            Ok(manager) => manager.status(language),
            Err(error) => Status::Failed(format!("{error:#}")),
        };
        *self.snapshot.lock().unwrap() = Some(Snapshot {
            statuses: [status(Language::Ruby), status(Language::TypeScript)],
            starting,
            trust,
            source: self.source,
        });
        let _ = self.changed.try_send(());
    }

    fn starting(&self, path: &Path) {
        if let Some(language) = Language::for_path(path)
            && self
                .manager
                .as_ref()
                .is_ok_and(|manager| manager.preparing(language))
        {
            self.publish(Some(language));
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Definition {
                path,
                line,
                utf16_col,
                request_id,
                reply,
            } => {
                self.starting(&path);
                let targets = match &mut self.manager {
                    Ok(manager) => manager.definition(&path, line, utf16_col),
                    Err(error) => Err(anyhow::anyhow!("{error:#}")),
                };
                if let Err(error) = &targets {
                    eprintln!("定義へのジャンプ失敗: {error:#}");
                }
                let _ = reply.try_send(Definition {
                    request_id,
                    targets,
                });
            }
            Request::DidOpen(path) => self.did_open(&path),
            Request::DidClose(path) => {
                if let Ok(manager) = &mut self.manager
                    && let Err(error) = manager.did_close(path)
                {
                    eprintln!("LSP のファイルを閉じられない: {error:#}");
                }
            }
            Request::Retrust { next, reply } => {
                let result = self.checkout(*next);
                let _ = reply.try_send(result);
            }
            Request::WatchedFiles(changes) => self.watched_files(changes),
            Request::SetTrust { allow, selected } => {
                let store = TrustStore::new(&self.session.dirs);
                let repo = repo_name(&self.opened);
                let result = if allow {
                    store.add(&repo)
                } else {
                    store.remove(&repo)
                };
                match result {
                    Ok(()) => {
                        let (config, source) = trust_config(&self.session, &self.opened);
                        self.manager = make_manager(&self.session, &self.opened, &config);
                        self.config = config;
                        self.source = source;
                        if let Some(path) = selected {
                            self.did_open(&path);
                        }
                    }
                    Err(error) => eprintln!("信頼の保存失敗: {error:#}"),
                }
            }
            Request::Shutdown => {}
        }
        self.publish(None);
    }

    fn did_open(&mut self, path: &Path) {
        self.starting(path);
        if let Ok(manager) = &mut self.manager
            && let Err(error) = manager.did_open(path)
        {
            eprintln!("LSP のファイルを開けない: {error:#}");
        }
    }

    fn checkout(&mut self, next: Opened) -> Result<Opened> {
        let changes = watched_changes(&self.session, &self.opened, &next)?;
        // 他の窓で控えを変えた場合も、新しい head を読む前に反映する。
        let (config, source) = trust_config(&self.session, &next);
        with_pr_input(&next.pr, &next.info, &next.files, &config, |input| {
            if let Ok(manager) = &mut self.manager {
                manager.retrust(input);
            }
            session::open_checkout(&self.session, &next)?;
            match &mut self.manager {
                Ok(manager) => manager.commit_retrust(input),
                Err(_) => self.manager = make_manager(&self.session, &next, &config),
            }
            Ok::<_, anyhow::Error>(())
        })?;
        self.opened = Arc::new(next.clone());
        self.config = config;
        self.source = source;
        self.handle(Request::WatchedFiles(changes));
        Ok(next)
    }

    fn watched_files(&mut self, changes: Vec<FileEvent>) {
        if !changes.is_empty()
            && let Ok(manager) = &mut self.manager
            && let Err(error) = manager.did_change_watched_files(changes)
        {
            eprintln!("LSP のファイル変更を送れない: {error:#}");
        }
    }
}

fn make_manager(session: &Context, opened: &Opened, config: &Config) -> Result<LspManager> {
    let result = with_pr_input(&opened.pr, &opened.info, &opened.files, config, |input| {
        LspManager::new(
            &session.runner,
            &opened.worktree,
            &session.dirs,
            config,
            input,
        )
    });
    if let Err(error) = &result {
        eprintln!("LSP の準備失敗: {error:#}");
    }
    result
}

fn repo_name(opened: &Opened) -> String {
    format!("{}/{}/{}", opened.pr.host, opened.pr.owner, opened.pr.repo).to_ascii_lowercase()
}

fn trust_config(session: &Context, opened: &Opened) -> (Config, Option<Source>) {
    let mut config = session.config.clone();
    let (stored, warning) = TrustStore::new(&session.dirs).load();
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    let repos = trusted_repos(&config, &stored);
    let source = repos.get(&repo_name(opened)).copied();
    config.trust.repos = repos.into_keys().collect();
    (config, source)
}

fn watched_changes(session: &Context, old: &Opened, next: &Opened) -> Result<Vec<FileEvent>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    if old.info.head_ref_oid == next.info.head_ref_oid {
        return Ok(Vec::new());
    }
    let diff = next.repo.diff(
        &session.runner,
        &session.git,
        &old.info.head_ref_oid,
        &next.info.head_ref_oid,
    )?;
    let root = next
        .worktree
        .canonicalize()
        .unwrap_or_else(|_| next.worktree.clone());
    let mut events = Vec::new();
    let mut push = |path: &[u8], typ| {
        let path = root.join(OsStr::from_bytes(path));
        match file_uri(&path) {
            Ok(uri) => events.push(FileEvent { uri, typ }),
            Err(error) => eprintln!("LSP のファイル変更を送れない: {error:#}"),
        }
    };
    for file in diff {
        match file.raw.status {
            Change::Renamed(_) => {
                push(&file.raw.old_path, FileChangeType::DELETED);
                push(&file.raw.new_path, FileChangeType::CREATED);
            }
            Change::Added | Change::Copied(_) => push(file.raw.path(), FileChangeType::CREATED),
            Change::Deleted => push(file.raw.path(), FileChangeType::DELETED),
            Change::Modified | Change::TypeChanged => {
                push(file.raw.path(), FileChangeType::CHANGED)
            }
        }
    }
    Ok(events)
}

pub async fn reload(sender: mpsc::Sender<Request>, next: Opened) -> Result<Opened> {
    let (reply, result) = async_channel::bounded(1);
    sender
        .send(Request::Retrust {
            next: Box::new(next),
            reply,
        })
        .map_err(|_| anyhow::anyhow!("LSP は終了済み"))?;
    result.recv().await.context("LSP は終了済み")?
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeManager(mpsc::Sender<()>);

    impl Drop for FakeManager {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn signal_stops_and_joins_registered_worker() {
        let (dropped, check) = mpsc::channel();
        let worker = spawn(move |rx, stopping| {
            let _manager = FakeManager(dropped);
            receive(rx, &stopping, |_| ());
        })
        .unwrap();
        let registry = Mutex::new(Registry {
            threads: vec![Arc::downgrade(&worker)],
            stopping: false,
        });
        assert_eq!(
            stop_for_signal(&registry, SIGTERM, Duration::from_secs(1)),
            128 + SIGTERM
        );
        assert!(check.try_recv().is_ok());
        assert!(worker.join.lock().unwrap().is_none());
    }

    #[test]
    fn join_times_out_while_fake_manager_is_busy_then_drops() {
        let (started, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (dropped, check) = mpsc::channel();
        let worker = spawn(move |rx, stopping| {
            let _manager = FakeManager(dropped);
            receive(rx, &stopping, |_| {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            });
        })
        .unwrap();
        worker.tx.send(Request::DidOpen("a.ts".into())).unwrap();
        waiting.recv().unwrap();
        worker.shutdown();
        assert!(!worker.join_until(Instant::now() + Duration::from_millis(10)));
        assert!(check.try_recv().is_err());
        release.send(()).unwrap();
        assert!(worker.join_until(Instant::now() + Duration::from_secs(1)));
        assert!(check.try_recv().is_ok());
    }

    #[test]
    fn discards_outdated_definition_replies() {
        let worker = spawn(move |rx, stopping| {
            receive(rx, &stopping, |request| {
                if let Request::Definition {
                    request_id, reply, ..
                } = request
                {
                    reply
                        .try_send(Definition {
                            request_id,
                            targets: Ok(vec![]),
                        })
                        .unwrap();
                }
            });
        })
        .unwrap();
        let (reply, results) = async_channel::bounded(2);
        for request_id in [10, 11] {
            worker
                .tx
                .send(Request::Definition {
                    path: "a.ts".into(),
                    line: 0,
                    utf16_col: 0,
                    request_id,
                    reply: reply.clone(),
                })
                .unwrap();
        }
        assert!(!results.recv_blocking().unwrap().is_current(11));
        assert!(results.recv_blocking().unwrap().is_current(11));
        worker.shutdown();
        assert!(worker.join_until(Instant::now() + Duration::from_secs(1)));
    }
}
