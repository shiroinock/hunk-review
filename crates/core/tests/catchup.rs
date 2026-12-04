use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hunk_review_core::catchup::{HunkState, classify};
use hunk_review_core::config::Dirs;
use hunk_review_core::hunk::{FileChange, Layout};
use hunk_review_core::interdiff::{CompareFrom, Note, PreviousVersion, Review};
use hunk_review_core::marks::{MarkTarget, Marks};
use hunk_review_core::pr::PrRef;
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::{FetchVia, Git, Repo};
use hunk_review_core::session::{FileView, load_file};
use hunk_review_core::space::{self, Commit, SpaceTarget};
use hunk_review_core::timeline::Timeline;

const PATH: &str = "f.txt";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
    String::from_utf8(out.stdout).unwrap().trim().into()
}

struct Fixture {
    tmp: tempfile::TempDir,
    source: PathBuf,
    origin: PathBuf,
    url: String,
    dirs: Dirs,
    runner: Runner,
    git: Git,
    repo: Repo,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let origin = tmp.path().join("origin.git");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "--quiet"]);
        git(
            &source,
            &["init", "--bare", "--quiet", origin.to_str().unwrap()],
        );
        let url = url::Url::from_file_path(&origin).unwrap().to_string();
        let dirs = Dirs {
            config: tmp.path().join("config"),
            cache: tmp.path().join("cache"),
            state: tmp.path().join("state"),
        };
        let runner = Runner::new(&dirs).unwrap();
        let git = Git::new(&runner).unwrap();
        let repo = Repo::ensure(&runner, &git, &Repo::path(&dirs, &Self::pr())).unwrap();
        Self {
            tmp,
            source,
            origin,
            url,
            dirs,
            runner,
            git,
            repo,
        }
    }

    fn pr() -> PrRef {
        PrRef {
            host: "example.com".into(),
            owner: "o".into(),
            repo: "r".into(),
            number: 1,
        }
    }

    fn push(&self, origin: &Path, base: &str, head: &str) {
        git(
            &self.source,
            &[
                "push",
                "--quiet",
                origin.to_str().unwrap(),
                &format!("+{base}:refs/heads/main"),
                &format!("+{head}:refs/pull/1/head"),
            ],
        );
    }

    fn snapshot(&self, base: &str, head: &str) {
        self.push(&self.origin, base, head);
        self.fetch(&self.repo, &self.url);
    }

    fn fetch(&self, repo: &Repo, url: &str) {
        repo.fetch(&self.runner, &self.git, url, 1, "main", FetchVia::Anonymous)
            .unwrap();
    }

    fn commit(&self, text: &str, subject: &str) -> String {
        fs::write(self.source.join(PATH), text).unwrap();
        git(&self.source, &["add", "-A"]);
        git(&self.source, &["commit", "--quiet", "-m", subject]);
        git(&self.source, &["rev-parse", "HEAD"])
    }

    fn reset_to(&self, sha: &str) {
        git(&self.source, &["switch", "--quiet", "--detach", sha]);
    }

    fn marks(&self) -> Marks {
        Marks::load(&self.dirs, &Self::pr()).unwrap()
    }

    fn review<'a>(&'a self, base: &'a str, head: &'a str) -> Review<'a> {
        Review::new(
            &self.runner,
            &self.git,
            &self.repo,
            &self.url,
            1,
            FetchVia::Anonymous,
            head,
            base,
        )
    }

    fn timeline(&self, base: &str, head: &str, marks: &Marks) -> Timeline {
        Timeline::build(&self.runner, &self.git, &self.repo, base, head, marks).unwrap()
    }

    fn mark(&self, base: &str, head: &str, hunk: usize, marks: &mut Marks) {
        let (_, layout) = file(&self.review(base, head));
        marks
            .set(
                &self.runner,
                &self.git,
                MarkTarget::new(PATH, &layout.hunks[hunk]),
                true,
                head,
                base,
            )
            .unwrap();
    }

    fn mark_times(&self, heads: &[&str], marks: &mut Marks) {
        let saved = self.dirs.state.join("marks/example.com/o/r/pr-1.json");
        let mut doc: serde_json::Value =
            serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
        for mark in doc["marks"].as_array_mut().unwrap() {
            let time = heads
                .iter()
                .position(|head| mark["head"].as_str() == Some(*head))
                .unwrap();
            mark["viewedAt"] = serde_json::json!(format!("2026-12-04T00:00:{time:02}Z"));
        }
        fs::write(saved, serde_json::to_vec(&doc).unwrap()).unwrap();
        marks.reload().unwrap();
    }
}

