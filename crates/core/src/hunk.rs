//! The files of a diff, their `-U3` hunks, and the rows of the whole file around them
//! (docs/design.md「差分の取り方」「hunk の識別と、印の引き継ぎ」).
//!
//! The file list comes from `git diff --raw -z -M` and the hunks from one `git diff -M -U3` over
//! the whole range, split by file. The rows are built from the hunks and both versions of the
//! file in full, so every line outside the hunks is there too: hunks are the unit of the
//! "viewed" mark, never a unit of what is shown.
use std::{collections::HashMap, ops::Range};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::i18n::{t, t_args};

/// How a file changed (`git diff --raw`'s letter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Added,
    Deleted,
    Modified,
    /// Renamed, with git's similarity score.
    Renamed(u8),
    Copied(u8),
    /// The type changed (a file became a link, …).
    TypeChanged,
}

/// A git file mode, as `--raw` prints it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode(pub u32);

impl Mode {
    pub const NONE: Mode = Mode(0);
    pub const GITLINK: Mode = Mode(0o160000);
    pub fn is_gitlink(self) -> bool {
        self == Self::GITLINK
    }
}

/// One file of `git diff --raw -z`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawEntry {
    pub status: Status,
    pub old_mode: Mode,
    pub new_mode: Mode,
    /// All zeros when the file is not on that side.
    pub old_oid: String,
    pub new_oid: String,
    /// The path in base (the same as `new_path` unless renamed or copied), as git's bytes.
    pub old_path: Vec<u8>,
    pub new_path: Vec<u8>,
}

impl RawEntry {
    /// The path the file is known by: the new one, or the old one for a deleted file.
    pub fn path(&self) -> &[u8] {
        if self.status == Status::Deleted {
            &self.old_path
        } else {
            &self.new_path
        }
    }

    pub fn has_old(&self) -> bool {
        self.status != Status::Added
    }

    pub fn has_new(&self) -> bool {
        self.status != Status::Deleted
    }
}

/// Reads `git diff --raw -z --no-abbrev` (`:old new oid oid S\0path\0[path\0]`).
pub fn parse_raw(out: &[u8]) -> Result<Vec<RawEntry>> {
    let mut fields = out.split(|&b| b == 0);
    let mut entries = Vec::new();
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let meta = std::str::from_utf8(meta).with_context(|| t("hunk.invalid_raw"))?;
        let meta = meta
            .strip_prefix(':')
            .with_context(|| t("hunk.invalid_raw"))?;
        let parts: Vec<&str> = meta.split(' ').collect();
        let [old_mode, new_mode, old_oid, new_oid, status] = parts.as_slice() else {
            bail!(t_args("hunk.invalid_raw_meta", &[("meta", &meta)]));
        };
        let mode = |m: &str| {
            u32::from_str_radix(m, 8)
                .map(Mode)
                .with_context(|| t("hunk.invalid_mode"))
        };
        let score = || status[1..].parse::<u8>().unwrap_or(0);
        let status = match status.as_bytes().first() {
            Some(b'A') => Status::Added,
            Some(b'D') => Status::Deleted,
            Some(b'M') => Status::Modified,
            Some(b'T') => Status::TypeChanged,
            Some(b'R') => Status::Renamed(score()),
            Some(b'C') => Status::Copied(score()),
            _ => bail!(t_args("hunk.invalid_status", &[("status", &status)])),
        };
        let path = fields
            .next()
            .with_context(|| t("hunk.missing_path"))?
            .to_vec();
        let (old_path, new_path) = match status {
            Status::Renamed(_) | Status::Copied(_) => {
                let new = fields
                    .next()
                    .with_context(|| t("hunk.missing_path"))?
                    .to_vec();
                (path, new)
            }
            _ => (path.clone(), path),
        };
        entries.push(RawEntry {
            status,
            old_mode: mode(old_mode)?,
            new_mode: mode(new_mode)?,
            old_oid: old_oid.to_string(),
            new_oid: new_oid.to_string(),
            old_path,
            new_path,
        });
    }
    Ok(entries)
}

/// What a line of a hunk is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Del,
    Add,
}

