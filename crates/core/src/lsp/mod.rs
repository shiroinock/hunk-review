//! Language servers for one PR worktree (docs/design.md「8. LSP」).
//!
//! Trust is decided from the cumulative diff before starting any server. The manager owns
//! the server processes and open documents; definition targets stay in LSP's UTF-16 units.

pub mod client;
pub mod deps;
mod hover;
pub mod manager;
pub mod target;
pub mod trust;
pub mod trust_store;

pub use lsp_types::{FileChangeType, FileEvent};

pub use client::{Client, utf8_to_utf16, utf16_to_utf8};
pub use hover::{HoverInfo, HoverPosition};
pub use manager::{Language, LspManager, Status};
pub use target::{Target, file_uri};
pub use trust::{Reason, Transition, Trust, TrustInput, decide, retrust, with_pr_input};
