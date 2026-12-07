//! Plan and submit one batch while its draft writer lock is held.
use std::collections::HashSet;
use std::time::SystemTime;

use crate::comments::{
    CommentAnchor, CompareStatus, NewComment, Preflight, ReviewEvent, ReviewSink, SendError,
    retain_versions,
};
use crate::drafts::{AcknowledgedPosts, CommentBaseline, Draft, Drafts};
use crate::interdiff::Review;
use crate::proc::redact;

pub const COMMENTS_ON: &str = "Comments on {sha}";

#[derive(Clone, Copy)]
pub struct SendSelection<'a> {
    pub event: ReviewEvent,
    pub summary: &'a str,
    pub loaded_head: &'a str,
    /// Sendable T, ordered from oldest to newest in the PR timeline.
    pub versions: &'a [String],
    pub reply_roots: &'a HashSet<u64>,
    pub in_hunk: &'a dyn Fn(&str, &CommentAnchor) -> bool,
    pub comment_baseline: Option<&'a CommentBaseline>,
    /// Compatibility fallback for hosts that reject comment reviews with an empty body.
    pub empty_comment_fallback: bool,
}

impl SendSelection<'_> {
    fn without_unconfirmed_review(self, drafts: &Drafts) -> Self {
        if drafts.review_is_unconfirmed() {
            Self {
                event: ReviewEvent::Comment,
                summary: "",
                ..self
            }
        } else {
            self
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Reply {
        id: String,
        reply_to: u64,
        body: String,
    },
    Review {
        commit: String,
        event: ReviewEvent,
        body: String,
        comments: Vec<NewComment>,
        ids: Vec<String>,
        carries_summary: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct SendPlan {
    pub steps: Vec<Step>,
    pub unsendable: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    PendingReview,
    HeadMoved,
    UnconfirmedDrafts,
    /// Request changes without a summary; GitHub rejects it with a 422 after
    /// earlier comment reviews were already posted. Only `send` reports it, so
    /// planning (the panel's counts) still works while the summary is empty.
    EmptySummary,
}

fn check(preflight: &Preflight, selection: &SendSelection<'_>) -> Result<(), Blocked> {
    if preflight.pending_review {
        Err(Blocked::PendingReview)
    } else if selection.event != ReviewEvent::Comment && preflight.head != selection.loaded_head {
        Err(Blocked::HeadMoved)
    } else {
        Ok(())
    }
}

/// Plan without I/O. When the head changed, a Comment plan also needs a
/// successful ancestry check before it can run.
pub fn plan_send(
    drafts: &Drafts,
    selection: &SendSelection<'_>,
    preflight: &Preflight,
) -> Result<SendPlan, Blocked> {
    if selection.event != ReviewEvent::Comment && drafts.has_unconfirmed_drafts() {
        return Err(Blocked::UnconfirmedDrafts);
    }
    let selection = &selection.without_unconfirmed_review(drafts);
    check(preflight, selection)?;
    let mut steps = Vec::new();
    let mut unsendable = Vec::new();
    let versions: HashSet<_> = selection.versions.iter().map(String::as_str).collect();
    let mut grouped = std::collections::HashMap::<_, (Vec<_>, Vec<_>)>::new();
    for (draft, unconfirmed) in drafts.iter_with_unconfirmed() {
        if unconfirmed {
            unsendable.push(draft.id().into());
            continue;
        }
        match draft {
            Draft::Reply {
                id, reply_to, body, ..
            } if selection.reply_roots.contains(reply_to) => {
                steps.push(Step::Reply {
                    id: id.clone(),
                    reply_to: *reply_to,
                    body: body.clone(),
                });
            }
            Draft::Comment {
                id,
                commit,
                anchor,
                body,
                ..
            } if versions.contains(commit.as_str()) && (selection.in_hunk)(commit, anchor) => {
                let (ids, comments) = grouped.entry(commit.as_str()).or_default();
                ids.push(id.clone());
                comments.push(NewComment::from_anchor(anchor, body.as_str()));
            }
            _ => unsendable.push(draft.id().into()),
        }
    }
    for commit in selection.versions {
        if selection.event != ReviewEvent::Comment && commit == &preflight.head {
            continue;
        }
        if let Some((ids, comments)) = grouped.remove(commit.as_str()) {
            steps.push(Step::Review {
                commit: commit.clone(),
                event: ReviewEvent::Comment,
                body: String::new(),
                comments,
                ids,
                carries_summary: false,
            });
        }
    }
    if selection.event != ReviewEvent::Comment {
        let (ids, comments) = grouped.remove(preflight.head.as_str()).unwrap_or_default();
        steps.push(Step::Review {
            commit: preflight.head.clone(),
            event: selection.event,
            body: selection.summary.into(),
            comments,
            ids,
            carries_summary: true,
        });
    } else if let Some(Step::Review {
        body,
        carries_summary,
        ..
    }) = steps.last_mut()
    {
        *body = selection.summary.into();
        *carries_summary = true;
    } else if !selection.summary.is_empty() {
        steps.push(Step::Review {
            commit: preflight.head.clone(),
            event: ReviewEvent::Comment,
            body: selection.summary.into(),
            comments: Vec::new(),
            ids: Vec::new(),
            carries_summary: true,
        });
    }
    if selection.empty_comment_fallback {
        for step in &mut steps {
            if let Step::Review {
                commit,
                event: ReviewEvent::Comment,
                body,
                ..
            } = step
                && body.is_empty()
            {
                *body = COMMENTS_ON.replace("{sha}", commit.get(..7).unwrap_or(commit));
            }
        }
    }
    Ok(SendPlan { steps, unsendable })
}

#[derive(Debug)]
pub enum Stopped {
    Blocked(Blocked),
    Send(SendError),
    Save(anyhow::Error),
}

#[derive(Debug, Default)]
pub struct SendResult {
    /// Number of drafts acknowledged as sent, excluding the summary.
    pub sent: usize,
    pub reviews_sent: usize,
    /// GitHub IDs from acknowledged writes, for filtering the next refresh notice.
    pub review_ids: Vec<u64>,
    pub reply_ids: Vec<String>,
    pub unsendable: Vec<String>,
    pub stopped: Option<Stopped>,
    pub rejected_commit: Option<String>,
    pub unconfirmed_save_error: Option<anyhow::Error>,
    pub drafts_saved: bool,
}

fn other(error: anyhow::Error) -> Stopped {
    Stopped::Send(SendError::Other(anyhow::anyhow!(
        "{}",
        redact(&format!("{error:#}"))
    )))
}

enum PostKind {
    Reply,
    Review { carries_summary: bool },
}

struct ConfirmationContext<'a> {
    baseline: Option<&'a CommentBaseline>,
    acknowledged: &'a AcknowledgedPosts,
}

fn record_send_error(
    error: SendError,
    drafts: &mut Drafts,
    ids: &[String],
    started: SystemTime,
    context: ConfirmationContext<'_>,
    kind: PostKind,
    result: &mut SendResult,
) -> Stopped {
    let carries_summary = matches!(
        kind,
        PostKind::Review {
            carries_summary: true
        }
    );
    if matches!(error, SendError::Unknown { .. }) && (!ids.is_empty() || carries_summary) {
        match drafts
            .mark_send_unconfirmed(
                ids,
                started,
                context.baseline,
                matches!(kind, PostKind::Review { .. }),
                context.acknowledged,
            )
            .and_then(|()| {
                if carries_summary {
                    drafts.mark_review_unconfirmed(ids, started, context.baseline)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| drafts.save().or_else(|_| drafts.save()))
        {
            Ok(()) => result.drafts_saved = true,
            Err(save_error) => result.unconfirmed_save_error = Some(save_error),
        }
    }
    Stopped::Send(error)
}

/// Read the live state, pin the versions in the plan, and save after every
/// acknowledged request. The caller reloads GitHub comments after the attempt.
pub fn send(
    sink: &dyn ReviewSink,
    drafts: &mut Drafts,
    selection: &SendSelection<'_>,
    review: &Review<'_>,
    attempted: &mut HashSet<String>,
) -> SendResult {
    let mut result = SendResult::default();
    result.stopped = execute(sink, drafts, selection, review, attempted, &mut result).err();
    result
}

fn execute(
    sink: &dyn ReviewSink,
    drafts: &mut Drafts,
    selection: &SendSelection<'_>,
    review: &Review<'_>,
    attempted: &mut HashSet<String>,
    result: &mut SendResult,
) -> Result<(), Stopped> {
    drafts.ensure_writable().map_err(Stopped::Save)?;
    let keep_unconfirmed_review = drafts.review_is_unconfirmed();
    let pr = drafts.pr().clone();
    let preflight = sink.preflight(&pr).map_err(other)?;
    let plan = plan_send(drafts, selection, &preflight).map_err(Stopped::Blocked)?;
    let selection = &selection.without_unconfirmed_review(drafts);
    result.unsendable = plan.unsendable;
    if preflight.head != selection.loaded_head {
        match sink.compare(&pr, selection.loaded_head, &preflight.head) {
            Ok(CompareStatus::Descendant) => {}
            Ok(CompareStatus::NotDescendant) => {
                return Err(Stopped::Blocked(Blocked::HeadMoved));
            }
            // A failed lookup says nothing about the history; do not claim a push.
            Err(error) => return Err(other(error)),
        }
    }
    if selection.event == ReviewEvent::RequestChanges && selection.summary.trim().is_empty() {
        return Err(Stopped::Blocked(Blocked::EmptySummary));
    }
    retain_versions(
        plan.steps.iter().filter_map(|step| match step {
            Step::Review { commit, .. } => Some(commit.as_str()),
            Step::Reply { .. } => None,
        }),
        review,
        attempted,
    );

    let mut summary_saved = false;
    let mut acknowledged = AcknowledgedPosts::default();
    for step in plan.steps {
        if matches!(
            &step,
            Step::Review {
                event: ReviewEvent::Approve | ReviewEvent::RequestChanges,
                ..
            }
        ) {
            let current = sink.preflight(&pr).map_err(other)?;
            check(&current, selection).map_err(Stopped::Blocked)?;
        }
        if !summary_saved {
            // Save only once we are about to make the first mutation. Keep it
            // available if a reply or an earlier review fails.
            if !keep_unconfirmed_review {
                if selection.summary.trim().is_empty() && selection.event == ReviewEvent::Comment {
                    if drafts.review_body().is_some() {
                        drafts.clear_review();
                        drafts.save().map_err(Stopped::Save)?;
                        result.drafts_saved = true;
                    }
                } else {
                    drafts.set_review(selection.summary, selection.event);
                    drafts.save().map_err(Stopped::Save)?;
                    result.drafts_saved = true;
                }
            }
            summary_saved = true;
        }
        let started = SystemTime::now();
        match step {
            Step::Reply { id, reply_to, body } => {
                let reply_node_id = sink.reply(&pr, reply_to, &body).map_err(|error| {
                    record_send_error(
                        error,
                        drafts,
                        std::slice::from_ref(&id),
                        started,
                        ConfirmationContext {
                            baseline: selection.comment_baseline,
                            acknowledged: &acknowledged,
                        },
                        PostKind::Reply,
                        result,
                    )
                })?;
                result.sent += 1;
                if let Some(node_id) = reply_node_id {
                    result.reply_ids.push(node_id.clone());
                    acknowledged.ids.replies.push(node_id);
                    drafts.remove(&id);
                } else {
                    acknowledged.without_ids.extend(drafts.take(&id));
                }
            }
            Step::Review {
                commit,
                event,
                body,
                comments,
                ids,
                carries_summary,
            } => {
                let review_database_id = match sink.submit(&pr, &commit, event, &body, &comments) {
                    Ok(id) => id,
                    Err(error) => {
                        if matches!(error, SendError::Rejected { status: 422, .. }) {
                            result.rejected_commit = Some(commit);
                            if sink.preflight(&pr).is_ok_and(|state| state.pending_review) {
                                return Err(Stopped::Blocked(Blocked::PendingReview));
                            }
                        }
                        return Err(record_send_error(
                            error,
                            drafts,
                            &ids,
                            started,
                            ConfirmationContext {
                                baseline: selection.comment_baseline,
                                acknowledged: &acknowledged,
                            },
                            PostKind::Review {
                                carries_summary: carries_summary && !keep_unconfirmed_review,
                            },
                            result,
                        ));
                    }
                };
                result.reviews_sent += 1;
                result.sent += ids.len();
                if let Some(review_id) = review_database_id {
                    result.review_ids.push(review_id);
                    acknowledged.ids.reviews.push(review_id);
                }
                for id in ids {
                    let draft = drafts.take(&id);
                    if review_database_id.is_none() {
                        acknowledged.without_ids.extend(draft);
                    }
                }
                if carries_summary && !keep_unconfirmed_review {
                    drafts.clear_review();
                }
            }
        }
        // The request is acknowledged: a transient write failure must not leave the
        // sent draft in the file, where a reopened window would send it again.
        if drafts.save().is_err() {
            drafts.save().map_err(Stopped::Save)?;
        }
        result.drafts_saved = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Dirs;
    use crate::pr::PrRef;
    use std::fs;

    #[test]
    fn a_failed_save_does_not_turn_unknown_into_a_definite_failure() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            config: temp.path().join("config"),
            cache: temp.path().join("cache"),
            state: temp.path().join("state"),
        };
        let pr = PrRef {
            host: "github.com".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            number: 1,
        };
        let mut drafts = Drafts::load(&dirs, &pr).unwrap();
        drafts.set_review("", ReviewEvent::Approve);
        drafts.save().unwrap();
        let path = Drafts::path(&dirs, &pr);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let mut result = SendResult::default();
        let stopped = record_send_error(
            SendError::Unknown {
                message: "lost response".into(),
            },
            &mut drafts,
            &[],
            SystemTime::now(),
            ConfirmationContext {
                baseline: None,
                acknowledged: &AcknowledgedPosts::default(),
            },
            PostKind::Review {
                carries_summary: true,
            },
            &mut result,
        );
        assert!(matches!(stopped, Stopped::Send(SendError::Unknown { .. })));
        assert!(result.unconfirmed_save_error.is_some());
        assert!(drafts.review_is_unconfirmed());
    }
}
