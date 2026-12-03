//! Language-server lifetimes and definition over real pipes.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hunk_review_core::config::{Config, Dirs};
use hunk_review_core::lsp::{
    FileChangeType, FileEvent, HoverInfo, HoverPosition, Language, LspManager, Reason, Status,
    Target, Transition, TrustInput, file_uri,
};
use hunk_review_core::proc::Runner;
use serde_json::{Value, json};

struct Fixture {
    tmp: tempfile::TempDir,
    worktree: PathBuf,
    bin: PathBuf,
    dirs: Dirs,
    runner: Runner,
    config: Config,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dirs = Dirs {
            cache: root.join("cache"),
            state: root.join("state"),
            config: root.join("config"),
        };
        hunk_review_core::i18n::init("ja", &dirs);
        let worktree = dirs.worktrees().join("pr-1");
        let bin = root.join("bin");
        for dir in [&worktree, &dirs.empty(), &bin] {
            fs::create_dir_all(dir).unwrap();
        }
        let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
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
        Self {
            tmp,
            worktree,
            bin,
            dirs,
            runner,
            config,
        }
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.worktree.join(name), content).unwrap();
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

    fn script(&self, name: &str, text: &str) {
        let script = self.bin.join(name);
        fs::write(&script, format!("#!/bin/sh\n{text}")).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn log_path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(format!("{name}.log"))
    }

    fn server(&self, name: &str, target: Option<&str>, before: &str, on_first_definition: &str) {
        self.server_with_hover(name, target, before, on_first_definition, ":", ":");
    }

    fn server_with_hover(
        &self,
        name: &str,
        target: Option<&str>,
        before: &str,
        on_first_definition: &str,
        on_hover: &str,
        on_cancel: &str,
    ) {
        let response = target.map_or(Value::Null, |target| {
            json!({
                "uri": url::Url::from_file_path(self.worktree.join(target)).unwrap().as_str(),
                "range": {
                    "start": { "line": 1, "character": 4 },
                    "end": { "line": 1, "character": 5 },
                },
            })
        });
        let script = format!(
            r#"
export LC_ALL=C
printf 'start:%s\n' "$PWD" >> {log}
{before}
send() {{
  printf 'Content-Length: %s\r\n\r\n%s' "${{#1}}" "$1"
}}
definitions=0
hovers=0
cr=$(printf '\r')
while IFS= read -r header; do
  case "$header" in
    'Content-Length: '*) count=${{header#Content-Length: }} ;;
    *) exit 2 ;;
  esac
  count=${{count%"$cr"}}
  IFS= read -r separator || exit 2
  # Single-byte reads keep the next frame in the pipe, even if reads are short.
  body=$(dd bs=1 count="$count" 2>/dev/null) || exit 2
  printf '%s\n' "$body" >> {log}
  id=${{body#*'"id":'}}
  id=${{id%%[!0-9]*}}
  case "$body" in
    *'"method":"initialize"'*)
      send '{{"jsonrpc":"2.0","id":"configuration","method":"workspace/configuration","params":{{"items":[{{}}]}}}}'
      send '{{"jsonrpc":"2.0","id":999999,"result":null}}'
      send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"capabilities\":{{}}}}}}"
      ;;
    *'"method":"textDocument/definition"'*)
      definitions=$((definitions + 1))
      if [ "$definitions" -eq 1 ]; then
        {on_first_definition}
      fi
      result={result}
      send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}}"
      ;;
    *'"method":"textDocument/hover"'*)
      hovers=$((hovers + 1))
      {on_hover}
      ;;
    *'"method":"$/cancelRequest"'*)
      {on_cancel}
      ;;
    *'"method":"shutdown"'*)
      send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}}"
      ;;
    *'"method":"exit"'*) exit 0 ;;
  esac
done
"#,
            log = quote(&self.log_path(name).to_string_lossy()),
            result = quote(&response.to_string()),
        );
        self.script(name, &script);
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

#[test]
fn hover_reads_lsp_contents_and_only_explicit_requests_start_servers() {
    let f = Fixture::new();
    f.write("a.rb", "あ😀abc\n");
    f.server_with_hover(
        "ruby-lsp",
        None,
        "",
        ":",
        r#"
case "$hovers" in
  1) result='{"contents":{"kind":"markdown","value":"  **hello**\n"}}';;
  2) result='{"contents":{"kind":"plaintext","value":"  **literal**  "}}';;
  3) result='{"contents":"  description\n"}';;
  4) result='{"contents":{"language":"ruby","value":"def f\nend"}}';;
  5) result='{"contents":["document",{"language":"ruby","value":"f"},"  "]}';;
  6) result='{"contents":[{"language":"ruby","value":"  "},"\n"]}';;
  *) result=null;;
