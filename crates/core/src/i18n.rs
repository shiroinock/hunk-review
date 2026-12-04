//! UI and diagnostic messages, keyed by their English source catalog.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::Path;
use std::sync::OnceLock;

use serde_json::Value;

use crate::config::Dirs;

type Messages = BTreeMap<String, String>;
type Args<'a> = [(&'a str, &'a dyn Display)];

static EN: OnceLock<Messages> = OnceLock::new();
static JA: OnceLock<Messages> = OnceLock::new();
static ACTIVE: OnceLock<Catalog> = OnceLock::new();

fn english() -> &'static Messages {
    EN.get_or_init(|| serde_json::from_str(include_str!("../locales/en.json")).expect("en.json"))
}

fn bundled(language: &str) -> &'static Messages {
    match language {
        "ja" => JA.get_or_init(|| {
            serde_json::from_str(include_str!("../locales/ja.json")).expect("ja.json")
        }),
        _ => english(),
    }
}

struct Catalog {
    language: String,
    overrides: Messages,
}

impl Catalog {
    fn load(language: String, root: &Path) -> Self {
        let mut catalog = Self {
            language,
            overrides: Messages::new(),
        };
        let path = root
            .join("locales")
            .join(format!("{}.json", catalog.language));
        let Ok(input) = std::fs::read(&path).inspect_err(|error| {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("{}: {error}", path.display());
            }
        }) else {
            return catalog;
        };
        catalog.overrides = parse_overrides(&input, |message| {
            eprintln!("{}: {message}", path.display());
        });
        catalog
    }

    fn message<'a>(&'a self, key: &'a str) -> &'a str {
        self.overrides
            .get(key)
            .or_else(|| bundled(&self.language).get(key))
            .map_or_else(|| source(key), String::as_str)
    }
}

fn source(key: &str) -> &str {
    english().get(key).map_or_else(|| key, String::as_str)
}

/// Select the locale and read its optional XDG override once at startup.
pub fn init(locale: &str, dirs: &Dirs) {
    ACTIVE.get_or_init(|| {
        let language = select(locale, |name| std::env::var(name).ok(), platform_locale);
        Catalog::load(language, &dirs.config)
    });
}

/// Select the OS language without an override directory (when the directories themselves
/// cannot be found). Like [`init`], the first call wins.
pub fn init_without_overrides() {
    ACTIVE.get_or_init(|| Catalog {
        language: select("auto", |name| std::env::var(name).ok(), platform_locale),
        overrides: Messages::new(),
    });
}

/// Fix the process-wide locale for tests, including messages from worker threads.
/// Like startup initialization, the first call wins. Uses bundled messages only.
#[cfg(any(test, feature = "test-support"))]
pub fn set_test_locale(locale: &str) {
    ACTIVE.get_or_init(|| Catalog {
        language: language_code(locale).unwrap_or_else(|| "en".into()),
        overrides: Messages::new(),
    });
}

/// Look up a message. English is used before initialization and for missing translations.
pub fn t(key: &str) -> &str {
    ACTIVE
        .get()
        .map_or_else(|| source(key), |catalog| catalog.message(key))
}

/// Interpolate named values without interpreting any braces in the values themselves.
pub fn t_args(key: &str, args: &Args<'_>) -> String {
    render(t(key), args)
}

/// Select a plural variant and make the count available as `{n}`.
pub fn t_plural(key: &str, n: u64, args: &Args<'_>) -> String {
    let catalog = ACTIVE.get();
    let language = catalog.map_or("en", |catalog| catalog.language.as_str());
    let key = plural_key(language, key, n);
    let text = catalog.map_or_else(|| source(&key), |catalog| catalog.message(&key));
    let mut values = vec![("n", &n as &dyn Display)];
    values.extend_from_slice(args);
    render(text, &values)
}

fn plural_key(language: &str, key: &str, n: u64) -> String {
    let category = match language {
        "ja" => japanese_plural(n),
        _ => english_plural(n),
    };
    format!("{key}.{category}")
}

fn english_plural(n: u64) -> &'static str {
    if n == 1 { "one" } else { "other" }
}

fn japanese_plural(_: u64) -> &'static str {
    "other"
}

