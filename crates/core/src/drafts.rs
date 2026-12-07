//! Drafts for one PR, with a writer lock independent of the PR worktree.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::comments::{Comment, CommentAnchor, ReviewEvent, Side, Threads};
use crate::config::Dirs;
use crate::i18n::{t, t_args};
use crate::pr::PrRef;
use crate::repo::{lock_file, lock_matches};

const VERSION: u32 = 1;
type CommentTime = chrono::DateTime<chrono::FixedOffset>;
type Extra = BTreeMap<String, Value>;

pub struct CommentBaseline {
    latest: Option<CommentTime>,
    existing_ids: Option<Vec<String>>,
    incomplete: bool,
}

impl CommentBaseline {
    pub fn from_threads(threads: &Threads) -> Self {
        let comments = || {
            threads
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .filter_map(|comment| Some((comment.timestamp()?, comment.id.as_str())))
        };
        let latest = comments().map(|(time, _)| time).max();
        let existing_ids = latest.map(|latest| {
            comments()
                .filter(|(time, _)| time.timestamp() == latest.timestamp())
                .map(|(_, id)| id)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect()
        });
        Self {
            latest,
            existing_ids,
            incomplete: !threads.complete,
        }
    }
}

#[derive(Debug)]
pub struct DraftsLocked;

impl std::fmt::Display for DraftsLocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(t("comments.drafts_locked"))
    }
}

impl std::error::Error for DraftsLocked {}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct PriorPostIds {
    pub reviews: Vec<u64>,
    pub replies: Vec<String>,
}

impl PriorPostIds {
    fn is_empty(&self) -> bool {
        self.reviews.is_empty() && self.replies.is_empty()
    }

    fn contains(&self, comment: &Comment) -> bool {
        self.replies.contains(&comment.id)
            || comment
                .review_database_id
                .is_some_and(|id| self.reviews.contains(&id))
    }
}

#[derive(Default)]
pub(crate) struct AcknowledgedPosts {
    pub ids: PriorPostIds,
    pub without_ids: Vec<Draft>,
}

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

    fn body(&self) -> &str {
        match self {
            Self::Comment { body, .. } | Self::Reply { body, .. } => body,
        }
    }

    fn same_destination_and_body(&self, other: &Self) -> bool {
        let same_destination = match (self, other) {
            (
                Self::Comment { commit, anchor, .. },
                Self::Comment {
                    commit: other,
                    anchor: other_anchor,
                    ..
                },
            ) => commit.eq_ignore_ascii_case(other) && anchor == other_anchor,
            (
                Self::Reply { reply_to, .. },
                Self::Reply {
                    reply_to: other, ..
                },
            ) => reply_to == other,
            _ => false,
        };
        same_destination && normalized_body(self.body()) == normalized_body(other.body())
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
    #[serde(
        default,
        deserialize_with = "read_confirmation_time",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedBaselineIncomplete",
        deserialize_with = "read_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    unconfirmed_baseline_incomplete: bool,
    #[serde(
        default,
        rename = "unconfirmedAfter",
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_after: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedAfterIds",
        deserialize_with = "read_optional_ids",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_after_ids: Option<Vec<String>>,
    #[serde(
        default,
        rename = "unconfirmedPriorPosts",
        deserialize_with = "read_prior_posts",
        skip_serializing_if = "is_zero"
    )]
    unconfirmed_prior_posts: usize,
    #[serde(
        default,
        rename = "unconfirmedPriorPostIds",
        deserialize_with = "read_prior_post_ids",
        skip_serializing_if = "PriorPostIds::is_empty"
    )]
    unconfirmed_prior_post_ids: PriorPostIds,
    #[serde(
        default,
        rename = "unconfirmedMatchedIds",
        deserialize_with = "read_linked_drafts",
        skip_serializing_if = "Vec::is_empty"
    )]
    unconfirmed_matched_ids: Vec<String>,
    #[serde(
        default,
        rename = "unconfirmedGroup",
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_group: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedMissedAt",
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_missed_at: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedSentBody",
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_sent_body: Option<String>,
    #[serde(flatten)]
    draft: Draft,
    #[serde(flatten)]
    extra: Extra,
}

impl Entry {
    fn keep_unknown_fields(&mut self) {
        // Deserializing a flattened, internally tagged enum leaves its keys in the
        // same map as the unknown fields. Drop its keys before writing the map back.
        for key in [
            "kind",
            "id",
            "body",
            "createdAt",
            "unconfirmed",
            "unconfirmedBaselineIncomplete",
            "unconfirmedAfter",
            "unconfirmedAfterIds",
            "unconfirmedPriorPosts",
            "unconfirmedPriorPostIds",
            "unconfirmedMatchedIds",
            "unconfirmedGroup",
            "unconfirmedMissedAt",
            "unconfirmedSentBody",
        ] {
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

    fn missed_confirmation(&self) -> Option<&str> {
        self.unconfirmed_missed_at
            .as_deref()
            .filter(|_| self.unconfirmed_sent_body.as_deref() == Some(self.draft.body()))
    }

    fn confirmation_time(&self) -> Option<&str> {
        self.unconfirmed
            .as_deref()
            .or_else(|| self.missed_confirmation())
    }

    fn matches_comment(
        &self,
        candidate: &ObservedComment<'_>,
        since: Option<CommentTime>,
        body: &str,
    ) -> bool {
        let comment = candidate.comment;
        !self.unconfirmed_prior_post_ids.contains(comment)
            && since.is_none_or(|since| match &self.unconfirmed_after_ids {
                Some(ids) => {
                    candidate.created >= since
                        && (candidate.created > since || !comment.id.is_empty())
                        && !ids.contains(&comment.id)
                }
                None => candidate.created > since,
            })
            && candidate.body == body
            && match &self.draft {
                Draft::Comment { anchor, commit, .. } => {
                    !comment.is_reply
                        && candidate.anchor == Some(anchor)
                        && comment
                            .original_commit
                            .as_deref()
                            .is_some_and(|oid| oid.eq_ignore_ascii_case(commit))
                }
                Draft::Reply { reply_to, .. } => comment.reply_to == Some(*reply_to),
            }
    }
}

struct ObservedComment<'a> {
    anchor: Option<&'a CommentAnchor>,
    comment: &'a Comment,
    created: CommentTime,
    body: String,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn read_prior_posts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<usize, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or_default())
}