esac
send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
"#,
        ":",
    );
    let mut manager = f.manager(&f.input(true, false, &[]));
    let position = HoverPosition {
        line: 0,
        byte: "あ😀".len(),
    };
    let timeout = Duration::from_secs(2);
    assert_eq!(
        manager
            .hover("a.rb", position, false, timeout, || false)
            .unwrap(),
        None
    );
    assert!(!f.log_path("ruby-lsp").exists());
    for (index, (text, plain)) in [
        ("**hello**", false),
        ("**literal**", true),
        ("description", false),
        ("```ruby\ndef f\nend\n```", false),
        ("document\n\n```ruby\nf\n```", false),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            manager
                .hover("a.rb", position, index == 0, timeout, || false)
                .unwrap(),
            Some(HoverInfo {
                markdown: text.into(),
                plain
            }),
        );
    }
    for _ in 0..2 {
        assert_eq!(
            manager
                .hover("a.rb", position, false, timeout, || false)
                .unwrap(),
            None
        );
    }
    drop(manager);
    let log = fs::read_to_string(f.log_path("ruby-lsp")).unwrap();
    let mut requests = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|packet| packet["method"] == "textDocument/hover");
    assert!(requests.all(|packet| packet["params"]["position"] == json!({"line":0,"character":3})));
}