/// One `@@ -a,b +c,d @@` and its lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    /// The lines' kinds, in the patch's order. The text is read from the files themselves.
    pub lines: Vec<LineKind>,
}

impl Hunk {
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_len, self.new_start, self.new_len
        )
    }

    /// The 0-based line in base where the hunk starts (`@@ -5,0` inserts after line 5).
    fn old_begin(&self) -> u32 {
        if self.old_len == 0 {
            self.old_start
        } else {
            self.old_start - 1
        }
    }

    fn new_begin(&self) -> u32 {
        if self.new_len == 0 {
            self.new_start
        } else {
            self.new_start - 1
        }
    }
}

/// One file's part of the patch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PatchFile {
    /// The `diff --git …` line, without the newline.
    pub header: Vec<u8>,
    pub hunks: Vec<Hunk>,
    /// `Binary files … differ` (or a `GIT binary patch`).
    pub binary: bool,
}

/// Splits `git diff -U3` into its files.
pub fn parse_patch(out: &[u8]) -> Result<Vec<PatchFile>> {
    let mut files: Vec<PatchFile> = Vec::new();
    let mut in_hunk = false;
    // Lines still expected in the current hunk, on each side.
    let (mut old_left, mut new_left) = (0u32, 0u32);
    for line in out.split(|&b| b == b'\n') {
        if old_left == 0 && new_left == 0 {
            in_hunk = false;
        }
        if in_hunk {
            let file = files.last_mut().unwrap();
            let hunk = file.hunks.last_mut().unwrap();
            let kind = match line.first() {
                Some(b' ') => LineKind::Context,
                Some(b'-') => LineKind::Del,
                Some(b'+') => LineKind::Add,
                Some(b'\\') => continue,
                // git writes an empty context line as " "; "" is a cut-off patch.
                None => bail!(t("hunk.truncated_patch")),
                _ => bail!(t_args(
                    "hunk.invalid_line",
                    &[("line", &String::from_utf8_lossy(line))]
                )),
            };
            match kind {
                LineKind::Context => {
                    ensure!(old_left > 0 && new_left > 0, t("hunk.line_count"));
                    old_left -= 1;
                    new_left -= 1;
                }
                LineKind::Del => {
                    ensure!(old_left > 0, t("hunk.line_count"));
                    old_left -= 1;
                }
                LineKind::Add => {
                    ensure!(new_left > 0, t("hunk.line_count"));
                    new_left -= 1;
                }
            }
            hunk.lines.push(kind);
            continue;
        }
        if line.starts_with(b"diff --git ") {
            files.push(PatchFile {
                header: line.to_vec(),
                ..Default::default()
            });
        } else if line.starts_with(b"@@ ") {
            let file = files
                .last_mut()
                .with_context(|| t("hunk.header_before_file"))?;
            let hunk = parse_hunk_header(line)?;
            old_left = hunk.old_len;
            new_left = hunk.new_len;
            in_hunk = old_left > 0 || new_left > 0;
            file.hunks.push(hunk);
        } else if (line.starts_with(b"Binary files ") || line == b"GIT binary patch")
            && let Some(file) = files.last_mut()
        {
            file.binary = true;
        }
    }
    ensure!(old_left == 0 && new_left == 0, t("hunk.truncated_patch"));
    Ok(files)
}

pub(crate) fn parse_hunk_header(line: &[u8]) -> Result<Hunk> {
    let text = std::str::from_utf8(line).unwrap_or("");
    let bad = || {
        t_args(
            "hunk.invalid_header",
            &[("line", &String::from_utf8_lossy(line))],
        )
    };
    let inner = text
        .strip_prefix("@@ -")
        .and_then(|t| t.split_once(" @@"))
        .map(|(t, _)| t)
        .with_context(bad)?;
    let (old, new) = inner.split_once(" +").with_context(bad)?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_len) = range(old).with_context(bad)?;
    let (new_start, new_len) = range(new).with_context(bad)?;
    Ok(Hunk {
        old_start,
        old_len,
        new_start,
        new_len,
        lines: Vec::new(),
    })
}