fn read_prior_post_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<PriorPostIds, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or_default())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReviewSummary {
    body: String,
    #[serde(
        default,
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    event: Option<String>,
    #[serde(
        default,
        deserialize_with = "read_confirmation_time",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedBaselineIncomplete",
        deserialize_with = "read_bool",
        skip_serializing_if = "std::ops::Not::not"
    )]
    unconfirmed_baseline_incomplete: bool,
    #[serde(
        default,
        rename = "unconfirmedGroup",
        deserialize_with = "read_optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    unconfirmed_group: Option<String>,
    #[serde(
        default,
        rename = "unconfirmedDrafts",
        deserialize_with = "read_linked_drafts",
        skip_serializing_if = "Vec::is_empty"
    )]
    unconfirmed_drafts: Vec<String>,
    #[serde(
        default,
        rename = "unconfirmedDraftMisses",
        deserialize_with = "read_linked_drafts",
        skip_serializing_if = "Vec::is_empty"
    )]
    unconfirmed_draft_misses: Vec<String>,
    #[serde(
        default,
        rename = "unconfirmedDraftBodies",
        deserialize_with = "read_draft_bodies",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    unconfirmed_draft_bodies: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: Extra,
}

impl ReviewSummary {
    fn clear_confirmation(&mut self) {
        self.unconfirmed = None;
        self.unconfirmed_baseline_incomplete = false;
        self.unconfirmed_group = None;
        self.unconfirmed_drafts.clear();
        self.unconfirmed_draft_misses.clear();
        self.unconfirmed_draft_bodies.clear();
    }
}

fn read_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    Ok(Value::deserialize(deserializer)?
        .as_bool()
        .unwrap_or_default())
}

fn read_optional_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(Value::deserialize(deserializer)?
        .as_str()
        .map(str::to_owned))
}

fn read_linked_drafts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or_default())
}

fn read_draft_bodies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or_default())
}

fn read_optional_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

fn read_confirmation_time<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .map(|value| value.as_str().unwrap_or_default().to_owned()))
}

fn confirmation_group(timestamp: &str, ids: &[String]) -> Option<String> {
    ids.first().map(|id| format!("{timestamp}/{id}"))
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
    pr: PrRef,
    document: Document,
    lock: Option<Arc<DraftLock>>,
    may_claim: bool,
    snapshot: Option<Vec<u8>>,
    lock_error: Option<Arc<anyhow::Error>>,
}

#[derive(Debug)]
struct DraftLock(File);

impl Drop for DraftLock {
    fn drop(&mut self) {
        // A child of another thread may still hold its inherited descriptor before exec.
        let _ = self.0.unlock();
    }
}

enum LockAttempt {
    Busy,
    Held(Arc<DraftLock>),
}