#[test]
fn hover_cancels_timeouts_and_external_cancellation_and_discards_late_replies() {
    let f = Fixture::new();
    f.write("a.rb", "ruby\n");
    f.server_with_hover(
        "ruby-lsp",
        None,
        "",
        ":",
        r#"
if [ "$hovers" -gt 2 ]; then
  send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"contents\":\"fresh\"}}"
fi
"#,
        r#"send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"contents\":\"stale\"}}""#,
    );
    let mut manager = f.manager(&f.input(true, false, &[]));
    let position = HoverPosition { line: 0, byte: 0 };
    manager.did_open("a.rb").unwrap();
    let error = manager
        .hover("a.rb", position, false, Duration::from_millis(50), || false)
        .unwrap_err();
    assert!(error.to_string().contains("時間切れ"));

    let log_path = f.log_path("ruby-lsp");
    let timeout = Duration::from_secs(2);
    let is_on_wire = || {
        fs::read_to_string(&log_path)
            .unwrap_or_default()
            .matches(r#""method":"textDocument/hover""#)
            .count()
            >= 2
    };
    assert_eq!(
        manager
            .hover("a.rb", position, false, timeout, is_on_wire)
            .unwrap(),
        None
    );
    assert_eq!(
        manager
            .hover("a.rb", position, false, timeout, || false)
            .unwrap(),
        Some(HoverInfo {
            markdown: "fresh".into(),
            plain: false
        }),
    );
    drop(manager);
    let log = fs::read_to_string(log_path).unwrap();
    let packets: Vec<Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let ids: Vec<_> = packets
        .iter()
        .filter(|packet| packet["method"] == "textDocument/hover")
        .take(2)
        .map(|packet| &packet["id"])
        .collect();
    let cancelled: Vec<_> = packets
        .iter()
        .filter(|packet| packet["method"] == "$/cancelRequest")
        .map(|packet| &packet["params"]["id"])
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(cancelled, ids);
}

#[test]
fn servers_initialize_with_the_worktree_folder_and_language_specific_cwd() {
    let mut f = Fixture::new();
    let tsserver = f.tmp.path().join("tsserver.js");
    fs::write(&tsserver, "").unwrap();
    f.config.lsp.typescript.tsserver = Some(tsserver.to_str().unwrap().into());
    f.write("a.rb", "foo\n");
    f.write("a.ts", "let a = 0;\n");

    let worktree = f.worktree.canonicalize().unwrap();
    let empty = f.dirs.empty().canonicalize().unwrap();
    let uri = file_uri(&worktree).unwrap();
    for (name, document, trusted, cwd) in [
        ("ruby-lsp", "a.rb", true, &worktree),
        ("typescript-language-server", "a.ts", false, &empty),
    ] {
        f.server(name, None, ":", ":");
        let mut manager = f.manager(&f.input(trusted, false, &[]));
        manager.did_open(document).unwrap();

        let log = fs::read_to_string(f.log_path(name)).unwrap();
        let mut lines = log.lines();
        let actual_cwd = lines.next().unwrap().strip_prefix("start:").unwrap();
        assert_eq!(Path::new(actual_cwd), cwd.as_path(), "{name}");
        let initialize: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(initialize["method"], "initialize");
        assert_eq!(initialize["params"]["rootUri"], json!(uri));
        assert_eq!(
            initialize["params"]["workspaceFolders"],
            json!([{ "uri": uri, "name": "pr-1" }]),
        );
    }
}

#[test]
fn untrusted_ruby_never_starts_and_downgrade_stops_the_running_server() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.write("b.rb", "\ndef foo; end\n");
    let bundle = f.log_path("bundle");
    f.script(
        "bundle",
        &format!(
            "printf '%s\\n' \"$*\" >> {}",
            quote(&bundle.to_string_lossy())
        ),
    );
    f.server("ruby-lsp", Some("b.rb"), "bundle install", ":");
    let ruby = f.log_path("ruby-lsp");
    let dependency = ["foo/Gemfile".into()];
    for input in [
        f.input(false, false, &[]),
        f.input(true, true, &[]),
        f.input(true, false, &dependency),
    ] {
        let mut manager = f.manager(&input);
        assert!(manager.definition("a.rb", 0, 0).unwrap().is_empty());
        assert_eq!(manager.status(Language::Ruby), Status::Off);
        assert!(!ruby.exists() && !bundle.exists());
    }

    let paths = ["b.rb".into()];
    let mut manager = f.manager(&f.input(true, false, &paths));
    assert!(!ruby.exists());
    assert_eq!(
        manager.definition("a.rb", 0, 0).unwrap(),
        [Target::InPr {
            path: "b.rb".into(),
            line: 1,
            character: 4
        }],
    );
    assert_eq!(manager.status(Language::Ruby), Status::Ready);
    assert_eq!(fs::read_to_string(&bundle).unwrap(), "install\n");
    assert_eq!(
        manager.retrust(&f.input(true, false, &dependency)),
        Transition::Downgraded(Reason::DependencyDefinition("foo/Gemfile".into())),
    );
    let log = fs::read_to_string(&ruby).unwrap();
    assert!(log.contains("\"method\":\"shutdown\""));
    assert!(log.contains("\"method\":\"exit\""));
    let response = json!({ "id": "configuration", "jsonrpc": "2.0", "result": [null] });
    assert!(
        log.lines()
            .any(|line| serde_json::from_str::<Value>(line).is_ok_and(|v| v == response))
    );
    assert_eq!(manager.status(Language::Ruby), Status::Off);
    assert!(manager.definition("a.rb", 0, 0).unwrap().is_empty());
    assert_eq!(fs::read_to_string(&ruby).unwrap(), log);
}

#[test]
fn failed_checkout_keeps_ruby_untrusted_until_a_successful_checkout() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.write("Gemfile", "# changed in the old head\n");
    f.server("ruby-lsp", Some("a.rb"), ":", ":");
    let dependency = ["Gemfile".into()];
    let mut manager = f.manager(&f.input(true, false, &dependency));
    let changed_paths = ["a.rb".into()];
    let trusted = f.input(true, false, &changed_paths);

    assert_eq!(manager.retrust(&trusted), Transition::Upgraded);
    // Checkout failed: Gemfile still belongs to the old head, so skip commit_retrust.
    assert!(manager.definition("a.rb", 0, 0).unwrap().is_empty());
    assert!(!f.log_path("ruby-lsp").exists());

    assert_eq!(manager.retrust(&trusted), Transition::Upgraded);
    fs::remove_file(f.worktree.join("Gemfile")).unwrap();
    manager.commit_retrust(&trusted);
    assert_eq!(
        manager.definition("a.rb", 0, 0).unwrap(),
        [Target::InPr {
            path: "a.rb".into(),
            line: 1,
            character: 4,
        }],
    );
}

