//! How every child process is started (docs/design.md「3. 全体の形」「7. gh の呼び出し」「8. LSP」の
//! PATH の決まり).
//!
//! - Never through a shell: the program and an array of arguments.
//! - The `PATH` the children get (and the one programs are looked up in) has no empty or
//!   relative entries and nothing inside the cache, where the PR's code is checked out, so a
//!   `#!/usr/bin/env node` cannot pick a `bin/node` from the PR.
//! - A program is found once and started by its absolute path. Executables in excluded
//!   directories, including the cache and the PR worktree, are refused.
//! - The working directory is fixed (an empty directory unless the caller names one).
//! - The log keeps only the command's name and its exit code; error text shown to the user has
//!   anything shaped like a GitHub token masked.
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Dirs;
use crate::i18n::{t, t_args};

/// What a child's environment starts from, and what is taken out or put in.
#[derive(Clone, Debug, Default)]
pub struct Env {
    /// Names taken out of the inherited environment.
    pub remove: Vec<String>,
    /// Name prefixes taken out, except names starting with one of `keep_prefixes`.
    pub remove_prefixes: Vec<String>,
    pub keep_prefixes: Vec<String>,
    /// Put in last (wins over the inherited value).
    pub set: Vec<(String, OsString)>,
}

/// One command to run.
#[derive(Clone, Debug)]
pub struct Command {
    /// What the log calls it (`git fetch`, `gh pr view`): never an argument that could hold a
    /// secret.
    pub label: String,
    /// `argv[0]` is an absolute path (from [`Runner::resolve`]).
    pub argv: Vec<OsString>,
    /// Where it runs. `None`: the runner's empty directory.
    pub cwd: Option<PathBuf>,
    pub env: Env,
    pub stdin: Option<Vec<u8>>,
}

