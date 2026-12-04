//! LSP の要求と checkout を作業スレッドで直列に扱う。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use hunk_review_core::config::Config;
use hunk_review_core::hunk::Status as Change;
use hunk_review_core::i18n::{t, t_args};
use hunk_review_core::lsp::trust_store::{Source, TrustStore, trusted_repos};
use hunk_review_core::lsp::{
    FileChangeType, FileEvent, HoverInfo, HoverPosition, Language, LspManager, Reason, Status,
    Target, Trust, TrustInput, decide, file_uri, with_pr_input,
};
use hunk_review_core::session::{self, Context, Opened};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

const JOIN_LIMIT: Duration = Duration::from_secs(10);

fn warn(key: &str, error: &anyhow::Error) {
    eprintln!("{}", t_args(key, &[("error", &format_args!("{error:#}"))]));
}

pub struct Definition {
    pub request_id: u64,
    pub outcome: DefinitionOutcome,
}

pub enum DefinitionOutcome {
    Complete(Result<Vec<Target>>),
    Stale,
}

impl Definition {
    pub fn is_current(&self, request_id: u64) -> bool {
        self.request_id == request_id
    }
}

pub struct HoverRequest {
    pub path: PathBuf,
    pub position: HoverPosition,
    pub start: bool,
    pub request_id: u64,
    pub reply: async_channel::Sender<HoverReply>,
}

pub struct HoverReply {
    pub request_id: u64,
    pub outcome: Result<Option<HoverInfo>>,
}

pub enum Request {
    Definition {
        path: PathBuf,
        line: u32,
        utf16_col: u32,
        request_id: u64,
        reply: async_channel::Sender<Definition>,
    },
    Hover(HoverRequest),
    WakeHover,
    DidOpen(PathBuf),
    DidClose(PathBuf),
    Retrust {
        next: Box<Opened>,
        reply: async_channel::Sender<Result<Opened>>,
    },
    WatchedFiles {
        changes: Vec<FileEvent>,
        reopen: bool,
    },
    SetTrust {
        allow: bool,
        selected: Option<PathBuf>,
        reply: async_channel::Sender<Result<()>>,
    },
    RefreshTrust,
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

    pub fn ready_for_hover(&self, language: Language) -> bool {
        self.starting != Some(language) && self.status(language) == &Status::Ready
    }
}

struct Thread {
    tx: mpsc::Sender<Request>,
    hover: Arc<Mutex<HoverSlot>>,
    stopping: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct HoverSlot {
    pending: Option<HoverRequest>,
    wake_queued: bool,
    revision: u64,
}

impl Thread {
    fn send(&self, request: Request) -> Result<(), mpsc::SendError<Request>> {
        // Submit requests under the same lock used to check the queue and take a hover.
        let mut hover = self.hover.lock().unwrap();
        match request {
            Request::Hover(request) if !request.start => {
                hover.revision += 1;
                hover.pending = Some(request);
                if !hover.wake_queued {
                    if let Err(error) = self.tx.send(Request::WakeHover) {
                        hover.pending = None;
                        return Err(error);
                    }
                    hover.wake_queued = true;
                }
                Ok(())
            }
            Request::Definition { .. }
            | Request::Hover(_)
            | Request::Retrust { .. }
            | Request::Shutdown => {
                hover.pending = None;
                hover.revision += 1;
                self.tx.send(request)
            }
            _ => self.tx.send(request),
        }
    }

    fn cancel_hover(&self) {
        let mut hover = self.hover.lock().unwrap();
        hover.pending = None;
        hover.revision += 1;
    }

    fn shutdown(&self) {
        if !self.stopping.swap(true, Ordering::AcqRel) {
            let _ = self.send(Request::Shutdown);
        }
    }