/// Undoes git's C-style quoting of a path (`"a/\346\227\245.txt"` → bytes). `s` starts at the
/// opening quote; returns the bytes and what follows the closing quote.
pub fn unquote(s: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut out = Vec::new();
    let mut i = 1;
    if s.first() != Some(&b'"') {
        return None;
    }
    while i < s.len() {
        match s[i] {
            b'"' => return Some((out, &s[i + 1..])),
            b'\\' => {
                let c = *s.get(i + 1)?;
                i += 2;
                out.push(match c {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'0'..=b'3' => {
                        let digits = s.get(i..i + 2)?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        i += 2;
                        (c - b'0') * 64 + (digits[0] - b'0') * 8 + (digits[1] - b'0')
                    }
                    _ => return None,
                });
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Whether `header` is `diff --git a/<old> b/<new>`, each side quoted or not.
pub fn header_matches(header: &[u8], old: &[u8], new: &[u8]) -> bool {
    let Some(rest) = header.strip_prefix(b"diff --git ") else {
        return false;
    };
    let side = |rest: &'_ [u8], prefix: &[u8], path: &[u8]| -> Option<usize> {
        let want: Vec<u8> = [prefix, path].concat();
        if rest.first() == Some(&b'"') {
            let (got, after) = unquote(rest)?;
            (got == want).then(|| rest.len() - after.len())
        } else {
            rest.starts_with(&want).then_some(want.len())
        }
    };
    let Some(a) = side(rest, b"a/", old) else {
        return false;
    };
    let Some(rest) = rest[a..].strip_prefix(b" ") else {
        return false;
    };
    side(rest, b"b/", new) == Some(rest.len())
}

/// A file of the PR: its entry in the list, and its hunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub raw: RawEntry,
    pub hunks: Vec<Hunk>,
    /// git saw it as binary.
    pub binary: bool,
}

impl FileChange {
    /// Whether a change without patch hunks needs one hunk covering the whole file.
    pub fn needs_whole_hunk(&self, contents_differ: impl FnOnce() -> bool) -> bool {
        self.hunks.is_empty() && (self.raw.status == Status::TypeChanged || contents_differ())
    }

    /// The path, for showing (invalid UTF-8 replaced).
    pub fn path(&self) -> String {
        String::from_utf8_lossy(self.raw.path()).into_owned()
    }

    pub fn old_path(&self) -> String {
        String::from_utf8_lossy(&self.raw.old_path).into_owned()
    }
}

/// Puts the patch's files on the list's. Both come from the same diff in the same order; each
/// patch header must name the entry's paths. A type change is two parts in the patch (the old
/// file deleted, the new one added) and gets no hunks of its own: its rows are made whole.
pub fn attach(raw: Vec<RawEntry>, patch: Vec<PatchFile>) -> Result<Vec<FileChange>> {
    let mut parts = patch.into_iter().peekable();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let (old, new) = match entry.status {
            Status::Added => (&entry.new_path, &entry.new_path),
            Status::Deleted => (&entry.old_path, &entry.old_path),
            _ => (&entry.old_path, &entry.new_path),
        };
        let mut mine = Vec::new();
        while let Some(part) = parts.next_if(|p| header_matches(&p.header, old, new)) {
            mine.push(part);
        }
        if mine.is_empty() {
            bail!(t_args(
                "hunk.missing_file",
                &[("path", &String::from_utf8_lossy(entry.path()))]
            ));
        }
        let binary = mine.iter().any(|p| p.binary);
        let hunks = if mine.len() == 1 {
            mine.pop().unwrap().hunks
        } else {
            Vec::new()
        };
        out.push(FileChange {
            raw: entry,
            hunks,
            binary,
        });
    }
    if let Some(left) = parts.next() {
        bail!(t_args(
            "hunk.extra_file",
            &[("header", &String::from_utf8_lossy(&left.header))]
        ));
    }
    Ok(out)
}

/// A file's text, split into lines that keep their line ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    pub bytes: Vec<u8>,
    /// Where each line starts, and the end of the text last.
    starts: Vec<usize>,
}

impl Text {
    pub fn new(bytes: Vec<u8>) -> Self {
        let mut starts = vec![0];
        starts.extend(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        );
        if *starts.last().unwrap() != bytes.len() {
            starts.push(bytes.len());
        }
        // An empty text has no lines; a text ending in "\n" has no empty last line.
        Self { bytes, starts }
    }

    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Line `i` (0-based) with its line end, as stored.
    pub fn raw(&self, i: usize) -> &[u8] {
        &self.bytes[self.starts[i]..self.starts[i + 1]]
    }

