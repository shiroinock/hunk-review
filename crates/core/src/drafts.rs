//! Drafts for one PR. The caller holds the PR worktree lease while writing.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::comments::{CommentAnchor, Side};
use crate::config::Dirs;
use crate::i18n::{t, t_args};
use crate::pr::PrRef;

const VERSION: u32 = 1;
type Extra = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Draft {
    Comment {
        id: String,
        commit: String,
        #[serde(flatten, with = "flat_anchor")]
        anchor: CommentAnchor,
        body: String,
        created_at: String,
    },
    Reply {
        id: String,
        reply_to: u64,
        body: String,
        created_at: String,
    },
}

impl Draft {
    pub fn comment(commit: String, anchor: CommentAnchor, body: String) -> Result<Self> {
        let (id, created_at) = identity()?;
        Ok(Self::Comment {
            id,
            commit,
            anchor,
            body,
            created_at,
        })
    }

    pub fn reply(reply_to: u64, body: String) -> Result<Self> {
        let (id, created_at) = identity()?;
        Ok(Self::Reply {
            id,
            reply_to,
            body,
            created_at,
        })
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Comment { id, .. } | Self::Reply { id, .. } => id,
        }
    }

    fn body_mut(&mut self) -> &mut String {
        match self {
            Self::Comment { body, .. } | Self::Reply { body, .. } => body,
        }
    }
}

fn identity() -> Result<(String, String)> {
    let now = SystemTime::now();
    let nanos = now.duration_since(SystemTime::UNIX_EPOCH)?.as_nanos();
    // tempfile provides a random suffix without adding a dependency.
    let random = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(16)
        .tempfile()
        .context(t("drafts.make_id"))?;
    let suffix = random.path().file_name().unwrap().to_string_lossy();
    Ok((
        format!("d-{nanos:x}-{suffix}"),
        crate::marks::timestamp(now)?,
    ))
}

mod flat_anchor {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FlatAnchor {
        path: String,
        side: Side,
        line: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_side: Option<Side>,
        #[serde(skip_serializing_if = "Option::is_none")]
        start_line: Option<u32>,
    }

    pub(super) fn serialize<S: serde::Serializer>(
        anchor: &CommentAnchor,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let start = anchor
            .start
            .filter(|start| *start != (anchor.side, anchor.end));
        FlatAnchor {
            path: anchor.path.clone(),
            side: anchor.side,
            line: anchor.end,
            start_side: start.map(|(side, _)| side),
            start_line: start.map(|(_, line)| line),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<CommentAnchor, D::Error> {
        let flat = FlatAnchor::deserialize(deserializer)?;
        if flat.start_side.is_some() != flat.start_line.is_some() {
            return Err(serde::de::Error::custom(t("drafts.invalid_anchor")));
        }
        Ok(CommentAnchor {
            path: flat.path,
            side: flat.side,
            end: flat.line,
            start: flat.start_side.zip(flat.start_line),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    draft: Draft,
    #[serde(flatten)]
    extra: Extra,
}

impl Entry {
    fn keep_unknown_fields(&mut self) {
        // Deserializing a flattened, internally tagged enum leaves its keys in the
        // same map as the unknown fields. Drop its keys before writing the map back.
        for key in ["kind", "id", "body", "createdAt"] {
            self.extra.remove(key);
        }
        let fields: &[&str] = match self.draft {
            Draft::Comment { .. } => &["commit", "path", "side", "line", "startSide", "startLine"],
            Draft::Reply { .. } => &["replyTo"],
        };
        for field in fields {
            self.extra.remove(*field);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReviewSummary {
    body: String,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pull {
    #[serde(flatten)]
    pr: PrRef,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Document {
    version: u32,
    pr: Pull,
    drafts: Vec<Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<ReviewSummary>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug)]
pub struct Drafts {
    path: PathBuf,
    document: Document,
}

impl Drafts {
    pub(crate) fn root(dirs: &Dirs) -> PathBuf {
        dirs.state.join("drafts")
    }

    pub(crate) fn path(dirs: &Dirs, pr: &PrRef) -> PathBuf {
        Self::root(dirs)
            .join(&pr.host)
            .join(&pr.owner)
            .join(&pr.repo)
            .join(format!("pr-{}.json", pr.number))
    }

    pub fn load(dirs: &Dirs, pr: &PrRef) -> Result<Self> {
        let pr = pr.canonical()?;
        let path = Self::path(dirs, &pr);
        let read = || t_args("drafts.load", &[("path", &path.display())]);
        let mut document: Document = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(read)?,
            Err(error) if error.kind() == ErrorKind::NotFound => Document {
                version: VERSION,
                pr: Pull {
                    pr: pr.clone(),
                    extra: Extra::new(),
                },
                drafts: Vec::new(),
                review: None,
                extra: Extra::new(),
            },
            Err(error) => return Err(error).with_context(read),
        };
        ensure!(document.version == VERSION, t("drafts.version"));
        ensure!(document.pr.pr.canonical()? == pr, t("drafts.wrong_pr"));
        let mut ids = std::collections::HashSet::new();
        ensure!(
            document
                .drafts
                .iter()
                .all(|entry| ids.insert(entry.draft.id())),
            t("drafts.duplicate")
        );
        for entry in &mut document.drafts {
            entry.keep_unknown_fields();
        }
        Ok(Self { path, document })
    }

    pub fn pr(&self) -> &PrRef {
        &self.document.pr.pr
    }

    pub fn iter(&self) -> impl Iterator<Item = &Draft> {
        self.document.drafts.iter().map(|entry| &entry.draft)
    }

    pub fn add(&mut self, draft: Draft) -> Result<()> {
        ensure!(
            !self.iter().any(|existing| existing.id() == draft.id()),
            t("drafts.duplicate")
        );
        self.document.drafts.push(Entry {
            draft,
            extra: Extra::new(),
        });
        Ok(())
    }

    pub fn edit(&mut self, id: &str, body: impl Into<String>) -> bool {
        let Some(entry) = self
            .document
            .drafts
            .iter_mut()
            .find(|entry| entry.draft.id() == id)
        else {
            return false;
        };
        *entry.draft.body_mut() = body.into();
        true
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let count = self.count();
        self.document.drafts.retain(|entry| entry.draft.id() != id);
        self.count() != count
    }

    pub fn review_body(&self) -> Option<&str> {
        self.document
            .review
            .as_ref()
            .map(|review| review.body.as_str())
    }

    pub fn set_review_body(&mut self, body: impl Into<String>) {
        self.document
            .review
            .get_or_insert_with(|| ReviewSummary {
                body: String::new(),
                extra: Extra::new(),
            })
            .body = body.into();
    }

    pub fn clear_review(&mut self) {
        self.document.review = None;
    }

    pub fn count(&self) -> usize {
        self.document.drafts.len()
    }

    pub fn by_commit(&self) -> BTreeMap<&str, Vec<&Draft>> {
        let mut grouped = BTreeMap::<_, Vec<_>>::new();
        for draft in self.iter() {
            if let Draft::Comment { commit, .. } = draft {
                grouped.entry(commit.as_str()).or_default().push(draft);
            }
        }
        grouped
    }

    pub fn save(&self) -> Result<()> {
        let write = || -> Result<()> {
            let parent = self.path.parent().unwrap();
            fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer_pretty(&mut file, &self.document)?;
            file.write_all(b"\n")?;
            file.as_file().sync_all()?;
            file.persist(&self.path)?;
            Ok(())
        };
        write().with_context(|| t_args("drafts.save", &[("path", &self.path.display())]))
    }
}