#[test]
fn definition_accepts_a_result_with_a_null_error() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    let uri = file_uri(&f.worktree.join("a.rb")).unwrap();
    let result = json!({
        "uri": uri,
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 3 },
        },
    });
    let reply = format!(
        r#"result={}; send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result,\"error\":null}}"; continue"#,
        quote(&result.to_string()),
    );
    f.server("ruby-lsp", None, ":", &reply);
    let mut manager = f.manager(&f.input(true, false, &[]));
    assert_eq!(
        manager.definition("a.rb", 0, 0).unwrap(),
        [Target::InRepo {
            path: "a.rb".into(),
            line: 0,
            character: 0,
        }],
    );
}

#[test]
fn watched_changes_resend_open_documents() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.server("ruby-lsp", None, ":", ":");
    let mut manager = f.manager(&f.input(true, false, &[]));
    manager.did_open("a.rb").unwrap();
    f.write("a.rb", "new_foo\n");
    let uri = file_uri(&f.worktree.join("a.rb")).unwrap();
    manager
        .did_change_watched_files(vec![FileEvent::new(uri, FileChangeType::CHANGED)])
        .unwrap();
    manager.definition("a.rb", 0, 0).unwrap();
    let log = fs::read_to_string(f.log_path("ruby-lsp")).unwrap();
    let methods: Vec<_> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|packet| packet["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "workspace/didChangeWatchedFiles",
            "textDocument/didClose",
            "textDocument/didOpen",
            "textDocument/definition",
        ]
    );
    assert!(log.contains(r#""text":"new_foo\n""#));
}

#[test]
fn npm_runs_only_for_trusted_typescript_and_when_the_lock_changes() {
    let mut f = Fixture::new();
    let outside = f.tmp.path().join("tsserver.js");
    fs::write(&outside, "").unwrap();
    f.config.lsp.typescript.tsserver = Some(outside.to_string_lossy().into_owned());
    f.write("a.ts", "let a = 0;\n");
    f.write("package.json", "{}");
    f.write("package-lock.json", "{}");
    f.server("typescript-language-server", None, ":", ":");
    let npm = f.log_path("npm");
    f.script(
        "npm",
        &format!(
            r#"printf '%s\n%s\n%s\n' "$*" "$PWD" "$npm_config_cache" >> {}"#,
            quote(&npm.to_string_lossy()),
        ),
    );
    let mut manager = f.manager(&f.input(false, false, &[]));
    assert!(manager.definition("a.ts", 0, 4).unwrap().is_empty());
    assert!(!npm.exists());
    let lsp_log = f.log_path("typescript-language-server");
    assert!(
        fs::read_to_string(&lsp_log)
            .unwrap()
            .contains("\"disableAutomaticTypingAcquisition\":true")
    );

    let trusted = f.input(true, false, &[]);
    assert_eq!(manager.retrust(&trusted), Transition::Upgraded);
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    manager.commit_retrust(&trusted);
    assert_eq!(manager.status(Language::TypeScript), Status::Off);
    let untrusted_log = fs::read_to_string(&lsp_log).unwrap();
    assert!(untrusted_log.contains("\"method\":\"shutdown\""));
    assert!(untrusted_log.contains("\"method\":\"exit\""));
    assert!(!npm.exists());
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    let log = fs::read_to_string(&npm).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        [
            "ci --ignore-scripts --no-audit --no-fund",
            f.worktree.canonicalize().unwrap().to_str().unwrap(),
            f.dirs.npm().to_str().unwrap(),
        ],
    );
    assert_eq!(
        manager.retrust(&f.input(true, true, &[])),
        Transition::Downgraded(Reason::CrossRepository),
    );
    assert_eq!(manager.status(Language::TypeScript), Status::Off);
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), log);
    let server_log = fs::read_to_string(&lsp_log).unwrap();
    assert_eq!(
        server_log
            .lines()
            .filter(|line| line.starts_with("start:"))
            .count(),
        3
    );
    assert_eq!(
        server_log
            .matches("\"disableAutomaticTypingAcquisition\":true")
            .count(),
        2
    );
    drop(manager);
    let input = f.input(true, false, &[]);
    let mut manager = f.manager(&input);
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), log);

    assert_eq!(manager.retrust(&input), Transition::Unchanged);
    manager.commit_retrust(&input);
    manager.did_open("a.ts").unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), log);

    assert_eq!(manager.retrust(&input), Transition::Unchanged);
    f.write("package-lock.json", "{\"lockfileVersion\":3}");
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    manager.did_open("a.ts").unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), log);
    manager.commit_retrust(&input);
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), log.repeat(2));
}

