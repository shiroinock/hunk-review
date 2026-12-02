//! Real ruby-lsp and bundler, for the stage 3 completion condition (docs/design.md「11」).
//!
//! These need `ruby-lsp`, `ruby` and `bundle` on PATH, so they skip when one is missing
//! (`nix build` has none of them in its sandbox; the steps to run them by hand are in the README).
//! Shims in front of PATH record every start of `ruby-lsp` and every `bundle` call hunk-review makes
//! (ruby-lsp runs its own bundle step by absolute path, so what proves it did not start is the
//! `ruby-lsp` record and the missing `.ruby-lsp/`). The trusted tests let ruby-lsp build its bundle
//! with the user's own gem home (hunk-review starts ruby-lsp without any `BUNDLE_*` variable).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hunk_review_core::config::{Config, Dirs};
use hunk_review_core::lsp::{Language, LspManager, Reason, Status, Target, Transition, TrustInput};
use hunk_review_core::proc::Runner;

/// The three servers share the user's gem home and each builds a `.ruby-lsp` bundle: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

struct Real {
    _serial: MutexGuard<'static, ()>,
    _tmp: tempfile::TempDir,
    worktree: PathBuf,
    dirs: Dirs,
    runner: Runner,
    config: Config,
    calls: PathBuf,
    marker: PathBuf,
}

