//! The settings file and the XDG places (docs/design.md「6. データ」「7. gh の呼び出し」).
//!
//! Nothing is written next to the program (the Nix store is read-only), and macOS uses the XDG
//! places too, not `~/Library`.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::i18n::{t, t_args};

/// Where hunk-review keeps its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    /// `$XDG_CONFIG_HOME/hunk-review` (`config.toml`).
    pub config: PathBuf,
    /// `$XDG_CACHE_HOME/hunk-review` (the clones and worktrees).
    pub cache: PathBuf,
    /// `$XDG_STATE_HOME/hunk-review` (the log and review marks).
    pub state: PathBuf,
}

impl Dirs {
    /// From `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME` and `HOME`. A relative XDG value
    /// is ignored, as the XDG spec says.
    pub fn from_env() -> Result<Self> {
        Self::from_vars(|name| std::env::var_os(name).map(PathBuf::from))
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<PathBuf>) -> Result<Self> {
        let home = var("HOME").filter(|h| h.is_absolute());
        let place = |name: &str, fallback: &str| -> Result<PathBuf> {
            match var(name).filter(|p| p.is_absolute()) {
                Some(p) => Ok(p.join("hunk-review")),
                None => match &home {
                    Some(h) => Ok(h.join(fallback).join("hunk-review")),
                    None => bail!(t_args("config.no_home_or_xdg", &[("name", &name)])),
                },
            }
        };
        Ok(Self {
            config: place("XDG_CONFIG_HOME", ".config")?,
            cache: place("XDG_CACHE_HOME", ".cache")?,
            state: place("XDG_STATE_HOME", ".local/state")?,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    /// The bare clones, one per repository.
    pub fn repos(&self) -> PathBuf {
        self.cache.join("repos")
    }

    /// The worktrees, one per PR.
    pub fn worktrees(&self) -> PathBuf {
        self.cache.join("worktrees")
    }

    /// An empty directory the child processes run in, so nothing in the user's working
    /// directory (a `.git`, a `.tool-versions`) is read by them.
    pub fn empty(&self) -> PathBuf {
        self.cache.join("empty")
    }

    pub fn log(&self) -> PathBuf {
        self.state.join("log")
    }

    pub fn npm(&self) -> PathBuf {
        self.cache.join("npm")
    }
}

/// `[ui] theme`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the OS appearance, and switch while open.
    #[default]
    System,
    Paper,
    Ink,
}

/// `[git] fetch_auth`: whether `git fetch` goes through the gh wrapper and gh's credential.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchAuth {
    /// Through gh only for a private repository (asked with `gh repo view`).
    #[default]
    Auto,
    /// Always through gh.
    Gh,
    /// Never: anonymous HTTPS.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Ui {
    pub theme: Theme,
    pub locale: String,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            locale: "auto".into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Gh {
    /// Put in front of `gh …` (and of `git fetch` through gh), such as
    /// `["ghtkn", "exec", "-e", "GH_TOKEN:<app>", "--"]`. Empty: gh is started on its own.
    pub wrapper: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Git {
    pub fetch_auth: FetchAuth,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Trust {
    pub repos: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Ruby {
    pub command: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TypeScript {
    pub command: Vec<String>,
    pub tsserver: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Lsp {
    pub ruby: Ruby,
    pub typescript: TypeScript,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Cleanup {
    pub unused_days: u64,
    pub closed: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            unused_days: 30,
            closed: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Comments {
    pub refresh_minutes: i64,
}

impl Default for Comments {
    fn default() -> Self {
        Self { refresh_minutes: 3 }
    }
}

/// `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ui: Ui,
    pub gh: Gh,
    pub git: Git,
    pub trust: Trust,
    pub lsp: Lsp,
    pub clones: BTreeMap<String, PathBuf>,
    pub cleanup: Cleanup,
    pub comments: Comments,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_with_home(text, std::env::var_os("HOME").as_deref().map(Path::new))
    }

    fn parse_with_home(text: &str, home: Option<&Path>) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        if !(0..=1440).contains(&config.comments.refresh_minutes) {
            bail!(t("config.comments_refresh_minutes"));
        }
        for (key, path) in std::mem::take(&mut config.clones) {
            let parts: Vec<_> = key.split('/').collect();
            let [host, owner, repo] = parts.as_slice() else {
                bail!(t_args("config.clone_key", &[("key", &key)]));
            };
            let pr = crate::pr::PrRef::checked(host, owner, repo, "1")
                .with_context(|| t_args("config.clone_key", &[("key", &key)]))?;
            let text = path.to_string_lossy();
            let expanded = ["~", "$HOME"].iter().find_map(|prefix| {
                let rest = text.strip_prefix(prefix)?;
                if rest.is_empty() {
                    Some(rest)
                } else {
                    rest.strip_prefix('/')
                }
            });
            let path = match expanded {
                Some(rest) => {
                    let home =
                        home.with_context(|| t_args("config.clone_home", &[("key", &key)]))?;
                    home.join(rest.trim_start_matches('/'))
                }
                None => path,
            };
            if !path.is_absolute() {
                bail!(t_args("config.clone_relative", &[("key", &key)]));
            }
            if config.clones.insert(pr.repo_arg(), path).is_some() {
                bail!(t_args("config.clone_duplicate", &[("key", &key)]));
            }
        }
        Ok(config)
    }

    /// The `[ui] locale` of `path`, read leniently so that diagnostics about an unreadable
    /// config can still be localized. Anything unreadable is `auto`.
    pub fn locale_hint(path: &Path) -> String {
        let Ok(text) = std::fs::read_to_string(path) else {
            return "auto".into();
        };
        let parsed = text
            .parse::<toml::Table>()
            .ok()
            .and_then(|table| table.get("ui")?.get("locale")?.as_str().map(str::to_owned));
        // A syntax error is the commonest config mistake: fall back to scanning the `[ui]` lines.
        parsed
            .or_else(|| {
                let mut in_ui = false;
                text.lines().find_map(|line| {
                    let line = line.trim();
                    if line.starts_with('[') {
                        in_ui = line == "[ui]";
                        return None;
                    }
                    let value = line
                        .strip_prefix("locale")?
                        .trim_start()
                        .strip_prefix('=')?;
                    let value = value.split('#').next()?.trim();
                    (in_ui && value.len() >= 2).then(|| {
                        value
                            .strip_prefix('"')?
                            .strip_suffix('"')
                            .map(str::to_owned)
                    })?
                })
            })
            .unwrap_or_else(|| "auto".into())
    }

    /// Reads `path`; a missing file is the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .with_context(|| t_args("config.read", &[("path", &path.display())])),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| t_args("config.read", &[("path", &path.display())])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_hint_reads_the_locale_even_when_the_rest_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(Config::locale_hint(&path), "auto");
        std::fs::write(&path, "[ui]\nlocale = \"ja\"\n").unwrap();
        assert_eq!(Config::locale_hint(&path), "ja");
        // Valid TOML with a wrong value elsewhere still gives the locale.
        std::fs::write(&path, "[ui]\nlocale = \"ja\"\ntheme = \"dark\"\n").unwrap();
        assert_eq!(Config::locale_hint(&path), "ja");
        std::fs::write(&path, "not toml [").unwrap();
        assert_eq!(Config::locale_hint(&path), "auto");
        // A syntax error elsewhere keeps the locale.
        std::fs::write(
            &path,
            "[ui]\nlocale = \"ja\" # comment\n[gh]\nbroken = = 1\n",
        )
        .unwrap();
        assert_eq!(Config::locale_hint(&path), "ja");
        std::fs::write(&path, "[gh]\nlocale = \"ja\"\nbroken = = 1\n").unwrap();
        assert_eq!(Config::locale_hint(&path), "auto");
    }

    #[test]
    fn xdg_places_and_their_fallbacks() {
        let dirs = Dirs::from_vars(|name| match name {
            "HOME" => Some("/home/u".into()),
            "XDG_CACHE_HOME" => Some("/var/c".into()),
            "XDG_STATE_HOME" => Some("relative/is/ignored".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(dirs.config, PathBuf::from("/home/u/.config/hunk-review"));
        assert_eq!(dirs.cache, PathBuf::from("/var/c/hunk-review"));
        assert_eq!(
            dirs.state,
            PathBuf::from("/home/u/.local/state/hunk-review")
        );
        assert!(Dirs::from_vars(|_| None).is_err());
    }

    #[test]
    fn reads_the_settings() {
        let config = Config::parse(
            r#"
            [ui]
            theme = "ink"
            locale = "ja"
            [gh]
            wrapper = ["ghtkn", "exec", "-e", "GH_TOKEN:app", "--"]
            [git]
            fetch_auth = "gh"
            [trust]
            repos = ["github.com/o/r"]
            "#,
        )
        .unwrap();
        assert_eq!(config.ui.theme, Theme::Ink);
        assert_eq!(config.ui.locale, "ja");
        assert_eq!(config.gh.wrapper[0], "ghtkn");
        assert_eq!(config.git.fetch_auth, FetchAuth::Gh);
        assert_eq!(config.trust.repos, ["github.com/o/r"]);
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert_eq!(
            Config::parse("[ui]\ntheme = \"paper\"").unwrap().ui.locale,
            "auto"
        );
        assert!(Config::parse("[ui]\nlocale = 1").is_err());
        assert!(Config::parse("[ui]\ntheme = \"dark\"").is_err());
    }

    #[test]
    fn reads_language_servers() {
        let config = Config::parse(
            r#"
            [lsp.ruby]
            command = ["solargraph", "stdio"]
            [lsp.typescript]
            command = ["/bin/typescript-language-server", "--stdio"]
            tsserver = "/opt/typescript/lib/tsserver.js"
            "#,
        )
        .unwrap();
        assert_eq!(config.lsp.ruby.command, ["solargraph", "stdio"]);
        assert_eq!(
            config.lsp.typescript.command,
            ["/bin/typescript-language-server", "--stdio"]
        );
        assert_eq!(
            config.lsp.typescript.tsserver.as_deref(),
            Some("/opt/typescript/lib/tsserver.js")
        );
        assert!(Config::parse("[lsp.typescript]\ncommand = \"ts-ls\"").is_err());
    }

    #[test]
    fn stage4_reads_clone_and_cleanup_settings() {
        let config = Config::parse_with_home(
            r#"
            [clones]
            "GitHub.COM/O/R" = "~/git/r"
            "github.com/o/second" = "$HOME/git/second"
            "github.com/o/third" = "/git/$HOME/third"
            [cleanup]
            unused_days = 0
            closed = false
            "#,
            Some(Path::new("/home/u")),
        )
        .unwrap();
        assert_eq!(config.clones["github.com/o/r"], Path::new("/home/u/git/r"));
        assert_eq!(
            config.clones["github.com/o/second"],
            Path::new("/home/u/git/second")
        );
        assert_eq!(
            config.clones["github.com/o/third"],
            Path::new("/git/$HOME/third")
        );
        assert_eq!(config.cleanup.unused_days, 0);
        assert!(!config.cleanup.closed);
        assert_eq!(
            Config::parse("").unwrap().cleanup,
            Cleanup {
                unused_days: 30,
                closed: true
            }
        );
        let error = Config::parse("[clones]\n\"GitHub.com/o/r\" = \"git/r\"").unwrap_err();
        assert!(error.to_string().contains("GitHub.com/o/r"));
    }
}