#[test]
fn npm_stamps_the_shrinkwrap_even_without_a_package_lock() {
    let f = Fixture::new();
    f.write("a.ts", "let a = 0;\n");
    f.write("package.json", "{}");
    f.write("npm-shrinkwrap.json", "{}");
    f.server("typescript-language-server", None, ":", ":");
    let npm = f.log_path("npm");
    f.script(
        "npm",
        &format!("printf 'install\\n' >> {}", quote(&npm.to_string_lossy())),
    );

    let input = f.input(true, false, &[]);
    let mut manager = f.manager(&input);
    manager.did_open("a.ts").unwrap();
    let stamp = f.worktree.join("node_modules/.hunk-review-lock");
    assert_eq!(
        fs::read_to_string(&stamp).unwrap().trim_end(),
        "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
    );
    assert_eq!(fs::read_to_string(&npm).unwrap(), "install\n");

    // npm still uses the shrinkwrap when a package lock is also present.
    f.write("package-lock.json", "{\"lockfileVersion\":3}");
    manager.commit_retrust(&input);
    manager.did_open("a.ts").unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), "install\n");

    f.write("npm-shrinkwrap.json", "{\"lockfileVersion\":3}");
    manager.commit_retrust(&input);
    manager.did_open("a.ts").unwrap();
    assert_eq!(fs::read_to_string(npm).unwrap(), "install\ninstall\n");
}

#[test]
fn failed_dependency_refresh_stops_typescript_and_retries_on_the_next_request() {
    let f = Fixture::new();
    f.write("a.ts", "let a = 0;\n");
    f.write("package.json", "{}");
    f.write("package-lock.json", "{}");
    f.server("typescript-language-server", None, ":", ":");
    f.script("npm", ":");
    let input = f.input(true, false, &[]);
    let mut manager = f.manager(&input);
    manager.did_open("a.ts").unwrap();
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);

    let modules = f.worktree.join("node_modules");
    fs::remove_dir_all(&modules).unwrap();
    symlink(f.tmp.path(), &modules).unwrap();
    assert_eq!(manager.retrust(&input), Transition::Unchanged);
    manager.commit_retrust(&input);
    let error = manager.did_open("a.ts").unwrap_err().to_string();
    assert_eq!(error, "node_modules は実体のディレクトリが必要");
    assert_eq!(manager.status(Language::TypeScript), Status::Failed(error));
    let server = f.log_path("typescript-language-server");
    assert!(
        fs::read_to_string(&server)
            .unwrap()
            .contains(r#""method":"exit""#)
    );

    fs::remove_file(&modules).unwrap();
    assert!(manager.definition("a.ts", 0, 4).unwrap().is_empty());
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    assert_eq!(
        fs::read_to_string(server)
            .unwrap()
            .matches("start:")
            .count(),
        2,
    );
}

#[test]
fn trusted_lock_change_stops_typescript_before_npm_and_selects_the_new_sdk() {
    let f = Fixture::new();
    f.write("a.ts", "let a = 0;\n");
    f.write("package.json", "{}");
    f.write("package-lock.json", "{}");
    let sdk = "node_modules/typescript/lib/tsserver.js";
    fs::create_dir_all(f.worktree.join(sdk).parent().unwrap()).unwrap();
    f.server("typescript-language-server", None, ":", ":");
    let server = f.log_path("typescript-language-server");
    let npm = f.log_path("npm");
    f.script(
        "npm",
        &format!(
            r#"
if [ -f {npm} ]; then
  while IFS= read -r packet; do last=$packet; done < {server}
  case "$last" in
    *'"method":"exit"'*) ;;
    *) exit 1 ;;
  esac
  printf '// installed\n' > {sdk}
fi
printf 'install\n' >> {npm}
"#,
            npm = quote(&npm.to_string_lossy()),
            server = quote(&server.to_string_lossy()),
        ),
    );

    let input = f.input(true, false, &[]);
    let mut manager = f.manager(&input);
    manager.definition("a.ts", 0, 4).unwrap();
    assert!(!f.worktree.join(sdk).exists());
    assert_eq!(manager.retrust(&input), Transition::Unchanged);
    manager.commit_retrust(&input);
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(fs::read_to_string(&npm).unwrap(), "install\n");
    assert_eq!(
        fs::read_to_string(&server)
            .unwrap()
            .matches("start:")
            .count(),
        1
    );

    assert_eq!(manager.retrust(&input), Transition::Unchanged);
    f.write("package-lock.json", "{\"lockfileVersion\":3}");
    manager.commit_retrust(&input);
    manager.definition("a.ts", 0, 4).unwrap();
    assert_eq!(fs::read_to_string(npm).unwrap(), "install\ninstall\n");
    let log = fs::read_to_string(server).unwrap();
    assert_eq!(log.matches("start:").count(), 2);
    let init = log
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|packet| packet["method"] == "initialize")
        .unwrap();
    let installed = f.worktree.join(sdk).canonicalize().unwrap();
    assert_eq!(
        init["params"]["initializationOptions"]["tsserver"]["path"].as_str(),
        installed.to_str()
    );
}

