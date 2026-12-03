//! Locally available PR history and the versions kept by review marks.
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};

use crate::i18n::{t, t_args};
use crate::marks::{Mark, Marks};
use crate::pr::is_oid;
use crate::proc::{Runner, redact};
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

#[derive(Clone, Debug)]
pub struct Timeline {
    pub entries: Vec<TimelineEntry>,
    runner: Runner,
    git: Git,
    repo: Repo,
    merge_base: String,
    ancestors: RefCell<BTreeMap<String, HashSet<String>>>,
}

impl Timeline {
    pub fn build<'a>(
        runner: &Runner,
        git: &Git,
        repo: &Repo,
        base_oid: &str,
        head: &str,
        marks: impl Into<Option<&'a Marks>>,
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
        for mark in marks.into().into_iter().flat_map(Marks::iter) {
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
            runner: runner.clone(),
            git: git.clone(),
            repo: repo.clone(),
            merge_base,
            ancestors: RefCell::default(),
        })
    }

    /// The timeline commits reachable from `sha` outside the current merge-base.
    /// An unavailable version includes just itself.
    pub fn ancestors_of(&self, sha: &str) -> HashSet<&str> {
        let commits = self.entries.iter().filter_map(|entry| match entry {
            TimelineEntry::Commit(commit) => Some(commit),
            TimelineEntry::Base { .. } => None,
        });
        let Some(commit) = commits.clone().find(|commit| commit.sha == sha) else {
            return HashSet::new();
        };
        if !commit.available {
            return HashSet::from([commit.sha.as_str()]);
        }
        let mut cache = self.ancestors.borrow_mut();
        let ancestors = cache.entry(sha.into()).or_insert_with(|| {
            let exclude = format!("^{}", self.merge_base);
            self.runner
                .run(
                    &self
                        .repo
                        .git(&self.git, "git rev-list")
                        .args(["rev-list", sha, &exclude, "--"]),
                )
                .map(|out| {
                    String::from_utf8_lossy(&out)
                        .lines()
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|error| {
                    self.runner.warn(&redact(&t_args(
                        "timeline.ancestors",
                        &[("error", &format_args!("{error:#}"))],
                    )));
                    HashSet::from([sha.into()])
                })
        });
        commits
            .map(|commit| commit.sha.as_str())
            .filter(|sha| ancestors.contains(*sha))
            .collect()
    }
}