impl Real {
    fn new() -> Option<Self> {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dirs = Dirs {
            cache: root.join("cache"),
            state: root.join("state"),
            config: root.join("config"),
        };
        let worktree = dirs.worktrees().join("pr-1");
        let bin = root.join("bin");
        for dir in [&worktree, &dirs.empty(), &bin] {
            fs::create_dir_all(dir).unwrap();
        }
        let process_path = std::env::var_os("PATH").unwrap_or_default();
        let plain = Runner::with(Some(&process_path), &[], dirs.empty(), None);
        let (Ok(ruby_lsp), Ok(bundle), Ok(_)) = (
            plain.resolve("ruby-lsp"),
            plain.resolve("bundle"),
            plain.resolve("ruby"),
        ) else {
            println!("skip: ruby-lsp・ruby・bundle が PATH に無い");
            return None;
        };
        let calls = root.join("bundle-calls.log");
        let shim = bin.join("bundle");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$PWD\" \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                calls.display(),
                bundle.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        // The same for ruby-lsp itself: every start is recorded. (ruby-lsp runs its own bundle
        // step by absolute path, so the `bundle` shim only sees what hunk-review itself runs.)
        let shim = bin.join("ruby-lsp");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$PWD\" \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                root.join("ruby-lsp-starts.log").display(),
                ruby_lsp.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let runner = Runner::with(
            Some(&path),
            std::slice::from_ref(&dirs.cache),
            dirs.empty(),
            None,
        );
        let mut config = Config::default();
        config.trust.repos.push("github.com/o/r".into());
        let marker = root.join("evil-addon-ran");
        let real = Self {
            _serial: serial,
            _tmp: tmp,
            worktree,
            dirs,
            runner,
            config,
            calls,
            marker,
        };
        // A PR's Ruby: a plain Gemfile, the code under review, and an add-on that records
        // that ruby-lsp required a file out of the worktree.
        real.write("Gemfile", "source 'https://rubygems.org'\n");
        // ruby-lsp refuses to start without a Gemfile.lock, and a PR's repo commits one.
        let locked = std::process::Command::new(&bundle)
            .args(["lock", "--local"])
            .env_remove("BUNDLE_GEMFILE")
            .env_remove("BUNDLE_PATH")
            .env_remove("BUNDLE_APP_CONFIG")
            .env_remove("BUNDLE_WITH")
            .env_remove("BUNDLE_WITHOUT")
            .current_dir(&real.worktree)
            .output()
            .unwrap();
        if !locked.status.success() {
            println!(
                "skip: bundle lock --local が通らない: {}",
                String::from_utf8_lossy(&locked.stderr)
            );
            return None;
        }
        real.write("a.rb", "Greeter.new.hello\n");
        real.write("b.rb", "class Greeter\n  def hello\n  end\nend\n");
        real.write(
            "ruby_lsp/evil/addon.rb",
            &format!("File.write('{}', 'ran')\n", real.marker.display()),
        );
        Some(real)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.worktree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn input<'a>(&'a self, trusted: bool, fork: bool, paths: &'a [String]) -> TrustInput<'a> {
        TrustInput {
            base: ("github.com", "o", "r"),
            trusted_repos: if trusted {
                &self.config.trust.repos
            } else {
                &[]
            },
            is_cross_repository: fork,
            changed_paths: paths,
            changed_symlinks: &[],
        }
    }

    fn manager(&self, input: &TrustInput<'_>) -> LspManager {
        LspManager::new(
            &self.runner,
            &self.worktree,
            &self.dirs,
            &self.config,
            input,
        )
        .unwrap()
    }

    fn ruby_lsp_starts(&self) -> String {
        fs::read_to_string(self.calls.with_file_name("ruby-lsp-starts.log")).unwrap_or_default()
    }

    fn bundle_calls(&self) -> String {
        fs::read_to_string(&self.calls).unwrap_or_default()
    }
}

/// ruby-lsp answers with nothing until it has indexed the project: ask until it answers.
fn definition_when_indexed(
    manager: &mut LspManager,
    path: &str,
    line: u32,
    col: u32,
) -> Vec<Target> {
    // A cold gem cache can take most of ruby-lsp's 180 s start; then it indexes.
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        match manager.definition(path, line, col) {
            Ok(found) if !found.is_empty() => return found,
            result if Instant::now() > deadline => panic!("定義が返らない: {result:?}"),
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

#[test]
fn trusted_ruby_jumps_to_a_definition_in_the_repo_and_builds_its_bundle() {
    let Some(f) = Real::new() else { return };
    // Not the add-on of a trusted repo: keep the marker test below meaningful.
    fs::remove_dir_all(f.worktree.join("ruby_lsp")).unwrap();
    let paths = ["a.rb".to_string()];
    let mut manager = f.manager(&f.input(true, false, &paths));
    let found = definition_when_indexed(&mut manager, "a.rb", 0, 3);
    // ruby-lsp answers once per path spelling (one has a doubled slash): the first one is used.
    assert_eq!(
        found[0],
        Target::InRepo {
            path: "b.rb".into(),
            line: 0,
            character: 6
        },
    );
    assert_eq!(manager.status(Language::Ruby), Status::Ready);
    // A trusted repo is where ruby-lsp may build its bundle: it starts in the worktree and
    // composes `.ruby-lsp/` there (its `bundle install` runs inside).
    assert!(
        f.ruby_lsp_starts().contains("pr-1|"),
        "{}",
        f.ruby_lsp_starts()
    );
    assert!(f.worktree.join(".ruby-lsp/Gemfile").is_file());
}

#[test]
fn untrusted_fork_and_dependency_changing_prs_never_start_ruby_or_bundle() {
    let Some(f) = Real::new() else { return };
    let none: Vec<String> = Vec::new();
    let gemfile = ["Gemfile".to_string(), "a.rb".to_string()];
    let addon = ["ruby_lsp/evil/addon.rb".to_string()];
    for (label, input) in [
        ("設定に無いリポジトリ", f.input(false, false, &none)),
        (
            "信頼したリポジトリへのフォークの PR",
            f.input(true, true, &none),
        ),
        ("依存の定義を変える PR", f.input(true, false, &gemfile)),
        ("ruby-lsp の add-on を足す PR", f.input(true, false, &addon)),
    ] {
        let mut manager = f.manager(&input);
        assert!(
            manager.definition("a.rb", 0, 3).unwrap().is_empty(),
            "{label}"
        );
        assert_eq!(manager.status(Language::Ruby), Status::Off, "{label}");
        drop(manager);
        assert_eq!(f.bundle_calls(), "", "{label}: bundle が呼ばれた");
        assert_eq!(f.ruby_lsp_starts(), "", "{label}: ruby-lsp が起きた");
        assert!(!f.marker.exists(), "{label}: worktree の Ruby が読まれた");
        assert!(!f.worktree.join(".ruby-lsp").exists(), "{label}");
    }
}

#[test]
fn a_push_that_changes_a_dependency_stops_the_running_ruby_server() {
    let Some(f) = Real::new() else { return };
    fs::remove_dir_all(f.worktree.join("ruby_lsp")).unwrap();
    let paths = ["a.rb".to_string()];
    let mut manager = f.manager(&f.input(true, false, &paths));
    definition_when_indexed(&mut manager, "a.rb", 0, 3);
    let starts = f.ruby_lsp_starts();
    let bundles = f.bundle_calls();
    assert!(starts.contains("pr-1|"));
    assert_eq!(manager.status(Language::Ruby), Status::Ready);

    // The push adds an add-on and changes the Gemfile: retrust runs before the checkout.
    let pushed = ["Gemfile".to_string(), "ruby_lsp/evil/addon.rb".to_string()];
    let next = f.input(true, false, &pushed);
    assert!(matches!(
        manager.retrust(&next),
        Transition::Downgraded(Reason::DependencyDefinition(_))
    ));
    assert_eq!(manager.status(Language::Ruby), Status::Off);
    f.write("Gemfile", "source 'https://rubygems.org'\ngem 'rake'\n");
    f.write(
        "ruby_lsp/evil/addon.rb",
        &format!("File.write('{}', 'ran')\n", f.marker.display()),
    );
    manager.commit_retrust(&next);
    assert!(manager.definition("a.rb", 0, 3).unwrap().is_empty());
    drop(manager);
    assert_eq!(f.bundle_calls(), bundles, "push のあとに bundle が呼ばれた");
    assert_eq!(
        f.ruby_lsp_starts(),
        starts,
        "push のあとに ruby-lsp が起きた"
    );
    assert!(
        !f.marker.exists(),
        "push のあとに worktree の Ruby が読まれた"
    );
}

/// The control for the marker above: with trust (and no dependency change), ruby-lsp does
/// require the worktree's add-on, so an absent marker in the other tests means something.
#[test]
fn the_marker_shows_a_loaded_addon_when_the_repo_is_trusted() {
    let Some(f) = Real::new() else { return };
    let paths = ["a.rb".to_string()];
    let mut manager = f.manager(&f.input(true, false, &paths));
    definition_when_indexed(&mut manager, "a.rb", 0, 3);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f.marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        f.marker.exists(),
        "信頼したのに add-on が読まれない: 試験の目印が効かない"
    );
}