fn select(
    setting: &str,
    env: impl Fn(&str) -> Option<String>,
    platform: impl FnOnce() -> Option<String>,
) -> String {
    let os_language = || {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|name| env(name).as_deref().and_then(language_code))
            .or_else(|| platform().as_deref().and_then(language_code))
    };
    let setting = setting.trim();
    let language = if setting.is_empty() || setting.eq_ignore_ascii_case("auto") {
        os_language()
    } else {
        language_code(setting)
    };
    language.unwrap_or_else(|| "en".into())
}

fn language_code(locale: &str) -> Option<String> {
    let language = locale.trim().split(['_', '-', '.', '@']).next()?;
    if matches!(language.to_ascii_lowercase().as_str(), "" | "c" | "posix")
        || !language.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    Some(language.to_ascii_lowercase())
}

#[cfg(not(target_os = "macos"))]
fn platform_locale() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn platform_locale() -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(value: *const c_void);
    }

    // The Copy result owns the array, whose strings stay valid until it is released.
    const UTF8: u32 = 0x0800_0100;
    unsafe {
        let languages = CFLocaleCopyPreferredLanguages();
        if languages.is_null() {
            return None;
        }
        let mut buffer = [0 as c_char; 128];
        let preferred = if CFArrayGetCount(languages) > 0 {
            let first = CFArrayGetValueAtIndex(languages, 0);
            if CFStringGetCString(first, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0 {
                CStr::from_ptr(buffer.as_ptr())
                    .to_str()
                    .ok()
                    .map(str::to_owned)
            } else {
                None
            }
        } else {
            None
        };
        CFRelease(languages);
        preferred
    }
}

fn parse_overrides(input: &[u8], mut warn: impl FnMut(&str)) -> Messages {
    let entries = match serde_json::from_slice::<BTreeMap<String, Value>>(input) {
        Ok(entries) => entries,
        Err(error) => {
            warn(&format!("Invalid locale JSON: {error}"));
            return Messages::new();
        }
    };
    entries
        .into_iter()
        .filter_map(|(key, value)| {
            let source = english().get(&key)?;
            if let Value::String(text) = value
                && placeholders(&text).is_some_and(|names| Some(names) == placeholders(source))
            {
                return Some((key, text));
            }
            warn(&format!("Invalid locale message: {key}"));
            None
        })
        .collect()
}

fn placeholders(mut text: &str) -> Option<BTreeSet<&str>> {
    let mut names = BTreeSet::new();
    while let Some(at) = text.find(['{', '}']) {
        let (name, rest) = text[at..].strip_prefix('{')?.split_once('}')?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        names.insert(name);
        text = rest;
    }
    Some(names)
}

fn render(mut text: &str, args: &Args<'_>) -> String {
    use std::fmt::Write as _;

    let mut message = String::with_capacity(text.len());
    while let Some((prefix, rest)) = text.split_once('{') {
        let Some((name, tail)) = rest.split_once('}') else {
            break;
        };
        message.push_str(prefix);
        if let Some((_, value)) = args.iter().find(|(arg, _)| *arg == name) {
            let _ = write!(message, "{value}");
        } else {
            message.push('{');
            message.push_str(name);
            message.push('}');
        }
        text = tail;
    }
    message.push_str(text);
    message
}

#[cfg(test)]
pub(crate) mod test_messages {
    pub const LSP_EXITED: &str = "言語サーバーが終了した";
    pub const NODE_FORBIDDEN: &str = "node: worktree やキャッシュの中のものは起こさない";
    pub const NPM_FAILURE: &str = "npm ci が失敗した(終わりのコード 1)";
    pub const NPM_TIMEOUT: &str = "npm ci が時間切れ";
    pub const SH_FAILURE: &str = "sh が失敗した(終わりのコード 3): token ghp_…";
    pub const TRUST_LINE_TWO: &str = "2 行目";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalogs_have_the_expected_keys_and_placeholders() {
        let en = english();
        let ja = bundled("ja");
        let expected_ja: BTreeSet<_> = en.keys().filter(|key| !key.ends_with(".one")).collect();
        assert_eq!(ja.keys().collect::<BTreeSet<_>>(), expected_ja);
        for (key, source) in en {
            let names = placeholders(source).unwrap_or_else(|| panic!("Invalid English key {key}"));
            if let Some(base) = key.strip_suffix(".one") {
                let other = &en[&format!("{base}.other")];
                assert_eq!(Some(names), placeholders(other), "{base}");
            } else {
                if let Some(base) = key.strip_suffix(".other") {
                    assert!(en.contains_key(&format!("{base}.one")), "{base}");
                }
                assert_eq!(Some(names), placeholders(&ja[key]), "{key}");
            }
        }
        assert_eq!(
            ja["repo.missing_alternate"],
            "手元の clone の object が無い"
        );
    }

