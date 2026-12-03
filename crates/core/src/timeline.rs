//! Locally available PR history and the versions kept by review marks.
use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};

use crate::i18n::{t, t_args};
use crate::marks::{Mark, Marks};
use crate::pr::is_oid;
use crate::proc::Runner;
use crate::repo::{Git, Repo};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitState {
    Current,
    Gone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    pub subject: String,
    pub state: CommitState,
    pub viewed: usize,
    pub available: bool,
    pub rebased_onto_main: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineEntry {
    Base { merge_base: String },
    Commit(Commit),
}

#[derive(Debug)]
pub struct Timeline {
    pub entries: Vec<TimelineEntry>,
    gone_ancestors: BTreeMap<String, HashSet<String>>,
}

impl Timeline {
    pub fn build(
        runner: &Runner,
        git: &Git,
        repo: &Repo,
        base_oid: &str,
        head: &str,
        marks: &Marks,
    ) -> Result<Self> {
        for oid in [base_oid, head] {
            ensure!(is_oid(oid), t_args("pr.invalid_commit", &[("sha", &oid)]));
        }
        let merge_base = repo.merge_base(runner, git, base_oid, head)?;
        let range = format!("{merge_base}..{head}");
        let out = runner.run(&repo.git(git, "git rev-list").args([
            "rev-list",
            "--reverse",
            "--topo-order",
            "--no-commit-header",
            "--encoding=UTF-8",
            "--format=%H%x00%s",
            &range,
            "--",
        ]))?;

        let mut marked: BTreeMap<&str, Vec<&Mark>> = BTreeMap::new();
        for mark in marks.iter() {
            marked.entry(&mark.head).or_default().push(mark);
        }
        let mut entries = vec![TimelineEntry::Base {
            merge_base: merge_base.clone(),
        }];
        for line in String::from_utf8_lossy(&out).lines() {
            let (sha, subject) = line
                .split_once('\0')
                .with_context(|| t("timeline.invalid_entry"))?;
            let viewed = marked.remove(sha).map_or(0, |marks| marks.len());
            entries.push(TimelineEntry::Commit(Commit {
                sha: sha.into(),
                subject: subject.into(),
                state: CommitState::Current,
                viewed,
                available: true,
                rebased_onto_main: false,
            }));
        }

        // Marks reachable through the merge-base are outside the displayed PR range.
        let mut gone: Vec<_> = marked
            .into_iter()
            .filter(|(sha, _)| !is_oid(sha) || !repo.contains(runner, git, sha, head))
            .collect();
        for (_, marks) in &mut gone {
            marks.sort_by_key(|&mark| mark.viewed_at.as_str());
        }
        // Position a gone version by the earliest mark still saved for it.
        gone.sort_by_key(|(sha, marks)| {
            let first = marks[0];
            (first.viewed_at.as_str(), *sha)
        });

        let mut gone_ancestors = BTreeMap::new();
        for (sha, marks) in gone {
            let subject = if is_oid(sha) {
                runner
                    .run(&repo.git(git, "git log").args([
                        "log",
                        "-1",
                        "--no-walk",
                        "--no-show-signature",
                        "--encoding=UTF-8",
                        "--format=%s",
                        sha,
                        "--",
                    ]))
                    .ok()
            } else {
                None
            };
            let available = subject.is_some();
            let old_base = if available {
                repo.merge_base(runner, git, base_oid, sha).ok()
            } else {
                marks
                    .iter()
                    .rev()
                    .find_map(|mark| mark.merge_base.as_deref())
                    .map(str::to_owned)
            };
            let mut ancestors: HashSet<String> = if available {
                runner
                    .run(&repo.git(git, "git rev-list").args(["rev-list", sha, "--"]))
                    .ok()
                    .map(|out| {
                        String::from_utf8_lossy(&out)
                            .lines()
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                HashSet::new()
            };
            ancestors.insert(sha.into());
            gone_ancestors.insert(sha.into(), ancestors);
            entries.push(TimelineEntry::Commit(Commit {
                sha: sha.into(),
                subject: subject.map_or_else(String::new, |out| {
                    String::from_utf8_lossy(&out).trim_end_matches('\n').into()
                }),
                state: CommitState::Gone,
                viewed: marks.len(),
                available,
                rebased_onto_main: old_base.is_some_and(|base| base != merge_base),
            }));
        }
        Ok(Self {
            entries,
            gone_ancestors,
        })
    }

    /// The current branch uses the prefix through `sha` in timeline order.
    /// A gone version uses its local Git ancestry, or just itself if unavailable.
    pub fn ancestors_of(&self, sha: &str) -> HashSet<&str> {
        if let Some(ancestors) = self.gone_ancestors.get(sha) {
            return ancestors.iter().map(String::as_str).collect();
        }
        let mut ancestors = HashSet::new();
        for entry in &self.entries {
            if let TimelineEntry::Commit(commit) = entry {
                ancestors.insert(commit.sha.as_str());
                if commit.sha == sha {
                    return ancestors;
                }
            }
        }
        HashSet::new()
    }
}