    /// Line `i` without its line ending, as stored.
    pub(crate) fn line_bytes(&self, i: usize) -> &[u8] {
        let raw = self.raw(i);
        let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
        raw.strip_suffix(b"\r").unwrap_or(raw)
    }

    /// Line `i` for showing: without `\n` or `\r\n`, invalid UTF-8 replaced.
    pub fn line(&self, i: usize) -> String {
        String::from_utf8_lossy(self.line_bytes(i)).into_owned()
    }

    /// Binary as hunk-review decides it: a NUL anywhere (`.gitattributes` is not read).
    pub fn is_binary(&self) -> bool {
        self.bytes.contains(&0)
    }

    /// The longest line, in bytes.
    pub fn longest_line(&self) -> usize {
        self.starts
            .windows(2)
            .map(|w| w[1] - w[0])
            .max()
            .unwrap_or(0)
    }
}

/// A run of the file, in 0-based lines of base (`old`) and head (`new`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// The same lines on both sides (`old.len() == new.len()`).
    Context { old: Range<u32>, new: Range<u32> },
    /// Lines taken out of base and lines put into head.
    Change { old: Range<u32>, new: Range<u32> },
}

/// A hunk inside the blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkSpan {
    /// The blocks of the hunk, its `-U3` context included.
    pub blocks: Range<usize>,
    /// The `@@ -a,b +c,d @@` numbers.
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub header: String,
    /// `sha256:` of the path and the deleted and added lines (not their line numbers).
    pub key: String,
    /// Which of the hunks with this key in the file it is, from the top.
    pub occurrence: u32,
    /// How many hunks have this key in the file, including this one.
    pub count: u32,
}

/// The whole file as runs of context and change, and the hunks among them. Both the unified
/// and the split view are made from this.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub blocks: Vec<Block>,
    pub hunks: Vec<HunkSpan>,
}

/// A row of the unified view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: LineKind,
    /// 0-based line in base (context and deleted rows).
    pub old: Option<u32>,
    /// 0-based line in head (context and added rows).
    pub new: Option<u32>,
    /// The hunk this row is inside (its context included).
    pub hunk: Option<usize>,
}

