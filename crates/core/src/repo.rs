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
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::config::Dirs;
use crate::hunk::{self, FileChange, Mode};
use crate::pr::{Gh, PrInfo, PrRef};
use crate::proc::{Command, Env, Runner};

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
            _ => bail!(
                "git {}.{} 以上が要る({})",
                MIN_GIT.0,
                MIN_GIT.1,
                version.trim()
            ),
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

    /// Opens the bare clone at `git_dir`, making an empty one (no template, so no hooks) when
    /// there is none.
    pub fn ensure(runner: &Runner, git: &Git, git_dir: &Path) -> Result<Self> {
        if !git_dir.join("HEAD").is_file() {
            std::fs::create_dir_all(git_dir)
                .with_context(|| format!("{} を作れない", git_dir.display()))?;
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
            "base のブランチの名前が読めない: {base}"
        );
        let mut cmd = Command::new("git fetch", git.program.clone())
            .env(Git::fetch_env())
            .args(["-c", "credential.helper="]);
        let wrapper = match via {
            FetchVia::Anonymous => Vec::new(),
            FetchVia::Gh(gh) => {
                let program = gh.program.to_string_lossy();
                ensure!(
                    !program.contains('\''),
                    "gh の path に ' があるので credential に渡せない"
                );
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
            .arg(format!("+refs/heads/{base}:{}", base_ref(base)))
            .arg(format!("+refs/pull/{number}/head:{}", head_ref(number)));
        runner.run(&cmd.wrapped(&wrapper)).map(|_| ())
    }

    fn git(&self, git: &Git, label: &str) -> Command {
        git.local(label, Some(&self.git_dir))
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
        // The head must be exactly gh's: a push after gh answered (even a fast-forward) means
        // the facts are stale, and the caller asks gh again.
        ensure!(
            self.rev_parse(runner, git, &head_ref(info.number))
                .as_deref()
                == Some(&info.head_ref_oid[..]),
            "取った head が {} でない(push された?)",
            &info.head_ref_oid[..7]
        );
        ensure!(
            self.contains(
                runner,
                git,
                &info.base_ref_oid,
                &base_ref(&info.base_ref_name)
            ),
            "取った base に {} が無い",
            &info.base_ref_oid[..7]
        );
        Ok(())
    }

    pub fn merge_base(&self, runner: &Runner, git: &Git, a: &str, b: &str) -> Result<String> {
        let out = runner.run(&self.git(git, "git merge-base").args(["merge-base", a, b]))?;
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        ensure!(crate::pr::is_oid(&oid), "merge-base が読めない");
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
        ensure!(crate::pr::is_oid(oid), "blob が読めない: {oid}");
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
        ensure!(path.starts_with(root), "worktree の場所がキャッシュの外");
        // A worktree whose clone is gone (the cache cleared in part) is made again.
        if path.join(".git").exists()
            && runner
                .run(
                    &git.local("git checkout", None)
                        .cwd(path)
                        .args(["checkout", "--quiet", "--force", "--detach", head]),
                )
                .is_ok()
        {
            return Ok(());
        }
        // The directory goes first, so prune drops its registration (with a lock left by a
        // checkout that was cut off) and `worktree add` is not refused.
        if path.exists() {
            std::fs::remove_dir_all(path)
                .with_context(|| format!("古い worktree を消せない: {}", path.display()))?;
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
    fn base_refs_never_nest_and_stay_short() {
        let long = "日本語".repeat(30);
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
}
