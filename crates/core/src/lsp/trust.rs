//! Which head commits may run Ruby and use the worktree's TypeScript.

use std::path::Path;

use super::deps::TYPESCRIPT_SDK_DIRS;
use crate::config::Config;
use crate::hunk::{FileChange, Status};
use crate::pr::{PrInfo, PrRef};

#[derive(Clone, Debug)]
pub struct TrustInput<'a> {
    pub base: (&'a str, &'a str, &'a str),
    pub trusted_repos: &'a [String],
    pub is_cross_repository: bool,
    pub changed_paths: &'a [String],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    Trusted,
    Untrusted(Reason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    NotConfigured,
    CrossRepository,
    DependencyDefinition(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    Downgraded(Reason),
    Upgraded,
}

/// Lends the input and its paths to the caller, including the source of each rename.
pub fn with_pr_input<T>(
    pr: &PrRef,
    info: &PrInfo,
    files: &[FileChange],
    config: &Config,
    use_input: impl FnOnce(&TrustInput<'_>) -> T,
) -> T {
    let mut changed_paths = Vec::with_capacity(files.len());
    for file in files {
        changed_paths.push(file.path());
        if matches!(file.raw.status, Status::Renamed(_)) {
            changed_paths.push(file.old_path());
        }
    }
    use_input(&TrustInput {
        base: (&pr.host, &pr.owner, &pr.repo),
        trusted_repos: &config.trust.repos,
        is_cross_repository: info.is_cross_repository,
        changed_paths: &changed_paths,
    })
}

pub fn decide(input: &TrustInput<'_>) -> Trust {
    let (host, owner, repo) = input.base;
    let base = format!("{host}/{owner}/{repo}");
    if !input
        .trusted_repos
        .iter()
        .any(|r| r.eq_ignore_ascii_case(&base))
    {
        return Trust::Untrusted(Reason::NotConfigured);
    }
    if input.is_cross_repository {
        return Trust::Untrusted(Reason::CrossRepository);
    }
    if let Some(path) = input
        .changed_paths
        .iter()
        .find(|p| dependency_definition(p))
    {
        return Trust::Untrusted(Reason::DependencyDefinition(path.clone()));
    }
    Trust::Trusted
}

pub fn retrust(old: Trust, new_input: &TrustInput<'_>) -> Transition {
    transition(&old, &decide(new_input))
}

pub(super) fn transition(old: &Trust, new: &Trust) -> Transition {
    match (old, new) {
        (Trust::Trusted, Trust::Untrusted(reason)) => Transition::Downgraded(reason.clone()),
        (Trust::Untrusted(_), Trust::Trusted) => Transition::Upgraded,
        _ => Transition::Unchanged,
    }
}

fn dependency_definition(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", &path));
    matches!(
        name,
        "gemfile"
            | "gemfile.lock"
            | "gems.rb"
            | "gems.locked"
            | ".ruby-version"
            | ".tool-versions"
            | "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "bun.lockb"
            | ".npmrc"
            | ".yarnrc"
            | ".yarnrc.yml"
            | ".pnpmfile.cjs"
            | "jsconfig.json"
            | ".solargraph.yml"
    ) || name.ends_with(".gemspec")
        || (name.starts_with("tsconfig") && name.ends_with(".json"))
        || (name == "config" && dirs.rsplit('/').next() == Some(".bundle"))
        || dirs
            .split('/')
            .any(|dir| dir == ".ruby-lsp" || (dir == "ruby_lsp" && name == "addon.rb"))
        || Path::new(&path).ancestors().any(|part| {
            TYPESCRIPT_SDK_DIRS
                .iter()
                .any(|(root, _)| part.ends_with(root))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decides_in_order_and_checks_names_at_every_depth() {
        let repos = ["github.com/Owner/REPO".into()];
        let paths = ["Gemfile".into()];
        let mut input = TrustInput {
            base: ("GitHub.com", "owner", "repo"),
            trusted_repos: &[],
            is_cross_repository: true,
            changed_paths: &paths,
        };
        assert_eq!(decide(&input), Trust::Untrusted(Reason::NotConfigured));
        input.trusted_repos = &repos;
        assert_eq!(decide(&input), Trust::Untrusted(Reason::CrossRepository));
        input.is_cross_repository = false;
        for path in [
            "Gemfile",
            "x/pACKAGE-lock.JSON",
            "foo/bar.gemspec",
            "tsconfig.base.json",
            "ruby_lsp/foo/addon.rb",
            "foo/.BuNdLe/CONFIG",
            "sub/.RUBY-LSP/foo.rb",
            "node_modules/typescript/lib/tsserver.js",
            "pkg/NODE_MODULES/plugin/index.js",
            ".yarn/sdks/typescript/lib/tsserver.js",
            ".pnpm/store/index.js",
            "pkg/.vscode/pnpify/typescript/lib/tsserver.js",
            ".vscode/pnpify",
        ] {
            assert_eq!(
                decide(&TrustInput {
                    changed_paths: &[path.into()],
                    ..input
                }),
                Trust::Untrusted(Reason::DependencyDefinition(path.into())),
            );
        }
        assert_eq!(
            decide(&TrustInput {
                changed_paths: &[
                    "src/node_modules.ts".into(),
                    "pkg/.vscode/pnpify-other/index.js".into(),
                    ".vscode/settings.json".into(),
                ],
                ..input
            }),
            Trust::Trusted
        );
    }

    #[test]
    fn rechecks_the_cumulative_diff() {
        let repos = ["github.com/o/r".into()];
        let input = TrustInput {
            base: ("github.com", "o", "r"),
            trusted_repos: &repos,
            is_cross_repository: false,
            changed_paths: &[],
        };
        let paths = ["Gemfile".into(), "lib/a.rb".into()];
        let after = TrustInput {
            changed_paths: &paths,
            ..input
        };
        assert_eq!(
            retrust(decide(&input), &after),
            Transition::Downgraded(Reason::DependencyDefinition("Gemfile".into())),
        );
        assert_eq!(retrust(decide(&after), &after), Transition::Unchanged);
        assert_eq!(retrust(decide(&after), &input), Transition::Upgraded);
    }

    #[test]
    fn rename_checks_the_old_path() {
        use crate::hunk::{Mode, RawEntry};

        let pr = PrRef {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            number: 1,
        };
        let info = PrInfo {
            number: 1,
            title: String::new(),
            url: String::new(),
            state: String::new(),
            base_ref_name: String::new(),
            base_ref_oid: String::new(),
            head_ref_name: String::new(),
            head_ref_oid: String::new(),
            is_cross_repository: false,
        };
        let files = [FileChange {
            raw: RawEntry {
                status: Status::Renamed(100),
                old_mode: Mode(0o100644),
                new_mode: Mode(0o100644),
                old_oid: String::new(),
                new_oid: String::new(),
                old_path: b"Gemfile".to_vec(),
                new_path: b"notes.txt".to_vec(),
            },
            hunks: vec![],
            binary: false,
        }];
        let config = Config::parse("[trust]\nrepos = [\"github.com/o/r\"]").unwrap();
        assert_eq!(
            with_pr_input(&pr, &info, &files, &config, decide),
            Trust::Untrusted(Reason::DependencyDefinition("Gemfile".into())),
        );
    }
}
