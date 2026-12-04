//! Lazy language servers, with one process per language and PR worktree.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use lsp_types::{FileEvent, Position, Uri};
use serde_json::{Value, json};

use super::client::{Client, utf8_to_utf16};
use super::deps::{
    TYPESCRIPT_SDK_DIRS, ensure_node_modules, ensure_node_modules_with, environment,
};
use super::hover::{HoverInfo, HoverPosition};
use super::target::{Target, classify, file_uri};
use super::trust::{Reason, Transition, Trust, TrustInput, decide, transition};
use crate::config::{Config, Dirs, Lsp};
use crate::i18n::{t, t_args};
use crate::proc::{Command, Runner, redact};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Ruby,
    TypeScript,
}

impl Language {
    pub fn for_path(path: impl AsRef<Path>) -> Option<Self> {
        language_id(path.as_ref()).map(|(language, _)| language)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ruby => "ruby-lsp",
            Self::TypeScript => "ts-ls",
        }
    }
}

fn language_id(path: &Path) -> Option<(Language, &'static str)> {
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    match extension.to_ascii_lowercase().as_str() {
        "rb" | "rake" | "gemspec" | "ru" => Some((Language::Ruby, "ruby")),
        "ts" | "mts" | "cts" => Some((Language::TypeScript, "typescript")),
        "tsx" => Some((Language::TypeScript, "typescriptreact")),
        "js" | "mjs" | "cjs" | "es6" => Some((Language::TypeScript, "javascript")),
        "jsx" => Some((Language::TypeScript, "javascriptreact")),
        _ if matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some("Gemfile" | "Rakefile")
        ) =>
        {
            Some((Language::Ruby, "ruby"))
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Ready,
    Failed(String),
}

impl Status {
    pub fn label(&self, language: Language) -> &'static str {
        match (language, self) {
            (Language::Ruby, Self::Off) => "ruby-lsp off",
            (Language::Ruby, Self::Ready) => "ruby-lsp ✓",
            (Language::Ruby, Self::Failed(_)) => "ruby-lsp !",
            (Language::TypeScript, Self::Off) => "ts-ls off",
            (Language::TypeScript, Self::Ready) => "ts-ls ✓",
            (Language::TypeScript, Self::Failed(_)) => "ts-ls !",
        }
    }
}

#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Running(Box<Server>),
    Retry {
        message: String,
        restarted: bool,
        retrying_start: bool,
    },
    Failed(String),
}

struct Server {
    client: Client,
    documents: BTreeMap<PathBuf, Document>,
    restarted: bool,
    refresh_dependencies: bool,
}

#[derive(PartialEq, Eq)]
struct Document {
    uri: Uri,
    text: String,
}

/// Dropping this manager can wait up to 3 seconds per server. Do not drop it on the UI thread.
pub struct LspManager {
    worktree: PathBuf,
    runner: Runner,
    dirs: Dirs,
    config: Lsp,
    changed_paths: Vec<String>,
    trust: Trust,
    ruby: Slot,
    typescript: Slot,
}

impl LspManager {
    pub fn new(
        runner: &Runner,
        worktree: &Path,
        dirs: &Dirs,
        config: &Config,
        input: &TrustInput<'_>,
    ) -> Result<Self> {
        Self::new_restricted(runner, worktree, dirs, config, input, None)
    }

    /// checkout の成否が確定していない head の制約を引き継ぐ。
    pub fn new_restricted(
        runner: &Runner,
        worktree: &Path,
        dirs: &Dirs,
        config: &Config,
        input: &TrustInput<'_>,
        restriction: Option<Reason>,
    ) -> Result<Self> {
        let worktree = worktree
            .canonicalize()
            .with_context(|| t_args("lsp_manager.real_path", &[("path", &worktree.display())]))?;
        ensure!(
            worktree.is_dir(),
            t_args(
                "lsp_manager.not_directory",
                &[("path", &worktree.display())]
            )
        );
        let runner = runner.excluding(&[worktree.clone(), dirs.cache.clone()]);
        Ok(Self {
            worktree,
            runner,
            dirs: dirs.clone(),
            config: config.lsp.clone(),
            changed_paths: input.changed_paths.to_vec(),
            trust: restriction.map_or_else(|| decide(input), Trust::Untrusted),
            ruby: Slot::Idle,
            typescript: Slot::Idle,
        })
    }

