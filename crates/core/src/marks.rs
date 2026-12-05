//! Local "viewed" marks, kept across changes to the PR (docs/design.md「6. データ」).
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::config::Dirs;
use crate::hunk::HunkSpan;
use crate::i18n::{t, t_args};
use crate::pr::{PrRef, is_oid};
use crate::proc::Runner;
use crate::repo::{Git, Repo, lock_file, lock_matches, mark_ref};

const VERSION: u32 = 1;

/// The identity that survives movement and context changes in a patch.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct MarkId {
    path: String,
    key: String,
    occurrence: u32,
}

/// A hunk's identity and the current number of hunks with the same key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkTarget {
    id: MarkId,
    count: u32,
}

impl MarkTarget {
    pub fn new(path: &str, span: &HunkSpan) -> Self {
        Self {
            id: MarkId {
                path: path.into(),
                key: span.key.clone(),
                occurrence: span.occurrence,
            },
            count: span.count,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mark {
    #[serde(flatten)]
    id: MarkId,
    pub count: u32,
    pub viewed_at: String,
    pub head: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Mark {
    pub fn path(&self) -> &str {
        &self.id.path
    }

    pub fn key(&self) -> &str {
        &self.id.key
    }

    pub fn occurrence(&self) -> u32 {
        self.id.occurrence
    }
}

type Entries = BTreeMap<(MarkId, String), Mark>;

/// A saved mark whose identity or count did not carry over to the current hunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UncarriedMark<'a> {
    pub key: &'a str,
    pub occurrence: u32,
    pub viewed_at: &'a str,
    pub head: &'a str,
    pub merge_base: Option<&'a str>,
}

#[derive(Deserialize, Serialize)]
struct Document<M> {
    version: u32,
    pr: PrRef,
    marks: M,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub viewed: usize,
    pub total: usize,
}

/// Counts marks for a file's current hunk spans, excluding any older spans.
pub fn progress(marks: &Marks, path: &str, hunks: &[HunkSpan]) -> Progress {
    Progress {
        viewed: hunks
            .iter()
            .filter(|span| marks.is_viewed(&MarkTarget::new(path, span)))
            .count(),
        total: hunks.len(),
    }
}

/// A snapshot for one PR. Each update merges one edit into the current file under a lock.
#[derive(Clone, Debug)]
pub struct Marks {
    dirs: Dirs,
    path: PathBuf,
    pr: PrRef,
    entries: Entries,
}

impl Marks {
    pub(crate) fn root(dirs: &Dirs) -> PathBuf {
        dirs.state.join("marks")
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
        let mut marks = Self {
            dirs: dirs.clone(),
            path: Self::path(dirs, &pr),
            pr,
            entries: BTreeMap::new(),
        };
        marks.reload()?;
        Ok(marks)
    }

    pub(crate) fn heads(&self) -> impl Iterator<Item = &str> {
        self.iter().map(|mark| mark.head.as_str())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Mark> {
        self.entries.values()
    }

    pub fn is_viewed(&self, target: &MarkTarget) -> bool {
        self.matching(target).next().is_some()
    }

    /// All saved versions whose mark matches the hunk's identity and count.
    pub fn viewed_heads(&self, target: &MarkTarget) -> Vec<(&str, &str)> {
        self.matching(target)
            .map(|mark| (mark.head.as_str(), mark.viewed_at.as_str()))
            .collect()
    }

    fn matching(&self, target: &MarkTarget) -> impl Iterator<Item = &Mark> {
        self.entries
            .range((target.id.clone(), String::new())..)
            .map(|(_, mark)| mark)
            .take_while(move |mark| mark.id == target.id)
            .filter(move |mark| mark.count == target.count)
    }

    pub fn count_at(&self, head: &str) -> usize {
        self.marks_at(head).count()
    }

    pub fn marks_at(&self, head: &str) -> impl Iterator<Item = &Mark> {
        self.iter().filter(move |mark| mark.head == head)
    }

    pub fn uncarried(&self, path: &str, hunks: &[HunkSpan]) -> Vec<UncarriedMark<'_>> {
        let counts: BTreeMap<_, _> = hunks
            .iter()
            .map(|span| ((span.key.as_str(), span.occurrence), span.count))
            .collect();
        self.at_path(path)
            .filter(|mark| counts.get(&(mark.key(), mark.occurrence())) != Some(&mark.count))
            .map(|mark| UncarriedMark {
                key: mark.key(),
                occurrence: mark.occurrence(),
                viewed_at: &mark.viewed_at,
                head: &mark.head,
                merge_base: mark.merge_base.as_deref(),
            })
            .collect()
    }

    /// Whether the saved review has any mark at this path, including older hunks.
    pub fn has_path(&self, path: &str) -> bool {
        self.at_path(path).next().is_some()
    }

    fn at_path(&self, path: &str) -> impl Iterator<Item = &Mark> {
        let first = MarkId {
            path: path.into(),
            key: String::new(),
            occurrence: 0,
        };
        self.entries
            .range((first, String::new())..)
            .map(|(_, mark)| mark)
            .take_while(move |mark| mark.path() == path)
    }

    pub fn reload(&mut self) -> Result<()> {
        self.entries = self.read()?;
        Ok(())
    }

    fn read(&self) -> Result<Entries> {
        let read = || {
            let bytes = match fs::read(&self.path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
                Err(e) => return Err(e.into()),
            };
            let doc: Document<Vec<Mark>> = serde_json::from_slice(&bytes)?;
            ensure!(
                doc.version == VERSION,
                t_args("marks.invalid_version", &[("version", &doc.version)])
            );
            ensure!(doc.pr == self.pr, t("marks.wrong_pr"));
            let mut entries = BTreeMap::new();
            for mark in doc.marks {
                ensure!(
                    entries
                        .insert((mark.id.clone(), mark.head.clone()), mark)
                        .is_none(),
                    t("marks.duplicate")
                );
            }
            Ok(entries)
        };
        read().with_context(|| t_args("marks.read", &[("path", &self.path.display())]))
    }

    pub fn set(
        &mut self,
        runner: &Runner,
        git: &Git,
        target: MarkTarget,
        viewed: bool,
        head: &str,
        merge_base: &str,
    ) -> Result<()> {
        let _cache = if viewed {
            let git_dir = Repo::path(&self.dirs, &self.pr);
            // ref と印がそろうまで、キャッシュの掃除を止める。
            let lock = Repo::cache_exists(&self.dirs, &git_dir).and_then(|exists| {
                if exists {
                    Repo::try_cache_lock(&git_dir)
                } else {
                    Ok(None)
                }
            });
            match lock {
                Ok(Some(lock)) => {
                    let saved = Repo::cache_exists(&self.dirs, &git_dir).and_then(|exists| {
                        ensure!(exists && is_oid(head), t("marks.retain_head"));
                        let reference = mark_ref(self.pr.number, head);
                        if fs::read_to_string(git_dir.join(&reference))
                            .is_ok_and(|contents| contents.trim_end() == head)
                        {
                            return Ok(());
                        }
                        runner.run(&git.local("git update-ref", Some(&git_dir)).args([
                            "update-ref",
                            "--no-deref",
                            &reference,
                            head,
                        ]))?;
                        Ok(())
                    });
                    if saved.is_err() {
                        runner.warn(t("marks.retain_cached_head"));
                    }
                    Some(lock)
                }
                Ok(None) | Err(_) => {
                    runner.warn(t("marks.retain_cached_head"));
                    None
                }
            }
        } else {
            None
        };
        self.update(target, viewed, head, merge_base)
            .with_context(|| t_args("marks.save", &[("path", &self.path.display())]))
    }

    fn update(
        &mut self,
        MarkTarget { id, count }: MarkTarget,
        viewed: bool,
        head: &str,
        merge_base: &str,
    ) -> Result<()> {
        fs::create_dir_all(self.path.parent().unwrap())?;
        let lock_path = self.path.with_extension("lock");
        let _lock = loop {
            let file = match lock_file(&lock_path, true) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    match lock_file(&lock_path, false) {
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        result => result?,
                    }
                }
                result => result?,
            };
            file.lock()?;
            if lock_matches(&file, &lock_path)? {
                break file;
            }
        };
        let mut entries = self.read()?;
        if viewed {
            let entry = (id.clone(), head.to_owned());
            let extra = entries
                .remove(&entry)
                .map_or_else(BTreeMap::new, |mark| mark.extra);
            let mark = Mark {
                id,
                count,
                viewed_at: timestamp(SystemTime::now())?,
                head: head.into(),
                merge_base: Some(merge_base.into()),
                extra,
            };
            entries.insert(entry, mark);
        } else {
            entries.retain(|_, mark| mark.id != id || mark.count != count);
        }
        let doc = Document {
            version: VERSION,
            pr: self.pr.clone(),
            marks: entries.values().collect::<Vec<_>>(),
        };
        let temporary = self.path.with_extension("tmp");
        // The lock covers this name too. A killed writer can leave its temporary file here.
        match fs::remove_file(&temporary) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let mut file = File::create_new(&temporary)?;
        serde_json::to_writer_pretty(&mut file, &doc)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, &self.path)?;
        self.entries = entries;
        Ok(())
    }
}

