//! Which head commits may run Ruby and use the worktree's TypeScript.

use std::path::Path;

use super::deps::TYPESCRIPT_SDK_DIRS;
use crate::config::Config;
use crate::hunk::{FileChange, Mode, Status};
use crate::pr::{PrInfo, PrRef};

const SYMLINK: Mode = Mode(0o120000);

#[derive(Clone, Debug)]
pub struct TrustInput<'a> {
    pub base: (&'a str, &'a str, &'a str),
    pub trusted_repos: &'a [String],
    pub is_cross_repository: bool,
    pub changed_paths: &'a [String],
    pub changed_symlinks: &'a [String],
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
    let mut changed_symlinks = Vec::new();
    for file in files {
        let path = file.path();
        if file.raw.old_mode == SYMLINK || file.raw.new_mode == SYMLINK {
            changed_symlinks.push(path.clone());
        }
        changed_paths.push(path);
        if matches!(file.raw.status, Status::Renamed(_)) {
            changed_paths.push(file.old_path());
        }
    }
    use_input(&TrustInput {
        base: (&pr.host, &pr.owner, &pr.repo),
        trusted_repos: &config.trust.repos,
        is_cross_repository: info.is_cross_repository,
        changed_paths: &changed_paths,
        changed_symlinks: &changed_symlinks,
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
    if let Some(path) = input.changed_symlinks.first() {
        return Trust::Untrusted(Reason::DependencyDefinition(format!("{path} (symlink)")));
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
            | ".ruby-version"
            | ".tool-versions"
            | ".nvmrc"
            | ".node-version"
            | ".envrc"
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
            | ".pnp.cjs"
            | ".pnp.loader.mjs"
            | ".solargraph.yml"
    ) || name.starts_with("gemfile.")
        || name.starts_with("gems.")
        || name.ends_with(".gemfile")
        || name.ends_with(".gemspec")
        || ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
            && name.ends_with(".json"))
        || path.split('/').any(|part| {
            part.starts_with("mise")
                || part.starts_with(".mise")
                || part.starts_with(".rtx")
                || part.starts_with(".rubocop")
                || part.starts_with(".standard")
                || matches!(part, "rubocop" | ".streerc" | ".prototools" | ".proto")
        })
        || dirs.split('/').any(|dir| {
            matches!(dir, "gemfiles" | ".bundle" | ".ruby-lsp")
                || (dir == "ruby_lsp" && name == "addon.rb")
        })
        || Path::new(dirs)
            .ancestors()
            .any(|dir| dir.ends_with("vendor/cache") || dir.ends_with("vendor/bundle"))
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
            changed_symlinks: &[],
        };
        assert_eq!(decide(&input), Trust::Untrusted(Reason::NotConfigured));
        input.trusted_repos = &repos;
        assert_eq!(decide(&input), Trust::Untrusted(Reason::CrossRepository));
        input.is_cross_repository = false;
        for path in [
            "Gemfile",
            "Gemfile.lock",
            "pkg/GemFILE.common",
            "pkg/test.GEMFILE",
            "gems.rb",
            "gems.locked",
            "pkg/GEMS.common",
            "pkg/Gemfiles/ci/dependencies.rb",
            "x/pACKAGE-lock.JSON",
            "foo/bar.gemspec",
            "tsconfig.base.json",
            "jsconfig.json",
            "pkg/JsConfig.base.JSON",
            ".rubocop.yml",
            "pkg/.RuBoCoP_todo.YML",
            "pkg/.rubocop.yaml",
            "pkg/.RUBOCOP/config.yml",
            "pkg/.config/RUBOCOP/config.yml",
            "pkg/.STANDARD.YML",
            "pkg/.standard/config.yml",
            "pkg/.STREERC",
            "pkg/.PROTOtOOLS",
            "pkg/.PROTO/tools/config.toml",
            "pkg/.proto",
            "pkg/.pnp.cjs",
            "lib/.PNP.loader.MJS",
            "ruby_lsp/foo/addon.rb",
            "foo/.BuNdLe/CONFIG",
            ".bundle/plugin/index",
            "pkg/.BUNDLE/plugin/gems/plugin.rb",
            "vendor/cache/library.gem",
            "pkg/VENDOR/CACHE/plugins/library.gem",
            "vendor/bundle/ruby/gems/library.rb",
            "pkg/VENDOR/BUNDLE/ruby/gems/library.rb",
            "sub/.RUBY-LSP/foo.rb",
            ".nvmrc",
            "pkg/.NODE-VERSION",
            "mise.toml",
            "pkg/.mise.toml",
            "mise.local.toml",
            "pkg/.MISE.LOCAL.TOML",
            "pkg/Mise.production.toml",
            ".mise.development.toml",
            "pkg/.config/mise.toml",
            "pkg/.CONFIG/MISE/conf.d/production.toml",
            "pkg/MISE/config.toml",
            "pkg/MISE/config.production.toml",
            "mise/sub/config.toml",
            "pkg/.RTX.toml",
            "pkg/.RTX.local.toml",
            "pkg/.rtx-cache/tools/file",
            "sub/.MISE/tasks/setup",
            "pkg/.mise-other/tasks/setup",
            "pkg/.config/mise-other/tasks/setup",
            "pkg/.config-other/mise/tasks/setup",
            "pkg/mise-other/config.toml",
            "pkg/mise/other.toml",
            "pkg/mise.production.json",
            "docs/mise-en-place.md",
            "pkg/.envrc",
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
                    "pkg/not-mise.production.toml".into(),
                    "docs/rubocop.md".into(),
                    "pkg/.proto-other/binary".into(),
                    "pkg/.bundle-other/plugin/index".into(),
                    "pkg/gemfiles-other/dependencies.rb".into(),
                    "pkg/vendor/cache-other/library.gem".into(),
                    "pkg/vendor/other/bundle/library.rb".into(),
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
            changed_symlinks: &[],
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
    fn raw_modes_and_paths_determine_trust() {
        use crate::hunk::parse_raw;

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
        let config = Config::parse("[trust]\nrepos = [\"github.com/o/r\"]").unwrap();
        let cases = [
            (
                ":100644 100644 a a R100\0Gemfile\0notes.txt\0",
                Some("Gemfile"),
            ),
            (
                concat!(
                    ":000000 120000 0 a A\0.bundle\0",
                    ":000000 100644 0 b A\0ci/settings/config\0",
                ),
                Some(".bundle (symlink)"),
            ),
            (
                concat!(
                    ":000000 120000 0 a A\0ruby_lsp/addon_dir\0",
                    ":000000 100644 0 b A\0tools/ruby/addon.rb\0",
                ),
                Some("ruby_lsp/addon_dir (symlink)"),
            ),
            (
                concat!(
                    ":000000 120000 0 a A\0.vscode\0",
                    ":000000 100644 0 b A\0tools/editor/pnpify/typescript/lib/tsserver.js\0",
                ),
                Some(".vscode (symlink)"),
            ),
            (
                ":120000 120000 a b M\0existing-link\0",
                Some("existing-link (symlink)"),
            ),
            (
                ":120000 000000 a 0 D\0removed-link\0",
                Some("removed-link (symlink)"),
            ),
            (
                ":100644 120000 a b T\0changed-type\0",
                Some("changed-type (symlink)"),
            ),
            (
                ":120000 100644 a b T\0replaced-link\0",
                Some("replaced-link (symlink)"),
            ),
            (":000000 100644 0 a A\0ci/settings/config\0", None),
        ];
        for (raw, reason) in cases {
            let files: Vec<_> = parse_raw(raw.as_bytes())
                .unwrap()
                .into_iter()
                .map(|raw| FileChange {
                    raw,
                    hunks: vec![],
                    binary: false,
                })
                .collect();
            let expected = reason.map_or(Trust::Trusted, |path| {
                Trust::Untrusted(Reason::DependencyDefinition(path.into()))
            });
            assert_eq!(
                with_pr_input(&pr, &info, &files, &config, decide),
                expected,
                "{raw:?}",
            );
        }
    }
}