    pub fn status(&self, language: Language) -> Status {
        match self.slot(language) {
            Slot::Idle => Status::Off,
            Slot::Running(server) if server.client.is_connected() => Status::Ready,
            Slot::Running(_) => Status::Failed(t("lsp_client.exited").into()),
            Slot::Retry { message, .. } | Slot::Failed(message) => Status::Failed(message.clone()),
        }
    }

    pub fn trust(&self) -> &Trust {
        &self.trust
    }

    pub fn preparing(&self, language: Language) -> bool {
        if language == Language::Ruby && self.trust != Trust::Trusted {
            return false;
        }
        match self.slot(language) {
            Slot::Idle | Slot::Retry { .. } => true,
            Slot::Running(server) => {
                !server.client.is_connected()
                    || (language == Language::TypeScript && server.refresh_dependencies)
            }
            Slot::Failed(_) => false,
        }
    }

    /// Rechecks trust before checkout and immediately applies any downgrade.
    /// Call [`Self::commit_retrust`] with the same input only after checkout succeeds.
    /// Can wait up to 3 seconds per server. Do not call this on the UI thread.
    pub fn retrust(&mut self, new_input: &TrustInput<'_>) -> Transition {
        let new = decide(new_input);
        let change = transition(&self.trust, &new);
        if matches!(change, Transition::Downgraded(_)) {
            self.trust = new;
            self.ruby = Slot::Idle;
            self.typescript = Slot::Idle;
        }
        change
    }

    /// Commits the trust and paths for the newly checked-out head, before sending file changes.
    /// On checkout failure, skip this call and keep any downgrade applied by [`Self::retrust`].
    /// Can wait up to 3 seconds per server. Do not call this on the UI thread.
    pub fn commit_retrust(&mut self, new_input: &TrustInput<'_>) {
        let new = decide(new_input);
        let change = transition(&self.trust, &new);
        self.trust = new;
        self.changed_paths = new_input.changed_paths.to_vec();
        match change {
            Transition::Downgraded(_) | Transition::Upgraded => {
                self.ruby = Slot::Idle;
                self.typescript = Slot::Idle;
            }
            Transition::Unchanged => {
                if self.trust == Trust::Trusted
                    && let Slot::Running(server) = &mut self.typescript
                {
                    server.refresh_dependencies = true;
                }
            }
        }
    }

    /// Looks up a position in a worktree-relative file. Positions are zero-based UTF-16.
    /// The first trusted TypeScript request after opening a PR or rechecking trust can
    /// wait up to 5 minutes for `npm ci`. Do not call this on the UI thread.
    pub fn definition(
        &mut self,
        path: impl AsRef<Path>,
        line: u32,
        utf16_character: u32,
    ) -> Result<Vec<Target>> {
        let path = path.as_ref();
        let Some((language, id)) = language_id(path) else {
            return Ok(Vec::new());
        };
        let Some(uri) = self.open_document(path, language, id)? else {
            return Ok(Vec::new());
        };
        let Slot::Running(server) = self.slot_mut(language) else {
            unreachable!()
        };
        let reply = server.client.definition(uri, line, utf16_character)?;
        classify(reply, &self.worktree, &self.changed_paths)
    }