#[test]
fn failed_npm_is_retried_on_the_next_definition() {
    let mut f = Fixture::new();
    let tsserver = f.tmp.path().join("tsserver.js");
    fs::write(&tsserver, "").unwrap();
    f.config.lsp.typescript.tsserver = Some(tsserver.to_string_lossy().into_owned());
    f.write("a.ts", "let a = 0;\n");
    f.write("package.json", "{}");
    f.write("package-lock.json", "{}");
    f.server("typescript-language-server", None, ":", ":");
    let npm = f.log_path("npm");
    f.script(
        "npm",
        &format!(
            r#"
if [ ! -f {log} ]; then
  printf 'failed\n' >> {log}
  printf '%s\n' 'discarded line' 'line 2' 'line 3' 'line 4' 'line 5' 'line 6' 'npm error invalid lock ghp_fake_token' >&2
  exit 1
fi
printf 'succeeded\n' >> {log}
"#,
            log = quote(&npm.to_string_lossy()),
        ),
    );

    let mut manager = f.manager(&f.input(true, false, &[]));
    let error = manager.definition("a.ts", 0, 4).unwrap_err();
    assert_eq!(
        error.to_string(),
        "npm ci が失敗した(終わりのコード 1): line 2\nline 3\nline 4\nline 5\nline 6\nnpm error invalid lock ghp_…",
    );
    assert!(matches!(
        manager.status(Language::TypeScript),
        Status::Failed(_)
    ));
    assert_eq!(fs::read_to_string(&npm).unwrap(), "failed\n");
    assert!(!f.log_path("typescript-language-server").exists());

    assert!(manager.definition("a.ts", 0, 4).unwrap().is_empty());
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    assert_eq!(fs::read_to_string(&npm).unwrap(), "failed\nsucceeded\n");
}

#[test]
fn failed_initialize_is_retried_once_on_the_next_definition() {
    for recovers in [true, false] {
        let f = Fixture::new();
        f.write("a.rb", "foo\n");
        let marker = f.log_path("initialize-failure");
        let fail_once = format!(
            "if [ ! -f {marker} ]; then : > {marker}; exit 1; fi",
            marker = quote(&marker.to_string_lossy()),
        );
        let before = if recovers {
            fail_once.as_str()
        } else {
            "exit 1"
        };
        f.server("ruby-lsp", None, before, ":");
        let log = f.log_path("ruby-lsp");
        let starts = || fs::read_to_string(&log).unwrap().matches("start:").count();
        let mut manager = f.manager(&f.input(true, false, &[]));

        assert!(manager.definition("a.rb", 0, 0).is_err());
        assert!(matches!(manager.status(Language::Ruby), Status::Failed(_)));
        assert_eq!(starts(), 1);

        assert_eq!(manager.definition("a.rb", 0, 0).is_ok(), recovers);
        assert_eq!(manager.definition("a.rb", 0, 0).is_ok(), recovers);
        assert_eq!(starts(), 2);
    }
}

#[test]
fn definition_timeout_cancels_only_its_request() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.server("ruby-lsp", None, ":", "continue");
    let mut manager = f.manager(&f.input(true, false, &[]));
    let error = manager.definition("a.rb", 0, 0).unwrap_err();
    assert!(error.to_string().contains("時間切れ"));
    assert!(manager.definition("a.rb", 0, 0).unwrap().is_empty());
    assert_eq!(manager.status(Language::Ruby), Status::Ready);
    let log = fs::read_to_string(f.log_path("ruby-lsp")).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains(r#""method":"$/cancelRequest","params":{"id":2}"#))
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("start:"))
            .count(),
        1
    );
}