fn file(review: &Review<'_>) -> (FileChange, Layout) {
    let file = review
        .repo
        .diff(review.runner, review.git, review.merge_base, review.head)
        .unwrap()
        .into_iter()
        .find(|file| file.raw.path() == PATH.as_bytes())
        .unwrap();
    let FileView::Text { layout, .. } =
        load_file(review.runner, review.git, review.repo, &file).unwrap()
    else {
        unreachable!();
    };
    (file, layout)
}

fn lines(change: impl Fn(u32) -> bool, value: char) -> String {
    (1..=40)
        .map(|i| format!("{}{i}\n", if change(i) { value } else { 'x' }))
        .collect()
}

#[test]
fn compares_from_last_pinned_and_main_at_t() {
    let f = Fixture::new();
    let original = "0\n";
    let base = f.commit(original, "0");
    let before = "1\n";
    let t1 = f.commit(before, "1");
    f.snapshot(&base, &t1);
    let mut marks = f.marks();
    f.mark(&base, &t1, 0, &mut marks);
    let after = "2\n";
    let t2 = f.commit(after, "2");
    f.snapshot(&base, &t2);
    let t3 = f.commit("3\n", "3");
    f.snapshot(&base, &t3);
    f.mark(&base, &t3, 0, &mut marks);
    f.mark_times(&[&t1, &t3], &mut marks);

    let review = f.review(&base, &t2);
    let (file, layout) = file(&review);
    let timeline = f.timeline(&base, &t3, &marks);
    let attempted = &mut HashSet::new();
    let states = classify(&review, &file, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(&states[..], [HunkState::Changed { from, gone: false, .. }] if *from == t1));
    for (source, sha, old) in [
        (CompareFrom::Last, &t1, before),
        (CompareFrom::Pinned(t1.clone()), &t1, before),
        (CompareFrom::Main, &base, original),
    ] {
        let compared = review
            .compare_from(&source, &file, &states[0], attempted)
            .unwrap()
            .unwrap();
        assert_eq!(compared.head.as_str(), sha.as_str());
        assert_eq!(compared.old.bytes.as_slice(), old.as_bytes());
        assert_eq!(compared.new.bytes.as_slice(), after.as_bytes());
        let expected = review
            .repo
            .diff(review.runner, review.git, sha, &t2)
            .unwrap();
        let FileView::Text { layout, .. } =
            load_file(review.runner, review.git, review.repo, &expected[0]).unwrap()
        else {
            unreachable!();
        };
        assert_eq!(compared.layout, layout);
    }
}

#[test]
fn compares_main_for_a_file_added_at_t() {
    let f = Fixture::new();
    git(
        &f.source,
        &["commit", "--quiet", "--allow-empty", "-m", "0"],
    );
    let base = git(&f.source, &["rev-parse", "HEAD"]);
    let head = f.commit("1\n", "1");
    f.snapshot(&base, &head);
    let review = f.review(&base, &head);
    let (file, layout) = file(&review);
    let compared = review
        .compare_from(
            &CompareFrom::Main,
            &file,
            &HunkState::Never,
            &mut HashSet::new(),
        )
        .unwrap()
        .unwrap();
    assert!(compared.old.is_empty());
    assert_eq!(compared.layout, layout);
}

#[test]
fn compares_a_force_pushed_mark_and_reports_an_unavailable_object() {
    let f = Fixture::new();
    let base = f.commit("0\n", "0");
    let gone = f.commit("1\n", "1");
    f.snapshot(&base, &gone);
    let mut marks = f.marks();
    f.mark(&base, &gone, 0, &mut marks);
    f.reset_to(&base);
    let head = f.commit("2\n", "2");
    f.snapshot(&base, &head);
    git(&f.repo.git_dir, &["gc", "--prune=now"]);

    let review = f.review(&base, &head);
    let (change, layout) = file(&review);
    let timeline = f.timeline(&base, &head, &marks);
    let attempted = &mut HashSet::new();
    let states = classify(&review, &change, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(&states[..], [HunkState::Changed { from, gone: true, .. }] if *from == gone));
    assert!(attempted.is_empty());

    let origin = f.tmp.path().join("fresh-origin.git");
    git(
        &f.source,
        &["init", "--bare", "--quiet", origin.to_str().unwrap()],
    );
    f.push(&origin, &base, &head);
    let url = url::Url::from_file_path(&origin).unwrap().to_string();
    let repo = Repo::ensure(&f.runner, &f.git, &f.tmp.path().join("fresh.git")).unwrap();
    f.fetch(&repo, &url);
    let review = Review::new(
        &f.runner,
        &f.git,
        &repo,
        &url,
        1,
        FetchVia::Anonymous,
        &head,
        &base,
    );
    let (change, layout) = file(&review);
    let timeline = Timeline::build(&f.runner, &f.git, &repo, &base, &head, &marks).unwrap();
    let states = classify(&review, &change, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(
        &states[..],
        [HunkState::Note(Note::PreviousVersionUnavailable)]
    ));
    let (diff, note) = review
        .compare_from_with_note(
            &CompareFrom::Pinned(gone.clone()),
            &change,
            &states[0],
            attempted,
        )
        .unwrap();
    assert!(diff.is_none());
    assert_eq!(note, Some(Note::PreviousVersionUnavailable));
    assert_eq!(*attempted, HashSet::from([gone]));
}