fn try_draft_lock(path: &Path, wait: Duration) -> Result<LockAttempt> {
    fs::create_dir_all(path.parent().unwrap())?;
    let deadline = Instant::now() + wait;
    // Cleanup can replace the inode between opening and locking it.
    for _ in 0..3 {
        let open = match lock_file(path, true) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => lock_file(path, false),
            result => result,
        };
        match open {
            Ok(file) => {
                if let Some(attempt) = try_opened_draft_lock(file, path, deadline)? {
                    return Ok(attempt);
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(std::io::Error::other(t("drafts.lock_changed")).into())
}

fn try_opened_draft_lock(
    file: File,
    path: &Path,
    deadline: Instant,
) -> Result<Option<LockAttempt>> {
    loop {
        match file.try_lock() {
            Ok(()) => {
                let lock = DraftLock(file);
                return Ok(lock_matches(&lock.0, path)?.then(|| LockAttempt::Held(Arc::new(lock))));
            }
            Err(TryLockError::WouldBlock) => {
                if !lock_matches(&file, path)? {
                    return Ok(None);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(Some(LockAttempt::Busy));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn draft_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn draft_load_context(path: &Path) -> String {
    t_args("drafts.load", &[("path", &path.display())])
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
        let snapshot = draft_bytes(&path).with_context(|| draft_load_context(&path))?;
        let document =
            Self::read_document(&pr, &snapshot).with_context(|| draft_load_context(&path))?;
        Ok(Self {
            path,
            pr,
            document,
            lock: None,
            may_claim: true,
            snapshot,
            lock_error: None,
        })
    }

    fn read_document(pr: &PrRef, bytes: &Option<Vec<u8>>) -> Result<Document> {
        let mut document: Document = match bytes {
            Some(bytes) => serde_json::from_slice(bytes)?,
            None => Document {
                version: VERSION,
                pr: Pull {
                    pr: pr.clone(),
                    extra: Extra::new(),
                },
                drafts: Vec::new(),
                review: None,
                extra: Extra::new(),
            },
        };
        ensure!(document.version == VERSION, t("drafts.version"));
        ensure!(document.pr.pr.canonical()? == *pr, t("drafts.wrong_pr"));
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
        Ok(document)
    }

    pub fn writable(&self) -> bool {
        self.lock_error.is_none() && (self.may_claim || self.owns_lock())
    }

    pub fn owns_lock(&self) -> bool {
        self.lock.is_some()
    }

    fn writer_lock_matches(&self) -> std::io::Result<bool> {
        match &self.lock {
            Some(lock) => lock_matches(&lock.0, &self.path.with_extension("json.lock")),
            None => Ok(false),
        }
    }

    pub fn check_writer_lock(&mut self) {
        if self.owns_lock() {
            match self.writer_lock_matches() {
                Ok(true) => self.lock_error = None,
                Ok(false) => {
                    self.lock = None;
                    self.lock_error = Some(Arc::new(anyhow::anyhow!(t("drafts.lock_changed"))));
                }
                Err(error) => {
                    self.record_lock_error(anyhow::Error::new(error).context(self.lock_context()));
                }
            }
        }
    }

    /// Try to acquire the writer lock, waiting briefly for temporary contention.
    /// Returns whether the document was reloaded.
    pub fn begin_write(&mut self) -> Result<bool> {
        self.acquire_writer(true, Duration::from_millis(100))
    }

    /// Try once without sleeping, for the UI thread.
    pub fn begin_write_now(&mut self) -> Result<bool> {
        self.acquire_writer(true, Duration::ZERO)
    }

    pub fn lock_error(&self) -> Option<&anyhow::Error> {
        self.lock_error.as_deref()
    }

    fn lock_context(&self) -> String {
        let path = self.path.with_extension("json.lock");
        t_args("drafts.lock", &[("path", &path.display())])
    }

    fn record_lock_error(&mut self, error: anyhow::Error) -> anyhow::Error {
        let message = format!("{error:#}");
        self.lock_error = Some(Arc::new(error));
        anyhow::anyhow!(message)
    }

    fn acquire_writer(&mut self, refresh: bool, wait: Duration) -> Result<bool> {
        match self.writer_lock_matches() {
            Ok(true) => {
                self.lock_error = None;
                return Ok(false);
            }
            Ok(false) => {}
            Err(error) => {
                return Err(
                    self.record_lock_error(anyhow::Error::new(error).context(self.lock_context()))
                );
            }
        }
        let replaced = self.lock.take().is_some();
        self.may_claim = false;
        self.lock_error = None;
        let path = self.path.with_extension("json.lock");
        let result = (|| -> Result<bool> {
            let LockAttempt::Held(lock) =
                try_draft_lock(&path, wait).with_context(|| self.lock_context())?
            else {
                if replaced {
                    return Err(
                        anyhow::anyhow!(t("drafts.lock_changed")).context(self.lock_context())
                    );
                }
                return Ok(false);
            };
            let bytes = draft_bytes(&self.path).with_context(|| draft_load_context(&self.path))?;
            let changed = bytes != self.snapshot;
            if changed {
                ensure!(refresh, t("drafts.changed"));
                self.document = Self::read_document(&self.pr, &bytes)
                    .with_context(|| draft_load_context(&self.path))?;
            }
            self.lock = Some(lock);
            self.snapshot = bytes;
            Ok(changed)
        })();
        result.map_err(|error| self.record_lock_error(error))
    }

    pub(crate) fn ensure_writable(&mut self) -> Result<()> {
        self.acquire_writer(false, Duration::ZERO)?;
        ensure!(self.owns_lock(), DraftsLocked);
        Ok(())
    }

    pub fn pr(&self) -> &PrRef {
        &self.pr
    }

    /// Carry a failed write's lock status back without replacing the open draft contents.
    pub fn update_writer_from(&mut self, attempt: &Self) {
        self.lock.clone_from(&attempt.lock);
        self.lock_error.clone_from(&attempt.lock_error);
        self.may_claim = attempt.may_claim;
    }

    pub fn same_snapshot(&self, other: &Self) -> bool {
        self.snapshot == other.snapshot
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
            unconfirmed: None,
            unconfirmed_baseline_incomplete: false,
            unconfirmed_after: None,
            unconfirmed_after_ids: None,
            unconfirmed_prior_posts: 0,
            unconfirmed_prior_post_ids: PriorPostIds::default(),
            unconfirmed_matched_ids: Vec::new(),
            unconfirmed_group: None,
            unconfirmed_missed_at: None,
            unconfirmed_sent_body: None,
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
        let body = body.into();
        if entry.draft.body() != body {
            *entry.draft.body_mut() = body;
            entry.unconfirmed_missed_at = None;
            if let Some(review) = &mut self.document.review {
                review
                    .unconfirmed_draft_misses
                    .retain(|missed| missed != id);
            }
        }
        true
    }

    pub fn remove(&mut self, id: &str) -> bool {
        self.take(id).is_some()
    }

    pub(crate) fn take(&mut self, id: &str) -> Option<Draft> {
        let index = self
            .document
            .drafts
            .iter()
            .position(|entry| entry.draft.id() == id)?;
        Some(self.document.drafts.remove(index).draft)
    }

    pub fn review_body(&self) -> Option<&str> {
        self.document
            .review
            .as_ref()
            .map(|review| review.body.as_str())
    }

    pub fn review_event(&self) -> Option<ReviewEvent> {
        match self.document.review.as_ref()?.event.as_deref()? {
            "COMMENT" => Some(ReviewEvent::Comment),
            "APPROVE" => Some(ReviewEvent::Approve),
            "REQUEST_CHANGES" => Some(ReviewEvent::RequestChanges),
            _ => None,
        }
    }

    pub fn set_review_body(&mut self, body: impl Into<String>) {
        let review = self.document.review.get_or_insert_with(|| ReviewSummary {
            body: String::new(),
            event: None,
            unconfirmed: None,
            unconfirmed_baseline_incomplete: false,
            unconfirmed_group: None,
            unconfirmed_drafts: Vec::new(),
            unconfirmed_draft_misses: Vec::new(),
            unconfirmed_draft_bodies: BTreeMap::new(),
            extra: Extra::new(),
        });
        review.body = body.into();
        review.clear_confirmation();
    }

    pub fn set_review(&mut self, body: impl Into<String>, event: ReviewEvent) {
        self.set_review_body(body);
        self.document.review.as_mut().unwrap().event = Some(
            match event {
                ReviewEvent::Comment => "COMMENT",
                ReviewEvent::Approve => "APPROVE",
                ReviewEvent::RequestChanges => "REQUEST_CHANGES",
            }
            .into(),
        );
    }

    pub fn unconfirmed(&self, id: &str) -> Option<&str> {
        self.document
            .drafts
            .iter()
            .find(|entry| entry.draft.id() == id)?
            .unconfirmed
            .as_deref()
    }

    pub fn has_unconfirmed(&self) -> bool {
        self.review_is_unconfirmed() || self.has_unconfirmed_drafts()
    }

    pub fn has_unconfirmed_drafts(&self) -> bool {
        self.document
            .drafts
            .iter()
            .any(|entry| entry.unconfirmed.is_some())
    }

    /// Identify returned comments assignable to drafts still awaiting confirmation.
    pub fn unconfirmed_comment_ids<'a>(&self, threads: &'a Threads) -> HashSet<&'a str> {
        if !self.has_unconfirmed_drafts() {
            return HashSet::new();
        }
        let entries = &self.document.drafts;
        let matches = confirmation_matches(entries, threads);
        matches
            .comments
            .iter()
            .zip(&matches.assignments)
            .filter_map(|(observed, assignment)| {
                let (index, _, _) = &matches.candidates[(*assignment)?];
                let id = observed.comment.id.as_str();
                (entries[*index].unconfirmed.is_some() && !id.is_empty()).then_some(id)
            })
            .collect()
    }

    pub fn has_incomplete_confirmation(&self) -> bool {
        self.document
            .drafts
            .iter()
            .any(|entry| entry.unconfirmed.is_some() && entry.unconfirmed_baseline_incomplete)
    }

    pub fn has_confirmation_to_revisit(&self) -> bool {
        self.has_incomplete_confirmation()
            || self
                .document
                .drafts
                .iter()
                .any(|entry| entry.missed_confirmation().is_some())
    }

    pub fn review_is_unconfirmed(&self) -> bool {
        self.document
            .review
            .as_ref()
            .is_some_and(|review| review.unconfirmed.is_some())
    }

    pub(crate) fn iter_with_unconfirmed(&self) -> impl Iterator<Item = (&Draft, bool)> {
        self.document
            .drafts
            .iter()
            .map(|entry| (&entry.draft, entry.unconfirmed.is_some()))
    }

    pub fn needs_confirmation_read(&self, read_started: SystemTime) -> bool {
        self.next_confirmation_deadline(read_started).is_some()
    }

    pub fn next_confirmation_deadline(&self, after: SystemTime) -> Option<SystemTime> {
        self.confirmation_deadlines(self.document.review.as_ref())
            .filter(|deadline| *deadline > after)
            .min()
    }

    pub fn has_overdue_confirmation(&self, now: SystemTime) -> bool {
        let grouped_review = self.document.review.as_ref().filter(|review| {
            self.document.drafts.iter().any(|entry| {
                let id = entry.draft.id();
                (entry.unconfirmed.is_some()
                    && review.unconfirmed_drafts.iter().any(|linked| linked == id))
                    || review
                        .unconfirmed_draft_misses
                        .iter()
                        .any(|missed| missed == id)
            })
        });
        self.confirmation_deadlines(grouped_review)
            .any(|deadline| deadline <= now)
    }

    fn confirmation_deadlines<'a>(
        &'a self,
        review: Option<&'a ReviewSummary>,
    ) -> impl Iterator<Item = SystemTime> + 'a {
        self.document
            .drafts
            .iter()
            .map(|entry| entry.unconfirmed.as_deref())
            .chain(
                review
                    .into_iter()
                    .map(|review| review.unconfirmed.as_deref()),
            )
            .filter_map(|time| {
                let started = chrono::DateTime::parse_from_rfc3339(time?).ok()?;
                let deadline = started.checked_add_signed(chrono::TimeDelta::minutes(2))?;
                Some(SystemTime::from(deadline.to_utc()))
            })
    }

    pub fn mark_unconfirmed(&mut self, ids: &[String], started: SystemTime) -> Result<()> {
        self.mark_send_unconfirmed(ids, started, None, false, &AcknowledgedPosts::default())
    }

    pub(crate) fn mark_send_unconfirmed(
        &mut self,
        ids: &[String],
        started: SystemTime,
        comment_baseline: Option<&CommentBaseline>,
        grouped: bool,
        acknowledged: &AcknowledgedPosts,
    ) -> Result<()> {
        let timestamp = crate::marks::timestamp(started)?;
        let group = if grouped {
            confirmation_group(&timestamp, ids)
        } else {
            None
        };
        for entry in &mut self.document.drafts {
            if ids.iter().any(|id| id == entry.draft.id()) {
                entry.unconfirmed = Some(timestamp.clone());
                entry.unconfirmed_baseline_incomplete =
                    comment_baseline.is_some_and(|baseline| baseline.incomplete);
                entry.unconfirmed_after = comment_baseline
                    .and_then(|baseline| baseline.latest.map(|time| time.to_rfc3339()));
                entry.unconfirmed_after_ids =
                    comment_baseline.and_then(|baseline| baseline.existing_ids.clone());
                entry.unconfirmed_prior_posts = acknowledged
                    .without_ids
                    .iter()
                    .filter(|draft| entry.draft.same_destination_and_body(draft))
                    .count();
                entry.unconfirmed_prior_post_ids = acknowledged.ids.clone();
                entry.unconfirmed_matched_ids.clear();
                entry.unconfirmed_group = group.clone();
                entry.unconfirmed_missed_at = None;
                entry.unconfirmed_sent_body = grouped.then(|| entry.draft.body().to_owned());
            }
        }
        Ok(())
    }

    pub(crate) fn mark_review_unconfirmed(
        &mut self,
        ids: &[String],
        started: SystemTime,
        comment_baseline: Option<&CommentBaseline>,
    ) -> Result<()> {
        if let Some(review) = &mut self.document.review
            && review.unconfirmed.is_none()
        {
            let timestamp = crate::marks::timestamp(started)?;
            review.unconfirmed_group = confirmation_group(&timestamp, ids);
            review.unconfirmed = Some(timestamp);
            review.unconfirmed_baseline_incomplete =
                comment_baseline.is_some_and(|baseline| baseline.incomplete);
            review.unconfirmed_drafts = ids.to_vec();
            review.unconfirmed_draft_bodies = self
                .document
                .drafts
                .iter()
                .map(|entry| &entry.draft)
                .filter(|draft| ids.iter().any(|id| id == draft.id()))
                .map(|draft| (draft.id().to_owned(), draft.body().to_owned()))
                .collect();
        }
        Ok(())
    }

    /// Match distinct returned comments using the time this read began.
    pub fn reconcile_at(&mut self, threads: &Threads, now: SystemTime) -> bool {
        if !threads.complete
            || threads.pending_review
            || !(self.has_unconfirmed() || self.has_confirmation_to_revisit())
        {
            return false;
        }
        let now = chrono::DateTime::<chrono::Utc>::from(now);
        let truncated: Vec<_> = threads
            .threads
            .iter()
            .filter(|thread| thread.truncated)
            .collect();
        let mut changed = false;
        let mut review_sent = false;
        let mut sent_groups = std::collections::HashSet::new();
        let mut review_grace_elapsed = false;
        let mut review_group = None;
        let mut linked = &[][..];
        if let Some(review) = &mut self.document.review
            && let Some(time) = &review.unconfirmed
        {
            match chrono::DateTime::parse_from_rfc3339(time) {
                Ok(started) => {
                    review_grace_elapsed = !review.unconfirmed_baseline_incomplete
                        && now.signed_duration_since(started.to_utc())
                            >= chrono::TimeDelta::minutes(2);
                    // Older files stored the group on draft entries only.
                    review_group = review
                        .unconfirmed_group
                        .clone()
                        .or_else(|| confirmation_group(time, &review.unconfirmed_drafts));
                    linked = &review.unconfirmed_drafts;
                }
                Err(_) if !review.unconfirmed_baseline_incomplete => {
                    review.clear_confirmation();
                    changed = true;
                }
                Err(_) => {}
            }
        }
        let (matched, recorded_matches) = match_unconfirmed(&mut self.document.drafts, threads);
        changed |= recorded_matches;
        let mut review_draft_misses = Vec::new();
        self.document.drafts.retain_mut(|entry| {
            if matched.contains(entry.draft.id()) {
                if let Some(group) = &entry.unconfirmed_group {
                    review_sent |= review_group.as_ref() == Some(group);
                    sent_groups.insert(group.clone());
                }
                changed = true;
                return false;
            }
            let Some(time) = entry.unconfirmed.as_deref() else {
                return true;
            };
            let Ok(started) = chrono::DateTime::parse_from_rfc3339(time) else {
                if !entry.unconfirmed_baseline_incomplete {
                    entry.unconfirmed = None;
                    changed = true;
                }
                return true;
            };
            if !entry.unconfirmed_baseline_incomplete
                && now.signed_duration_since(started.to_utc()) >= chrono::TimeDelta::minutes(2)
                && !matches!(&entry.draft, Draft::Reply { reply_to, .. } if
                truncated.iter().any(|thread| thread.comments.iter().any(|comment| {
                    comment.database_id == Some(*reply_to)
                        || comment.reply_to == Some(*reply_to)
                })))
            {
                if review_group.as_ref().is_some_and(|group| {
                    linked.iter().any(|id| id == entry.draft.id())
                        && entry
                            .unconfirmed_group
                            .as_ref()
                            .is_none_or(|active| active == group)
                }) {
                    review_draft_misses.push(entry.draft.id().to_owned());
                }
                if entry.unconfirmed_group.is_some() && entry.unconfirmed_sent_body.is_some() {
                    entry.unconfirmed_missed_at = entry.unconfirmed.take();
                } else {
                    entry.unconfirmed = None;
                }
                changed = true;
            }
            true
        });
        self.document.drafts.retain_mut(|entry| {
            if entry
                .unconfirmed_group
                .as_ref()
                .is_some_and(|group| sent_groups.contains(group))
                && (entry.unconfirmed.is_some() || entry.missed_confirmation().is_some())
                && !(review_sent
                    && review_draft_misses
                        .iter()
                        .any(|missed| missed == entry.draft.id()))
            {
                return false;
            }
            if entry.confirmation_time().is_none() {
                changed |= std::mem::take(&mut entry.unconfirmed_baseline_incomplete);
                changed |= entry.unconfirmed_group.take().is_some();
                changed |= entry.unconfirmed_after.take().is_some();
                changed |= entry.unconfirmed_after_ids.take().is_some();
                changed |= std::mem::take(&mut entry.unconfirmed_prior_posts) != 0;
                changed |= !std::mem::take(&mut entry.unconfirmed_prior_post_ids).is_empty();
                changed |= !entry.unconfirmed_matched_ids.is_empty();
                entry.unconfirmed_matched_ids.clear();
                changed |= entry.unconfirmed_missed_at.take().is_some();
                changed |= entry.unconfirmed_sent_body.take().is_some();
            }
            true
        });
        if review_sent {
            if let Some(review) = &self.document.review {
                self.document.drafts.retain(|entry| {
                    let id = entry.draft.id();
                    let was_missed = review
                        .unconfirmed_draft_misses
                        .iter()
                        .chain(&review_draft_misses)
                        .any(|missed| missed == id);
                    !(was_missed
                        && review
                            .unconfirmed_draft_bodies
                            .get(id)
                            .is_some_and(|sent| sent == entry.draft.body()))
                });
            }
            self.clear_review();
        } else if let Some(group) = review_group
            && let Some(review) = &mut self.document.review
        {
            let before = review.unconfirmed_drafts.len();
            review.unconfirmed_drafts.retain(|id| {
                self.document.drafts.iter().any(|entry| {
                    entry.draft.id() == id
                        && entry.unconfirmed.is_some()
                        && entry
                            .unconfirmed_group
                            .as_ref()
                            .is_none_or(|active| active == &group)
                })
            });
            let previous_misses = review.unconfirmed_draft_misses.len();
            review.unconfirmed_draft_misses.retain(|id| {
                self.document
                    .drafts
                    .iter()
                    .any(|entry| entry.draft.id() == id)
            });
            changed |= review.unconfirmed_draft_misses.len() != previous_misses
                || !review_draft_misses.is_empty();
            review.unconfirmed_draft_misses.extend(review_draft_misses);
            if review_grace_elapsed
                && !review.unconfirmed_draft_misses.is_empty()
                && review.unconfirmed_drafts.is_empty()
            {
                review.clear_confirmation();
                changed = true;
            } else if review.unconfirmed_drafts.len() != before {
                review.unconfirmed_group = Some(group);
                changed = true;
            }
        }
        changed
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

    pub fn save(&mut self) -> Result<()> {
        self.ensure_writable()?;
        let mut write = || -> Result<()> {
            let parent = self.path.parent().unwrap();
            fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            let mut bytes = serde_json::to_vec_pretty(&self.document)?;
            bytes.push(b'\n');
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(&self.path)?;
            self.snapshot = Some(bytes);
            Ok(())
        };
        let result =
            write().with_context(|| t_args("drafts.save", &[("path", &self.path.display())]));
        self.check_writer_lock();
        result
    }
}

struct ConfirmationMatches<'a> {
    comments: Vec<ObservedComment<'a>>,
    candidates: Vec<(usize, CommentTime, Vec<usize>)>,
    assignments: Vec<Option<usize>>,
}

fn confirmation_matches<'a>(entries: &[Entry], threads: &'a Threads) -> ConfirmationMatches<'a> {
    let mut comments: Vec<_> = threads
        .threads
        .iter()
        .flat_map(|thread| {
            thread.comments.iter().filter_map(move |comment| {
                if comment.pending
                    || !comment
                        .author
                        .as_deref()
                        .is_some_and(|author| author.eq_ignore_ascii_case(&threads.viewer))
                {
                    return None;
                }
                Some(ObservedComment {
                    anchor: thread.anchor.as_ref(),
                    comment,
                    created: comment.timestamp()?,
                    body: normalized_body(&comment.body),
                })
            })
        })
        .collect();
    comments.sort_by_key(|candidate| {
        (
            candidate.created,
            candidate.comment.database_id,
            &candidate.comment.id,
        )
    });
    let mut observed_ids = HashSet::new();
    comments.retain(|candidate| {
        candidate.comment.id.is_empty() || observed_ids.insert(candidate.comment.id.as_str())
    });
    let consumed: HashSet<_> = entries
        .iter()
        .filter(|entry| entry.confirmation_time().is_some())
        .flat_map(|entry| entry.unconfirmed_matched_ids.iter().map(String::as_str))
        .collect();
    let mut reserved = HashSet::new();
    let mut candidates = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(started) = entry
            .confirmation_time()
            .and_then(|time| CommentTime::parse_from_rfc3339(time).ok())
        else {
            continue;
        };
        let since = entry
            .unconfirmed_after
            .as_deref()
            .and_then(|time| CommentTime::parse_from_rfc3339(time).ok());
        let body = normalized_body(entry.draft.body());
        let eligible: Vec<_> = comments
            .iter()
            .enumerate()
            .filter(|(_, comment)| entry.matches_comment(comment, since, &body))
            .map(|(index, _)| index)
            .collect();
        // Reserve posts acknowledged earlier in the same Send before assigning any uncertain draft.
        reserved.extend(eligible.iter().copied().take(entry.unconfirmed_prior_posts));
        candidates.push((index, started, eligible));
    }
    for (_, _, eligible) in &mut candidates {
        eligible.retain(|index| {
            !reserved.contains(index) && !consumed.contains(comments[*index].comment.id.as_str())
        });
    }
    // Narrower matches go first, then older sends. Draft storage order does not determine ownership.
    candidates.sort_by_key(|(index, started, eligible)| {
        (eligible.len(), *started, entries[*index].draft.id())
    });
    let mut assignments = vec![None; comments.len()];
    for draft in 0..candidates.len() {
        assign_comment(draft, &candidates, &mut assignments, &mut HashSet::new());
    }
    ConfirmationMatches {
        comments,
        candidates,
        assignments,
    }
}