#[test]
fn a_trusted_pr_cannot_supply_the_server_executable() {
    let mut f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.server("ruby-lsp", None, ":", ":");
    let program = f.worktree.join("ruby-lsp");
    fs::copy(f.bin.join("ruby-lsp"), &program).unwrap();
    f.config.lsp.ruby.command = vec![program.to_string_lossy().into_owned()];
    let mut manager = f.manager(&f.input(true, false, &[]));
    assert_eq!(
        manager.definition("a.rb", 0, 0).unwrap_err().to_string(),
        format!(
            "{}: worktree やキャッシュの中のものは起こさない",
            program.display(),
        ),
    );
    assert!(matches!(manager.status(Language::Ruby), Status::Failed(_)));
    assert!(!f.log_path("ruby-lsp").exists());
}

#[test]
fn crashed_server_restarts_once_on_a_later_request() {
    let f = Fixture::new();
    f.write("a.rb", "foo\n");
    f.server("ruby-lsp", None, ":", "exit 1");
    let mut manager = f.manager(&f.input(true, false, &[]));
    for _ in 0..3 {
        assert!(manager.definition("a.rb", 0, 0).is_err());
    }
    assert!(matches!(manager.status(Language::Ruby), Status::Failed(_)));
    let log = fs::read_to_string(f.log_path("ruby-lsp")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("start:"))
            .count(),
        2
    );
}

#[test]
fn external_tsserver_requires_the_typescript_package_name_when_a_workspace_sdk_exists() {
    let mut f = Fixture::new();
    f.write("a.ts", "let a = 0;\n");
    fs::create_dir_all(f.worktree.join("node_modules/typescript/lib")).unwrap();
    let package = f.tmp.path().join("sdk");
    fs::create_dir_all(package.join("lib")).unwrap();
    let tsserver = package.join("lib/tsserver.js");
    fs::write(&tsserver, "").unwrap();
    f.config.lsp.typescript.tsserver = Some(tsserver.to_string_lossy().into_owned());
    f.server("typescript-language-server", None, ":", ":");
    let manifest = package.join("package.json");
    let mut manager = f.manager(&f.input(false, false, &[]));
    for metadata in [
        r#"{"version":"5.9.3"}"#,
        r#"{"name":"other","version":"5.9.3"}"#,
    ] {
        fs::write(&manifest, metadata).unwrap();
        assert_eq!(
            manager.did_open("a.ts").unwrap_err().to_string(),
            "外の有効な tsserver.js が必要",
        );
    }
    assert!(!f.log_path("typescript-language-server").exists());

    fs::write(manifest, r#"{"name":"typescript","version":"5.9.3"}"#).unwrap();
    manager.did_open("a.ts").unwrap();
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
}

#[test]
fn real_typescript_server_finds_an_import_without_installing_dependencies() {
    let f = Fixture::new();
    if f.runner.resolve("typescript-language-server").is_err() {
        println!("skip: typescript-language-server が PATH に無い");
        return;
    }
    if !std::env::var_os("HUNK_REVIEW_TSSERVER").is_some_and(|path| Path::new(&path).is_file()) {
        println!("skip: HUNK_REVIEW_TSSERVER の tsserver.js が無い");
        return;
    }
    f.write(
        "tsconfig.json",
        r#"{"compilerOptions":{"module":"commonjs"}}"#,
    );
    f.write("a.ts", "import { value } from './b';\nvalue();\n");
    f.write("b.ts", "export function value() { return 42; }\n");
    let mut manager = f.manager(&f.input(false, false, &[]));
    // tsserver answers with the import itself until it has loaded the project: ask until it
    // answers with the declaration (a person clicks long after the file opened).
    let expected = [Target::InRepo {
        path: "b.ts".into(),
        line: 0,
        character: 16,
    }];
    let mut found = manager.definition("a.ts", 1, 2).unwrap();
    for _ in 0..20 {
        if found == expected {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        found = manager.definition("a.ts", 1, 2).unwrap();
    }
    assert_eq!(found, expected);
    assert_eq!(
        found,
        [Target::InRepo {
            path: "b.ts".into(),
            line: 0,
            character: 16
        }],
    );
    assert_eq!(manager.status(Language::TypeScript), Status::Ready);
    assert!(!f.worktree.join("node_modules").exists());
}