/// The key of a hunk: what it deletes and adds, byte for byte, line ends included.
pub fn hunk_key(path: &[u8], dels: &[&[u8]], adds: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    h.update(path);
    h.update([0]);
    for line in dels {
        h.update(line);
    }
    h.update([0]);
    for line in adds {
        h.update(line);
    }
    let digest = h.finalize();
    let mut out = String::from("sha256:");
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

impl Layout {
    /// Lays the hunks over both files in full. Every line of `old` and of `new` ends up in a
    /// block: the lines outside the hunks become context blocks. Fails when the hunks do not
    /// fit the files (the patch and the blobs are not of the same diff).
    pub fn build(path: &[u8], old: &Text, new: &Text, hunks: &[Hunk]) -> Result<Layout> {
        let mut blocks: Vec<Block> = Vec::new();
        let mut spans: Vec<HunkSpan> = Vec::new();
        let mut counts = HashMap::new();
        let (mut o, mut n) = (0u32, 0u32);
        let (old_len, new_len) = (old.len() as u32, new.len() as u32);
        let context = |blocks: &mut Vec<Block>, o: &mut u32, n: &mut u32, len: u32| {
            if len > 0 {
                blocks.push(Block::Context {
                    old: *o..*o + len,
                    new: *n..*n + len,
                });
                *o += len;
                *n += len;
            }
        };
        for hunk in hunks {
            let (ob, nb) = (hunk.old_begin(), hunk.new_begin());
            ensure!(
                ob >= o && nb >= n,
                t_args("hunk.order", &[("header", &hunk.header())])
            );
            ensure!(
                ob - o == nb - n,
                t_args("hunk.gap_count", &[("header", &hunk.header())])
            );
            let gap = ob - o;
            context(&mut blocks, &mut o, &mut n, gap);
            ensure!(
                ob + hunk.old_len <= old_len && nb + hunk.new_len <= new_len,
                t_args("hunk.outside_file", &[("header", &hunk.header())])
            );
            let first = blocks.len();
            let (mut dels, mut adds): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
            let mut i = 0;
            while i < hunk.lines.len() {
                let kind = hunk.lines[i];
                let run = hunk.lines[i..].iter().take_while(|k| **k == kind).count() as u32;
                match kind {
                    LineKind::Context => {
                        for k in 0..run {
                            ensure!(
                                old.raw((o + k) as usize) == new.raw((n + k) as usize),
                                t_args("hunk.context_mismatch", &[("header", &hunk.header())])
                            );
                        }
                        context(&mut blocks, &mut o, &mut n, run);
                        i += run as usize;
                    }
                    _ => {
                        // A change is the deleted lines then the added ones, as git writes them.
                        let d = hunk.lines[i..]
                            .iter()
                            .take_while(|k| **k == LineKind::Del)
                            .count() as u32;
                        let a = hunk.lines[i + d as usize..]
                            .iter()
                            .take_while(|k| **k == LineKind::Add)
                            .count() as u32;
                        dels.extend((o..o + d).map(|l| old.raw(l as usize)));
                        adds.extend((n..n + a).map(|l| new.raw(l as usize)));
                        blocks.push(Block::Change {
                            old: o..o + d,
                            new: n..n + a,
                        });
                        o += d;
                        n += a;
                        i += (d + a) as usize;
                    }
                }
            }
            ensure!(
                o == ob + hunk.old_len && n == nb + hunk.new_len,
                t_args("hunk.header_count", &[("header", &hunk.header())])
            );
            let key = hunk_key(path, &dels, &adds);
            let count = counts.entry(key.clone()).or_insert(0);
            let occurrence = *count;
            *count += 1;
            spans.push(HunkSpan {
                blocks: first..blocks.len(),
                old_start: hunk.old_start,
                old_len: hunk.old_len,
                new_start: hunk.new_start,
                new_len: hunk.new_len,
                header: hunk.header(),
                key,
                occurrence,
                count: 0,
            });
        }
        for span in &mut spans {
            span.count = counts[&span.key];
        }
        ensure!(old_len - o == new_len - n, t("hunk.trailing_count"));
        let rest = old_len - o;
        context(&mut blocks, &mut o, &mut n, rest);
        Ok(Layout {
            blocks,
            hunks: spans,
        })
    }

    /// Everything deleted and then everything added, as one hunk: for a file whose patch has no
    /// hunks of its own (a type change).
    pub fn whole(path: &[u8], old: &Text, new: &Text) -> Layout {
        let (o, n) = (old.len() as u32, new.len() as u32);
        if o == 0 && n == 0 {
            return Layout::default();
        }
        let dels: Vec<&[u8]> = (0..old.len()).map(|i| old.raw(i)).collect();
        let adds: Vec<&[u8]> = (0..new.len()).map(|i| new.raw(i)).collect();
        Layout {
            blocks: vec![Block::Change {
                old: 0..o,
                new: 0..n,
            }],
            hunks: vec![HunkSpan {
                blocks: 0..1,
                old_start: o.min(1),
                old_len: o,
                new_start: n.min(1),
                new_len: n,
                header: format!("@@ -{},{o} +{},{n} @@", o.min(1), n.min(1)),
                key: hunk_key(path, &dels, &adds),
                occurrence: 0,
                count: 1,
            }],
        }
    }

    /// The unified view: blocks one after another, a change's deleted rows before its added
    /// ones.
    pub fn rows(&self) -> Vec<Row> {
        let mut hunk_of = vec![None; self.blocks.len()];
        for (h, span) in self.hunks.iter().enumerate() {
            for slot in &mut hunk_of[span.blocks.clone()] {
                *slot = Some(h);
            }
        }
        let mut rows = Vec::new();
        for (block, hunk) in self.blocks.iter().zip(hunk_of) {
            match block {
                Block::Context { old, new } => {
                    rows.extend(old.clone().zip(new.clone()).map(|(o, n)| Row {
                        kind: LineKind::Context,
                        old: Some(o),
                        new: Some(n),
                        hunk,
                    }))
                }
                Block::Change { old, new } => {
                    rows.extend(old.clone().map(|o| Row {
                        kind: LineKind::Del,
                        old: Some(o),
                        new: None,
                        hunk,
                    }));
                    rows.extend(new.clone().map(|n| Row {
                        kind: LineKind::Add,
                        old: None,
                        new: Some(n),
                        hunk,
                    }));
                }
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_raw_entries() {
        let z = "0".repeat(40);
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let out = format!(
            ":100644 100644 {a} {b} M\0x.rb\0:000000 100644 {z} {b} A\0new\0\
             :100644 100644 {a} {b} R087\0old name\0new name\0"
        );
        let raw = parse_raw(out.as_bytes()).unwrap();
        assert_eq!(raw.len(), 3);
        assert_eq!(raw[0].status, Status::Modified);
        assert_eq!(raw[1].status, Status::Added);
        assert!(!raw[1].has_old());
        assert_eq!(raw[2].status, Status::Renamed(87));
        assert_eq!(raw[2].old_path, b"old name");
        assert_eq!(raw[2].path(), b"new name");
    }

    #[test]
    fn unquotes_paths() {
        let (path, rest) = unquote(br#""a/\346\227\245 \"x\"\t.txt" b/y"#).unwrap();
        assert_eq!(path, "a/\u{65e5} \"x\"\t.txt".as_bytes());
        assert_eq!(rest, b" b/y");
        assert!(unquote(br#""a/\9""#).is_none());
        assert!(unquote(b"\"open").is_none());
        assert!(header_matches(
            br#"diff --git "a/\346\227\245.txt" "b/\346\227\245.txt""#,
            "\u{65e5}.txt".as_bytes(),
            "\u{65e5}.txt".as_bytes(),
        ));
        assert!(header_matches(
            b"diff --git a/a b c/d b/e f",
            b"a b c/d",
            b"e f"
        ));
        assert!(!header_matches(b"diff --git a/a b/b", b"a", b"c"));
        assert!(header_matches(
            br#"diff --git a/plain "b/\346\227\245""#,
            b"plain",
            "\u{65e5}".as_bytes()
        ));
    }

    #[test]
    fn splits_the_patch_by_file() {
        let patch = b"diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n\
@@ -1,3 +1,3 @@ fn\n a\n-b\n+B\n c\n@@ -10 +10,0 @@\n-j\n\\ No newline at end of file\n\
diff --git a/bin b/bin\nBinary files a/bin and b/bin differ\n\
diff --git a/e b/e\nnew file mode 100644\nindex 0..1\n--- /dev/null\n+++ b/e\n\
@@ -0,0 +1 @@\n+@@ -1 +1 @@\n";
        let files = parse_patch(patch).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].hunks.len(), 2);
        assert_eq!(
            files[0].hunks[0].lines,
            [
                LineKind::Context,
                LineKind::Del,
                LineKind::Add,
                LineKind::Context
            ]
        );
        assert_eq!(files[0].hunks[1].header(), "@@ -10,1 +10,0 @@");
        assert!(files[1].binary);
        // A line that looks like a hunk header inside a hunk is a line.
        assert_eq!(files[2].hunks.len(), 1);
        assert_eq!(files[2].hunks[0].lines, [LineKind::Add]);
    }

    fn text(s: &str) -> Text {
        Text::new(s.as_bytes().to_vec())
    }

    #[test]
    fn text_lines_keep_their_ends() {
        let t = text("a\r\nb\nc");
        assert_eq!(t.len(), 3);
        assert_eq!(t.raw(0), b"a\r\n");
        assert_eq!(t.line(0), "a");
        assert_eq!(t.line(2), "c");
        assert_eq!(text("").len(), 0);
        assert_eq!(text("a\n").len(), 1);
        assert_eq!(text("\n").len(), 1);
        assert!(Text::new(b"a\0b".to_vec()).is_binary());
    }

    fn hunk(old: (u32, u32), new: (u32, u32), lines: &str) -> Hunk {
        Hunk {
            old_start: old.0,
            old_len: old.1,
            new_start: new.0,
            new_len: new.1,
            lines: lines
                .chars()
                .map(|c| match c {
                    ' ' => LineKind::Context,
                    '-' => LineKind::Del,
                    _ => LineKind::Add,
                })
                .collect(),
        }
    }

    /// Every line of both files is in the rows, in order, whatever the hunks.
    fn assert_whole(layout: &Layout, old: &Text, new: &Text) {
        let rows = layout.rows();
        let olds: Vec<u32> = rows.iter().filter_map(|r| r.old).collect();
        let news: Vec<u32> = rows.iter().filter_map(|r| r.new).collect();
        assert_eq!(olds, (0..old.len() as u32).collect::<Vec<_>>());
        assert_eq!(news, (0..new.len() as u32).collect::<Vec<_>>());
    }

    #[test]
    fn the_rows_hold_every_line_outside_the_hunks() {
        let old = text("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n");
        let new = text("1\n2\n3\nfour\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\nadded\n16\n");
        let hunks = [
            hunk((1, 7), (1, 7), "   -+   "),
            hunk((13, 4), (13, 5), "   + "),
        ];
        let layout = Layout::build(b"f", &old, &new, &hunks).unwrap();
        assert_whole(&layout, &old, &new);
        assert_eq!(layout.hunks.len(), 2);
        // Lines 8..12 are outside both hunks and still there, as context.
        let rows = layout.rows();
        let outside: Vec<u32> = rows
            .iter()
            .filter(|r| r.hunk.is_none())
            .filter_map(|r| r.old)
            .collect();
        assert_eq!(outside, [7, 8, 9, 10, 11]);
        let change = rows.iter().position(|r| r.kind == LineKind::Del).unwrap();
        assert_eq!((rows[change].old, rows[change + 1].new), (Some(3), Some(3)));
        assert_eq!(rows[change + 1].kind, LineKind::Add);
    }

    #[test]
    fn hunks_that_do_not_fit_are_refused() {
        let old = text("a\nb\nc\n");
        let new = text("a\nB\nc\n");
        assert!(Layout::build(b"f", &old, &new, &[hunk((2, 1), (2, 1), "-+")]).is_ok());
        // A context line that is not the same on both sides.
        assert!(Layout::build(b"f", &old, &new, &[hunk((2, 1), (2, 1), " ")]).is_err());
        assert!(Layout::build(b"f", &old, &new, &[hunk((3, 2), (3, 2), "-+")]).is_err());
    }

    #[test]
    fn new_and_deleted_files() {
        let empty = text("");
        let new = text("x\ny\n");
        let layout = Layout::build(b"f", &empty, &new, &[hunk((0, 0), (1, 2), "++")]).unwrap();
        assert_whole(&layout, &empty, &new);
        let layout = Layout::build(b"f", &new, &empty, &[hunk((1, 2), (0, 0), "--")]).unwrap();
        assert_whole(&layout, &new, &empty);
        let whole = Layout::whole(b"f", &new, &text("z\n"));
        assert_whole(&whole, &new, &text("z\n"));
        assert_eq!(whole.hunks[0].count, 1);
    }

    #[test]
    fn keys_hold_the_content_not_the_place() {
        let old = text("a\nx\nb\nc\nd\ne\nf\ng\nh\ni\nx\nj\n");
        let new = text("a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
        let hunks = [hunk((1, 3), (1, 2), " - "), hunk((10, 3), (9, 2), " - ")];
        let layout = Layout::build(b"f", &old, &new, &hunks).unwrap();
        assert_eq!(layout.hunks[0].key, layout.hunks[1].key);
        assert_eq!((layout.hunks[0].count, layout.hunks[1].count), (2, 2));
        assert_eq!(
            (layout.hunks[0].occurrence, layout.hunks[1].occurrence),
            (0, 1)
        );
        // An empty line deleted is not nothing deleted, and the line end is part of the key.
        assert_ne!(hunk_key(b"f", &[b"\n"], &[]), hunk_key(b"f", &[], &[]));
        assert_ne!(hunk_key(b"f", &[b"a"], &[]), hunk_key(b"f", &[b"a\n"], &[]));
        assert_ne!(
            hunk_key(b"f", &[b"a\n"], &[]),
            hunk_key(b"g", &[b"a\n"], &[])
        );
    }
}
