//! Installs the locked Node dependencies for a trusted worktree.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::config::Dirs;
use crate::i18n::{t, t_args};
use crate::proc::{Command, Env, Runner};

// Each entry pairs a dependency root with the SDK directory below it.
pub(super) const TYPESCRIPT_SDK_DIRS: [(&str, &str); 4] = [
    ("node_modules", "typescript/lib"),
    (".vscode/pnpify", "typescript/lib"),
    (".yarn", "sdks/typescript/lib"),
    (".pnpm", "sdks/typescript/lib"),
];

pub(super) fn environment() -> Env {
    Env {
        remove: ["NODE_OPTIONS", "NODE_PATH", "RUBYOPT", "RUBYLIB"]
            .into_iter()
            .map(String::from)
            .collect(),
        remove_prefixes: ["GH_", "GITHUB_", "BUNDLE_"]
            .into_iter()
            .map(String::from)
            .collect(),
        ..Env::default()
    }
}

/// Call only after deciding the current head is trusted.
pub fn ensure_node_modules(runner: &Runner, worktree: &Path, dirs: &Dirs) -> Result<()> {
    ensure_node_modules_with(runner, worktree, dirs, || {})
}

/// Calls `before_install` only when about to run `npm ci`.
pub(super) fn ensure_node_modules_with(
    runner: &Runner,
    worktree: &Path,
    dirs: &Dirs,
    before_install: impl FnOnce(),
) -> Result<()> {
    if !worktree.join("package.json").is_file() {
        return Ok(());
    }
    // npm ci prefers the shrinkwrap when both lockfiles exist.
    let Some(lock) = ["npm-shrinkwrap.json", "package-lock.json"]
        .into_iter()
        .map(|name| worktree.join(name))
        .find(|path| path.is_file())
    else {
        return Ok(());
    };
    let lock_bytes = fs::read(&lock)
        .with_context(|| t_args("lsp_deps.read_lock", &[("path", &lock.display())]))?;
    let mut hash = String::with_capacity(64);
    for byte in Sha256::digest(&lock_bytes) {
        write!(hash, "{byte:02x}").expect("write to a string");
    }
    let modules = worktree.join("node_modules");
    let stamp = modules.join(".hunk-review-lock");
    if let Ok(metadata) = modules.symlink_metadata() {
        ensure!(metadata.is_dir(), t("lsp_deps.node_modules_not_directory"));
        if stamp.symlink_metadata().is_ok_and(|m| m.is_file())
            && fs::read_to_string(&stamp).is_ok_and(|value| value.trim_end() == hash)
        {
            return Ok(());
        }
        remove_stamp(&stamp)?;
    }

    let runner = runner.excluding(&[worktree.into(), dirs.cache.clone()]);
    let mut env = environment();
    let npm = runner.resolve("npm")?;
    env.set
        .push(("npm_config_cache".into(), dirs.npm().into_os_string()));
    before_install();
    runner.run_quiet(
        &Command::new("npm ci", npm)
            .args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
            .cwd(worktree)
            .env(env),
        Duration::from_secs(5 * 60),
    )?;
    // npm need not make the directory when the lockfile has no dependencies.
    let _ = fs::create_dir(&modules);
    ensure!(
        modules.symlink_metadata().is_ok_and(|m| m.is_dir()),
        t("lsp_deps.node_modules_missing")
    );
    // A successful npm ci clears node_modules. Remove any stamp left by a test runner or
    // dependency, and use create_new so a symlink can never become the destination.
    remove_stamp(&stamp)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stamp)
        .with_context(|| t_args("lsp_deps.create_stamp", &[("path", &stamp.display())]))?;
    writeln!(file, "{hash}")
        .with_context(|| t_args("lsp_deps.write_stamp", &[("path", &stamp.display())]))?;
    Ok(())
}

fn remove_stamp(stamp: &Path) -> Result<()> {
    match fs::remove_file(stamp) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| t_args("lsp_deps.remove_stamp", &[("path", &stamp.display())])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn environment_keeps_user_directories_and_removes_server_overrides() {
        let runner = Runner::with(None, &[], Path::new("/unused").into(), None);
        let vars = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "NODE_OPTIONS",
            "NODE_PATH",
            "RUBYOPT",
            "RUBYLIB",
            "BUNDLE_PATH",
            "HOME",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
        ];
        let env = runner.environment_from(
            vars.into_iter()
                .map(|key| (OsString::from(key), OsString::from("value"))),
            &environment(),
        );
        for key in &vars[..7] {
            assert!(!env.contains_key(std::ffi::OsStr::new(key)), "{key}");
        }
        for key in &vars[7..] {
            assert!(env.contains_key(std::ffi::OsStr::new(key)), "{key}");
        }
    }
}
