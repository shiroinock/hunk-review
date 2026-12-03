//! Which PR to open, and its facts from gh (docs/design.md「3. 全体の形」「7. gh の呼び出し」).
//!
//! The host, owner and repository are always filled in by the app (`-R host/owner/repo`); gh's
//! own `{owner}`/`{repo}` (which come from the working directory's remotes) are never used, and
//! gh runs in an empty directory with `GH_REPO`/`GH_HOST` taken out.
use std::ffi::OsString;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::i18n::{t, t_args};
use crate::proc::{Command, Env, Runner};

/// A PR: `github.com/owner/repo#123`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub struct PrRef {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

impl PrRef {
    /// `host/owner/repo`, as `gh -R` takes it.
    pub fn repo_arg(&self) -> String {
        format!("{}/{}/{}", self.host, self.owner, self.repo)
    }

    /// Where the anonymous fetch goes.
    pub fn https_url(&self) -> String {
        format!("https://{}/{}/{}.git", self.host, self.owner, self.repo)
    }

    pub fn short(&self) -> String {
        format!("{}/{}#{}", self.owner, self.repo, self.number)
    }

    fn new(host: &str, owner: &str, repo: &str, number: &str) -> Result<Self> {
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        Self::checked(host, owner, repo, number)
    }

    pub(crate) fn canonical(&self) -> Result<Self> {
        Self::checked(
            &self.host,
            &self.owner,
            &self.repo,
            &self.number.to_string(),
        )
    }

    pub(crate) fn checked(host: &str, owner: &str, repo: &str, number: &str) -> Result<Self> {
        if !is_host(host) {
            bail!(t_args("pr.invalid_host", &[("host", &host)]));
        }
        if !is_name(owner) || !is_name(repo) {
            bail!(t_args(
                "pr.invalid_repo",
                &[("owner", &owner), ("repo", &repo)]
            ));
        }
        let number: u64 = number
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .with_context(|| t_args("pr.invalid_number", &[("number", &number)]))?;
        Ok(Self {
            host: host.to_ascii_lowercase(),
            // GitHub's names are not case-sensitive: one PR, one place in the cache.
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
            number,
        })
    }
}

/// A host name (no port, no user, no path): it becomes a directory name in the cache.
fn is_host(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !s.contains("..")
}

/// An owner or repository name as GitHub allows them; never `.` or `..`, so it is a safe
/// directory name.
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Reads `owner/repo#123`, `host/owner/repo#123`, a PR's URL (`https://github.com/o/r/pull/1`,
/// with anything after the number), or `123`/`#123` with `local` giving the repository of the
/// clone the command runs in.
pub fn parse(
    target: &str,
    local: impl FnOnce() -> Result<(String, String, String)>,
) -> Result<PrRef> {
    let target = target.trim();
    if let Some(rest) = target
        .strip_prefix("https://")
        .or_else(|| target.strip_prefix("http://"))
    {
        let parts: Vec<&str> = rest.split(['/', '?', '#']).collect();
        if parts.len() >= 5 && parts[3] == "pull" {
            return PrRef::new(parts[0], parts[1], parts[2], parts[4]);
        }
        bail!(t_args("pr.invalid_url", &[("target", &target)]));
    }
    if let Some((repo, number)) = target.rsplit_once('#') {
        if repo.is_empty() {
            let (host, owner, name) = local()?;
            return PrRef::new(&host, &owner, &name, number);
        }
        let parts: Vec<&str> = repo.split('/').collect();
        return match parts.as_slice() {
            [owner, name] => PrRef::new("github.com", owner, name, number),
            [host, owner, name] => PrRef::new(host, owner, name, number),
            _ => bail!(t_args("pr.invalid_slug", &[("target", &target)])),
        };
    }
    if target.bytes().all(|b| b.is_ascii_digit()) && !target.is_empty() {
        let (host, owner, name) = local()?;
        return PrRef::new(&host, &owner, &name, target);
    }
    bail!(t_args("pr.invalid_target", &[("target", &target)]))
}