    #[test]
    fn selects_explicit_then_environment_then_platform_language() {
        let select_with = |setting: &str, vars: [Option<&str>; 3], os: Option<&str>| {
            select(
                setting,
                |name| {
                    match name {
                        "LC_ALL" => vars[0],
                        "LC_MESSAGES" => vars[1],
                        "LANG" => vars[2],
                        _ => panic!("{name}"),
                    }
                    .map(str::to_owned)
                },
                || os.map(str::to_owned),
            )
        };
        assert_eq!(select_with("ja", [Some("en"), None, None], None), "ja");
        for auto in ["", " AUTO ", "Auto"] {
            assert_eq!(
                select_with(auto, [Some("ja"), None, None], None),
                "ja",
                "{auto:?}"
            );
        }
        assert_eq!(select_with(" ja ", [Some("en"), None, None], None), "ja");
        assert_eq!(
            select_with("auto", [Some("ja_JP.UTF-8"), Some("en"), Some("en")], None),
            "ja"
        );
        assert_eq!(
            select_with("auto", [Some("C"), Some("ja"), Some("en")], None),
            "ja"
        );
        assert_eq!(
            select_with(
                "auto",
                [Some("C.UTF-8"), Some("POSIX"), Some("en_US.UTF-8")],
                Some("ja")
            ),
            "en"
        );
        assert_eq!(
            select_with("auto", [Some(""), Some("C"), Some("POSIX")], Some("ja-JP")),
            "ja"
        );
        assert_eq!(select_with("auto", [None; 3], None), "en");
        assert_eq!(select_with("../ja", [None; 3], None), "en");
    }

    #[test]
    fn invalid_overrides_warn_once_per_key_and_keep_valid_entries() {
        let mut warnings = Vec::new();
        let overrides = parse_overrides(
            br#"{
                "cleanup.closed":"Custom",
                "proc.program_missing":"No {name}",
                "cleanup.merged":12,
                "proc.timeout":"Unclosed {command",
                "other.key":"Unknown"
            }"#,
            |message| warnings.push(message.to_owned()),
        );
        let catalog = Catalog {
            language: "ja".into(),
            overrides,
        };
        assert_eq!(catalog.message("cleanup.closed"), "Custom");
        for key in ["proc.program_missing", "cleanup.merged", "proc.timeout"] {
            assert_eq!(catalog.message(key), bundled("ja")[key]);
            assert_eq!(
                warnings
                    .iter()
                    .filter(|warning| warning.ends_with(key))
                    .count(),
                1
            );
        }
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn broken_json_falls_back_to_bundled_messages() {
        let root = tempfile::tempdir().unwrap();
        let locales = root.path().join("locales");
        std::fs::create_dir(&locales).unwrap();
        std::fs::write(locales.join("ja.json"), b"{").unwrap();
        let catalog = Catalog::load("ja".into(), root.path());
        assert_eq!(catalog.message("cleanup.closed"), "終了");
        let mut warnings = 0;
        assert!(parse_overrides(b"{", |_| warnings += 1).is_empty());
        assert_eq!(warnings, 1);
    }

    #[test]
    fn other_languages_fall_back_to_english_and_use_english_plural_rules_by_default() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::load("fr".into(), root.path());
        assert_eq!(catalog.message("cleanup.closed"), "Closed");
        assert_eq!(
            plural_key("en", "cleanup.summary", 0),
            "cleanup.summary.other"
        );
        assert_eq!(
            plural_key("en", "cleanup.summary", 1),
            "cleanup.summary.one"
        );
        assert_eq!(
            plural_key("en", "cleanup.summary", 2),
            "cleanup.summary.other"
        );
        assert_eq!(
            plural_key("ja", "cleanup.summary", 1),
            "cleanup.summary.other"
        );
        assert_eq!(
            plural_key("ja", "cleanup.summary", 2),
            "cleanup.summary.other"
        );
    }

    #[test]
    fn substitution_uses_names_and_leaves_values_intact() {
        assert_eq!(
            render(
                "{repo}/{owner} #{number} ({repo})",
                &[("owner", &"o"), ("number", &5), ("repo", &"{raw}")],
            ),
            "{raw}/o #5 ({raw})"
        );
    }
}
