//! hunk-review's layer that does not touch gpui (docs/design.md「3. 全体の形」).
//!
//! - [`config`]: `$XDG_CONFIG_HOME/hunk-review/config.toml` and the XDG places.
//! - [`proc`]: how every child process (git, gh) is started: an argument array, a cleaned `PATH`,
//!   an absolute program, a fixed working directory, and nothing secret in the log.
//! - [`pr`]: which PR to open, and its facts from `gh pr view`.
//! - [`repo`]: the cache clone, the fetch, the worktree and the diff, all from local git.
//! - [`hunk`]: the `-U3` hunks, their keys, and the rows of the whole file around them.
//! - [`marks`]: the local review marks and their progress in the current diff.
//! - [`timeline`]: the PR commits and marked versions kept after a force-push.
//! - [`session`]: opening a PR from end to end, and loading one file.
//! - [`lsp`]: language servers for a PR worktree, trust, and definition targets.
pub mod catchup;
pub mod cleanup;
pub mod comments;
pub mod config;
pub mod drafts;
pub mod hunk;
pub mod i18n;
pub mod interdiff;
pub mod lsp;
pub mod marks;
pub mod pr;
pub mod proc;
pub mod repo;
pub mod send;
pub mod session;
pub mod space;
pub mod timeline;