/// The host, owner and repository in a remote's URL (`https://host/o/r(.git)`,
/// `git@host:o/r(.git)`, `ssh://git@host/o/r(.git)`).
pub fn parse_remote(url: &str) -> Result<(String, String, String)> {
    let url = url.trim();
    let rest = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        let rest = rest.split_once('@').map_or(rest, |(_, r)| r);
        rest.to_string()
    } else if let Some((user_host, path)) = url.split_once(':') {
        let host = user_host.split_once('@').map_or(user_host, |(_, h)| h);
        format!("{host}/{path}")
    } else {
        bail!(t_args("pr.invalid_remote", &[("url", &url)]));
    };
    let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        [host, owner, repo] => {
            let host = host.split_once(':').map_or(*host, |(h, _)| h);
            let p = PrRef::new(host, owner, repo, "1")?;
            Ok((p.host, p.owner, p.repo))
        }
        _ => bail!(t_args("pr.invalid_remote", &[("url", &url)])),
    }
}

/// What `gh pr view --json` tells about the PR.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub base_ref_name: String,
    pub base_ref_oid: String,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    pub is_cross_repository: bool,
}

pub const PR_FIELDS: &str =
    "number,title,url,state,baseRefName,baseRefOid,headRefName,headRefOid,isCrossRepository";

impl PrInfo {
    pub fn parse(json: &[u8], expect: &PrRef) -> Result<Self> {
        let info: PrInfo = serde_json::from_slice(json).with_context(|| t("pr.pr_reply"))?;
        if info.number != expect.number {
            bail!(t_args("pr.wrong_pr", &[("number", &info.number)]));
        }
        for oid in [&info.base_ref_oid, &info.head_ref_oid] {
            if !is_oid(oid) {
                bail!(t_args("pr.invalid_commit", &[("sha", &oid)]));
            }
        }
        if !is_branch(&info.base_ref_name) {
            bail!(t_args("pr.invalid_base", &[("base", &info.base_ref_name)]));
        }
        Ok(info)
    }
}

/// A full hex object name (SHA-1 or SHA-256).
pub fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A branch name that can go in a refspec as is (git's check-ref-format, and no `:`/`*`).
pub fn is_branch(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '/', '.'])
        && !s.ends_with(['/', '.'])
        && !s.ends_with(".lock")
        && !s.contains("..")
        && !s.contains("//")
        && !s.contains("@{")
        && !s.contains("/.")
        && s != "@"
        && s.bytes()
            .all(|b| b > 0x20 && b != 0x7f && !b" ~^:?*[\\".contains(&b))
}

/// gh, started as `wrapper + [gh, …]` with the target filled in by the app.
#[derive(Clone, Debug)]
pub struct Gh {
    pub program: std::path::PathBuf,
    pub wrapper: Vec<OsString>,
}

impl Gh {
    pub fn new(runner: &Runner, wrapper: &[String]) -> Result<Self> {
        Ok(Self {
            program: runner.resolve("gh")?,
            wrapper: runner.resolve_wrapper(wrapper)?,
        })
    }

    /// What gh's environment loses and gets: no `GH_REPO`/`GH_HOST` (the app names the target),
    /// no prompts, no colors.
    pub fn env() -> Env {
        Env {
            remove: vec!["GH_REPO".into(), "GH_HOST".into()],
            set: vec![
                ("GH_PROMPT_DISABLED".into(), "1".into()),
                ("GH_NO_UPDATE_NOTIFIER".into(), "1".into()),
                ("GH_SPINNER_DISABLED".into(), "1".into()),
                ("NO_COLOR".into(), "1".into()),
                ("CLICOLOR".into(), "0".into()),
            ],
            ..Default::default()
        }
    }

    pub fn command(&self, label: &str) -> Command {
        Command::new(label, self.program.clone())
            .env(Self::env())
            .wrapped(&self.wrapper)
    }