fn match_unconfirmed(entries: &mut [Entry], threads: &Threads) -> (HashSet<String>, bool) {
    let ConfirmationMatches {
        comments,
        candidates,
        assignments,
    } = confirmation_matches(entries, threads);
    let matched: HashSet<_> = assignments
        .iter()
        .flatten()
        .map(|draft| entries[candidates[*draft].0].draft.id().to_owned())
        .collect();
    let mut changed = false;
    for (index, _, eligible) in candidates {
        let entry = &mut entries[index];
        if !matched.contains(entry.draft.id()) {
            for id in eligible
                .into_iter()
                .filter(|index| assignments[*index].is_some())
                .map(|index| &comments[index].comment.id)
                .filter(|id| !id.is_empty())
            {
                entry.unconfirmed_matched_ids.push(id.to_owned());
                changed = true;
            }
        }
    }
    (matched, changed)
}

fn assign_comment(
    draft: usize,
    candidates: &[(usize, CommentTime, Vec<usize>)],
    assignments: &mut [Option<usize>],
    visited: &mut HashSet<usize>,
) -> bool {
    for &comment in &candidates[draft].2 {
        if visited.insert(comment)
            && assignments[comment]
                .is_none_or(|other| assign_comment(other, candidates, assignments, visited))
        {
            assignments[comment] = Some(draft);
            return true;
        }
    }
    false
}