    /// Queries hover at a worktree-relative position. Only explicit requests may start a server.
    /// The timeout applies to the hover request itself, after any server startup.
    pub fn hover(
        &mut self,
        path: impl AsRef<Path>,
        position: HoverPosition,
        start: bool,
        timeout: Duration,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<HoverInfo>> {
        let path = path.as_ref();
        let Some((language, id)) = language_id(path) else {
            return Ok(None);
        };
        if cancelled() || (language == Language::Ruby && self.trust != Trust::Trusted) {
            return Ok(None);
        }
        if !start {
            let Slot::Running(server) = self.slot_mut(language) else {
                return Ok(None);
            };
            // An explicit open or jump must refresh dependencies after checkout.
            if server.refresh_dependencies || !server.client.is_running() {
                return Ok(None);
            }
        }
        let document = read_document(&self.worktree, path)?;
        // A final newline creates a last, empty line in a text document.
        let Some(character) = document
            .text
            .split('\n')
            .nth(position.line as usize)
            .and_then(|line| utf8_to_utf16(line.strip_suffix('\r').unwrap_or(line), position.byte))
        else {
            return Ok(None);
        };
        if cancelled() {
            return Ok(None);
        }
        let server = if start {
            self.server(language)?
        } else {
            let Slot::Running(server) = self.slot_mut(language) else {
                unreachable!("checked the ready server above");
            };
            server
        };
        let uri = document.uri.clone();
        server.open(path, id, document)?;
        server.client.hover(
            uri,
            Position::new(position.line, character),
            timeout,
            &mut cancelled,
        )
    }

    /// Opens a worktree-relative document in its language server.
    /// The first trusted TypeScript request after opening a PR or rechecking trust can
    /// wait up to 5 minutes for `npm ci`. Do not call this on the UI thread.
    pub fn did_open(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some((language, id)) = language_id(path) {
            self.open_document(path, language, id)?;
        }
        Ok(())
    }

    pub fn did_close(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(language) = Language::for_path(path)
            && let Slot::Running(server) = self.slot_mut(language)
        {
            server.close(path)?;
        }
        Ok(())
    }

    /// Sends changes after checkout, then closes and reopens documents whose contents changed.
    pub fn did_change_watched_files(&mut self, changes: Vec<FileEvent>) -> Result<()> {
        self.update_watched_files(changes, false)
    }

    /// 差分を取得できない場合は、開いている文書をすべて同期し直す。
    pub fn reopen_documents(&mut self) -> Result<()> {
        self.update_watched_files(Vec::new(), true)
    }

    fn update_watched_files(&mut self, changes: Vec<FileEvent>, reopen: bool) -> Result<()> {
        let mut result = Ok(());
        for slot in [&mut self.ruby, &mut self.typescript] {
            let Slot::Running(server) = slot else {
                continue;
            };
            if server.client.is_running() {
                let sent = server.watched_files_changed(&self.worktree, changes.clone(), reopen);
                result = result.and(sent);
            }
        }
        result
    }

    fn open_document(&mut self, path: &Path, language: Language, id: &str) -> Result<Option<Uri>> {
        if language == Language::Ruby && self.trust != Trust::Trusted {
            return Ok(None);
        }
        let document = read_document(&self.worktree, path)?;
        let uri = document.uri.clone();
        self.server(language)?.open(path, id, document)?;
        Ok(Some(uri))
    }

    fn server(&mut self, language: Language) -> Result<&mut Server> {
        let trusted = self.trust == Trust::Trusted;
        let mut restart = false;
        let mut retrying_start = false;
        let mut start = false;
        match self.slot_mut(language) {
            Slot::Idle => start = true,
            Slot::Retry {
                restarted,
                retrying_start: retry,
                ..
            } => {
                start = true;
                restart = *restarted;
                retrying_start = *retry;
            }
            Slot::Failed(message) => bail!("{message}"),
            Slot::Running(server) => {
                if !server.client.is_running() {
                    if server.restarted {
                        let message = t("lsp_manager.exited_after_restart");
                        *self.slot_mut(language) = Slot::Failed(message.into());
                        bail!("{message}");
                    }
                    start = true;
                    restart = true;
                }
            }
        }
        if language == Language::TypeScript
            && !start
            && let Slot::Running(server) = &self.typescript
            && server.refresh_dependencies
        {
            restart = server.restarted;
            let slot = &mut self.typescript;
            let result = ensure_node_modules_with(&self.runner, &self.worktree, &self.dirs, || {
                // npm ci removes node_modules before installing the locked dependencies.
                *slot = Slot::Idle;
                start = true;
            });
            if let Err(error) = result {
                *slot = Slot::Retry {
                    message: redact(&format!("{error:#}")),
                    restarted: restart,
                    retrying_start: false,
                };
                return Err(error);
            }
        }
        if start {
            *self.slot_mut(language) = Slot::Idle;
            let slot = self.start(language, trusted, restart, retrying_start);
            *self.slot_mut(language) = slot;
        }
        match self.slot_mut(language) {
            Slot::Running(server) => {
                server.refresh_dependencies = false;
                Ok(server)
            }
            Slot::Retry { message, .. } | Slot::Failed(message) => bail!("{message}"),
            Slot::Idle => unreachable!(),
        }
    }

    fn slot(&self, language: Language) -> &Slot {
        match language {
            Language::Ruby => &self.ruby,
            Language::TypeScript => &self.typescript,
        }
    }

    fn slot_mut(&mut self, language: Language) -> &mut Slot {
        match language {
            Language::Ruby => &mut self.ruby,
            Language::TypeScript => &mut self.typescript,
        }
    }

    fn start(
        &self,
        language: Language,
        trusted: bool,
        restarted: bool,
        retrying_start: bool,
    ) -> Slot {
        let (command, options) = match self.prepare_start(language, trusted) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Slot::Retry {
                    message: redact(&format!("{error:#}")),
                    restarted,
                    retrying_start,
                };
            }
        };
        let timeout = Duration::from_secs(if language == Language::Ruby { 180 } else { 30 });
        match Client::start(&self.runner, &command, &self.worktree, options, timeout) {
            Ok(client) => Slot::Running(Box::new(Server {
                client,
                documents: BTreeMap::new(),
                restarted,
                refresh_dependencies: false,
            })),
            Err(error) if retrying_start => Slot::Failed(redact(&format!("{error:#}"))),
            Err(error) => Slot::Retry {
                message: redact(&format!("{error:#}")),
                restarted,
                retrying_start: true,
            },
        }
    }

    fn prepare_start(&self, language: Language, trusted: bool) -> Result<(Command, Option<Value>)> {
        let (configured, default): (&[String], &[&str]) = match language {
            Language::Ruby => (&self.config.ruby.command, &["ruby-lsp"]),
            Language::TypeScript => (
                &self.config.typescript.command,
                &["typescript-language-server", "--stdio"],
            ),
        };
        let command = if let Some((program, args)) = configured.split_first() {
            Command::new(language.label(), self.runner.resolve(program)?).args(args)
        } else {
            Command::new(language.label(), self.runner.resolve(default[0])?).args(&default[1..])
        }
        .env(environment());
        let command = if language == Language::Ruby && trusted {
            // ruby-lsp composes its bundle relative to Dir.pwd.
            command.cwd(&self.worktree)
        } else {
            command
        };
        let options = if language == Language::TypeScript {
            if trusted {
                ensure_node_modules(&self.runner, &self.worktree, &self.dirs)?;
            }
            Some(self.typescript_options(trusted)?)
        } else {
            None
        };
        Ok((command, options))
    }

    fn typescript_options(&self, trusted: bool) -> Result<Value> {
        let local = self
            .worktree
            .join("node_modules/typescript/lib/tsserver.js");
        let configured = self.config.typescript.tsserver.as_ref().map(PathBuf::from);
        let candidate = configured
            .or_else(|| (trusted && local.is_file()).then_some(local))
            .or_else(|| std::env::var_os("HUNK_REVIEW_TSSERVER").map(PathBuf::from));

        let mut options = json!({ "disableAutomaticTypingAcquisition": !trusted });
        if let Some(path) = candidate {
            ensure!(path.is_absolute(), t("lsp_manager.ts_relative"));
            let real = path
                .canonicalize()
                .with_context(|| t_args("lsp_manager.real_path", &[("path", &path.display())]))?;
            ensure!(
                real.is_file(),
                t_args("lsp_manager.not_file", &[("path", &real.display())])
            );
            if !trusted {
                let cache = crate::proc::canonical(&self.dirs.cache);
                ensure!(
                    !path.starts_with(&self.worktree)
                        && !real.starts_with(&self.worktree)
                        && !path.starts_with(&cache)
                        && !real.starts_with(&cache),
                    t("lsp_manager.ts_external"),
                );
                if has_workspace_typescript(&self.worktree) {
                    ensure!(
                        valid_typescript(&real),
                        t("lsp_manager.ts_invalid_external")
                    );
                }
            }
            let name = real
                .to_str()
                .with_context(|| t("lsp_manager.ts_path_encoding"))?;
            options["tsserver"] = json!({ "path": name });
        } else if !trusted && has_workspace_typescript(&self.worktree) {
            bail!(t("lsp_manager.ts_configure_external"));
        }
        Ok(options)
    }
}