#[test]
fn limits_marks_to_ancestors_and_uses_gone_marks_for_other_hunks() {
    let f = Fixture::new();
    let base = f.commit(&lines(|_| false, '_'), "0");
    let gone = f.commit(&lines(|i| i == 5 || i == 25, 'g'), "g");
    f.snapshot(&base, &gone);
    let mut marks = f.marks();
    f.reset_to(&base);
    let t1 = f.commit(&lines(|i| i == 5, 'a'), "1");
    let t2 = f.commit(&lines(|i| i == 5 || i == 25, 'b'), "2");
    fs::write(f.source.join("another"), b"0\n").unwrap();
    let t3 = f.commit(&lines(|i| i == 5 || i == 25, 'b'), "3");
    f.snapshot(&base, &t3);
    f.mark(&base, &t3, 0, &mut marks);
    f.mark(&base, &t3, 1, &mut marks);

    let mut review = f.review(&base, &t2);
    let (file, layout) = file(&review);
    let attempted = &mut HashSet::new();
    let timeline = f.timeline(&base, &t3, &marks);
    let states = classify(&review, &file, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(&states[..], [HunkState::Never, HunkState::Never]));
    f.mark(&base, &gone, 0, &mut marks);
    f.mark(&base, &gone, 1, &mut marks);
    f.mark(&base, &t1, 0, &mut marks);
    f.mark_times(&[&t1, &gone, &t3], &mut marks);
    let timeline = f.timeline(&base, &t3, &marks);
    let states = classify(&review, &file, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(&states[..], [
        HunkState::Changed { from: first, gone: false, .. },
        HunkState::Changed { from: second, gone: true, .. },
    ] if *first == t1 && *second == gone));

    review.eligible = Some(
        timeline
            .ancestors_of(&t2)
            .into_iter()
            .map(str::to_owned)
            .collect(),
    );
    let detection = review.detect(&file, &layout, &marks, attempted).unwrap();
    assert_eq!(
        detection
            .changed
            .iter()
            .map(|h| h.previous.head.as_str())
            .collect::<Vec<_>>(),
        [t1.as_str(), gone.as_str()]
    );

    f.mark(&base, &t2, 0, &mut marks);
    f.mark_times(&[&t1, &t3, &gone, &t2], &mut marks);
    let timeline = f.timeline(&base, &t3, &marks);
    let tip = f.review(&base, &t3);
    let states = classify(&tip, &file, &layout, &marks, &timeline, attempted).unwrap();
    assert!(matches!(&states[0], HunkState::Viewed { last: Some(last) } if *last == t3));
    assert!(
        tip.compare_from(&CompareFrom::Last, &file, &states[0], attempted)
            .unwrap()
            .is_none()
    );
}

#[test]
fn timeline_uses_git_ancestry_across_a_merge() {
    let f = Fixture::new();
    let base = f.commit("base\n", "base");
    let pr = f.commit("PR\n", "PR change");
    f.reset_to(&base);
    fs::write(f.source.join("main.txt"), b"main\n").unwrap();
    let merged_main = f.commit("base\n", "main change");
    f.reset_to(&pr);
    git(
        &f.source,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "-m",
            "merge main",
            &merged_main,
        ],
    );
    let head = git(&f.source, &["rev-parse", "HEAD"]);
    f.snapshot(&base, &head);

    let timeline = f.timeline(&base, &head, &f.marks());
    assert_eq!(timeline.ancestors_of(&pr), HashSet::from([pr.as_str()]));
    assert_eq!(
        timeline.ancestors_of(&merged_main),
        HashSet::from([merged_main.as_str()])
    );
    assert_eq!(
        timeline.ancestors_of(&head),
        HashSet::from([pr.as_str(), merged_main.as_str(), head.as_str()])
    );
}