    fn finished(&self) -> bool {
        self.join
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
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

    fn detach(&self) {
        drop(self.join.lock().unwrap().take());
    }
}

#[derive(Default)]
struct Registry {
    threads: Vec<Arc<Thread>>,
    stopping: bool,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    threads: Vec::new(),
    stopping: false,
});

fn spawn(
    run: impl FnOnce(mpsc::Receiver<Request>, Arc<AtomicBool>, Arc<Mutex<HoverSlot>>) + Send + 'static,
) -> Result<Arc<Thread>> {
    let mut registry = REGISTRY.lock().unwrap();
    anyhow::ensure!(!registry.stopping, t("proc.lsp_stopping"));
    let (tx, rx) = mpsc::channel();
    let stopping = Arc::new(AtomicBool::new(false));
    let worker_stopping = stopping.clone();
    let hover = Arc::new(Mutex::new(HoverSlot::default()));
    let worker_hover = hover.clone();
    let join = thread::Builder::new()
        .name("hunk-review-lsp".into())
        .spawn(move || run(rx, worker_stopping, worker_hover))?;
    let worker = Arc::new(Thread {
        tx,
        hover,
        stopping,
        join: Mutex::new(Some(join)),
    });
    // 窓を閉じた worker も、終了処理が済むまでアプリ終了時の join に含める。
    registry.threads.retain(|entry| !entry.finished());
    registry.threads.push(worker.clone());
    Ok(worker)
}

pub fn install_signals() -> Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    thread::Builder::new()
        .name("hunk-review-signals".into())
        .spawn(move || {
            let mut incoming = signals.forever();
            if let Some(signal) = incoming.next() {
                if thread::Builder::new()
                    .name("hunk-review-signal-shutdown".into())
                    .spawn(move || {
                        std::process::exit(stop_for_signal(&REGISTRY, signal, JOIN_LIMIT));
                    })
                    .is_err()
                {
                    std::process::exit(128 + signal);
                }
                if let Some(signal) = incoming.next() {
                    std::process::exit(128 + signal);
                }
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

fn broadcast_trust_refresh() {
    for worker in &REGISTRY.lock().unwrap().threads {
        let _ = worker.send(Request::RefreshTrust);
    }
}

fn stop_all(registry: &Mutex<Registry>, limit: Duration) {
    let deadline = Instant::now() + limit;
    let workers: Vec<_> = {
        let mut registry = registry.lock().unwrap();
        registry.stopping = true;
        registry.threads.clone()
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

/// 失敗した checkout の信頼制約を、worker の作り直し後も保持する。
#[derive(Default)]
pub struct CheckoutTrust(Mutex<Option<Reason>>);

impl CheckoutTrust {
    fn restriction(&self) -> Option<Reason> {
        self.0.lock().unwrap().clone()
    }

    fn effective(&self, input: &TrustInput<'_>) -> Trust {
        self.restriction()
            .map_or_else(|| decide(input), Trust::Untrusted)
    }

    fn checkout<T>(
        &self,
        input: &TrustInput<'_>,
        checkout: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if let Some(reason) = blocking_reason(input) {
            *self.0.lock().unwrap() = Some(reason);
        }
        let result = checkout();
        if result.is_ok() {
            self.clear();
        }
        result
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

fn blocking_reason(input: &TrustInput<'_>) -> Option<Reason> {
    let (host, owner, repo) = input.base;
    let repos = [format!("{host}/{owner}/{repo}")];
    match decide(&TrustInput {
        trusted_repos: &repos,
        ..input.clone()
    }) {
        Trust::Untrusted(reason @ (Reason::CrossRepository | Reason::DependencyDefinition(_))) => {
            Some(reason)
        }
        _ => None,
    }
}

impl Worker {
    pub fn new(
        session: Arc<Context>,
        opened: Arc<Opened>,
        checkout_trust: Arc<CheckoutTrust>,
        latest_definition: Arc<AtomicU64>,
    ) -> Result<(Self, async_channel::Receiver<()>)> {
        let snapshot = Arc::new(Mutex::new(None));
        let (changed, updates) = async_channel::bounded(1);
        let shared = snapshot.clone();
        let thread = spawn(move |rx, stopping, hover| {
            let session = Arc::new(Context {
                runner: session.runner.with_stop(stopping.clone()),
                ..(*session).clone()
            });
            let mut backend = Backend::new(session, opened, checkout_trust, shared, changed);
            receive(
                rx,
                &stopping,
                &latest_definition,
                &hover,
                |request, cancelled| backend.handle(request, cancelled),
            );
        })?;
        Ok((Self { thread, snapshot }, updates))
    }

    pub fn reload_handle(&self) -> ReloadHandle {
        ReloadHandle(self.thread.clone())
    }

    pub fn send(&self, request: Request) {
        let _ = self.thread.send(request);
    }

    pub fn cancel_hover(&self) {
        self.thread.cancel_hover();
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.snapshot.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn fake_hover() -> (Self, impl FnMut() -> Option<HoverRequest>) {
        let (worker, rx) = Self::fake_requests();
        let hover = worker.thread.hover.clone();
        let take_hover = move || {
            let mut slot = hover.lock().unwrap();
            if matches!(rx.try_recv(), Ok(Request::WakeHover)) {
                slot.wake_queued = false;
            }
            slot.pending.take()
        };
        (worker, take_hover)
    }

    #[cfg(test)]
    pub(crate) fn fake_requests() -> (Self, mpsc::Receiver<Request>) {
        let (tx, rx) = mpsc::channel();
        let thread = Arc::new(Thread {
            tx,
            hover: Arc::new(Mutex::new(HoverSlot::default())),
            stopping: Arc::new(AtomicBool::new(false)),
            join: Mutex::new(None),
        });
        let snapshot = Arc::new(Mutex::new(Some(Snapshot {
            statuses: [Status::Off, Status::Ready],
            starting: None,
            trust: Trust::Untrusted(Reason::NotConfigured),
            source: None,
        })));
        (Self { thread, snapshot }, rx)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.thread.shutdown();
    }
}

fn receive(
    rx: mpsc::Receiver<Request>,
    stopping: &AtomicBool,
    latest_definition: &AtomicU64,
    hover: &Mutex<HoverSlot>,
    mut handle: impl FnMut(Request, &mut dyn FnMut() -> bool),
) {
    while !stopping.load(Ordering::Acquire) {
        let request = {
            let mut slot = hover.lock().unwrap();
            match rx.try_recv() {
                Ok(request) => request,
                Err(mpsc::TryRecvError::Empty) => {
                    if let Some(request) = slot.pending.take() {
                        let revision = slot.revision;
                        drop(slot);
                        // Senders invalidate this revision only for requests that cancel hover.
                        let mut cancelled = || {
                            stopping.load(Ordering::Acquire)
                                || hover.lock().unwrap().revision != revision
                        };
                        handle(Request::Hover(request), &mut cancelled);
                        continue;
                    }
                    drop(slot);
                    let Ok(request) = rx.recv() else { break };
                    request
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        };
        if stopping.load(Ordering::Acquire) || matches!(request, Request::Shutdown) {
            break;
        }
        if matches!(request, Request::WakeHover) {
            hover.lock().unwrap().wake_queued = false;
            continue;
        }
        if let Request::Definition {
            request_id, reply, ..
        } = &request
            && *request_id != latest_definition.load(Ordering::Acquire)
        {
            let _ = reply.try_send(Definition {
                request_id: *request_id,
                outcome: DefinitionOutcome::Stale,
            });
            continue;
        }
        handle(request, &mut || false);
    }
}

struct Backend {
    session: Arc<Context>,
    opened: Arc<Opened>,
    config: Config,
    checkout_trust: Arc<CheckoutTrust>,
    source: Option<Source>,
    manager: Result<LspManager>,
    snapshot: Arc<Mutex<Option<Snapshot>>>,
    changed: async_channel::Sender<()>,
}

impl Backend {
    fn new(
        session: Arc<Context>,
        opened: Arc<Opened>,
        checkout_trust: Arc<CheckoutTrust>,
        snapshot: Arc<Mutex<Option<Snapshot>>>,
        changed: async_channel::Sender<()>,
    ) -> Self {
        let (config, source) = trust_config(&session, &opened);
        let manager = make_manager(&session, &opened, &config, &checkout_trust);
        let backend = Self {
            session,
            opened,
            config,
            checkout_trust,
            source,
            manager,
            snapshot,
            changed,
        };
        backend.publish(None);
        backend
    }

    fn publish(&self, starting: Option<Language>) {
        let trust = match (self.checkout_trust.restriction(), &self.manager) {
            (Some(reason), _) => Trust::Untrusted(reason),
            (None, Ok(manager)) => manager.trust().clone(),
            (None, Err(_)) => with_pr_input(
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
                |input| blocking_reason(input).map_or(trust, Trust::Untrusted),
            )
        } else {
            trust
        };
        let status = |language| match &self.manager {
            Ok(manager) => manager.status(language),
            Err(_) if language == Language::Ruby && self.checkout_trust.restriction().is_some() => {
                Status::Off
            }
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

    fn handle(&mut self, request: Request, cancelled: &mut dyn FnMut() -> bool) {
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
                    warn("lsp_worker.definition_failed", error);
                }
                let _ = reply.try_send(Definition {
                    request_id,
                    outcome: DefinitionOutcome::Complete(targets),
                });
            }
            Request::Hover(request) => {
                if request.reply.is_closed() {
                    return;
                }
                let timeout = if request.start {
                    self.starting(&request.path);
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(2)
                };
                let outcome = match &mut self.manager {
                    Ok(manager) => manager.hover(
                        &request.path,
                        request.position,
                        request.start,
                        timeout,
                        || request.reply.is_closed() || cancelled(),
                    ),
                    Err(_) if !request.start => Ok(None),
                    Err(error) => Err(anyhow::anyhow!("{error:#}")),
                };
                if let Err(error) = &outcome {
                    warn("lsp_worker.hover_failed", error);
                }
                let _ = request.reply.try_send(HoverReply {
                    request_id: request.request_id,
                    outcome,
                });
            }
            Request::DidOpen(path) => self.did_open(&path),
            Request::DidClose(path) => {
                if let Ok(manager) = &mut self.manager
                    && let Err(error) = manager.did_close(path)
                {
                    warn("lsp_worker.close_failed", &error);
                }
            }
            Request::Retrust { next, reply } => {
                let result = self.checkout(*next);
                let _ = reply.try_send(result);
            }
            Request::WatchedFiles { changes, reopen } => self.watched_files(changes, reopen),
            Request::SetTrust {
                allow,
                selected,
                reply,
            } => {
                let result = self.set_trust(allow);
                let saved = result.is_ok();
                if saved {
                    broadcast_trust_refresh();
                    self.refresh_trust();
                }
                self.publish(None);
                let _ = reply.try_send(result);
                if saved && let Some(path) = selected {
                    self.did_open(&path);
                }
            }
            Request::RefreshTrust => self.refresh_trust(),
            Request::Shutdown | Request::WakeHover => {}
        }
        self.publish(None);
    }

    fn set_trust(&mut self, allow: bool) -> Result<()> {
        let store = TrustStore::new(&self.session.dirs);
        let repo = repo_name(&self.opened);
        if allow {
            anyhow::ensure!(
                self.checkout_trust.restriction().is_none(),
                t("lsp_worker.cannot_trust")
            );
            // 待機中に head が変わった場合も、現在の PR で許せるものだけ控える。
            let can_trust = with_pr_input(
                &self.opened.pr,
                &self.opened.info,
                &self.opened.files,
                &self.config,
                |input| {
                    decide(&hunk_review_core::lsp::TrustInput {
                        trusted_repos: std::slice::from_ref(&repo),
                        ..input.clone()
                    }) == Trust::Trusted
                },
            );
            anyhow::ensure!(can_trust, t("lsp_worker.cannot_trust"));
            store.add(&repo)?;
        } else {
            store.remove(&repo)?;
        }
        Ok(())
    }

    fn refresh_trust(&mut self) {
        let opened = &self.opened;
        let (config, source) = trust_config(&self.session, opened);
        let trust = with_pr_input(&opened.pr, &opened.info, &opened.files, &config, |input| {
            self.checkout_trust.effective(input)
        });
        if !self
            .manager
            .as_ref()
            .is_ok_and(|manager| manager.trust() == &trust)
        {
            self.manager = make_manager(&self.session, opened, &config, &self.checkout_trust);
        }
        self.config = config;
        self.source = source;
    }

    fn did_open(&mut self, path: &Path) {
        self.starting(path);
        if let Ok(manager) = &mut self.manager
            && let Err(error) = manager.did_open(path)
        {
            warn("lsp_worker.open_failed", &error);
        }
    }

    fn checkout(&mut self, next: Opened) -> Result<Opened> {
        let (changes, reopen) = match watched_changes(&self.session, &self.opened, &next) {
            Ok(changes) => (changes, false),
            Err(error) => {
                warn("lsp_worker.read_change_failed", &error);
                (Vec::new(), true)
            }
        };
        // 他の窓で控えを変えた場合も、新しい head を読む前に反映する。
        let (config, source) = trust_config(&self.session, &next);
        with_pr_input(&next.pr, &next.info, &next.files, &config, |input| {
            self.checkout_trust.checkout(input, || {
                if let Ok(manager) = &mut self.manager {
                    manager.retrust(input);
                }
                session::open_checkout(&self.session, &next)
            })?;
            match &mut self.manager {
                Ok(manager) => {
                    manager.commit_retrust(input);
                    let head_paths: std::collections::HashSet<_> = next
                        .files
                        .iter()
                        .filter(|file| file.raw.has_new())
                        .map(|file| file.raw.path())
                        .collect();
                    for file in &self.opened.files {
                        if file.raw.has_new()
                            && !head_paths.contains(file.raw.path())
                            && let Err(error) = manager.did_close(file.path())
                        {
                            warn("lsp_worker.close_failed", &error);
                        }
                    }
                }
                Err(_) => {
                    self.manager = make_manager(&self.session, &next, &config, &self.checkout_trust)
                }
            }
            Ok::<_, anyhow::Error>(())
        })?;
        self.opened = Arc::new(next.clone());
        self.config = config;
        self.source = source;
        self.handle(Request::WatchedFiles { changes, reopen }, &mut || false);
        Ok(next)
    }

    fn watched_files(&mut self, changes: Vec<FileEvent>, reopen: bool) {
        let Ok(manager) = &mut self.manager else {
            return;
        };
        let result = if reopen {
            manager.reopen_documents()
        } else if !changes.is_empty() {
            manager.did_change_watched_files(changes)
        } else {
            Ok(())
        };
        if let Err(error) = result {
            warn("lsp_worker.send_change_failed", &error);
        }
    }
}

fn make_manager(
    session: &Context,
    opened: &Opened,
    config: &Config,
    checkout_trust: &CheckoutTrust,
) -> Result<LspManager> {
    let result = with_pr_input(&opened.pr, &opened.info, &opened.files, config, |input| {
        LspManager::new_restricted(
            &session.runner,
            &opened.worktree,
            &session.dirs,
            config,
            input,
            checkout_trust.restriction(),
        )
    });
    if let Err(error) = &result {
        warn("lsp_worker.prepare_failed", error);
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
            Err(error) => warn("lsp_worker.send_change_failed", &error),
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

pub struct ReloadHandle(Arc<Thread>);

impl ReloadHandle {
    pub async fn reload(&self, next: &Opened) -> Option<Result<Opened>> {
        let (reply, result) = async_channel::bounded(1);
        self.0
            .send(Request::Retrust {
                next: Box::new(next.clone()),
                reply,
            })
            .ok()?;
        result.recv().await.ok()
    }

    pub fn recover_checkout(
        &self,
        session: &Context,
        next: &Opened,
        trust: &CheckoutTrust,
    ) -> Result<()> {
        let (config, _) = trust_config(session, next);
        with_pr_input(&next.pr, &next.info, &next.files, &config, |input| {
            trust.checkout(input, || {
                // 古いスレッドが残っている間、この再読込で checkout しない。
                self.wait_for_shutdown(&REGISTRY, JOIN_LIMIT)?;
                session::open_checkout(session, next)
            })
        })
    }

    fn wait_for_shutdown(&self, registry: &Mutex<Registry>, limit: Duration) -> Result<()> {
        self.0.shutdown();
        if self.0.join_until(Instant::now() + limit) {
            return Ok(());
        }
        registry
            .lock()
            .unwrap()
            .threads
            .retain(|worker| !Arc::ptr_eq(worker, &self.0));
        self.0.detach();
        anyhow::bail!(t("lsp_worker.stop_failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_mode::tests::TempDir;
    use hunk_review_core::{config::Dirs, proc::Runner};

    struct FakeManager(mpsc::Sender<()>);

    impl Drop for FakeManager {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn signal_stops_and_joins_registered_worker() {
        let (dropped, check) = mpsc::channel();
        let worker = spawn(move |rx, stopping, hover| {
            let _manager = FakeManager(dropped);
            receive(rx, &stopping, &AtomicU64::new(0), &hover, |_, _| ());
        })
        .unwrap();
        let registry = Mutex::new(Registry {
            threads: vec![worker.clone()],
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
        let worker = spawn(move |rx, stopping, hover| {
            let _manager = FakeManager(dropped);
            receive(rx, &stopping, &AtomicU64::new(0), &hover, |_, _| {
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
    fn recovery_timeout_detaches_and_unregisters_a_busy_worker() {
        let (release, blocked) = mpsc::channel();
        let (dropped, check) = mpsc::channel();
        let worker = spawn(move |_, _, _| {
            let _manager = FakeManager(dropped);
            blocked.recv().unwrap();
        })
        .unwrap();
        let registry = Mutex::new(Registry {
            threads: vec![worker.clone()],
            stopping: false,
        });
        let handle = ReloadHandle(worker.clone());

        assert!(handle.wait_for_shutdown(&registry, Duration::ZERO).is_err());
        assert!(worker.stopping.load(Ordering::Acquire));
        assert!(registry.lock().unwrap().threads.is_empty());
        assert!(worker.join.lock().unwrap().is_none());
        assert!(check.try_recv().is_err());

        release.send(()).unwrap();
        check.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn skips_obsolete_definition_before_calling_backend() {
        let latest = Arc::new(AtomicU64::new(10));
        let worker_latest = latest.clone();
        let (unblock, waiting) = mpsc::channel();
        let worker = spawn(move |rx, stopping, hover| {
            waiting.recv().unwrap();
            receive(rx, &stopping, &worker_latest, &hover, |request, _| {
                if let Request::Definition {
                    request_id, reply, ..
                } = request
                {
                    assert_eq!(request_id, 11);
                    reply
                        .try_send(Definition {
                            request_id,
                            outcome: DefinitionOutcome::Complete(Ok(vec![])),
                        })
                        .unwrap();
                }
            });
        })
        .unwrap();
        let (reply, results) = async_channel::bounded(2);
        for request_id in [10, 11] {
            latest.store(request_id, Ordering::Release);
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
        drop(reply);
        unblock.send(()).unwrap();
        let stale = results.recv_blocking().unwrap();
        assert!(!stale.is_current(11));
        assert!(matches!(stale.outcome, DefinitionOutcome::Stale));
        let current = results.recv_blocking().unwrap();
        assert!(current.is_current(11));
        assert!(matches!(
            current.outcome,
            DefinitionOutcome::Complete(Ok(_))
        ));
        worker.shutdown();
        assert!(worker.join_until(Instant::now() + Duration::from_secs(1)));
    }

    #[test]
    fn hover_slot_replaces_pending_work_and_definition_cancels_active_hover() {
        let timeout = Duration::from_secs(1);
        let (unblock, waiting) = mpsc::channel();
        let (events, observed) = mpsc::channel();
        let latest = Arc::new(AtomicU64::new(1));
        let worker_latest = latest.clone();
        let worker = spawn(move |rx, stopping, hover| {
            waiting.recv_timeout(timeout).unwrap();
            receive(
                rx,
                &stopping,
                &worker_latest,
                &hover,
                |request, cancelled| match request {
                    Request::Definition { request_id, .. } => {
                        events.send(("definition", request_id)).unwrap();
                    }
                    Request::Hover(request) => {
                        events.send(("hover", request.request_id)).unwrap();
                        if request.request_id == 3 {
                            let deadline = Instant::now() + timeout;
                            while !cancelled() {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            events.send(("cancelled", request.request_id)).unwrap();
                        }
                    }
                    _ => unreachable!(),
                },
            );
        })
        .unwrap();
        let hover = |request_id| {
            Request::Hover(HoverRequest {
                path: "a.ts".into(),
                position: HoverPosition { line: 0, byte: 0 },
                start: false,
                request_id,
                reply: async_channel::bounded(1).0,
            })
        };
        let definition = |request_id| Request::Definition {
            path: "a.ts".into(),
            line: 0,
            utf16_col: 0,
            request_id,
            reply: async_channel::bounded(1).0,
        };
        for request in [hover(1), definition(1), hover(2), hover(3)] {
            assert!(worker.send(request).is_ok());
        }
        unblock.send(()).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), ("definition", 1));
        assert_eq!(observed.recv_timeout(timeout).unwrap(), ("hover", 3));

        latest.store(2, Ordering::Release);
        assert!(worker.send(definition(2)).is_ok());
        assert!(worker.send(hover(4)).is_ok());
        assert_eq!(observed.recv_timeout(timeout).unwrap(), ("cancelled", 3));
        assert_eq!(observed.recv_timeout(timeout).unwrap(), ("definition", 2));
        assert_eq!(observed.recv_timeout(timeout).unwrap(), ("hover", 4));
        worker.shutdown();
        assert!(worker.join_until(Instant::now() + timeout));
    }

    #[test]
    fn maintenance_requests_preserve_pending_and_active_hover() {
        let timeout = Duration::from_secs(2);
        let (begin, waiting) = mpsc::channel();
        let (finish_hover, active) = mpsc::channel();
        let (events, observed) = mpsc::channel();
        let worker = spawn(move |rx, stopping, hover| {
            waiting.recv_timeout(timeout).unwrap();
            receive(
                rx,
                &stopping,
                &AtomicU64::new(0),
                &hover,
                |request, cancelled| match request {
                    Request::DidOpen(_) => events.send("open").unwrap(),
                    Request::DidClose(_) => events.send("close").unwrap(),
                    Request::WatchedFiles { .. } => events.send("watch").unwrap(),
                    Request::RefreshTrust => events.send("trust").unwrap(),
                    Request::Hover(_) => {
                        events.send("hover").unwrap();
                        active.recv_timeout(timeout).unwrap();
                        assert!(!cancelled());
                        events.send("complete").unwrap();
                    }
                    _ => unreachable!(),
                },
            );
        })
        .unwrap();
        let maintenance = || {
            for request in [
                Request::DidOpen("b.ts".into()),
                Request::DidClose("b.ts".into()),
                Request::WatchedFiles {
                    changes: Vec::new(),
                    reopen: false,
                },
                Request::RefreshTrust,
            ] {
                assert!(worker.send(request).is_ok());
            }
        };
        assert!(
            worker
                .send(Request::Hover(HoverRequest {
                    path: "a.ts".into(),
                    position: HoverPosition { line: 0, byte: 0 },
                    start: false,
                    request_id: 1,
                    reply: async_channel::bounded(1).0,
                }))
                .is_ok()
        );
        maintenance();
        begin.send(()).unwrap();
        for event in ["open", "close", "watch", "trust", "hover"] {
            assert_eq!(observed.recv_timeout(timeout).unwrap(), event);
        }
        maintenance();
        finish_hover.send(()).unwrap();
        for event in ["complete", "open", "close", "watch", "trust"] {
            assert_eq!(observed.recv_timeout(timeout).unwrap(), event);
        }
        worker.shutdown();
        assert!(worker.join_until(Instant::now() + timeout));
    }

    #[test]
    fn failed_checkout_keeps_recreated_manager_untrusted_until_success() {
        let dir = TempDir::new();
        let dirs = Dirs {
            config: dir.0.join("config"),
            cache: dir.0.join("cache"),
            state: dir.0.join("state"),
        };
        let runner = Runner::with(None, &[], dir.0.clone(), None);
        let config = Config::default();
        let repos = ["github.com/owner/repo".into()];
        let old = TrustInput {
            base: ("github.com", "owner", "repo"),
            trusted_repos: &repos,
            is_cross_repository: false,
            changed_paths: &[],
            changed_symlinks: &[],
        };
        let changes = ["Gemfile".into()];
        let next = TrustInput {
            changed_paths: &changes,
            ..old.clone()
        };
        let trust = CheckoutTrust::default();
        let recreate = || {
            LspManager::new_restricted(&runner, &dir.0, &dirs, &config, &old, trust.restriction())
                .unwrap()
        };
        assert_eq!(recreate().trust(), &Trust::Trusted);
        assert!(
            trust
                .checkout::<()>(&next, || anyhow::bail!("Checkout failed"))
                .is_err()
        );
        let downgraded = Trust::Untrusted(Reason::DependencyDefinition("Gemfile".into()));
        assert_eq!(trust.effective(&old), downgraded);
        assert_eq!(recreate().trust(), &downgraded);
        assert_eq!(recreate().status(Language::Ruby), Status::Off);

        // 次の候補が信頼できても、checkout の成功までは戻さない。
        assert!(
            trust
                .checkout::<()>(&old, || anyhow::bail!("Checkout failed"))
                .is_err()
        );
        assert_eq!(recreate().trust(), &downgraded);
        trust.checkout(&old, || Ok(())).unwrap();
        assert_eq!(recreate().trust(), &Trust::Trusted);
    }

    #[test]
    fn failed_checkout_only_keeps_reasons_that_cannot_be_fixed_by_allowing_the_repo() {
        let trust = CheckoutTrust::default();
        let unconfigured = TrustInput {
            base: ("github.com", "owner", "repo"),
            trusted_repos: &[],
            is_cross_repository: false,
            changed_paths: &[],
            changed_symlinks: &[],
        };
        let repos = ["github.com/owner/repo".into()];
        let allowed = TrustInput {
            trusted_repos: &repos,
            ..unconfigured.clone()
        };
        let failed = || anyhow::bail!("Checkout failed");

        assert_eq!(
            decide(&unconfigured),
            Trust::Untrusted(Reason::NotConfigured)
        );
        assert!(trust.checkout::<()>(&unconfigured, failed).is_err());
        assert_eq!(trust.restriction(), None);
        assert_eq!(trust.effective(&allowed), Trust::Trusted);

        let fork = TrustInput {
            is_cross_repository: true,
            ..unconfigured.clone()
        };
        assert!(trust.checkout::<()>(&fork, failed).is_err());
        assert_eq!(
            trust.effective(&allowed),
            Trust::Untrusted(Reason::CrossRepository)
        );

        let changes = ["Gemfile".into()];
        let dependencies = TrustInput {
            changed_paths: &changes,
            ..unconfigured
        };
        assert!(trust.checkout::<()>(&dependencies, failed).is_err());
        assert_eq!(
            trust.effective(&allowed),
            Trust::Untrusted(Reason::DependencyDefinition("Gemfile".into()))
        );
    }
}