// typescript-language-server tries workspace SDKs (including ancestors) before its bundled
// SDK if no explicit SDK is usable. Guard that fallback for an untrusted checkout.
fn has_workspace_typescript(worktree: &Path) -> bool {
    worktree.ancestors().any(|dir| {
        TYPESCRIPT_SDK_DIRS
            .iter()
            .any(|(root, sdk)| dir.join(root).join(sdk).exists())
    })
}

fn valid_typescript(path: &Path) -> bool {
    if path.file_name().and_then(|name| name.to_str()) != Some("tsserver.js") {
        return false;
    }
    path.parent()
        .and_then(Path::parent)
        .and_then(|package| fs::read(package.join("package.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|package| package["name"].as_str() == Some("typescript"))
        .and_then(|package| {
            let version = package["version"].as_str()?;
            let mut parts = version.split('.');
            parts.next()?.parse::<u32>().ok()?;
            parts.next()?.parse::<u32>().ok()?;
            Some(())
        })
        .is_some()
}

fn read_document(worktree: &Path, path: &Path) -> Result<Document> {
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_))),
        t_args("lsp_manager.not_relative", &[("path", &path.display())]),
    );
    let absolute = worktree.join(path);
    let real = absolute
        .canonicalize()
        .with_context(|| t_args("lsp_manager.real_path", &[("path", &path.display())]))?;
    ensure!(
        real.starts_with(worktree) && real.is_file(),
        t_args("lsp_manager.open", &[("path", &path.display())])
    );
    let text = fs::read_to_string(&real)
        .with_context(|| t_args("lsp_manager.read", &[("path", &path.display())]))?;
    Ok(Document {
        uri: file_uri(&absolute)?,
        text,
    })
}