pub(crate) fn timestamp(time: SystemTime) -> Result<String> {
    let seconds = time.duration_since(UNIX_EPOCH)?.as_secs();
    let (days, clock) = (seconds / 86_400, seconds % 86_400);
    // The Gregorian calendar repeats every 400 years, even starting with 1970.
    let mut year = 1970 + 400 * (days / 146_097);
    let mut day = days % 146_097;
    let leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    while day >= 365 + u64::from(leap(year)) {
        day -= 365 + u64::from(leap(year));
        year += 1;
    }
    ensure!(year <= 9999, t("marks.time_range"));
    let mut month = 1;
    for length in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    Ok(format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        day + 1,
        clock / 3600,
        clock / 60 % 60,
        clock % 60,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn setup() -> (tempfile::TempDir, Dirs, PrRef) {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            config: tmp.path().join("config"),
            cache: tmp.path().join("cache"),
            state: tmp.path().join("state"),
        };
        let pr = crate::pr::parse("Example.com/O/R#1", || unreachable!()).unwrap();
        (tmp, dirs, pr)
    }

    fn span(occurrence: u32, count: u32) -> HunkSpan {
        HunkSpan {
            blocks: 0..1,
            old_start: 1,
            old_len: 1,
            new_start: 1,
            new_len: 1,
            header: String::new(),
            key: format!("sha256:{}", "a".repeat(64)),
            occurrence,
            count,
        }
    }

    fn target(occurrence: u32) -> MarkTarget {
        MarkTarget::new("f.txt", &span(occurrence, 2))
    }

    const HEAD: &str = "1111111111111111111111111111111111111111";

    const BASE: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn reads_writes_and_removes_one_mark() {
        let (_tmp, dirs, mut pr) = setup();
        pr.owner = "O".into();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        assert_eq!(
            marks.path,
            dirs.state.join("marks/example.com/o/r/pr-1.json")
        );
        assert!(!marks.is_viewed(&target(0)));
        marks.update(target(0), true, HEAD, BASE).unwrap();
        marks.update(target(1), true, HEAD, BASE).unwrap();
        let text = fs::read_to_string(&marks.path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["pr"]["owner"], "o");
        assert_eq!(doc["marks"][0]["head"], HEAD);
        assert_eq!(doc["marks"][0]["key"], span(0, 2).key);
        assert_eq!(doc["marks"][0]["path"], "f.txt");
        assert_eq!(doc["marks"][0]["occurrence"], 0);
        assert_eq!(doc["marks"][0]["count"], 2);
        assert!(doc["marks"][0]["viewedAt"].as_str().unwrap().ends_with('Z'));
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        assert!(marks.is_viewed(&target(0)));
        let hunks = [span(0, 2), span(1, 2)];
        assert_eq!(
            progress(&marks, "f.txt", &hunks),
            Progress {
                viewed: 2,
                total: 2
            }
        );
        assert_eq!(progress(&marks, "other.txt", &hunks).viewed, 0);
        marks.update(target(0), false, HEAD, BASE).unwrap();
        let marks = Marks::load(&dirs, &pr).unwrap();
        assert!(!marks.is_viewed(&target(0)));
        assert!(marks.is_viewed(&target(1)));
    }

    #[test]
    fn unmarks_matching_counts_across_versions() {
        let (_tmp, dirs, pr) = setup();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        let displayed = "3333333333333333333333333333333333333333";
        let other_count = MarkTarget::new("f.txt", &span(0, 1));
        marks.update(target(0), true, HEAD, BASE).unwrap();
        marks.update(target(0), true, BASE, BASE).unwrap();
        marks
            .update(other_count.clone(), true, displayed, BASE)
            .unwrap();
        marks.update(target(1), true, HEAD, BASE).unwrap();

        let hunks = [span(0, 2), span(1, 2)];
        assert_eq!(progress(&marks, "f.txt", &hunks).viewed, 2);
        marks.update(target(0), false, displayed, BASE).unwrap();
        let marks = Marks::load(&dirs, &pr).unwrap();
        assert_eq!(progress(&marks, "f.txt", &hunks).viewed, 1);
        assert!(marks.is_viewed(&target(1)));
        assert!(marks.is_viewed(&other_count));
    }

    #[test]
    fn keeps_unknown_fields_and_updates_the_merge_base() {
        let (_tmp, dirs, pr) = setup();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        marks.update(target(0), true, HEAD, BASE).unwrap();
        let mut doc: serde_json::Value =
            serde_json::from_slice(&fs::read(&marks.path).unwrap()).unwrap();
        let mark = doc["marks"][0].as_object_mut().unwrap();
        assert_eq!(mark.remove("mergeBase").unwrap(), BASE);
        mark.insert("future".into(), serde_json::json!({"details": [1, 2]}));
        fs::write(&marks.path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let mut marks = Marks::load(&dirs, &pr).unwrap();
        assert_eq!(marks.entries[&(target(0).id, HEAD.into())].merge_base, None);
        marks.update(target(1), true, HEAD, BASE).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&marks.path).unwrap()).unwrap();
        assert!(saved["marks"][0].get("mergeBase").is_none());
        assert_eq!(
            saved["marks"][0]["future"],
            serde_json::json!({"details": [1, 2]})
        );

        marks.update(target(0), true, HEAD, BASE).unwrap();
        marks.update(target(0), true, HEAD, HEAD).unwrap();
        marks.reload().unwrap();
        let mark = &marks.entries[&(target(0).id, HEAD.into())];
        assert_eq!(mark.merge_base.as_deref(), Some(HEAD));
        assert_eq!(mark.extra["future"], serde_json::json!({"details": [1, 2]}));
    }

    #[test]
    fn a_count_mismatch_keeps_the_old_mark_until_replaced() {
        let (_tmp, dirs, pr) = setup();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        let old = MarkTarget::new("f.txt", &span(0, 1));
        let current = [span(0, 2), span(1, 2)];
        marks.update(old.clone(), true, HEAD, BASE).unwrap();
        marks
            .update(MarkTarget::new("other.txt", &span(0, 1)), true, HEAD, BASE)
            .unwrap();

        let mut marks = Marks::load(&dirs, &pr).unwrap();
        assert!(marks.is_viewed(&old));
        assert!(!marks.is_viewed(&target(0)));
        assert_eq!(progress(&marks, "f.txt", &current).viewed, 0);

        marks.update(target(0), true, HEAD, BASE).unwrap();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        assert!(!marks.is_viewed(&old));
        assert!(marks.is_viewed(&target(0)));
        assert_eq!(progress(&marks, "f.txt", &current).viewed, 1);
        marks.update(target(0), false, HEAD, BASE).unwrap();
        assert!(!Marks::load(&dirs, &pr).unwrap().is_viewed(&target(0)));
    }

    #[test]
    fn leaves_bad_files_alone() {
        let (_tmp, dirs, pr) = setup();
        let mut marks = Marks::load(&dirs, &pr).unwrap();
        fs::create_dir_all(marks.path.parent().unwrap()).unwrap();
        for bad in [
            "{",
            r#"{"version":2,"pr":{"host":"example.com","owner":"o","repo":"r","number":1},"marks":[]}"#,
            r#"{"version":1,"pr":{"host":"example.com","owner":"o","repo":"r","number":2},"marks":[]}"#,
            r#"{"version":1,"pr":{"host":"example.com","owner":"o","repo":"r","number":1},"marks":[{"path":"f.txt","key":"sha256:abc","occurrence":0,"viewedAt":"2026-11-29T10:00:00Z","head":"abc"}]}"#,
        ] {
            fs::write(&marks.path, bad).unwrap();
            assert!(Marks::load(&dirs, &pr).is_err());
            assert!(marks.update(target(0), true, HEAD, BASE).is_err());
            assert_eq!(fs::read_to_string(&marks.path).unwrap(), bad);
        }
        fs::remove_file(&marks.path).unwrap();
        fs::create_dir(&marks.path).unwrap();
        assert!(Marks::load(&dirs, &pr).is_err());
        assert!(marks.update(target(0), true, HEAD, BASE).is_err());
        assert!(marks.path.is_dir());
    }

    #[test]
    fn merges_edits_from_separate_windows_and_recovers_a_temporary_file() {
        let (_tmp, dirs, pr) = setup();
        let mut a = Marks::load(&dirs, &pr).unwrap();
        let mut b = Marks::load(&dirs, &pr).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| a.update(target(0), true, HEAD, BASE).unwrap());
            scope.spawn(|| b.update(target(1), true, HEAD, BASE).unwrap());
        });
        let both = Marks::load(&dirs, &pr).unwrap();
        assert!(both.is_viewed(&target(0)));
        assert!(both.is_viewed(&target(1)));
        fs::write(a.path.with_extension("tmp"), "{").unwrap();
        a.update(target(0), false, HEAD, BASE).unwrap();
        assert!(a.is_viewed(&target(1)));
        assert!(!a.is_viewed(&target(0)));
    }

    #[test]
    fn checks_pr_path_components() {
        let (_tmp, dirs, pr) = setup();
        for bad in ["..", ".", "a/b", "/tmp"] {
            let pr = PrRef {
                repo: bad.into(),
                ..pr.clone()
            };
            assert!(Marks::load(&dirs, &pr).is_err());
        }
        let pr = crate::pr::parse("o/r..r#1", || unreachable!()).unwrap();
        let marks = Marks::load(&dirs, &pr).unwrap();
        assert!(marks.path.ends_with("o/r..r/pr-1.json"));
    }

    #[test]
    fn writes_rfc3339_utc_to_the_second() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_827_696, "2000-02-29T12:34:56Z"),
            (1_795_946_400, "2026-11-29T10:00:00Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(
                timestamp(UNIX_EPOCH + Duration::new(seconds, 999)).unwrap(),
                expected
            );
        }
    }
}