impl Command {
    pub fn new(label: impl Into<String>, program: PathBuf) -> Self {
        Self {
            label: label.into(),
            argv: vec![program.into_os_string()],
            cwd: None,
            env: Env::default(),
            stdin: None,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.argv.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.argv
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    /// Puts `prefix` (a wrapper such as `ghtkn exec … --`, already resolved) in front.
    pub fn wrapped(mut self, prefix: &[OsString]) -> Self {
        if !prefix.is_empty() {
            let mut argv = prefix.to_vec();
            argv.append(&mut self.argv);
            self.argv = argv;
        }
        self
    }
}

/// Starts the child processes. Built once at startup from the user's `PATH`.
#[derive(Clone, Debug)]
pub struct Runner {
    path: Vec<PathBuf>,
    /// Canonical directories nothing may be started from (the cache).
    forbidden: Vec<PathBuf>,
    empty: PathBuf,
    log: Option<PathBuf>,
    stop: Option<Arc<AtomicBool>>,
}

pub(crate) enum OutputError {
    BeforeStart(anyhow::Error),
    AfterStart(anyhow::Error),
}

impl OutputError {
    pub fn into_inner(self) -> anyhow::Error {
        match self {
            Self::BeforeStart(error) | Self::AfterStart(error) => error,
        }
    }
}

impl Runner {
    /// For the app: `PATH` from the environment, the cache forbidden, the log in the state
    /// directory. Makes the cache's empty directory.
    pub fn new(dirs: &Dirs) -> Result<Self> {
        std::fs::create_dir_all(dirs.empty())
            .with_context(|| t_args("proc.create_dir", &[("path", &dirs.empty().display())]))?;
        let _ = std::fs::create_dir_all(dirs.log());
        Ok(Self::with(
            std::env::var_os("PATH").as_deref(),
            std::slice::from_ref(&dirs.cache),
            dirs.empty(),
            Some(dirs.log().join("hunk-review.log")),
        ))
    }

    pub fn with(
        path: Option<&OsStr>,
        forbidden: &[PathBuf],
        empty: PathBuf,
        log: Option<PathBuf>,
    ) -> Self {
        let forbidden: Vec<PathBuf> = forbidden.iter().map(|p| canonical(p)).collect();
        let path = clean_path(path, &forbidden);
        Self {
            path,
            forbidden,
            empty,
            log,
            stop: None,
        }
    }

    /// LSP の長い処理を終了時に中断できるようにする。
    pub fn with_stop(&self, stop: Arc<AtomicBool>) -> Self {
        let mut runner = self.clone();
        runner.stop = Some(stop);
        runner
    }

    pub(crate) fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        self.stop.clone()
    }

    fn stopping(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Acquire))
    }

    /// The cleaned `PATH` the children get.
    pub fn path_var(&self) -> OsString {
        std::env::join_paths(&self.path).unwrap_or_default()
    }

    pub fn empty_dir(&self) -> &Path {
        &self.empty
    }

    /// Excludes directories from executable lookup and rejects explicit paths inside them.
    pub(crate) fn excluding(&self, dirs: &[PathBuf]) -> Self {
        let mut runner = self.clone();
        runner.forbidden.extend(dirs.iter().map(|p| canonical(p)));
        runner.path = clean_path(Some(&self.path_var()), &runner.forbidden);
        runner
    }

    /// `program` as an absolute path: a name is looked up in the cleaned `PATH`, a path must
    /// already be absolute. Refuses paths into excluded directories, including symlinks.
    pub fn resolve(&self, program: &str) -> Result<PathBuf> {
        let found = if program.contains('/') {
            let path = PathBuf::from(program);
            if !path.is_absolute() {
                bail!(t_args("proc.relative_program", &[("program", &program)]));
            }
            is_executable(&path).then_some(path)
        } else {
            self.path
                .iter()
                .map(|dir| dir.join(program))
                .find(|p| is_executable(p))
        };
        let Some(found) = found else {
            bail!(t_args("proc.program_missing", &[("program", &program)]));
        };
        let real = canonical(&found);
        let parent = found.parent().map(canonical);
        if self.forbidden.iter().any(|f| {
            found.starts_with(f)
                || real.starts_with(f)
                || parent.as_ref().is_some_and(|p| p.starts_with(f))
        }) {
            bail!(t_args("proc.program_forbidden", &[("program", &program)]));
        }
        Ok(found)
    }

    /// Resolves a wrapper (`["ghtkn", "exec", …]`): its program like [`Self::resolve`], the rest
    /// as given.
    pub fn resolve_wrapper(&self, wrapper: &[String]) -> Result<Vec<OsString>> {
        let Some((program, rest)) = wrapper.split_first() else {
            return Ok(Vec::new());
        };
        let mut out = vec![self.resolve(program)?.into_os_string()];
        out.extend(rest.iter().map(OsString::from));
        Ok(out)
    }

    /// Runs `command` and returns its standard output. A failure carries the label, the exit
    /// code and the end of standard error, with tokens masked.
    pub fn run(&self, command: &Command) -> Result<Vec<u8>> {
        let output = self.run_output(command)?;
        if !output.status.success() {
            return Err(command_failure(
                &command.label,
                output.status,
                &output.stderr,
            ));
        }
        Ok(output.stdout)
    }

    /// Keep stdout available to protocols that return usable data alongside an error.
    pub(crate) fn run_output(&self, command: &Command) -> Result<std::process::Output> {
        let mut child = self.process(command)?;
        child
            .stdin(if command.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = child
            .spawn()
            .with_context(|| t_args("proc.spawn", &[("command", &command.label)]))?;
        let writer = command.stdin.clone().and_then(|input| {
            child.stdin.take().map(|mut stdin| {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&input);
                })
            })
        });
        let output = child
            .wait_with_output()
            .with_context(|| t_args("proc.wait", &[("command", &command.label)]))?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        self.log(&command.label, output.status.code());
        Ok(output)
    }

    /// Bound calls whose remote result can be uncertain once the process has started.
    pub(crate) fn run_output_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> Result<std::process::Output, OutputError> {
        use OutputError::{AfterStart, BeforeStart};

        // Files avoid pipe backpressure and keep polling independent of child I/O.
        let capture = || tempfile::tempfile().with_context(|| t("proc.output_temp"));
        let mut stdout = capture().map_err(BeforeStart)?;
        let mut stderr = capture().map_err(BeforeStart)?;
        let duplicate = |file: &std::fs::File| {
            file.try_clone()
                .with_context(|| t("proc.output_temp"))
                .map_err(BeforeStart)
        };
        let stdin = if let Some(input) = &command.stdin {
            let mut file = tempfile::tempfile()
                .with_context(|| t("proc.input_temp"))
                .map_err(BeforeStart)?;
            file.write_all(input)
                .and_then(|()| file.rewind())
                .with_context(|| t("proc.input_temp"))
                .map_err(BeforeStart)?;
            Stdio::from(file)
        } else {
            Stdio::null()
        };
        let mut child = self
            .process(command)
            .map_err(BeforeStart)?
            .process_group(0)
            .stdin(stdin)
            .stdout(duplicate(&stdout)?)
            .stderr(duplicate(&stderr)?)
            .spawn()
            .with_context(|| t_args("proc.spawn", &[("command", &command.label)]))
            .map_err(BeforeStart)?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Ok(None) => {
                    kill_group(&mut child);
                    self.log(&command.label, None);
                    return Err(AfterStart(anyhow::anyhow!(t_args(
                        "proc.timeout",
                        &[("command", &command.label)]
                    ))));
                }
                Err(error) => {
                    kill_group(&mut child);
                    return Err(AfterStart(
                        anyhow::Error::from(error)
                            .context(t_args("proc.wait", &[("command", &command.label)])),
                    ));
                }
            }
        };
        self.log(&command.label, status.code());
        let read = |file: &mut std::fs::File| {
            let mut bytes = Vec::new();
            file.rewind()
                .and_then(|()| file.read_to_end(&mut bytes))
                .with_context(|| t("proc.output_temp"))
                .map_err(AfterStart)?;
            Ok(bytes)
        };
        Ok(std::process::Output {
            status,
            stdout: read(&mut stdout)?,
            stderr: read(&mut stderr)?,
        })
    }

    fn process(&self, command: &Command) -> Result<std::process::Command> {
        let (program, args) = command
            .argv
            .split_first()
            .with_context(|| t("proc.empty_command"))?;
        let mut process = std::process::Command::new(program);
        process
            .args(args)
            .current_dir(command.cwd.as_deref().unwrap_or(&self.empty))
            .env_clear()
            .envs(self.environment(&command.env));
        Ok(process)
    }

    /// A server has its own process group so a forced stop also stops its children.
    pub(crate) fn spawn_server(&self, command: &Command) -> Result<Child> {
        anyhow::ensure!(!self.stopping(), t("proc.lsp_stopping"));
        self.process(command)?
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| t_args("proc.spawn", &[("command", &command.label)]))
    }

    /// Runs a command that does not need to exchange data with its parent.
    pub(crate) fn run_quiet(&self, command: &Command, timeout: Duration) -> Result<()> {
        anyhow::ensure!(!self.stopping(), t("proc.lsp_stopping"));
        // A file lets the child write while we poll without waiting for pipe EOF.
        let mut stderr = tempfile::tempfile().with_context(|| t("proc.stderr_temp"))?;
        let capture = stderr
            .try_clone()
            .with_context(|| t("proc.stderr_capture"))?;
        let mut child = self
            .process(command)?
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(capture)
            .spawn()
            .with_context(|| t_args("proc.spawn", &[("command", &command.label)]))?;
        let deadline = Instant::now() + timeout;
        loop {
            if self.stopping() {
                kill_group(&mut child);
                self.log(&command.label, None);
                bail!(t("proc.lsp_stopping"));
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    // The group can outlive its leader, even on a successful exit.
                    kill_group(&mut child);
                    self.log(&command.label, status.code());
                    if status.success() {
                        return Ok(());
                    }
                    let mut output = Vec::new();
                    if let Ok(metadata) = stderr.metadata()
                        && stderr.rewind().is_ok()
                    {
                        let _ = stderr.take(metadata.len()).read_to_end(&mut output);
                    }
                    return Err(command_failure(&command.label, status, &output));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    kill_group(&mut child);
                    self.log(&command.label, None);
                    bail!(t_args("proc.timeout", &[("command", &command.label)]));
                }
                Err(error) => {
                    kill_group(&mut child);
                    return Err(error)
                        .with_context(|| t_args("proc.wait", &[("command", &command.label)]));
                }
            }
        }
    }

    /// The child's environment: the inherited one with `PATH` replaced and `env` applied.
    pub fn environment(&self, env: &Env) -> BTreeMap<OsString, OsString> {
        self.environment_from(std::env::vars_os(), env)
    }

    /// [`Self::environment`] from the variables `vars` instead of this process's.
    pub fn environment_from(
        &self,
        vars: impl Iterator<Item = (OsString, OsString)>,
        env: &Env,
    ) -> BTreeMap<OsString, OsString> {
        let mut out: BTreeMap<OsString, OsString> = vars
            .filter(|(name, _)| {
                let name = name.to_string_lossy();
                if env.remove.iter().any(|r| *r == name) {
                    return false;
                }
                let removed = env
                    .remove_prefixes
                    .iter()
                    .any(|p| name.starts_with(p.as_str()));
                let kept = env
                    .keep_prefixes
                    .iter()
                    .any(|p| name.starts_with(p.as_str()));
                !removed || kept
            })
            .collect();
        out.insert("PATH".into(), self.path_var());
        for (name, value) in &env.set {
            out.insert(name.into(), value.clone());
        }
        out
    }

    fn log(&self, label: &str, code: Option<i32>) {
        let code = code.map_or_else(|| "signal".to_string(), |c| c.to_string());
        self.note(&format!("{label} {code}"));
    }

    /// Records an application event without command arguments or child output.
    pub(crate) fn note(&self, message: &str) {
        let Some(path) = &self.log else { return };
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        else {
            return;
        };
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let _ = writeln!(file, "{time} {}", message.replace(['\r', '\n'], " "));
    }

    /// 標準エラーとログにアプリの警告を1行出す。
    pub fn warn(&self, message: &str) {
        let message = message.replace(['\r', '\n'], " ");
        eprintln!("{message}");
        self.note(&message);
    }
}

