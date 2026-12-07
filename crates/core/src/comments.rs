//! GitHub review threads and their locations in local PR versions.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hunk::{Block, FileChange, LineKind, Mode, Text, parse_hunk_header};
use crate::i18n::{t, t_args};
use crate::interdiff::{Review, map_range, map_range_with_deletions, overlaps};
use crate::pr::{Gh, PrRef, is_oid};
use crate::proc::{Command, OutputError, Runner, command_failure, redact};
use crate::repo::{Git, Repo};
use crate::session::{FileView, load_file};
use crate::space::Commit;
use crate::timeline::{CommitState, Timeline, TimelineEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentAnchor {
    pub path: String,
    pub start: Option<(Side, u32)>,
    pub side: Side,
    pub end: u32,
}

impl CommentAnchor {
    /// Lines on the end side of the diff, as a zero-based half-open range.
    /// A mixed-side start belongs to a different file version.
    pub fn range(&self) -> Range<u32> {
        let end = self.end;
        let start = self
            .start
            .filter(|(side, line)| *side == self.side && *line > 0)
            .map_or(end, |(_, line)| line.min(end));
        start.saturating_sub(1)..end
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub database_id: Option<u64>,
    pub review_database_id: Option<u64>,
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
    pub original_commit: Option<String>,
    pub diff_hunk: String,
    pub reply_to: Option<u64>,
    pub can_edit: bool,
    pub can_delete: bool,
    pub edited: bool,
    pub is_reply: bool,
    pub minimized: bool,
    pub minimized_reason: Option<String>,
    pub pending: bool,
}

impl Comment {
    pub fn timestamp(&self) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        chrono::DateTime::parse_from_rfc3339(&self.created_at).ok()
    }
}

pub fn sort_comments(comments: &mut [Comment], prefer_root: bool) {
    let root = prefer_root
        .then(|| comments.iter().position(|comment| !comment.is_reply))
        .flatten();
    if let Some(root) = root {
        comments[..=root].rotate_right(1);
    }
    comments[usize::from(root.is_some())..].sort_by_cached_key(Comment::timestamp);
    if root.is_none()
        && let Some(substitute) = comments.iter().position(|comment| !comment.pending)
    {
        comments[..=substitute].rotate_right(1);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rootless {
    #[default]
    Rooted,
    Rootless,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Thread {
    pub id: String,
    pub path: String,
    pub anchor: Option<CommentAnchor>,
    pub commit: Option<String>,
    pub resolved: bool,
    pub can_resolve: bool,
    pub can_unresolve: bool,
    pub can_reply: bool,
    pub outdated: bool,
    pub truncated: bool,
    /// Null comment nodes in the returned page.
    pub unread_comments: usize,
    pub rootless: Rootless,
    /// Root or oldest submitted substitute first, then remaining comments in timestamp order.
    pub comments: Vec<Comment>,
}

impl Thread {
    /// The root if visible, or the first display comment as a substitute.
    pub fn root(&self) -> Option<&Comment> {
        if self.rootless == Rootless::Unknown
            && let Some(root) = self.comments.iter().find(|comment| !comment.is_reply)
        {
            return Some(root);
        }
        self.comments.first()
    }

    pub fn root_pending(&self) -> bool {
        self.root().is_some_and(|comment| comment.pending)
    }

    pub fn can_toggle_resolution(&self) -> bool {
        if self.root_pending() {
            return false;
        }
        if self.resolved {
            self.can_unresolve
        } else {
            self.can_resolve
        }
    }

    fn anchor_path(&self) -> &[u8] {
        self.anchor
            .as_ref()
            .map_or(&self.path, |anchor| &anchor.path)
            .as_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Threads {
    pub viewer: String,
    pub author: Option<String>,
    pub pending_review: bool,
    pub complete: bool,
    /// Some thread nodes were null, so their IDs could not be read.
    pub missing_threads: bool,
    /// Known thread IDs omitted because their comment connection or all its nodes were unreadable.
    pub unread_thread_comments: HashSet<String>,
    pub threads: Vec<Thread>,
}

impl Threads {
    pub fn comments_may_be_missing(&self, thread: &str) -> bool {
        match self.threads.iter().find(|candidate| candidate.id == thread) {
            Some(candidate) => candidate.truncated || candidate.rootless == Rootless::Unknown,
            None => self.missing_threads || self.unread_thread_comments.contains(thread),
        }
    }

    /// Counts of resolved and unresolved submitted threads, in that order.
    pub fn resolution_counts(&self) -> (usize, usize) {
        self.threads
            .iter()
            .filter(|thread| !thread.root_pending())
            .fold((0, 0), |(resolved, unresolved), thread| {
                (
                    resolved + usize::from(thread.resolved),
                    unresolved + usize::from(!thread.resolved),
                )
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preflight {
    pub head: String,
    pub pending_review: bool,
}

/// Validators and page count from earlier REST checks, kept by the caller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Etags {
    pub head: Option<String>,
    /// Number of previously nonempty pages. `None` bootstraps through the first short page,
    /// up to the REST page limit. Keep the count when clearing comment validators.
    pub known_comment_pages: Option<usize>,
    /// Validators by one-based page number, including the probe page when available.
    pub comment_pages: BTreeMap<usize, String>,
}

#[derive(Debug)]
pub struct Changed {
    pub head: Result<HeadCheck>,
    pub comments: Result<CommentsCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadCheck {
    NotModified,
    Updated { oid: String, etag: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentsCheck {
    /// Requested pages and any later known pages inferred empty from a short response.
    /// The caller owns validator adoption.
    pub pages: Vec<CommentPageCheck>,
    /// Whether this poll calls for a GraphQL read.
    pub needs_threads: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentPageCheck {
    pub number: usize,
    pub etag: Option<String>,
    /// For a 304 this is inferred from the previous known page count.
    pub has_comments: bool,
    pub not_modified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareStatus {
    Descendant,
    NotDescendant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewComment {
    pub path: String,
    pub side: Side,
    pub line: u32,
    pub start: Option<(Side, u32)>,
    pub body: String,
}

impl NewComment {
    pub fn from_anchor(anchor: &CommentAnchor, body: impl Into<String>) -> Self {
        Self {
            path: anchor.path.clone(),
            side: anchor.side,
            line: anchor.end,
            start: anchor
                .start
                .filter(|start| *start != (anchor.side, anchor.end)),
            body: body.into(),
        }
    }
}

#[derive(Debug)]
pub enum SendError {
    Rejected { status: u16, message: String },
    Unknown { message: String },
    Other(anyhow::Error),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected { message, .. } | Self::Unknown { message } => f.write_str(message),
            Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for SendError {}

pub trait ReviewSink {
    fn threads(&self, pr: &PrRef) -> Result<Threads> {
        let mut threads = self.threads_with_pending(pr)?;
        threads.threads.retain_mut(|thread| {
            if thread.root_pending() {
                return false;
            }
            thread.comments.retain(|comment| !comment.pending);
            !thread.comments.is_empty()
        });
        Ok(threads)
    }
    fn threads_with_pending(&self, pr: &PrRef) -> Result<Threads>;
    /// Refresh callers handle warnings and retry limits at the window level.
    fn threads_for_refresh(&self, pr: &PrRef) -> Result<Threads> {
        self.threads_with_pending(pr)
    }
    fn changed(&self, pr: &PrRef, etags: &Etags) -> Changed;
    /// Report head before reading the comment pages so a slow page cannot delay it.
    fn changed_with_head(
        &self,
        pr: &PrRef,
        etags: &Etags,
        report_head: &mut dyn FnMut(Result<HeadCheck>),
    ) -> Result<CommentsCheck> {
        let changed = self.changed(pr, etags);
        report_head(changed.head);
        changed.comments
    }
    fn head(&self, pr: &PrRef, etag: Option<&str>) -> Result<HeadCheck>;
    fn preflight(&self, pr: &PrRef) -> Result<Preflight>;
    fn submit(
        &self,
        pr: &PrRef,
        commit: &str,
        event: ReviewEvent,
        body: &str,
        comments: &[NewComment],
    ) -> Result<Option<u64>, SendError>;
    fn reply(&self, pr: &PrRef, reply_to: u64, body: &str) -> Result<Option<String>, SendError>;
    fn edit(&self, pr: &PrRef, comment: u64, body: &str) -> Result<(), SendError>;
    fn delete(&self, pr: &PrRef, comment: u64) -> Result<(), SendError>;
    fn comment(&self, pr: &PrRef, comment: u64) -> Result<Option<String>>;
    fn compare(&self, pr: &PrRef, base: &str, head: &str) -> Result<CompareStatus>;
    fn resolve(&self, pr: &PrRef, thread_id: &str, resolved: bool) -> Result<bool>;
}

pub struct GhSink<'a> {
    pub runner: &'a Runner,
    pub gh: &'a Gh,
}

const PR_FIELDS: &str = "author { login } reviews(states: PENDING, first: 1) { totalCount }";

const QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      PR_FIELDS
      reviewThreads(first: 50, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id path diffSide startDiffSide originalLine originalStartLine isResolved isOutdated subjectType
          viewerCanResolve viewerCanUnresolve viewerCanReply
          comments(first: 100) {
            pageInfo { hasNextPage }
            nodes {
              id fullDatabaseId state author { login } body createdAt originalCommit { oid }
              diffHunk replyTo { fullDatabaseId } pullRequestReview { fullDatabaseId }
              viewerCanUpdate viewerCanDelete lastEditedAt isMinimized minimizedReason
            }
          }
        }
      }
    }
  }
}
"#;

const PREFLIGHT: &str = r#"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefOid
      reviews(states: PENDING, first: 1) { totalCount }
    }
  }
}
"#;

const RESOLVE: &str = r#"
mutation($threadId: ID!) {
  resolveReviewThread(input: {threadId: $threadId}) { thread { isResolved } }
}
"#;

const UNRESOLVE: &str = r#"
mutation($threadId: ID!) {
  unresolveReviewThread(input: {threadId: $threadId}) { thread { isResolved } }
}
"#;

impl GhSink<'_> {
    fn review_threads(&self, pr: &PrRef, report_warnings: bool) -> Result<Threads> {
        let pr = pr.canonical()?;
        let command = self.graphql(&pr, &QUERY.replace("PR_FIELDS", PR_FIELDS));
        let mut warned = report_warnings.then(HashSet::new);
        let Page {
            mut threads,
            mut next,
            ..
        } = self.page(&command, &mut warned)?;
        let command = self.graphql(&pr, &QUERY.replace("PR_FIELDS", ""));
        let mut seen = HashSet::new();
        while let Some(cursor) = next {
            ensure!(seen.insert(cursor.clone()), t("comments.invalid_cursor"));
            let page = self.page(
                &command.clone().arg("-f").arg(format!("cursor={cursor}")),
                &mut warned,
            )?;
            threads.pending_review |= page.threads.pending_review;
            threads.complete &= page.threads.complete;
            threads.missing_threads |= page.threads.missing_threads;
            threads
                .unread_thread_comments
                .extend(page.threads.unread_thread_comments);
            threads.threads.extend(page.threads.threads);
            next = page.next;
        }
        Ok(threads)
    }
}

impl ReviewSink for GhSink<'_> {
    fn threads_with_pending(&self, pr: &PrRef) -> Result<Threads> {
        self.review_threads(pr, true)
    }

    fn threads_for_refresh(&self, pr: &PrRef) -> Result<Threads> {
        self.review_threads(pr, false)
    }

    fn changed(&self, pr: &PrRef, etags: &Etags) -> Changed {
        Changed {
            head: self.head(pr, etags.head.as_deref()),
            comments: pr
                .canonical()
                .and_then(|pr| self.check_comment_pages(&pr, etags)),
        }
    }

    fn changed_with_head(
        &self,
        pr: &PrRef,
        etags: &Etags,
        report_head: &mut dyn FnMut(Result<HeadCheck>),
    ) -> Result<CommentsCheck> {
        report_head(self.head(pr, etags.head.as_deref()));
        self.check_comment_pages(&pr.canonical()?, etags)
    }

    fn head(&self, pr: &PrRef, etag: Option<&str>) -> Result<HeadCheck> {
        let pr = pr.canonical()?;
        let endpoint = format!("repos/{}/{}/pulls/{}", pr.owner, pr.repo, pr.number);
        match self.get(&pr, &endpoint, etag, false)? {
            ConditionalGet::Missing => unreachable!("missing responses are disabled"),
            ConditionalGet::NotModified => Ok(HeadCheck::NotModified),
            ConditionalGet::Updated { body, etag } => {
                let oid = body["head"]["sha"]
                    .as_str()
                    .filter(|oid| is_oid(oid))
                    .context(t("comments.invalid_rest_reply"))?;
                Ok(HeadCheck::Updated {
                    oid: oid.to_ascii_lowercase(),
                    etag,
                })
            }
        }
    }

    fn preflight(&self, pr: &PrRef) -> Result<Preflight> {
        let pr = pr.canonical()?;
        let output = self
            .runner
            .run_output_timeout(&self.graphql(&pr, PREFLIGHT), GH_TIMEOUT)
            .map_err(OutputError::into_inner)?;
        let response = checked_json("gh api graphql", output)?;
        ensure!(
            response["errors"].as_array().is_none_or(Vec::is_empty),
            redact(&response["errors"].to_string())
        );
        let pull = &response["data"]["repository"]["pullRequest"];
        let head = pull["headRefOid"]
            .as_str()
            .filter(|head| is_oid(head))
            .context(t("comments.invalid_reply"))?;
        let pending = pull["reviews"]["totalCount"]
            .as_u64()
            .context(t("comments.invalid_reply"))?;
        Ok(Preflight {
            head: head.to_ascii_lowercase(),
            pending_review: pending > 0,
        })
    }

    fn submit(
        &self,
        pr: &PrRef,
        commit: &str,
        event: ReviewEvent,
        body: &str,
        comments: &[NewComment],
    ) -> Result<Option<u64>, SendError> {
        let comments: Vec<_> = comments
            .iter()
            .map(|comment| {
                let mut value = serde_json::json!({
                    "path": comment.path,
                    "side": comment.side,
                    "line": comment.line,
                    "body": comment.body,
                });
                if let Some((side, line)) = comment
                    .start
                    .filter(|start| *start != (comment.side, comment.line))
                {
                    value["start_side"] = serde_json::json!(side);
                    value["start_line"] = serde_json::json!(line);
                }
                value
            })
            .collect();
        let response = self.post(
            pr,
            "reviews",
            serde_json::json!({
                "commit_id": commit, "event": event, "body": body, "comments": comments,
            }),
        )?;
        Ok(serde_json::from_slice::<Value>(&response)
            .ok()
            .and_then(|value| value.get("id")?.as_u64()))
    }

    fn reply(&self, pr: &PrRef, reply_to: u64, body: &str) -> Result<Option<String>, SendError> {
        let response = self.post(
            pr,
            &format!("comments/{reply_to}/replies"),
            serde_json::json!({"body": body}),
        )?;
        Ok(serde_json::from_slice::<Value>(&response)
            .ok()
            .and_then(|value| {
                value
                    .get("node_id")?
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            }))
    }

    fn edit(&self, pr: &PrRef, comment: u64, body: &str) -> Result<(), SendError> {
        self.mutate(
            pr,
            "PATCH",
            &format!("comments/{comment}"),
            Some(serde_json::json!({"body": body})),
        )
        .map(|_| ())
    }

    fn delete(&self, pr: &PrRef, comment: u64) -> Result<(), SendError> {
        self.mutate(pr, "DELETE", &format!("comments/{comment}"), None)
            .map(|_| ())
    }

    fn comment(&self, pr: &PrRef, comment: u64) -> Result<Option<String>> {
        let pr = pr.canonical()?;
        let endpoint = format!("repos/{}/{}/pulls/comments/{comment}", pr.owner, pr.repo);
        match self.get(&pr, &endpoint, None, true)? {
            ConditionalGet::Missing => Ok(None),
            ConditionalGet::Updated { body, .. } => body["body"]
                .as_str()
                .map(|body| Some(body.to_owned()))
                .context(t("comments.invalid_rest_reply")),
            ConditionalGet::NotModified => unreachable!("no conditional validator was sent"),
        }
    }

    fn compare(&self, pr: &PrRef, base: &str, head: &str) -> Result<CompareStatus> {
        let pr = pr.canonical()?;
        ensure!(is_oid(base) && is_oid(head), t("comments.invalid_commit"));
        let command = self.api(&pr, "gh api compare").arg(format!(
            "repos/{}/{}/compare/{base}...{head}",
            pr.owner, pr.repo
        ));
        let output = self
            .runner
            .run_output_timeout(&command, GH_TIMEOUT)
            .map_err(OutputError::into_inner)?;
        match checked_json(&command.label, output)?["status"].as_str() {
            Some("ahead" | "identical") => Ok(CompareStatus::Descendant),
            Some("behind" | "diverged") => Ok(CompareStatus::NotDescendant),
            _ => anyhow::bail!(t("comments.invalid_reply")),
        }
    }

    fn resolve(&self, pr: &PrRef, thread_id: &str, resolved: bool) -> Result<bool> {
        let pr = pr.canonical()?;
        let (query, field) = if resolved {
            (RESOLVE, "resolveReviewThread")
        } else {
            (UNRESOLVE, "unresolveReviewThread")
        };
        let command = self.gh.command("gh api graphql").args([
            "api".into(),
            "--hostname".into(),
            pr.host,
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
            "-f".into(),
            format!("threadId={thread_id}"),
        ]);
        let output = self
            .runner
            .run_output_timeout(&command, GH_TIMEOUT)
            .map_err(OutputError::into_inner)?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&output.stdout);
        if let Ok(reply) = &parsed
            && let Some(error) = reply["errors"].as_array().and_then(|errors| errors.first())
        {
            let message = error["message"]
                .as_str()
                .unwrap_or(t("comments.invalid_reply"));
            anyhow::bail!("{}", redact(message));
        }
        if !output.status.success() {
            return Err(command_failure(
                &command.label,
                output.status,
                &output.stderr,
            ));
        }
        parsed.context(t("comments.invalid_reply"))?["data"][field]["thread"]["isResolved"]
            .as_bool()
            .context(t("comments.invalid_reply"))
    }
}

impl GhSink<'_> {
    fn api(&self, pr: &PrRef, label: &str) -> Command {
        self.gh.command(label).args(["api", "--hostname", &pr.host])
    }

    fn graphql(&self, pr: &PrRef, query: &str) -> Command {
        self.api(pr, "gh api graphql").args([
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
            "-f".into(),
            format!("owner={}", pr.owner),
            "-f".into(),
            format!("name={}", pr.repo),
            "-F".into(),
            format!("number={}", pr.number),
        ])
    }

    fn post(
        &self,
        pr: &PrRef,
        endpoint: &str,
        input: serde_json::Value,
    ) -> Result<Vec<u8>, SendError> {
        self.mutate(
            pr,
            "POST",
            &format!("{}/{endpoint}", pr.number),
            Some(input),
        )
    }

    fn mutate(
        &self,
        pr: &PrRef,
        method: &str,
        endpoint: &str,
        input: Option<serde_json::Value>,
    ) -> Result<Vec<u8>, SendError> {
        let other = |error: anyhow::Error| {
            SendError::Other(anyhow::anyhow!("{}", redact(&format!("{error:#}"))))
        };
        let pr = pr.canonical().map_err(other)?;
        let mut command = self
            .api(&pr, &format!("gh api {method}"))
            .args(["-X", method])
            .arg(format!("repos/{}/{}/pulls/{endpoint}", pr.owner, pr.repo));
        if let Some(input) = input {
            command = command.args(["--input", "-"]);
            command.stdin = Some(serde_json::to_vec(&input).map_err(|error| other(error.into()))?);
        }
        let output = self
            .runner
            .run_output_timeout(&command, GH_TIMEOUT)
            .map_err(|error| match error {
                OutputError::BeforeStart(error) => other(error),
                OutputError::AfterStart(error) => SendError::Unknown {
                    message: redact(&format!("{error:#}")),
                },
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let message = command_failure(&command.label, output.status, &output.stderr).to_string();
        match http_status(&output.stderr) {
            Some(status @ 400..=499) => Err(SendError::Rejected { status, message }),
            _ => Err(SendError::Unknown { message }),
        }
    }

    fn check_comment_pages(&self, pr: &PrRef, etags: &Etags) -> Result<CommentsCheck> {
        let mut pages = Vec::new();
        let known = etags
            .known_comment_pages
            .map(|count| count.min(MAX_COMMENT_PAGES));
        let mut needs_threads = known.is_none() || etags.comment_pages.is_empty();
        for number in 1..=MAX_COMMENT_PAGES {
            let endpoint = format!(
                "repos/{}/{}/pulls/{}/comments?per_page={COMMENTS_PER_PAGE}&page={number}",
                pr.owner, pr.repo, pr.number
            );
            let cached = known.and_then(|_| etags.comment_pages.get(&number));
            let was_known = known.is_some_and(|count| number <= count);
            let (page, short) = match self.get(pr, &endpoint, cached.map(String::as_str), false)? {
                ConditionalGet::Missing => unreachable!("missing responses are disabled"),
                ConditionalGet::NotModified => (
                    CommentPageCheck {
                        number,
                        etag: cached.cloned(),
                        has_comments: was_known,
                        not_modified: true,
                    },
                    false,
                ),
                ConditionalGet::Updated { body, etag } => {
                    let len = body
                        .as_array()
                        .context(t("comments.invalid_rest_reply"))?
                        .len();
                    let has_comments = len > 0;
                    needs_threads |= was_known || has_comments;
                    (
                        CommentPageCheck {
                            number,
                            etag,
                            has_comments,
                            not_modified: false,
                        },
                        len < COMMENTS_PER_PAGE,
                    )
                }
            };
            pages.push(page);
            if short {
                pages.extend(
                    (number + 1..=known.unwrap_or(0)).map(|number| CommentPageCheck {
                        number,
                        etag: None,
                        has_comments: false,
                        not_modified: false,
                    }),
                );
                break;
            }
            if known.is_some() && !was_known {
                break;
            }
        }
        Ok(CommentsCheck {
            pages,
            needs_threads,
        })
    }

    fn get(
        &self,
        pr: &PrRef,
        endpoint: &str,
        etag: Option<&str>,
        allow_missing: bool,
    ) -> Result<ConditionalGet> {
        let mut command = self.api(pr, "gh api REST").arg("-i");
        if let Some(etag) = etag {
            command = command.arg("-H").arg(format!("If-None-Match: {etag}"));
        }
        command = command.arg(endpoint);
        let output = self
            .runner
            .run_output_timeout(&command, REST_TIMEOUT)
            .map_err(OutputError::into_inner)?;
        let status_line = output
            .stdout
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        let status = std::str::from_utf8(status_line)
            .unwrap_or_default()
            .strip_prefix("HTTP/")
            .and_then(|line| line.split_ascii_whitespace().nth(1));
        if status == Some("304") {
            ensure!(etag.is_some(), t("comments.unexpected_304"));
            return Ok(ConditionalGet::NotModified);
        }
        if status == Some("404") && allow_missing {
            return Ok(ConditionalGet::Missing);
        }
        if !output.status.success() {
            return Err(command_failure(
                &command.label,
                output.status,
                &output.stderr,
            ));
        }
        ensure!(status == Some("200"), t("comments.invalid_rest_reply"));

        let response =
            std::str::from_utf8(&output.stdout).context(t("comments.invalid_rest_reply"))?;
        let mut body_start = status_line.len() + 1;
        let mut etag = None;
        for line in response.split_inclusive('\n').skip(1) {
            body_start += line.len();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let body = serde_json::from_str(&response[body_start..])
                    .context(t("comments.invalid_rest_reply"))?;
                return Ok(ConditionalGet::Updated { body, etag });
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("etag")
                && !value.trim().is_empty()
            {
                etag = Some(value.trim().to_owned());
            }
        }
        anyhow::bail!(t("comments.invalid_rest_reply"))
    }

    fn page(&self, command: &Command, warned: &mut Option<HashSet<String>>) -> Result<Page> {
        let output = self
            .runner
            .run_output_timeout(command, GH_TIMEOUT)
            .map_err(OutputError::into_inner)?;
        let parsed = parse_page(&output.stdout);
        if !output.status.success() && !parsed.as_ref().is_ok_and(|page| !page.errors.is_empty()) {
            return Err(command_failure(
                &command.label,
                output.status,
                &output.stderr,
            ));
        }
        let page = parsed?;
        let Some(warned) = warned else {
            return Ok(page);
        };
        for error in &page.errors {
            let message = error.get("message").and_then(serde_json::Value::as_str);
            let message = message.map_or_else(|| error.to_string(), str::to_owned);
            let warning = redact(&t_args("comments.graphql_warning", &[("error", &message)]));
            if warned.insert(warning.clone()) {
                self.runner.warn(&warning);
            }
        }
        for id in &page.truncated {
            self.runner
                .warn(&redact(&t_args("comments.truncated", &[("id", id)])));
        }
        for warning in &page.warnings {
            self.runner.warn(&redact(warning));
        }
        Ok(page)
    }
}

const GH_TIMEOUT: Duration = Duration::from_secs(30);
const REST_TIMEOUT: Duration = Duration::from_secs(15);
const COMMENTS_PER_PAGE: usize = 100;
const MAX_COMMENT_PAGES: usize = 100;

enum ConditionalGet {
    Missing,
    NotModified,
    Updated {
        body: serde_json::Value,
        etag: Option<String>,
    },
}

fn checked_json(label: &str, output: std::process::Output) -> Result<serde_json::Value> {
    if !output.status.success() {
        return Err(command_failure(label, output.status, &output.stderr));
    }
    serde_json::from_slice(&output.stdout).context(t("comments.invalid_reply"))
}

fn http_status(stderr: &[u8]) -> Option<u16> {
    let stderr = String::from_utf8_lossy(stderr);
    let diagnostic = stderr.lines().rev().find_map(|line| {
        line.strip_prefix("gh: ")
            .or_else(|| line.starts_with("HTTP ").then_some(line))
    })?;
    let status = diagnostic
        .strip_prefix("HTTP ")
        .and_then(|text| text.split_ascii_whitespace().next())
        .or_else(|| {
            diagnostic
                .strip_suffix(')')?
                .rsplit_once(" (HTTP ")
                .map(|(_, code)| code)
        })?;
    let status = status.trim_end_matches(':');
    (status.len() == 3 && status.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| status.parse().ok())
        .flatten()
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct OriginalCommit {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDatabaseId {
    full_database_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireComment {
    #[serde(default)]
    id: String,
    full_database_id: Option<String>,
    state: Option<String>,
    author: Option<Login>,
    body: String,
    created_at: String,
    original_commit: Option<OriginalCommit>,
    diff_hunk: String,
    reply_to: Option<WireDatabaseId>,
    pull_request_review: Option<WireDatabaseId>,
    viewer_can_update: Option<bool>,
    viewer_can_delete: Option<bool>,
    last_edited_at: Option<String>,
    is_minimized: Option<bool>,
    minimized_reason: Option<String>,
}

impl From<WireComment> for Comment {
    fn from(comment: WireComment) -> Self {
        Self {
            id: comment.id,
            database_id: comment.full_database_id.and_then(|id| id.parse().ok()),
            review_database_id: comment
                .pull_request_review
                .and_then(|review| review.full_database_id?.parse().ok()),
            author: comment.author.map(|author| author.login),
            body: comment.body,
            created_at: comment.created_at,
            original_commit: comment.original_commit.map(|commit| commit.oid),
            diff_hunk: comment.diff_hunk,
            is_reply: comment.reply_to.is_some(),
            reply_to: comment
                .reply_to
                .and_then(|reply| reply.full_database_id?.parse().ok()),
            can_edit: comment.viewer_can_update.unwrap_or_default(),
            can_delete: comment.viewer_can_delete.unwrap_or_default(),
            edited: comment.last_edited_at.is_some(),
            minimized: comment.is_minimized.unwrap_or_default(),
            minimized_reason: comment.minimized_reason,
            pending: comment.state.as_deref() == Some("PENDING"),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    page_info: PageInfo,
    nodes: Vec<Option<T>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThread {
    id: String,
    path: String,
    diff_side: Option<Side>,
    start_diff_side: Option<Side>,
    original_line: Option<u32>,
    original_start_line: Option<u32>,
    is_resolved: bool,
    is_outdated: Option<bool>,
    viewer_can_resolve: Option<bool>,
    viewer_can_unresolve: Option<bool>,
    viewer_can_reply: Option<bool>,
    subject_type: SubjectType,
    comments: Option<Connection<WireComment>>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
enum SubjectType {
    Line,
    #[serde(other)]
    File,
}

/// One decoded page. Diagnostics are kept for the caller to redact before logging.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub threads: Threads,
    pub next: Option<String>,
    pub truncated: Vec<String>,
    pub errors: Vec<serde_json::Value>,
    pub warnings: Vec<String>,
}

pub fn parse_page(json: &[u8]) -> Result<Page> {
    #[derive(Deserialize)]
    struct Response {
        data: Option<Data>,
        #[serde(default)]
        errors: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Data {
        viewer: Login,
        repository: Repository,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Repository {
        pull_request: PullRequest,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PullRequest {
        author: Option<Login>,
        reviews: Option<Reviews>,
        review_threads: Connection<WireThread>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reviews {
        total_count: u64,
    }

    let response: Response = serde_json::from_slice(json).context(t("comments.invalid_reply"))?;
    let data = response.data.context(t("comments.invalid_reply"))?;
    let PullRequest {
        author,
        reviews,
        review_threads,
    } = data.repository.pull_request;
    let Connection { page_info, nodes } = review_threads;
    let mut pending_review = reviews.is_some_and(|reviews| reviews.total_count > 0);
    let next = if page_info.has_next_page {
        Some(
            page_info
                .end_cursor
                .filter(|cursor| !cursor.is_empty())
                .context(t("comments.invalid_cursor"))?,
        )
    } else {
        None
    };
    let mut truncated = Vec::new();
    let mut warnings = Vec::new();
    let mut missing_threads = false;
    let mut unread_thread_comments = HashSet::new();
    let threads = nodes
        .into_iter()
        .filter_map(|thread| {
            let Some(thread) = thread else {
                missing_threads = true;
                warnings.push(t("comments.null_thread").to_owned());
                return None;
            };
            let Some(connection) = thread.comments else {
                warnings.push(t_args("comments.null_connection", &[("id", &thread.id)]));
                unread_thread_comments.insert(thread.id);
                return None;
            };
            let is_truncated = connection.page_info.has_next_page;
            let anchor = thread
                .original_line
                .filter(|end| *end > 0 && thread.subject_type == SubjectType::Line)
                .zip(thread.diff_side)
                .map(|(end, side)| CommentAnchor {
                    path: thread.path.clone(),
                    start: thread
                        .start_diff_side
                        .zip(thread.original_start_line.filter(|start| *start > 0))
                        .filter(|start| *start != (side, end)),
                    side,
                    end,
                });
            let unread_comments = connection
                .nodes
                .iter()
                .filter(|node| node.is_none())
                .count();
            if unread_comments > 0 {
                warnings.push(t_args("comments.null_comment", &[("id", &thread.id)]));
            }
            let mut comments: Vec<_> = connection
                .nodes
                .into_iter()
                .flatten()
                .map(Comment::from)
                .collect();
            if comments.is_empty() {
                if unread_comments > 0 {
                    unread_thread_comments.insert(thread.id);
                }
                return None;
            }
            if is_truncated {
                truncated.push(thread.id.clone());
            }
            pending_review |= comments.iter().any(|comment| comment.pending);
            let root = comments.iter().position(|comment| !comment.is_reply);
            let rootless = if unread_comments > 0 {
                Rootless::Unknown
            } else if root.is_some() {
                Rootless::Rooted
            } else {
                Rootless::Rootless
            };
            sort_comments(&mut comments, rootless == Rootless::Rooted);
            let commit = comments
                .first()
                .and_then(|comment| comment.original_commit.as_deref())
                .filter(|oid| is_oid(oid))
                .map(str::to_ascii_lowercase);
            Some(Thread {
                id: thread.id,
                path: thread.path,
                anchor,
                commit,
                resolved: thread.is_resolved,
                can_resolve: thread.viewer_can_resolve.unwrap_or_default(),
                can_unresolve: thread.viewer_can_unresolve.unwrap_or_default(),
                can_reply: thread.viewer_can_reply.unwrap_or_default(),
                outdated: thread.is_outdated.unwrap_or_default(),
                truncated: is_truncated,
                unread_comments,
                rootless,
                comments,
            })
        })
        .collect();
    Ok(Page {
        threads: Threads {
            viewer: data.viewer.login,
            author: author
                .map(|author| author.login)
                .filter(|login| !login.eq_ignore_ascii_case("ghost")),
            pending_review,
            complete: response.errors.is_empty() && warnings.is_empty(),
            missing_threads,
            unread_thread_comments,
            threads,
        },
        next,
        truncated,
        errors: response.errors,
        warnings,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadChanges {
    pub new_comments: usize,
    /// A change besides new comments, such as a deletion, edit, or resolution.
    pub updated: bool,
}

pub fn compare_threads(before: &Threads, after: &Threads) -> ThreadChanges {
    let mut changes = ThreadChanges {
        updated: before.pending_review != after.pending_review,
        ..ThreadChanges::default()
    };
    let old_threads = index_threads(before);
    let new_threads = index_threads(after);
    let old_comments = index_comments(before);
    let new_comments = index_comments(after);

    for (&id, &(comment, thread)) in &new_comments {
        if comment.pending {
            continue;
        }
        match old_comments.get(id) {
            Some((old, _)) if old.pending => changes.new_comments += 1,
            Some((old, _)) => {
                changes.updated |= old.body != comment.body
                    || old.minimized != comment.minimized
                    || old.minimized_reason != comment.minimized_reason;
            }
            None => {
                let old_thread = old_threads.get(thread.id.as_str());
                if !before.complete
                    && old_thread.is_some_and(|old| old.rootless == Rootless::Unknown)
                {
                    changes.updated = true;
                } else if (before.complete || old_thread.is_some())
                    && !is_truncated(thread, &old_threads)
                {
                    changes.new_comments += 1;
                }
            }
        }
    }
    if after.complete {
        for (&id, &(_, thread)) in &old_comments {
            if !is_truncated(thread, &new_threads) {
                changes.updated |= !new_comments.contains_key(id);
            }
        }
    }
    for (&id, thread) in &new_threads {
        let old_thread = old_threads.get(id);
        if !before.complete && old_thread.is_none() {
            changes.updated = true;
        }
        if let Some(old) = old_thread
            && old.resolved != thread.resolved
            && old
                .comments
                .iter()
                .chain(&thread.comments)
                .any(|comment| !comment.pending)
        {
            changes.updated = true;
        }
    }
    changes
}

fn index_threads(threads: &Threads) -> HashMap<&str, &Thread> {
    threads
        .threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread))
        .collect()
}

fn index_comments(threads: &Threads) -> HashMap<&str, (&Comment, &Thread)> {
    threads
        .threads
        .iter()
        .flat_map(|thread| {
            thread
                .comments
                .iter()
                .filter(|comment| !comment.id.is_empty())
                .map(move |comment| (comment.id.as_str(), (comment, thread)))
        })
        .collect()
}

fn is_truncated(thread: &Thread, other_threads: &HashMap<&str, &Thread>) -> bool {
    thread.truncated
        || other_threads
            .get(thread.id.as_str())
            .is_some_and(|other| other.truncated)
}

/// Read and retain each root commit, including file threads and resolved threads.
pub fn read(
    sink: &dyn ReviewSink,
    pr: &PrRef,
    review: &Review<'_>,
    attempted: &mut HashSet<String>,
) -> Result<Threads> {
    let threads = sink.threads(pr)?;
    retain_commits(&threads, review, attempted);
    Ok(threads)
}

/// Keep the set of attempted fetches for the life of the window.
/// Call in the background: short cache contention is retried for up to two seconds.
pub fn retain_commits(threads: &Threads, review: &Review<'_>, attempted: &mut HashSet<String>) {
    retain_versions(
        threads
            .threads
            .iter()
            .filter_map(|thread| thread.commit.as_deref()),
        review,
        attempted,
    );
}

pub(crate) fn retain_versions<'a>(
    commits: impl Iterator<Item = &'a str>,
    review: &Review<'_>,
    attempted: &mut HashSet<String>,
) {
    let mut commits = commits.peekable();
    if commits.peek().is_none() {
        return;
    }
    let _cache = match Repo::try_cache_lock_for(&review.repo.git_dir, Duration::from_secs(2)) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            review.runner.warn(t("comments.cache_busy"));
            return;
        }
        Err(error) => {
            review.runner.warn(&redact(&t_args(
                "comments.retain_commit",
                &[("error", &format_args!("{error:#}"))],
            )));
            return;
        }
    };
    let mut seen = HashSet::new();
    for commit in commits {
        if seen.insert(commit) {
            review.repo.retain_comment_commit_locked(
                review.runner,
                review.git,
                review.url,
                review.number,
                commit,
                review.via.clone(),
                attempted,
            );
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineRow {
    Commit(String),
    Kept(String),
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedThread {
    pub row: TimelineRow,
    pub anchor_version: Option<String>,
    /// One flag per input column, in order.
    pub columns: Vec<bool>,
    pub buried: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// One entry per input thread, in order.
    pub threads: Vec<PlacedThread>,
    pub unresolved: usize,
    pub resolved: usize,
}

type Column<'a> = (&'a str, &'a [u8]);

/// Anchor blobs in thread order, reusable while only the comparison column changes.
pub struct AnchorBlobs(Vec<Option<(Vec<u8>, String)>>);

impl AnchorBlobs {
    /// Look up only the newly displayed column. No anchor versions are resolved here.
    pub fn column_matches(
        &self,
        review: &Review<'_>,
        version: &str,
        path: &[u8],
    ) -> Result<Vec<bool>> {
        let column = (version, path);
        if !self
            .0
            .iter()
            .flatten()
            .any(|(anchor_path, _)| anchor_path == path)
        {
            return Ok(vec![false; self.0.len()]);
        }
        let blobs = blob_ids(review, std::iter::once(column))?;
        Ok(self
            .0
            .iter()
            .map(|anchor| {
                anchor.as_ref().is_some_and(|(anchor_path, oid)| {
                    anchor_path == path && blobs.get(&column) == Some(oid)
                })
            })
            .collect())
    }
}

/// Locate threads at the displayed version. Pass the PR base OID from `Opened::info`,
/// and the actual version and path for each displayed side of the diff.
pub fn place(
    threads: &Threads,
    timeline: &Timeline,
    review: &Review<'_>,
    base: &str,
    columns: &[(&str, &[u8])],
) -> Result<Placement> {
    place_with_anchors(threads, timeline, review, base, columns).map(|(placement, _)| placement)
}

/// Locate threads and retain the anchor blobs for additional columns.
pub fn place_with_anchors(
    threads: &Threads,
    timeline: &Timeline,
    review: &Review<'_>,
    base: &str,
    columns: &[(&str, &[u8])],
) -> Result<(Placement, AnchorBlobs)> {
    let mut commits = HashMap::new();
    let mut bases = HashMap::new();
    let mut placed = Vec::with_capacity(threads.threads.len());
    for thread in &threads.threads {
        let commit = thread.commit.as_deref().filter(|oid| is_oid(oid));
        let located = commit.map(|oid| {
            commits
                .entry(oid)
                .or_insert_with(|| {
                    let entry = timeline.entries.iter().find(|entry| match entry {
                        TimelineEntry::Base { merge_base } => merge_base == oid,
                        TimelineEntry::Commit(commit) => commit.sha == oid,
                    });
                    let available = match entry {
                        Some(TimelineEntry::Base { .. }) => true,
                        Some(TimelineEntry::Commit(commit))
                            if commit.state == CommitState::Current && commit.available =>
                        {
                            true
                        }
                        _ => review
                            .repo
                            .rev_parse(review.runner, review.git, oid)
                            .is_some(),
                    };
                    match (entry, available) {
                        (_, false) => TimelineRow::Unavailable,
                        (Some(_), true) => TimelineRow::Commit(oid.into()),
                        (None, true) => TimelineRow::Kept(oid.into()),
                    }
                })
                .clone()
        });
        let row = located.unwrap_or(TimelineRow::Unavailable);
        let anchor_version = match (commit, &row) {
            (Some(commit), TimelineRow::Commit(_) | TimelineRow::Kept(_)) => {
                match thread.anchor.as_ref().map(|anchor| anchor.side) {
                    Some(Side::Left) => bases
                        .entry(commit)
                        .or_insert_with(|| merge_base(review, base, commit))
                        .clone(),
                    _ => Some(commit.into()),
                }
            }
            _ => None,
        };
        placed.push(PlacedThread {
            row,
            anchor_version,
            columns: Vec::new(),
            buried: false,
        });
    }
    let blobs = blob_ids(
        review,
        placed
            .iter()
            .zip(&threads.threads)
            .filter_map(|(placed, thread)| {
                Some((placed.anchor_version.as_deref()?, thread.anchor_path()))
            })
            .chain(columns.iter().copied()),
    )?;
    // For a FILE thread on a deletion, its original version has no blob. The
    // pre-deletion blob can still match the old side of the displayed diff.
    let fallback_versions: Vec<_> = placed
        .iter()
        .zip(&threads.threads)
        .map(|(placed, thread)| {
            let version = placed.anchor_version.as_deref()?;
            if thread.anchor.is_some() || blobs.contains_key(&(version, thread.anchor_path())) {
                return None;
            }
            bases
                .entry(thread.commit.as_deref()?)
                .or_insert_with(|| merge_base(review, base, version))
                .clone()
                .filter(|base| base != version)
        })
        .collect();
    let fallback_blobs = blob_ids(
        review,
        fallback_versions
            .iter()
            .zip(&threads.threads)
            .filter_map(|(version, thread)| Some((version.as_deref()?, thread.anchor_path()))),
    )?;
    let visibility: Vec<_> = placed
        .iter()
        .zip(&threads.threads)
        .zip(&fallback_versions)
        .map(|((placed, thread), fallback)| {
            let path = thread.anchor_path();
            let fallback = fallback.as_deref().and_then(|version| {
                fallback_blobs
                    .get(&(version, path))
                    .map(|oid| (version, oid))
            });
            let anchor = fallback
                .map(|(_, oid)| oid)
                .or_else(|| blobs.get(&(placed.anchor_version.as_deref()?, path)));
            let columns = columns
                .iter()
                .map(|column| {
                    column.1 == path && anchor.is_some_and(|oid| blobs.get(column) == Some(oid))
                })
                .collect();
            (
                columns,
                fallback.map(|(version, _)| version.to_owned()),
                anchor.map(|oid| (path.to_vec(), oid.clone())),
            )
        })
        .collect();
    let anchors = placed
        .iter_mut()
        .zip(visibility)
        .map(|(placed, (columns, fallback, anchor))| {
            placed.columns = columns;
            placed.buried = !placed.columns.contains(&true);
            if let Some(fallback) = fallback {
                placed.anchor_version = Some(fallback);
            }
            anchor
        })
        .collect();
    let (resolved, unresolved) = threads.resolution_counts();
    Ok((
        Placement {
            threads: placed,
            unresolved,
            resolved,
        },
        AnchorBlobs(anchors),
    ))
}

fn merge_base(review: &Review<'_>, base: &str, commit: &str) -> Option<String> {
    if !is_oid(base) {
        review.runner.warn(t("comments.invalid_commit"));
        return None;
    }
    review
        .repo
        .merge_base(review.runner, review.git, base, commit)
        .map_err(|error| {
            review.runner.warn(&redact(&t_args(
                "comments.merge_base",
                &[("error", &format_args!("{error:#}"))],
            )));
        })
        .ok()
}

fn blob_ids<'a>(
    review: &Review<'_>,
    columns: impl Iterator<Item = Column<'a>>,
) -> Result<HashMap<Column<'a>, String>> {
    let columns: HashSet<_> = columns
        .filter(|(oid, path)| is_oid(oid) && !path.contains(&0))
        .collect();
    if columns.is_empty() {
        return Ok(HashMap::new());
    }
    let requests: Vec<_> = columns.into_iter().collect();
    let mut input = Vec::new();
    for (oid, path) in &requests {
        input.extend_from_slice(oid.as_bytes());
        input.push(b':');
        input.extend_from_slice(path);
        input.push(0);
    }
    let mut command = review.repo.git(review.git, "git cat-file").args([
        "cat-file",
        "--batch-check=%(objectname) %(objecttype)",
        "-z",
    ]);
    command.stdin = Some(input);
    let output = review.runner.run(&command)?;
    let mut remaining = output.as_slice();
    let mut blobs = HashMap::new();
    for column @ (revision, path) in requests {
        // In -z mode Git echoes the full input of a missing object, including newlines.
        if let Some(rest) = remaining
            .strip_prefix(revision.as_bytes())
            .and_then(|rest| rest.strip_prefix(b":"))
            .and_then(|rest| rest.strip_prefix(path))
            .and_then(|rest| rest.strip_prefix(b" missing\n"))
        {
            remaining = rest;
            continue;
        }
        let (line, rest) = remaining.split_at(
            remaining
                .iter()
                .position(|byte| *byte == b'\n')
                .context(t("comments.invalid_blobs"))?,
        );
        remaining = &rest[1..];
        let line = std::str::from_utf8(line).context(t("comments.invalid_blobs"))?;
        let (oid, kind) = line.split_once(' ').context(t("comments.invalid_blobs"))?;
        ensure!(is_oid(oid), t("comments.invalid_blobs"));
        if kind == "blob" {
            blobs.insert(column, oid.into());
        }
    }
    ensure!(remaining.is_empty(), t("comments.invalid_blobs"));
    Ok(blobs)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinceStatus {
    LinesChanged,
    Untouched,
    CheckByComparing,
}

impl SinceStatus {
    pub fn message_key(self) -> &'static str {
        match self {
            Self::LinesChanged => "comments.lines_changed",
            Self::Untouched => "comments.untouched",
            Self::CheckByComparing => "comments.check_by_comparing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Since {
    pub anchor_version: Option<String>,
    /// The path at T after following renames from the comment's commit.
    pub target_path: Vec<u8>,
    pub commits: Vec<Commit>,
    pub status: SinceStatus,
    pub fallback: Option<Fallback>,
    /// Git confirmed that the original comment commit is missing locally.
    pub original_missing: bool,
}

/// Determine which commits changed the anchored lines between the original version and T.
/// Use `anchor_version` and `target_path` with `Review::diff_from_paths` for the comparison.
pub fn since(
    thread: &Thread,
    timeline: &Timeline,
    review: &Review<'_>,
    base: &str,
) -> Result<Since> {
    let commit = thread.commit.as_deref().filter(|oid| is_oid(oid));
    let original =
        commit.and_then(|commit| review.repo.rev_parse(review.runner, review.git, commit));
    let left = thread
        .anchor
        .as_ref()
        .is_some_and(|anchor| anchor.side == Side::Left);
    let version = original.as_deref().and_then(|commit| {
        if left {
            merge_base(review, base, commit)
        } else {
            Some(commit.to_owned())
        }
    });
    let path = thread.path.as_bytes();
    let current = (review.head, path);
    let anchor_column = version.as_deref().map(|version| (version, path));
    let original_column = original.as_deref().map(|commit| (commit, path));
    let blobs = blob_ids(
        review,
        anchor_column
            .into_iter()
            .chain(original_column)
            .chain(std::iter::once(current)),
    )?;
    let old_blob = anchor_column.and_then(|column| blobs.get(&column));
    let new_blob = blobs.get(&current);
    let text = |oid: &String| {
        review
            .repo
            .content(review.runner, review.git, oid, Mode(0o100644))
            .map(Text::new)
    };
    let mut result = Since {
        anchor_version: version.clone(),
        target_path: path.to_vec(),
        commits: Vec::new(),
        status: SinceStatus::Untouched,
        fallback: None,
        original_missing: false,
    };
    if version.is_none() || (thread.anchor.is_some() && old_blob.is_none()) {
        let right = new_blob
            .map(text)
            .transpose()?
            .unwrap_or_else(|| Text::new(Vec::new()));
        result.anchor_version = None;
        result.status = SinceStatus::CheckByComparing;
        result.fallback = Some(fallback_rows(thread, &right));
        result.original_missing = commit
            .filter(|_| original.is_none())
            .is_some_and(|commit| original_is_missing(review, commit));
        return Ok(result);
    }
    let (Some(original), Some(version)) = (original.as_deref(), version.as_deref()) else {
        return Ok(result);
    };
    let original_blob = original_column.and_then(|column| blobs.get(&column));
    let history = history(review, timeline, original)?;
    if history.is_none()
        && is_oid(review.head)
        && !review.head.eq_ignore_ascii_case(original)
        && review
            .repo
            .contains(review.runner, review.git, review.head, original)
    {
        // The viewed version predates the comment, so there are no later changes to report.
        result.status = SinceStatus::CheckByComparing;
        return Ok(result);
    }
    let Some(anchor) = &thread.anchor else {
        if let Some(history) = history {
            let mut paths = HashMap::from([(original, path.to_vec())]);
            for (commit, parent) in &history {
                let Some(path) = paths.get(parent.as_str()) else {
                    continue;
                };
                let diff = review
                    .repo
                    .diff(review.runner, review.git, parent, &commit.sha)?;
                let current = if let Some(file) = change_at_path(&diff, path) {
                    if !is_pure_rename(file, path) {
                        result.commits.push(commit.clone());
                    }
                    file.raw.path().to_vec()
                } else {
                    path.clone()
                };
                paths.insert(commit.sha.as_str(), current);
            }
            if let Some(current) = paths.remove(review.head) {
                result.target_path = current;
            }
        }
        let renamed = (result.target_path != path)
            .then(|| {
                blob_ids(
                    review,
                    std::iter::once((review.head, result.target_path.as_slice())),
                )
            })
            .transpose()?;
        let new_blob = renamed.as_ref().map_or(new_blob, |blobs| {
            blobs.get(&(review.head, result.target_path.as_slice()))
        });
        if original_blob != new_blob {
            result.status = SinceStatus::LinesChanged;
        }
        return Ok(result);
    };
    let range = anchor.range();
    let ranges = if left && old_blob != original_blob {
        let diff = review
            .repo
            .diff(review.runner, review.git, version, original)?;
        let file = diff
            .iter()
            .find(|file| file.raw.has_old() && file.raw.old_path == path)
            .context(t("comments.invalid_history"))?;
        let FileView::Text { layout, .. } =
            load_file(review.runner, review.git, review.repo, file)?
        else {
            let right = new_blob
                .map(text)
                .transpose()?
                .unwrap_or_else(|| Text::new(Vec::new()));
            result.anchor_version = None;
            result.status = SinceStatus::CheckByComparing;
            result.fallback = Some(fallback_rows(thread, &right));
            return Ok(result);
        };
        map_range_with_deletions(&layout, &range)
    } else {
        vec![range]
    };
    if let Some(history) = history {
        let mut by_commit = HashMap::from([(original, (path.to_vec(), ranges))]);
        for (commit, parent) in &history {
            let Some((path, ranges)) = by_commit.get(parent.as_str()) else {
                continue;
            };
            let diff = review
                .repo
                .diff(review.runner, review.git, parent, &commit.sha)?;
            let Some(file) = change_at_path(&diff, path) else {
                by_commit.insert(commit.sha.as_str(), (path.clone(), ranges.clone()));
                continue;
            };
            if !file.raw.has_new() {
                if !ranges.is_empty() {
                    result.commits.push(commit.clone());
                }
                continue;
            }
            if ranges.is_empty() {
                by_commit.insert(commit.sha.as_str(), (file.raw.new_path.clone(), Vec::new()));
                continue;
            }
            if is_pure_rename(file, path) {
                by_commit.insert(
                    commit.sha.as_str(),
                    (file.raw.new_path.clone(), ranges.clone()),
                );
                continue;
            }
            let FileView::Text { layout, .. } =
                load_file(review.runner, review.git, review.repo, file)?
            else {
                result.commits.push(commit.clone());
                by_commit.insert(commit.sha.as_str(), (file.raw.new_path.clone(), Vec::new()));
                continue;
            };
            let changed = layout.blocks.iter().any(|block| {
                matches!(block, Block::Change { old, .. }
                    if ranges.iter().any(|range| overlaps(old, range)))
            });
            if changed {
                result.commits.push(commit.clone());
            }
            let mapped: Vec<_> = ranges
                .iter()
                .flat_map(|range| map_range(&layout, range))
                .collect();
            by_commit.insert(commit.sha.as_str(), (file.raw.new_path.clone(), mapped));
        }
        if let Some((current, _)) = by_commit.remove(review.head) {
            result.target_path = current;
        }
        if !result.commits.is_empty() {
            result.status = SinceStatus::LinesChanged;
        }
    } else if original_blob != new_blob || ranges.iter().any(Range::is_empty) {
        let old = original_blob
            .map(text)
            .transpose()?
            .unwrap_or_else(|| Text::new(Vec::new()));
        let new = new_blob
            .map(text)
            .transpose()?
            .unwrap_or_else(|| Text::new(Vec::new()));
        for range in ranges {
            match compare_range(&old, &new, range) {
                SinceStatus::Untouched => (),
                status => result.status = status,
            }
            if result.status == SinceStatus::LinesChanged {
                break;
            }
        }
        if result.status == SinceStatus::CheckByComparing {
            result.fallback = Some(fallback_rows(thread, &new));
        }
    }
    Ok(result)
}

fn original_is_missing(review: &Review<'_>, commit: &str) -> bool {
    // A batch lookup distinguishes a missing object from a failed git command.
    let mut env = Git::local_env();
    env.set.push(("GIT_NO_LAZY_FETCH".into(), "1".into()));
    let mut command = review
        .repo
        .git(review.git, "git cat-file")
        .env(env)
        .args(["cat-file", "--batch-check=%(objecttype)"]);
    command.stdin = Some(format!("{commit}\n").into_bytes());
    match review.runner.run(&command) {
        Ok(output) => output == format!("{commit} missing\n").as_bytes(),
        Err(error) => {
            review.runner.warn(&redact(&t_args(
                "comments.original_probe_failed",
                &[("error", &format_args!("{error:#}"))],
            )));
            false
        }
    }
}

fn compare_range(old: &Text, new: &Text, range: Range<u32>) -> SinceStatus {
    use SinceStatus::{CheckByComparing, LinesChanged, Untouched};

    let mut range = range.start as usize..range.end as usize;
    if range.is_empty() {
        // A deletion has no lines of its own. Search for its adjacent lines together.
        range = range.start.saturating_sub(1)..range.start.saturating_add(1).min(old.len());
        if range.is_empty() || new.is_empty() {
            return CheckByComparing;
        }
    }
    let Some(last_start) = new.len().checked_sub(range.len()) else {
        return LinesChanged;
    };
    if range.end <= old.len()
        && nearest_match(range.start, last_start, |start| {
            range
                .clone()
                .enumerate()
                .all(|(offset, line)| old.line_bytes(line) == new.line_bytes(start + offset))
        })
        .is_some()
    {
        Untouched
    } else {
        LinesChanged
    }
}

/// Search outwards from the original line, preferring the earlier match at equal distance.
fn nearest_match(
    origin: usize,
    last: usize,
    mut matches: impl FnMut(usize) -> bool,
) -> Option<usize> {
    let origin = origin.min(last);
    let after = last - origin;
    (0..=origin.max(after))
        .flat_map(|distance| {
            [
                origin.checked_sub(distance),
                (distance > 0 && distance <= after).then(|| origin + distance),
            ]
        })
        .flatten()
        .find(|&line| matches(line))
}

fn is_pure_rename(file: &FileChange, path: &[u8]) -> bool {
    file.raw.has_old()
        && file.raw.has_new()
        && file.raw.new_path != path
        && file.raw.old_oid == file.raw.new_oid
}

fn change_at_path<'a>(diff: &'a [FileChange], path: &[u8]) -> Option<&'a FileChange> {
    diff.iter()
        .find(|file| file.raw.has_old() && file.raw.old_path == path)
        .or_else(|| diff.iter().find(|file| file.raw.path() == path))
}

/// Use the first parent descending from the anchor for each commit. Keep the
/// parent coordinates for each branch independently until the merge.
fn history(
    review: &Review<'_>,
    timeline: &Timeline,
    from: &str,
) -> Result<Option<Vec<(Commit, String)>>> {
    if !is_oid(review.head)
        || !review
            .repo
            .contains(review.runner, review.git, from, review.head)
    {
        return Ok(None);
    }
    let subjects: HashMap<_, _> = timeline
        .entries
        .iter()
        .filter_map(|entry| match entry {
            TimelineEntry::Commit(commit) => Some((commit.sha.as_str(), commit.subject.as_str())),
            _ => None,
        })
        .collect();
    let range = format!("{from}..{}", review.head);
    let output = review
        .runner
        .run(&review.repo.git(review.git, "git rev-list").args([
            "rev-list",
            "--reverse",
            "--topo-order",
            "--ancestry-path",
            "--parents",
            &range,
            "--",
        ]))?;
    let output = std::str::from_utf8(&output).context(t("comments.invalid_history"))?;
    let mut seen = HashSet::from([from]);
    let mut history = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_ascii_whitespace();
        let sha = parts.next().context(t("comments.invalid_history"))?;
        let (Some(parent), Some(subject)) = (
            parts.find(|parent| seen.contains(parent)),
            subjects.get(sha),
        ) else {
            return Ok(None);
        };
        history.push((
            Commit {
                sha: sha.into(),
                subject: (*subject).into(),
            },
            parent.into(),
        ));
        seen.insert(sha);
    }
    Ok(seen
        .contains(review.head.to_ascii_lowercase().as_str())
        .then_some(history))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackRow {
    pub kind: LineKind,
    /// One-based line numbers in the original diff.
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fallback {
    pub rows: Vec<FallbackRow>,
    /// A line in T, clamped to 1 through the line count. Zero only when T is empty.
    pub right_line: usize,
}

impl Fallback {
    /// The snippet row used to find the corresponding line in T.
    pub fn reference_index(&self) -> Option<usize> {
        reference_index(&self.rows)
    }
}

fn reference_index(rows: &[FallbackRow]) -> Option<usize> {
    rows.iter().rposition(|row| row.new.is_some())
}

pub fn fallback_rows(thread: &Thread, t_text: &Text) -> Fallback {
    let mut rows = Vec::new();
    let mut new_start = 0;
    if let Some(root) = thread.comments.first() {
        let mut lines = root.diff_hunk.split_terminator('\n');
        if let Some(header) = lines
            .next()
            .and_then(|line| parse_hunk_header(line.as_bytes()).ok())
        {
            new_start = header.new_start as usize;
            let (mut old, mut new) = (header.old_start, header.new_start);
            for line in lines {
                let (kind, old_line, new_line, text) = match line.as_bytes().first() {
                    Some(b'\\') => continue,
                    Some(b' ') => (LineKind::Context, Some(old), Some(new), &line[1..]),
                    Some(b'-') => (LineKind::Del, Some(old), None, &line[1..]),
                    Some(b'+') => (LineKind::Add, None, Some(new), &line[1..]),
                    _ => (LineKind::Context, Some(old), Some(new), line),
                };
                rows.push(FallbackRow {
                    kind,
                    old: old_line,
                    new: new_line,
                    text: text.trim_end_matches('\r').into(),
                });
                old = old.saturating_add(u32::from(old_line.is_some()));
                new = new.saturating_add(u32::from(new_line.is_some()));
            }
        }
    }
    let reference = reference_index(&rows).map(|index| &rows[index]);
    let original = match &thread.anchor {
        Some(anchor) if anchor.side == Side::Left => reference
            .and_then(|row| row.new)
            .map_or(new_start, |line| line as usize),
        anchor => anchor.as_ref().map_or(0, |anchor| anchor.end as usize),
    };
    let right_line = reference
        .and_then(|last| {
            let end = t_text.len().checked_sub(1)?;
            nearest_match(original.saturating_sub(1), end, |line| {
                t_text.line(line) == last.text
            })
            .map(|line| line + 1)
        })
        .unwrap_or_else(|| original.max(1).min(t_text.len()));
    Fallback { rows, right_line }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_line_contents_without_crlf_or_a_final_newline() {
        let old = Text::new(b"anchor\r\nlast".to_vec());
        let new = Text::new(b"anchor\nlast\n".to_vec());
        assert_eq!(compare_range(&old, &new, 0..2), SinceStatus::Untouched);
        assert_eq!(compare_range(&new, &old, 1..2), SinceStatus::Untouched);
        assert_eq!(compare_range(&old, &new, 1..1), SinceStatus::Untouched);
    }

    #[test]
    fn follows_the_old_path_when_two_renames_share_a_name() {
        use crate::hunk::{RawEntry, Status};

        let rename = |old: &[u8], new: &[u8]| FileChange {
            raw: RawEntry {
                status: Status::Renamed(100),
                old_mode: Mode(0o100644),
                new_mode: Mode(0o100644),
                old_oid: String::new(),
                new_oid: String::new(),
                old_path: old.to_vec(),
                new_path: new.to_vec(),
            },
            hunks: Vec::new(),
            binary: false,
        };
        let diff = [rename(b"b", b"a"), rename(b"a", b"c")];
        assert_eq!(change_at_path(&diff, b"a").unwrap().raw.path(), b"c");
    }

    #[test]
    fn rejects_graphql_errors_and_missing_cursors() {
        assert!(parse_page(br#"{"errors":[{"message":"error"}]}"#).is_err());
        assert!(
            parse_page(
                br#"{"data":{"viewer":{"login":"user"},"repository":{
            "pullRequest":{"reviewThreads":{"nodes":[],"pageInfo":{"hasNextPage":true}}}
        }}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn fallback_clamps_to_eof_without_matching_text() {
        let thread = Thread {
            id: "thread".into(),
            path: "file".into(),
            anchor: Some(CommentAnchor {
                path: "file".into(),
                start: None,
                side: Side::Left,
                end: 9,
            }),
            commit: None,
            resolved: false,
            can_resolve: false,
            can_unresolve: false,
            can_reply: false,
            comments: vec![Comment {
                database_id: None,
                author: None,
                body: String::new(),
                created_at: String::new(),
                original_commit: None,
                diff_hunk: "@@ -9 +8,0 @@\n-old".into(),
                reply_to: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let fallback = fallback_rows(&thread, &Text::new(b"new\nlast\n".to_vec()));
        assert_eq!(fallback.right_line, 2);
        assert_eq!(fallback.rows[0].old, Some(9));
        assert_eq!(fallback.rows[0].new, None);
        assert_eq!(fallback_rows(&thread, &Text::new(Vec::new())).right_line, 0);
    }

    #[test]
    fn fallback_keeps_empty_context_lines_and_uses_the_first_line_without_an_anchor() {
        let mut thread = Thread {
            id: "thread".into(),
            path: "file".into(),
            anchor: None,
            commit: None,
            resolved: false,
            can_resolve: false,
            can_unresolve: false,
            can_reply: false,
            comments: vec![Comment {
                database_id: None,
                author: None,
                body: String::new(),
                created_at: String::new(),
                original_commit: None,
                diff_hunk: String::new(),
                reply_to: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let right = Text::new(b"one\ntwo\nthree\n".to_vec());
        assert_eq!(fallback_rows(&thread, &right).right_line, 1);
        thread.comments[0].diff_hunk =
            "@@ -2,3 +5,3 @@\n leading\n\n-old\n\\ No newline at end of file\n+new".into();
        let rows = fallback_rows(&thread, &right).rows;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].kind, LineKind::Context);
        assert!(rows[1].text.is_empty());
        assert_eq!((rows[1].old, rows[1].new), (Some(3), Some(6)));
        assert_eq!((rows[2].old, rows[2].new), (Some(4), None));
        assert_eq!((rows[3].old, rows[3].new), (None, Some(7)));
    }

    #[test]
    fn left_fallback_matches_new_side_text_near_its_new_line() {
        let mut thread = Thread {
            id: "thread".into(),
            path: "file".into(),
            anchor: Some(CommentAnchor {
                path: "file".into(),
                start: None,
                side: Side::Left,
                end: 12,
            }),
            commit: None,
            resolved: false,
            can_resolve: false,
            can_unresolve: false,
            can_reply: false,
            comments: vec![Comment {
                database_id: None,
                author: None,
                body: String::new(),
                created_at: String::new(),
                original_commit: None,
                diff_hunk: "@@ -10,3 +2,2 @@\n context\n-old first\n+new\n-old last".into(),
                reply_to: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = Text::new(b"a\ncontext\nb\nnew\nc\nold last\nd\nnew\n".to_vec());
        assert_eq!(fallback_rows(&thread, &text).right_line, 4);
        let no_match = Text::new(b"a\nb\nc\nd\ne\n".to_vec());
        assert_eq!(fallback_rows(&thread, &no_match).right_line, 3);
        thread.anchor.as_mut().unwrap().side = Side::Right;
        assert_eq!(fallback_rows(&thread, &text).right_line, 8);
    }
}