impl Server {
    fn watched_files_changed(
        &mut self,
        root: &Path,
        changes: Vec<FileEvent>,
        reopen: bool,
    ) -> Result<()> {
        let mut result = self.client.did_change_watched_files(changes);
        let paths: Vec<_> = self.documents.keys().cloned().collect();
        for path in paths {
            let sent = match read_document(root, &path) {
                Ok(document) => {
                    let (_, id) = language_id(&path).expect("open document language");
                    let closed = if reopen { self.close(&path) } else { Ok(()) };
                    let opened = self.open(&path, id, document);
                    closed.and(opened)
                }
                Err(_) => self.close(&path),
            };
            result = result.and(sent);
        }
        result
    }

    fn open(&mut self, path: &Path, language_id: &str, document: Document) -> Result<()> {
        if self.documents.get(path) == Some(&document) {
            return Ok(());
        }
        self.close(path)?;
        self.client
            .did_open(document.uri.clone(), language_id, document.text.clone())?;
        self.documents.insert(path.into(), document);
        Ok(())
    }

    fn close(&mut self, path: &Path) -> Result<()> {
        if let Some(document) = self.documents.remove(path) {
            self.client.did_close(document.uri)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn watched_changes_attempt_all_document_updates_when_sends_fail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let runner = Runner::with(None, &[], root.clone(), None);
        let command = Command::new("fake LSP", PathBuf::from("/bin/sh"))
            .args(["-c", "while IFS= read -r line; do :; done"]);
        let (outgoing, messages) = mpsc::channel();
        let mut server = Server {
            client: Client::with_test_writer(&runner, &command, outgoing).unwrap(),
            documents: BTreeMap::new(),
            restarted: false,
            refresh_dependencies: false,
        };
        let changed = Path::new("a.rb");
        let deleted = Path::new("b.rb");
        for path in [changed, deleted] {
            fs::write(root.join(path), "before\n").unwrap();
            let document = read_document(&root, path).unwrap();
            server.open(path, "ruby", document).unwrap();
        }
        fs::write(root.join(changed), "after\n").unwrap();
        fs::remove_file(root.join(deleted)).unwrap();
        drop(messages);

        let changes = vec![
            FileEvent::new(
                file_uri(&root.join(changed)).unwrap(),
                crate::lsp::FileChangeType::CHANGED,
            ),
            FileEvent::new(
                file_uri(&root.join(deleted)).unwrap(),
                crate::lsp::FileChangeType::DELETED,
            ),
        ];
        crate::i18n::set_test_locale("ja");
        let error = server
            .watched_files_changed(&root, changes, false)
            .unwrap_err();
        assert_eq!(error.to_string(), crate::i18n::test_messages::LSP_EXITED);
        // Each attempted close removes its document, even when the notification fails.
        assert!(server.documents.is_empty());
    }

    #[test]
    fn watched_changes_reach_typescript_when_the_ruby_send_fails() {
        crate::i18n::set_test_locale("ja");
        let dir = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            cache: dir.path().join("cache"),
            state: dir.path().join("state"),
            config: dir.path().join("config"),
        };
        let worktree = dir.path().join("pr");
        fs::create_dir(&worktree).unwrap();
        fs::create_dir_all(dirs.empty()).unwrap();
        let runner = Runner::with(None, &[], dirs.empty(), None);
        let config = Config::parse("[trust]\nrepos = [\"github.com/o/r\"]").unwrap();
        let input = TrustInput {
            base: ("github.com", "o", "r"),
            trusted_repos: &config.trust.repos,
            is_cross_repository: false,
            changed_paths: &[],
            changed_symlinks: &[],
        };
        let mut manager = LspManager::new(&runner, &worktree, &dirs, &config, &input).unwrap();
        let server = |outgoing| {
            let command = Command::new("fake LSP", PathBuf::from("/bin/sh"))
                .args(["-c", "while IFS= read -r line; do :; done"]);
            let client = Client::with_test_writer(&runner, &command, outgoing).unwrap();
            Slot::Running(Box::new(Server {
                client,
                documents: BTreeMap::new(),
                restarted: false,
                refresh_dependencies: false,
            }))
        };
        let (ruby, ruby_messages) = mpsc::channel();
        let (typescript, typescript_messages) = mpsc::channel();
        manager.ruby = server(ruby);
        manager.typescript = server(typescript);
        // Break the Ruby writer while the process and reader still appear live.
        drop(ruby_messages);

        let uri = file_uri(&manager.worktree.join("a.ts")).unwrap();
        let change = FileEvent::new(uri, crate::lsp::FileChangeType::CHANGED);
        let error = manager
            .did_change_watched_files(vec![change.clone()])
            .unwrap_err();
        assert_eq!(error.to_string(), crate::i18n::test_messages::LSP_EXITED);
        assert_eq!(
            typescript_messages.try_recv().unwrap(),
            json!({
                "jsonrpc": "2.0",
                "method": "workspace/didChangeWatchedFiles",
                "params": { "changes": [change] },
            }),
        );
    }

    #[test]
    fn trust_upgrade_clears_a_failed_ruby_slot() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            cache: dir.path().join("cache"),
            state: dir.path().join("state"),
            config: dir.path().join("config"),
        };
        let worktree = dir.path().join("pr");
        fs::create_dir(&worktree).unwrap();
        let runner = Runner::with(None, &[], dirs.empty(), None);
        let config = Config::parse("[trust]\nrepos = [\"github.com/o/r\"]").unwrap();
        let input = TrustInput {
            base: ("github.com", "o", "r"),
            trusted_repos: &config.trust.repos,
            is_cross_repository: true,
            changed_paths: &[],
            changed_symlinks: &[],
        };
        let mut manager = LspManager::new(&runner, &worktree, &dirs, &config, &input).unwrap();
        manager.ruby = Slot::Failed("previous failure".into());

        let upgraded = TrustInput {
            is_cross_repository: false,
            ..input
        };
        assert_eq!(manager.retrust(&upgraded), Transition::Upgraded);
        assert_eq!(
            manager.status(Language::Ruby),
            Status::Failed("previous failure".into())
        );
        manager.commit_retrust(&upgraded);
        assert_eq!(manager.status(Language::Ruby), Status::Off);
    }
}
