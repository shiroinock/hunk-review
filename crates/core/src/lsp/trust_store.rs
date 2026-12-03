//! 画面で許したリポジトリを XDG の状態ディレクトリに控える。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::config::{Config, Dirs};
use crate::i18n::{t, t_args};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Store,
    Config,
}

pub struct TrustStore(PathBuf);

impl TrustStore {
    pub fn new(dirs: &Dirs) -> Self {
        Self(dirs.state.join("trusted-repos"))
    }

    pub fn load(&self) -> (BTreeSet<String>, Option<String>) {
        match self.read() {
            Ok(repos) => (repos, None),
            Err(error) => (
                BTreeSet::new(),
                Some(t_args(
                    "lsp_trust_store.load",
                    &[
                        ("path", &self.0.display()),
                        ("error", &format_args!("{error:#}")),
                    ],
                )),
            ),
        }
    }

    fn read(&self) -> Result<BTreeSet<String>> {
        let text = match fs::read_to_string(&self.0) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(error) => return Err(error.into()),
        };
        text.lines()
            .enumerate()
            .map(|(i, line)| (i, line.trim()))
            .filter(|(_, line)| !line.is_empty())
            .map(|(i, line)| {
                normalize(line)
                    .with_context(|| t_args("lsp_trust_store.line", &[("line", &(i + 1))]))
            })
            .collect()
    }

    pub fn add(&self, repo: &str) -> Result<()> {
        self.edit(repo, true)
    }

    pub fn remove(&self, repo: &str) -> Result<()> {
        self.edit(repo, false)
    }

    fn edit(&self, repo: &str, add: bool) -> Result<()> {
        let repo = normalize(repo)?;
        let dir = self.0.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.0.with_extension("lock"))?;
        lock.lock()?;
        let mut repos = self
            .read()
            .with_context(|| t_args("lsp_trust_store.read", &[("path", &self.0.display())]))?;
        if add {
            repos.insert(repo);
        } else {
            repos.remove(&repo);
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        for repo in repos {
            writeln!(tmp, "{repo}")?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&self.0)?;
        Ok(())
    }
}

fn normalize(repo: &str) -> Result<String> {
    let repo = repo.to_ascii_lowercase();
    let parts: Vec<_> = repo.split('/').collect();
    ensure!(
        parts.len() == 3
            && parts[0] == "github.com"
            && parts[1..]
                .iter()
                .all(|part| !matches!(*part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
        t("lsp_trust_store.invalid_repo"),
    );
    Ok(repo)
}

pub fn trusted_repos(config: &Config, store: &BTreeSet<String>) -> BTreeMap<String, Source> {
    let mut repos: BTreeMap<_, _> = store
        .iter()
        .map(|repo| (repo.to_ascii_lowercase(), Source::Store))
        .collect();
    repos.extend(
        config
            .trust
            .repos
            .iter()
            .map(|repo| (repo.to_ascii_lowercase(), Source::Config)),
    );
    repos
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_edits_store_with_blank_lines_and_padding() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore(dir.path().join("trusted-repos"));
        fs::write(
            &store.0,
            "\n \t\n GitHub.COM/O/r  \t\n\tgithub.com/o/other\n\n",
        )
        .unwrap();
        assert_eq!(
            store.load(),
            (
                BTreeSet::from(["github.com/o/r".into(), "github.com/o/other".into()]),
                None
            )
        );
        store.remove("github.com/o/r").unwrap();
        assert_eq!(
            fs::read_to_string(&store.0).unwrap(),
            "github.com/o/other\n"
        );
    }

    #[test]
    fn edits_are_private_normalized_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore(dir.path().join("trusted-repos"));
        assert_eq!(store.load(), (BTreeSet::new(), None));
        store.add("GitHub.com/Owner/Repo").unwrap();
        store.add("github.com/owner/repo").unwrap();
        store.add("github.com/o/other").unwrap();
        assert_eq!(
            fs::read_to_string(&store.0).unwrap(),
            "github.com/o/other\ngithub.com/owner/repo\n"
        );
        assert_eq!(
            fs::metadata(&store.0).unwrap().permissions().mode() & 0o777,
            0o600
        );
        store.remove("github.com/OWNER/repo").unwrap();
        assert_eq!(
            store.load().0,
            BTreeSet::from(["github.com/o/other".into()])
        );
    }

    #[test]
    fn rejects_the_whole_store_on_read_error_or_invalid_line() {
        crate::i18n::set_test_locale("ja");
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore(dir.path().join("trusted-repos"));
        fs::write(&store.0, "github.com/o/valid\nwrong\n").unwrap();
        let (repos, warning) = store.load();
        assert!(repos.is_empty());
        assert!(
            warning
                .unwrap()
                .contains(crate::i18n::test_messages::TRUST_LINE_TWO)
        );
        fs::write(&store.0, [0xff]).unwrap();
        let (repos, warning) = store.load();
        assert!(repos.is_empty() && warning.is_some());
        fs::remove_file(&store.0).unwrap();
        fs::create_dir(&store.0).unwrap();
        let (repos, warning) = store.load();
        assert!(repos.is_empty() && warning.is_some());
    }

    #[test]
    fn edit_preserves_the_store_on_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore(dir.path().join("trusted-repos"));
        for contents in [b"github.com/o/r\nwrong\n".as_slice(), b"\xff"] {
            fs::write(&store.0, contents).unwrap();
            assert!(store.add("github.com/o/new").is_err());
            assert!(store.remove("github.com/o/r").is_err());
            assert_eq!(fs::read(&store.0).unwrap().as_slice(), contents);
        }
        fs::remove_file(&store.0).unwrap();
        fs::create_dir(&store.0).unwrap();
        assert!(store.add("github.com/o/new").is_err());
        assert!(store.0.is_dir());
    }

    #[test]
    fn merges_sources_with_config_taking_precedence() {
        let config =
            Config::parse("[trust]\nrepos = ['GitHub.COM/O/r', 'github.com/o/c']").unwrap();
        let store = BTreeSet::from(["github.com/O/r".into(), "github.com/o/s".into()]);
        assert_eq!(
            trusted_repos(&config, &store),
            BTreeMap::from([
                ("github.com/o/r".into(), Source::Config),
                ("github.com/o/c".into(), Source::Config),
                ("github.com/o/s".into(), Source::Store),
            ])
        );
    }
}
