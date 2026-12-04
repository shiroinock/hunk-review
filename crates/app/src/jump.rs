use std::path::{Path, PathBuf};

use gpui::SharedString;
use hunk_review_core::i18n::t;
use hunk_review_core::lsp::Target;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BannerSpec {
    pub label: SharedString,
    pub text: Option<SharedString>,
    pub back: bool,
    pub failed: bool,
}

impl BannerSpec {
    pub fn note(label: &'static str) -> Self {
        Self {
            label: label.into(),
            text: None,
            back: false,
            failed: false,
        }
    }

    pub fn failed() -> Self {
        Self {
            failed: true,
            ..Self::note(t("jump.failed"))
        }
    }

    pub fn outside(source: Option<SharedString>) -> Self {
        Self {
            label: t("jump.outside_pr").into(),
            text: source,
            back: true,
            failed: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    OpenPr { index: usize, line: u32 },
    OpenOutside { path: PathBuf, line: u32 },
    Note(BannerSpec),
}

pub fn route(target: &Target, files: &[impl AsRef<Path>]) -> Action {
    match target {
        Target::InPr { path, line, .. } => {
            if let Some(index) = files.iter().position(|file| file.as_ref() == path) {
                Action::OpenPr { index, line: *line }
            } else {
                Action::OpenOutside {
                    path: path.clone(),
                    line: *line,
                }
            }
        }
        Target::InRepo { path, line, .. } | Target::Dependency { path, line, .. } => {
            Action::OpenOutside {
                path: path.clone(),
                line: *line,
            }
        }
        Target::Outside { .. } => Action::Note(BannerSpec::note(t("jump.outside"))),
    }
}

pub fn route_reply(targets: Result<&[Target], ()>, files: &[impl AsRef<Path>]) -> Action {
    match targets {
        Ok([first, ..]) => route(first, files),
        Ok([]) => Action::Note(BannerSpec::note(t("jump.none"))),
        Err(()) => Action::Note(BannerSpec::failed()),
    }
}

pub fn head_line(left: bool, new: Option<u32>) -> Option<u32> {
    (!left).then_some(new).flatten()?.checked_sub(1)
}

pub fn jumps_on_press(secondary: bool, left: bool, new: Option<u32>) -> bool {
    secondary && head_line(left, new).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_the_first_target_and_preserves_zero_based_lines() {
        hunk_review_core::i18n::set_test_locale("ja");
        let files = ["a.ts", "b.ts"];
        let in_pr = Target::InPr {
            path: "b.ts".into(),
            line: 8,
            character: 0,
        };
        let outside = Target::Outside {
            uri: "file:///tmp/x".into(),
        };
        assert_eq!(
            route_reply(Ok(&[in_pr.clone(), outside.clone()]), &files),
            Action::OpenPr { index: 1, line: 8 }
        );
        let open_outside = Action::OpenOutside {
            path: "b.ts".into(),
            line: 8,
        };
        for target in [
            in_pr,
            Target::InRepo {
                path: "b.ts".into(),
                line: 8,
                character: 0,
            },
            Target::Dependency {
                path: "b.ts".into(),
                line: 8,
                character: 0,
            },
        ] {
            assert_eq!(route(&target, &["a.ts"]), open_outside);
        }
        for (action, label, failed) in [
            (route(&outside, &files), "\u{5916}", false),
            (route_reply(Ok(&[]), &files), "\u{306a}\u{3057}", false),
            (route_reply(Err(()), &files), "\u{5931}\u{6557}", true),
        ] {
            let Action::Note(spec) = action else {
                panic!("Banner missing")
            };
            assert_eq!(spec.label.as_ref(), label);
            assert_eq!(spec.text, None);
            assert!(!spec.back);
            assert_eq!(spec.failed, failed);
        }
        let spec = BannerSpec::outside(Some("a.ts".into()));
        assert_eq!(spec.label.as_ref(), "PR \u{5916}");
        assert_eq!(spec.text, Some("a.ts".into()));
        assert!(spec.back);
        assert_eq!(BannerSpec::note(t("definition.unreadable")).text, None);
    }

    #[test]
    fn only_modified_presses_on_head_jump() {
        assert!(jumps_on_press(true, false, Some(1)));
        assert!(!jumps_on_press(false, false, Some(1)));
        assert!(!jumps_on_press(true, false, None));
        assert!(!jumps_on_press(true, true, Some(1)));
        assert_eq!(head_line(false, Some(1)), Some(0));
    }
}
