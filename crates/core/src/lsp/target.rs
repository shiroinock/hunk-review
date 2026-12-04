//! Resolves definition locations without taking a path outside the worktree.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use lsp_types::{Position, Range, Uri};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::i18n::{t, t_args};

/// Paths are relative to the worktree. Line and character are zero-based, in LSP units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    InPr {
        path: PathBuf,
        line: u32,
        character: u32,
    },
    InRepo {
        path: PathBuf,
        line: u32,
        character: u32,
    },
    Dependency {
        path: PathBuf,
        line: u32,
        character: u32,
    },
    Outside {
        uri: String,
    },
}

/// Encodes an absolute path as a local file URI.
pub fn file_uri(path: &Path) -> Result<Uri> {
    Url::from_file_path(path)
        .ok()
        .and_then(|url| url.as_str().parse().ok())
        .with_context(|| t_args("lsp_target.file_uri", &[("path", &path.display())]))
}

// Keep the URI as sent so even a malformed URI can be reported as Outside.
#[derive(Deserialize)]
#[serde(untagged)]
enum Definition {
    Location {
        uri: String,
        range: Range,
    },
    Link {
        #[serde(rename = "targetUri")]
        target_uri: String,
        #[serde(rename = "targetSelectionRange")]
        target_selection_range: Range,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Response {
    One(Definition),
    Many(Vec<Definition>),
}

pub fn classify(result: Value, worktree: &Path, changed_paths: &[String]) -> Result<Vec<Target>> {
    let response: Option<Response> =
        serde_json::from_value(result).with_context(|| t("lsp_target.invalid_definition"))?;
    let definitions = match response {
        None => return Ok(Vec::new()),
        Some(Response::One(location)) => vec![location],
        Some(Response::Many(locations)) => locations,
    };
    let root = worktree.canonicalize().ok();
    Ok(definitions
        .into_iter()
        .map(|location| {
            let (uri, position) = match location {
                Definition::Location { uri, range } => (uri, range.start),
                Definition::Link {
                    target_uri,
                    target_selection_range,
                } => (target_uri, target_selection_range.start),
            };
            if let Some(target) = root
                .as_deref()
                .and_then(|root| in_worktree(&uri, position, worktree, root, changed_paths))
            {
                target
            } else {
                Target::Outside { uri }
            }
        })
        .collect())
}

fn in_worktree(
    uri: &str,
    position: Position,
    worktree: &Path,
    root: &Path,
    changed_paths: &[String],
) -> Option<Target> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let original = url.to_file_path().ok()?;
    let real = original.canonicalize().ok()?;
    let path = real.strip_prefix(root).ok()?;
    let original = original
        .strip_prefix(root)
        .or_else(|_| original.strip_prefix(worktree))
        .unwrap_or(path);
    if !real.is_file() || std::fs::File::open(&real).is_err() {
        return None;
    }
    let Position { line, character } = position;
    if dependency(path) || dependency(original) {
        Some(Target::Dependency {
            path: path.into(),
            line,
            character,
        })
    } else if changed_paths
        .iter()
        .any(|p| Path::new(p) == path || Path::new(p) == original)
    {
        Some(Target::InPr {
            path: path.into(),
            line,
            character,
        })
    } else {
        Some(Target::InRepo {
            path: path.into(),
            line,
            character,
        })
    }
}

fn dependency(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        let mut vendor = false;
        for part in parent.iter() {
            if ["node_modules", ".bundle", ".ruby-lsp"]
                .iter()
                .any(|dir| part.eq_ignore_ascii_case(OsStr::new(dir)))
                || (vendor && part.eq_ignore_ascii_case(OsStr::new("bundle")))
            {
                return true;
            }
            vendor = part.eq_ignore_ascii_case(OsStr::new("vendor"));
        }
        false
    })
}