    pub fn pr_view(&self, runner: &Runner, pr: &PrRef) -> Result<PrInfo> {
        let out = runner.run(
            &self
                .command("gh pr view")
                .arg("pr")
                .arg("view")
                .arg(pr.number.to_string())
                .arg("-R")
                .arg(pr.repo_arg())
                .arg("--json")
                .arg(PR_FIELDS),
        )?;
        PrInfo::parse(&out, pr)
    }

    /// Whether the repository is private (then the fetch goes through gh's credential).
    pub fn is_private(&self, runner: &Runner, pr: &PrRef) -> Result<bool> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repo {
            is_private: bool,
        }
        let out = runner.run(
            &self
                .command("gh repo view")
                .arg("repo")
                .arg("view")
                .arg(pr.repo_arg())
                .arg("--json")
                .arg("isPrivate"),
        )?;
        let repo: Repo = serde_json::from_slice(&out).with_context(|| t("pr.repo_reply"))?;
        Ok(repo.is_private)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_local() -> Result<(String, String, String)> {
        bail!(t("pr.outside_clone"))
    }

    #[test]
    fn reads_every_form() {
        let want = PrRef {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r.js".into(),
            number: 12,
        };
        assert_eq!(parse("o/r.js#12", no_local).unwrap(), want);
        assert_eq!(parse("github.com/o/r.js#12", no_local).unwrap(), want);
        assert_eq!(
            parse("https://github.com/o/r.js/pull/12/files#diff-1", no_local).unwrap(),
            want
        );
        let local = || Ok(("github.com".into(), "o".into(), "r.js".into()));
        assert_eq!(parse("12", local).unwrap(), want);
        assert_eq!(parse("#12", local).unwrap(), want);
        assert!(parse("12", no_local).is_err());
        // One PR, whatever the case it is typed in.
        assert_eq!(parse("O/R.js#12", no_local).unwrap(), want);
    }

    #[test]
    fn refuses_names_that_would_leave_the_cache() {
        assert!(parse("../r#1", no_local).is_err());
        assert!(parse("o/..#1", no_local).is_err());
        assert!(parse("o/r#0", no_local).is_err());
        assert!(parse("o/r#-1", no_local).is_err());
        assert!(parse("https://evil/../o/r/pull/1", no_local).is_err());
        assert!(parse("x/o/r/s#1", no_local).is_err());
    }

    #[test]
    fn reads_remotes() {
        let want = ("github.com".to_string(), "o".to_string(), "r".to_string());
        assert_eq!(parse_remote("https://github.com/o/r.git").unwrap(), want);
        assert_eq!(parse_remote("git@github.com:o/r.git").unwrap(), want);
        assert_eq!(parse_remote("ssh://git@github.com:22/o/r").unwrap(), want);
        assert!(parse_remote("/local/path").is_err());
    }

    #[test]
    fn reads_gh_pr_view() {
        let pr = parse("o/r#5", no_local).unwrap();
        let json = br#"{"number":5,"title":"t","url":"u","state":"OPEN","baseRefName":"main",
            "baseRefOid":"0123456789012345678901234567890123456789",
            "headRefName":"feat","headRefOid":"abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            "isCrossRepository":true}"#;
        let info = PrInfo::parse(json, &pr).unwrap();
        assert!(info.is_cross_repository);
        let wrong = String::from_utf8_lossy(json).replace("\"main\"", "\"a:b\"");
        assert!(PrInfo::parse(wrong.as_bytes(), &pr).is_err());
        let other = parse("o/r#6", no_local).unwrap();
        assert!(PrInfo::parse(json, &other).is_err());
    }

    #[test]
    fn branch_names() {
        assert!(is_branch("main"));
        assert!(is_branch("release/1.2"));
        assert!(is_branch("\u{65e5}\u{672c}\u{8a9e}"));
        for bad in ["-x", "a:b", "a..b", "a b", "+x/*", "x.lock", "a/.b", "@"] {
            assert!(!is_branch(bad), "{bad}");
        }
    }
}