#[test]
fn marks_all_overlapping_hunks_in_the_displayed_version() {
    let f = Fixture::new();
    let base = f.commit(&lines(|_| false, '_'), "0");
    let t1 = f.commit(&lines(|i| (4..=20).contains(&i), 'a'), "1");
    let t2 = f.commit(&lines(|i| i == 5 || i == 19, 'b'), "2");
    f.snapshot(&base, &t2);
    let review = f.review(&base, &t2);
    let (_, current) = file(&review);
    let PreviousVersion::Available(compare) = review
        .diff_from(PATH.as_bytes(), &t1, &mut HashSet::new())
        .unwrap()
    else {
        unreachable!();
    };
    assert_eq!(compare.layout.hunks.len(), 1);
    assert_eq!(
        space::targets(&compare, 0, &current),
        SpaceTarget::Mark(vec![0, 1])
    );
}

#[test]
fn explains_a_change_between_versions_that_was_reverted() {
    let f = Fixture::new();
    let base = f.commit("0\n2\n", "0");
    fs::write(f.source.join("before"), b"0\n").unwrap();
    f.commit("0\n2\n", "p");
    let introduced = f.commit("0\n1\n2\n", "1");
    fs::write(f.source.join("another"), b"0\n").unwrap();
    let t1 = f.commit("0\n1\n2\n", "a");
    fs::write(f.source.join("another"), b"1\n").unwrap();
    f.commit("0\n1\n2\n", "b");
    let t2 = f.commit("0\n2\n", "2");
    f.snapshot(&base, &t2);
    let review = f.review(&base, &t2);
    let attempted = &mut HashSet::new();
    let PreviousVersion::Available(compare) =
        review.diff_from(PATH.as_bytes(), &t1, attempted).unwrap()
    else {
        unreachable!();
    };
    let files = f.repo.diff(&f.runner, &f.git, &base, &t2).unwrap();
    assert!(files.iter().all(|file| file.raw.path() != PATH.as_bytes()));
    assert_eq!(
        space::targets(&compare, 0, &Layout::default()),
        SpaceTarget::NotMarked
    );
    let reason = space::explain_not_marked(&review, PATH.as_bytes(), &t1, 1..2, attempted).unwrap();
    assert_eq!(
        reason.introduced,
        Some(Commit {
            sha: introduced,
            subject: "1".into()
        })
    );
    assert_eq!(
        reason.removed,
        Some(Commit {
            sha: t2,
            subject: "2".into()
        })
    );
}

#[test]
fn explains_removal_in_the_rebased_pr_instead_of_main() {
    let f = Fixture::new();
    let base = f.commit("0\n2\n", "base");
    let from = f.commit("0\n1\n2\n", "introduced");
    let old_head = f.commit("0\n2\n", "removed");
    f.snapshot(&base, &old_head);
    f.reset_to(&base);
    fs::write(f.source.join("main.txt"), b"advanced main\n").unwrap();
    let new_base = f.commit("0\n2\n", "advanced main");
    f.reset_to(&old_head);
    git(&f.source, &["rebase", &new_base]);
    let head = git(&f.source, &["rev-parse", "HEAD"]);
    f.snapshot(&new_base, &head);

    let reason = space::explain_not_marked(
        &f.review(&new_base, &head),
        PATH.as_bytes(),
        &from,
        1..2,
        &mut HashSet::new(),
    )
    .unwrap();
    assert_eq!(
        reason.removed,
        Some(Commit {
            sha: head,
            subject: "removed".into(),
        })
    );
}

#[test]
fn does_not_attribute_a_line_already_present_in_the_merge_base() {
    let f = Fixture::new();
    let base = f.commit("0\n1\n2\n", "base");
    fs::write(f.source.join("another"), b"0\n").unwrap();
    let from = f.commit("0\n1\n2\n", "unrelated PR change");
    let head = f.commit("0\n2\n", "removed");
    f.snapshot(&base, &head);

    let reason = space::explain_not_marked(
        &f.review(&base, &head),
        PATH.as_bytes(),
        &from,
        1..2,
        &mut HashSet::new(),
    )
    .unwrap();
    assert_eq!(reason.introduced, None);
    assert_eq!(
        reason.removed,
        Some(Commit {
            sha: head,
            subject: "removed".into(),
        })
    );
}