/// 作業ツリーの中にある通常の UTF-8 ファイルを上限付きで読む。
pub fn read_worktree_text(root: &Path, path: &Path, limit: u64) -> Result<String> {
    ensure!(
        path.components().all(|c| matches!(c, Component::Normal(_))),
        t("lsp_target.outside_worktree")
    );
    let root = root.canonicalize()?;
    let real = root.join(path).canonicalize()?;
    let relative = real
        .strip_prefix(&root)
        .with_context(|| t("lsp_target.outside_worktree"))?;
    let mut components = relative.components().peekable();
    let mut dir = open(
        &root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    // 実体を確かめた後にリンクへ置き換わっても、外へ出ないよう一段ずつ開く。
    while let Some(Component::Normal(part)) = components.next() {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if components.peek().is_some() {
            dir = openat(&dir, part, flags | OFlags::DIRECTORY, Mode::empty())?;
            continue;
        }
        let file = File::from(openat(&dir, part, flags | OFlags::NONBLOCK, Mode::empty())?);
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= limit,
            t("lsp_target.not_file_or_large")
        );
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= limit, t("lsp_target.too_large"));
        return Ok(String::from_utf8(bytes)?);
    }
    anyhow::bail!(t("lsp_target.missing_file"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::{create_dir_all, write};
    use std::os::unix::fs::symlink;

    #[test]
    fn reads_only_bounded_utf8_inside_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pr");
        create_dir_all(&root).unwrap();
        write(root.join("good"), "abc").unwrap();
        write(root.join("bad"), [0xff]).unwrap();
        write(dir.path().join("outside"), "abc").unwrap();
        symlink("good", root.join("inside-link")).unwrap();
        symlink("../outside", root.join("outside-link")).unwrap();
        assert_eq!(
            read_worktree_text(&root, Path::new("good"), 3).unwrap(),
            "abc"
        );
        assert_eq!(
            read_worktree_text(&root, Path::new("inside-link"), 3).unwrap(),
            "abc"
        );
        assert!(read_worktree_text(&root, Path::new("good"), 2).is_err());
        for path in ["bad", "outside-link", "../outside", "missing", ""] {
            assert!(
                read_worktree_text(&root, Path::new(path), 3).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn classifies_locations_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pr");
        create_dir_all(root.join("lib/vendor/bundle")).unwrap();
        for path in ["a #\u{3042}.ts", "b.ts", "lib/vendor/bundle/c.rb"] {
            write(root.join(path), "").unwrap();
        }
        let outside = dir.path().join("outside.ts");
        write(&outside, "").unwrap();
        symlink(&outside, root.join("link.ts")).unwrap();
        let range = json!({
            "start": { "line": 3, "character": 8 },
            "end": { "line": 3, "character": 9 }
        });
        let loc = |path: &Path| json!({ "uri": file_uri(path).unwrap(), "range": range });
        let link = json!({
            "targetUri": file_uri(&root.join("b.ts")).unwrap(),
            "targetSelectionRange": range,
            "targetRange": {
                "start": { "line": 1, "character": 0 },
                "end": { "line": 4, "character": 0 }
            }
        });
        let result = classify(
            json!([
                loc(&root.join("a #\u{3042}.ts")), link, loc(&root.join("lib/vendor/bundle/c.rb")),
                loc(&outside), loc(&root.join("link.ts")), loc(&root.join("missing.ts")),
                { "uri": "untitled:abc", "range": range }
            ]),
            &root,
            &["a #\u{3042}.ts".into(), "lib/vendor/bundle/c.rb".into()],
        )
        .unwrap();
        assert_eq!(
            result[0],
            Target::InPr {
                path: "a #\u{3042}.ts".into(),
                line: 3,
                character: 8
            }
        );
        assert_eq!(
            result[1],
            Target::InRepo {
                path: "b.ts".into(),
                line: 3,
                character: 8
            }
        );
        assert_eq!(
            result[2],
            Target::Dependency {
                path: "lib/vendor/bundle/c.rb".into(),
                line: 3,
                character: 8
            }
        );
        assert!(
            result[3..]
                .iter()
                .all(|target| matches!(target, Target::Outside { .. }))
        );
        assert_eq!(classify(link.clone(), &root, &[]).unwrap(), result[1..2]);
        assert_eq!(classify(json!([link]), &root, &[]).unwrap(), result[1..2]);
        assert!(classify(Value::Null, &root, &[]).unwrap().is_empty());
    }

    #[test]
    fn recognizes_dependency_directories_at_any_depth() {
        for path in [
            "node_modules/a/index.js",
            "sub/vendor/bundle/a.rb",
            "Vendor/Bundle/x.rb",
            "sub/.bundle/a.rb",
            ".ruby-lsp/a.rb",
        ] {
            assert!(dependency(Path::new(path)), "{path}");
        }
        for path in ["vendor/other/bundle/a.rb", "node_modules", "bundle/a.rb"] {
            assert!(!dependency(Path::new(path)), "{path}");
        }
    }
}