fn normalized_body(body: &str) -> String {
    body.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comments::{Comment, Thread};
    use std::time::Duration;

    #[test]
    fn the_comment_baseline_keeps_nonempty_ids_in_the_latest_second() {
        let mut threads = Threads {
            viewer: "viewer".into(),
            author: None,
            complete: true,
            missing_threads: false,
            unread_thread_comments: Default::default(),
            pending_review: false,
            threads: vec![Thread {
                comments: vec![
                    Comment {
                        id: "older".into(),
                        created_at: "2026-12-04T08:00:00Z".into(),
                        ..Comment::default()
                    },
                    Comment {
                        id: "boundary".into(),
                        created_at: "2026-12-04T08:00:01Z".into(),
                        ..Comment::default()
                    },
                    Comment {
                        created_at: "2026-12-04T08:00:01Z".into(),
                        ..Comment::default()
                    },
                ],
                ..Thread::default()
            }],
        };
        let baseline = CommentBaseline::from_threads(&threads);
        assert_eq!(
            baseline.existing_ids.as_deref(),
            Some(&["boundary".into()][..])
        );
        threads.threads[0].comments.remove(1);
        let baseline = CommentBaseline::from_threads(&threads);
        assert_eq!(baseline.existing_ids.as_deref(), Some(&[][..]));
    }

    #[test]
    fn only_a_match_in_the_original_group_confirms_a_waiting_summary() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            config: temp.path().join("config"),
            cache: temp.path().join("cache"),
            state: temp.path().join("state"),
        };
        let pr = PrRef {
            host: "example.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            number: 1,
        };
        let mut drafts = Drafts::load(&dirs, &pr).unwrap();
        let ids: Vec<_> = (1..=3)
            .map(|root| {
                let draft = Draft::reply(root, format!("reply {root}")).unwrap();
                let id = draft.id().to_owned();
                drafts.add(draft).unwrap();
                id
            })
            .collect();
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let retry = started + Duration::from_secs(120);
        drafts.set_review("summary", ReviewEvent::Approve);
        drafts
            .mark_send_unconfirmed(&ids, started, None, true, &AcknowledgedPosts::default())
            .unwrap();
        drafts.mark_review_unconfirmed(&ids, started, None).unwrap();
        let mut threads = Threads {
            viewer: "viewer".into(),
            author: None,
            complete: true,
            missing_threads: false,
            unread_thread_comments: Default::default(),
            pending_review: false,
            threads: vec![Thread {
                truncated: true,
                comments: [2, 3]
                    .map(|root| Comment {
                        database_id: Some(root),
                        ..Comment::default()
                    })
                    .into(),
                ..Thread::default()
            }],
        };
        let posted = |root, at| Comment {
            author: Some("viewer".into()),
            reply_to: Some(root),
            body: format!("reply {root}"),
            created_at: crate::marks::timestamp(at).unwrap(),
            ..Comment::default()
        };
        // A saved link from an older version can still point at a retried draft.
        let mut stale_link = drafts.clone();
        stale_link
            .mark_send_unconfirmed(&ids[..1], retry, None, true, &AcknowledgedPosts::default())
            .unwrap();
        threads.threads[0].comments.push(posted(1, retry));
        assert!(stale_link.reconcile_at(&threads, retry));
        assert!(stale_link.review_is_unconfirmed());
        assert_eq!(stale_link.count(), 2);
        threads.threads[0].comments.pop();

        assert!(drafts.reconcile_at(&threads, retry));
        assert!(drafts.unconfirmed(&ids[0]).is_none());
        assert_eq!(
            drafts.document.review.as_ref().unwrap().unconfirmed_drafts,
            ids[1..]
        );
        drafts.save().unwrap();
        drop(drafts);
        let mut drafts = Drafts::load(&dirs, &pr).unwrap();
        let mut missed = drafts.clone();
        assert!(missed.remove(&ids[1]) && missed.remove(&ids[2]));
        let mut all_deleted = missed.clone();
        assert!(all_deleted.remove(&ids[0]));
        assert!(all_deleted.reconcile_at(&threads, retry));
        assert!(all_deleted.review_is_unconfirmed());
        assert!(missed.reconcile_at(&threads, retry));
        assert!(!missed.review_is_unconfirmed());
        assert_eq!(missed.review_event(), Some(ReviewEvent::Approve));
        let mut original_only = drafts.clone();
        assert!(original_only.edit(&ids[0], "reply 1"));
        let unrelated = Draft::reply(9, "Unrelated".into()).unwrap();
        let unrelated_id = unrelated.id().to_owned();
        original_only.add(unrelated).unwrap();
        let mut edited = drafts.clone();
        assert!(edited.edit(&ids[0], "Edited after the grace period"));
        assert!(
            !edited
                .document
                .review
                .as_ref()
                .unwrap()
                .unconfirmed_draft_misses
                .contains(&ids[0])
        );
        let mut external_edit = drafts.clone();
        *external_edit.document.drafts[0].draft.body_mut() = "Edited on disk".into();
        let mut legacy = drafts.clone();
        legacy
            .document
            .review
            .as_mut()
            .unwrap()
            .unconfirmed_draft_bodies
            .clear();
        legacy.document.drafts[0].unconfirmed_missed_at = None;
        legacy.document.drafts[0].unconfirmed_sent_body = None;
        threads.threads[0].comments.push(posted(2, started));
        assert!(original_only.reconcile_at(&threads, retry));
        assert!(original_only.review_body().is_none());
        assert_eq!(original_only.iter().next().unwrap().id(), unrelated_id);
        assert_eq!(original_only.count(), 1);
        for (mut document, body) in [
            (edited, "Edited after the grace period"),
            (external_edit, "Edited on disk"),
            (legacy, "reply 1"),
        ] {
            assert!(document.reconcile_at(&threads, retry));
            assert!(document.review_body().is_none());
            assert_eq!(document.count(), 1);
            let draft = document.iter().next().unwrap();
            assert_eq!(draft.id(), ids[0]);
            assert_eq!(draft.body(), body);
        }
        threads.threads[0].comments.pop();
        drafts
            .mark_send_unconfirmed(&ids[..1], retry, None, true, &AcknowledgedPosts::default())
            .unwrap();
        threads.threads[0].comments.push(posted(1, retry));
        assert!(drafts.reconcile_at(&threads, retry));
        assert!(drafts.review_is_unconfirmed());
        assert_eq!(drafts.review_body(), Some("summary"));
        assert_eq!(drafts.review_event(), Some(ReviewEvent::Approve));
        assert_eq!(drafts.count(), 2);
    }

    #[test]
    fn a_busy_lock_on_a_replaced_inode_requires_reopening() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("draft.lock");
        let file = lock_file(&path, true).unwrap();
        file.try_lock().unwrap();
        let _writer = DraftLock(file);
        let open = lock_file(&path, false).unwrap();
        assert!(matches!(
            try_opened_draft_lock(open, &path, Instant::now()).unwrap(),
            Some(LockAttempt::Busy)
        ));
        let stale = lock_file(&path, false).unwrap();
        fs::remove_file(&path).unwrap();
        drop(lock_file(&path, true).unwrap());
        assert!(
            try_opened_draft_lock(stale, &path, Instant::now())
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            try_draft_lock(&path, Duration::ZERO).unwrap(),
            LockAttempt::Held(_)
        ));
    }

    #[test]
    fn a_lock_released_during_the_retry_window_can_be_claimed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("draft.lock");
        let holder = lock_file(&path, true).unwrap();
        holder.try_lock().unwrap();
        assert!(matches!(
            try_draft_lock(&path, Duration::ZERO).unwrap(),
            LockAttempt::Busy
        ));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(DraftLock(holder));
        });
        // The window is wide so a loaded builder (nix build runs the tests in parallel) still
        // releases inside it; the claim returns as soon as the lock is free.
        let claim = try_draft_lock(&path, Duration::from_secs(5));
        release.join().unwrap();
        assert!(matches!(claim.unwrap(), LockAttempt::Held(_)));
    }

    #[test]
    fn last_writer_releases_the_lock_even_with_an_inherited_descriptor() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let file = lock_file(temp.path(), false).unwrap();
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        let writer = DraftLock(file);
        let next = lock_file(temp.path(), false).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        drop(writer);
        next.try_lock().unwrap();
        drop(inherited);
    }
}