pub(crate) fn command_failure(label: &str, status: ExitStatus, stderr: &[u8]) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(stderr);
    let mut tail: Vec<&str> = stderr.trim_end().lines().rev().take(6).collect();
    tail.reverse();
    let code = status
        .code()
        .map_or_else(|| t("proc.no_exit_code").to_owned(), |c| c.to_string());
    let mut message = t_args("proc.failed", &[("command", &label), ("code", &code)]);
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(&redact(&tail.join("\n")));
    }
    CommandFailure {
        code: status.code(),
        message,
    }
    .into()
}

#[derive(Debug)]
pub(crate) struct CommandFailure {
    pub code: Option<i32>,
    message: String,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandFailure {}

pub(crate) fn kill_group(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process_group};

    // The group may already be gone (ESRCH).
    let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    let _ = child.wait();
}

/// The entries of `path` that are absolute and not inside `forbidden` (canonical paths).
pub fn clean_path(path: Option<&OsStr>, forbidden: &[PathBuf]) -> Vec<PathBuf> {
    let Some(path) = path else { return Vec::new() };
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in std::env::split_paths(path) {
        if entry.as_os_str().is_empty() || !entry.is_absolute() {
            continue;
        }
        let real = canonical(&entry);
        if forbidden
            .iter()
            .any(|f| real.starts_with(f) || entry.starts_with(f))
        {
            continue;
        }
        if !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

/// The canonical form of `path`, or of its nearest existing parent with the rest joined back
/// (a directory that is not made yet still compares with `starts_with`).
pub fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let mut rest = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            rest.push(name.to_os_string());
        }
        if let Ok(real) = parent.canonicalize() {
            let mut out = real;
            for name in rest.iter().rev() {
                out.push(name);
            }
            return out;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Masks anything shaped like a GitHub token (`ghp_…`, `gho_…`, `ghu_…`, `ghs_…`, `ghr_…`,
/// `github_pat_…`) in text about to be shown.
pub fn redact(text: &str) -> String {
    const PREFIXES: [&str; 6] = ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let at_start = i == 0 || !word(bytes[i - 1]);
        let prefix = at_start
            .then(|| PREFIXES.iter().find(|p| text[i..].starts_with(**p)))
            .flatten();
        if let Some(prefix) = prefix {
            let mut end = i + prefix.len();
            while end < bytes.len() && word(bytes[end]) {
                end += 1;
            }
            if end > i + prefix.len() {
                out.push_str(prefix);
                out.push('…');
                i = end;
                continue;
            }
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_masked() {
        assert_eq!(
            redact("bad credentials ghp_abcDEF123 for github_pat_11AA_x"),
            "bad credentials ghp_… for github_pat_…"
        );
        assert_eq!(redact("ghs_"), "ghs_");
        assert_eq!(
            redact("xghp_abc \u{65e5}\u{672c} gho_Z9"),
            "xghp_abc \u{65e5}\u{672c} gho_…"
        );
    }

    #[test]
    fn the_path_keeps_only_absolute_entries_outside_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let inside = cache.join("worktrees/pr-1/bin");
        std::fs::create_dir_all(&inside).unwrap();
        let path = std::env::join_paths([
            PathBuf::from("/usr/bin"),
            PathBuf::from("relative/bin"),
            PathBuf::from(""),
            inside.clone(),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap();
        let cleaned = clean_path(Some(&path), &[canonical(&cache)]);
        assert_eq!(cleaned, [PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
    }

    #[test]
    fn programs_are_absolute_and_never_from_the_cache() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // A program in the cache, and a link to it from a directory on PATH.
        let evil = cache.join("node");
        std::fs::write(&evil, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&evil, bin.join("node")).unwrap();
        let good = bin.join("tool");
        std::fs::write(&good, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        let runner = Runner::with(
            Some(&path),
            std::slice::from_ref(&cache),
            tmp.path().into(),
            None,
        );
        crate::i18n::set_test_locale("ja");
        assert_eq!(runner.resolve("tool").unwrap(), good);
        assert_eq!(
            runner.resolve("node").unwrap_err().to_string(),
            crate::i18n::test_messages::NODE_FORBIDDEN,
        );
        assert!(runner.resolve(evil.to_str().unwrap()).is_err());
        assert!(runner.resolve("bin/tool").is_err());
        assert!(runner.resolve("missing").is_err());
    }

    #[test]
    fn the_environment_is_cleaned() {
        let runner = Runner::with(Some(OsStr::new("/usr/bin")), &[], PathBuf::from("/"), None);
        let vars = [
            ("GIT_DIR", "/elsewhere"),
            ("GIT_SSL_CAINFO", "/ca.pem"),
            ("HOME", "/h"),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let env = runner.environment_from(
            vars,
            &Env {
                remove_prefixes: vec!["GIT_".into()],
                keep_prefixes: vec!["GIT_SSL_".into()],
                set: vec![("GIT_CONFIG_NOSYSTEM".into(), "1".into())],
                ..Default::default()
            },
        );
        assert!(!env.contains_key(OsStr::new("GIT_DIR")));
        assert_eq!(env[OsStr::new("GIT_SSL_CAINFO")], "/ca.pem");
        assert_eq!(env[OsStr::new("GIT_CONFIG_NOSYSTEM")], "1");
        assert_eq!(env[OsStr::new("PATH")], "/usr/bin");
    }

    #[test]
    fn a_failure_names_the_command_and_masks_tokens() {
        crate::i18n::set_test_locale("ja");
        let path = std::env::var_os("PATH");
        let runner = Runner::with(path.as_deref(), &[], std::env::temp_dir(), None);
        let sh = runner.resolve("sh").unwrap();
        let out = runner
            .run(&Command::new("sh", sh.clone()).args(["-c", "printf hi"]))
            .unwrap();
        assert_eq!(out, b"hi");
        let err = runner
            .run(&Command::new("sh", sh).args(["-c", "echo token ghp_secret1 >&2; exit 3"]))
            .unwrap_err()
            .to_string();
        assert_eq!(err, crate::i18n::test_messages::SH_FAILURE);
    }

    #[test]
    fn a_timed_out_process_has_already_started() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = Runner::with(None, &[], tmp.path().into(), None);
        let command =
            Command::new("gh api POST", "/bin/sh".into()).args(["-c", "while :; do :; done"]);
        assert!(matches!(
            runner.run_output_timeout(&command, Duration::from_millis(50)),
            Err(OutputError::AfterStart(_))
        ));
    }

    #[test]
    fn quiet_npm_kills_grandchildren_on_success_failure_and_timeout() {
        use crate::i18n::{set_test_locale, test_messages};

        set_test_locale("ja");
        let tmp = tempfile::tempdir().unwrap();
        let runner = Runner::with(None, &[], tmp.path().into(), None);
        let npm = tmp.path().join("npm");
        // The grandchild beats a counter into a file; a killed one stops (no `ps` needed, which
        // the Nix sandbox does not allow).
        std::fs::write(
            &npm,
            r#"
/bin/sh -c 'n=0; while :; do n=$((n+1)); echo $n > "$1"; done' sh "$1" &
while [ ! -s "$1" ]; do :; done
case "$2" in
    timeout) while :; do :; done ;;
    *) exit "$2" ;;
esac
"#,
        )
        .unwrap();

        for (exit, expected_error) in [
            ("0", None),
            ("1", Some(test_messages::NPM_FAILURE)),
            ("timeout", Some(test_messages::NPM_TIMEOUT)),
        ] {
            let marker = tmp.path().join(exit);
            let command = Command::new("npm ci", PathBuf::from("/bin/sh"))
                .arg(&npm)
                .arg(&marker)
                .arg(exit);
            let actual_error = runner
                .run_quiet(&command, Duration::from_secs(2))
                .err()
                .map(|error| error.to_string());
            assert_eq!(actual_error.as_deref(), expected_error);

            std::thread::sleep(Duration::from_millis(200));
            let before = std::fs::read_to_string(&marker).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let after = std::fs::read_to_string(&marker).unwrap();
            assert_eq!(before, after, "grandchild survived npm {exit}");
        }
    }
}
