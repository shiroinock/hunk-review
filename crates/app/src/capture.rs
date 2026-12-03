//! `--capture <dir>`: opens the PR in a window off the screen (never focused), shows each file
//! in turn, and writes what the window shows with GPUI's `Window::render_to_image`. No screen
//! recording permission is needed. Built with the feature `capture` only.
use std::path::PathBuf;
use std::sync::Arc;

use gpui::App;
use hunk_review_core::i18n::t;
#[cfg(any(feature = "capture", test))]
use hunk_review_core::i18n::t_args;
use hunk_review_core::pr::PrRef;
use hunk_review_core::session::Context;

#[cfg(feature = "capture")]
pub struct Options {
    pub dir: PathBuf,
    pub marks: Vec<(usize, usize)>,
}

#[cfg(not(feature = "capture"))]
pub type Options = PathBuf;

#[cfg(feature = "capture")]
pub fn parse_mark(value: &str) -> Result<(usize, usize), String> {
    let parse = || {
        let (file, hunk) = value.split_once(':')?;
        Some((file.parse().ok()?, hunk.parse().ok()?))
    };
    parse().ok_or_else(|| t_args("capture.invalid_mark", &[("value", &value)]))
}

#[cfg(any(feature = "capture", test))]
fn validate_marks(
    marks: &[(usize, usize)],
    hunk_counts: &[Option<usize>],
    marks_error: Option<&str>,
) -> Result<(), String> {
    if let Some(&(file, hunk)) = marks.iter().find(|&&(file, _)| file >= hunk_counts.len()) {
        return Err(t_args(
            "capture.missing_file",
            &[("file", &file), ("hunk", &hunk)],
        ));
    }
    for &(file, hunk) in marks {
        if hunk_counts[file].is_none_or(|count| hunk >= count) {
            return Err(t_args(
                "capture.missing_hunk",
                &[("file", &file), ("hunk", &hunk)],
            ));
        }
    }
    if let (Some(&(file, hunk)), Some(error)) = (marks.first(), marks_error) {
        return Err(mark_error(error, file, hunk));
    }
    Ok(())
}

#[cfg(any(feature = "capture", test))]
fn mark_error(error: &str, file: usize, hunk: usize) -> String {
    t_args(
        "capture.mark_error",
        &[("error", &error), ("file", &file), ("hunk", &hunk)],
    )
}

#[cfg(feature = "capture")]
pub fn run(Options { dir, marks }: Options, session: Arc<Context>, pr: PrRef, cx: &mut App) {
    use std::time::Duration;

    use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, point, px, size};
    use lievre_gpui::core::theme::Mode;
    use lievre_gpui::ui::LievreTheme;

    use crate::review::{Review, State};

    std::fs::create_dir_all(&dir).expect(t("capture.create_dir"));
    let bounds = Bounds {
        origin: point(px(-10000.0), px(-10000.0)),
        size: size(px(1280.0), px(820.0)),
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        focus: false,
        show: true,
        ..Default::default()
    };
    let handle = cx
        .open_window(options, move |_, cx| {
            cx.new(|cx| Review::new(session, pr, false, cx))
        })
        .expect(t("main.open_window"));
    let any: gpui::AnyWindowHandle = handle.into();
    cx.spawn(async move |cx| {
        let wait = async |cx: &mut gpui::AsyncApp| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let settled = cx.update(|cx| handle.entity(cx).map(|r| r.read(cx).settled()));
            if settled.unwrap_or(true) {
                break;
            }
        };
        let shot = |name: String, cx: &mut App| {
            let path = dir.join(name);
            cx.update_window(any, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.refresh();
                window.draw(cx).clear(cx);
                window
                    .render_to_image()
                    .expect(t("capture.render_failed"))
                    .save(&path)
                    .expect(t("capture.write_png"));
            })
            .ok();
            println!("{}", path.display());
        };
        wait(cx).await;
        let count = cx.update(|cx| -> Result<usize, String> {
            let Ok(review) = handle.entity(cx) else {
                validate_marks(&marks, &[], None)?;
                return Ok(0);
            };
            let current = review.read(cx);
            if !marks.is_empty()
                && let State::Failed(error) = &current.state
            {
                return Err(error.to_string());
            }
            let counts = current.capture_hunk_counts();
            validate_marks(&marks, &counts, current.marks_error())?;
            for (file, hunk) in marks {
                review.update(cx, |review, cx| review.save_mark(file, hunk, true, cx));
                if let Some(error) = review.read(cx).marks_error() {
                    return Err(mark_error(error, file, hunk));
                }
            }
            Ok(counts.len())
        });
        let count = count.unwrap_or_else(|error| {
            eprintln!("{error}");
            crate::lsp_worker::shutdown_all();
            std::process::exit(2);
        });
        for i in 0..count {
            cx.update(|cx| {
                if let Ok(review) = handle.entity(cx) {
                    review.update(cx, |this, cx| this.open_file(i, cx));
                }
            });
            wait(cx).await;
            for mode in [Mode::Paper, Mode::Ink] {
                cx.update(|cx| {
                    cx.global_mut::<LievreTheme>().0.mode = mode;
                    shot(format!("{i:02}-{}.png", mode.name()), cx);
                });
            }
            // The end of a long file too: nothing is cut after the last hunk.
            let long = cx.update(|cx| {
                let view = handle.entity(cx).ok()?.read(cx).shown()?;
                (view.row_count(cx) > 40).then_some(view)
            });
            if let Some(view) = long {
                cx.update(|cx| {
                    view.scroll_to_end(cx);
                    shot(format!("{i:02}-end-{}.png", Mode::Ink.name()), cx);
                });
            }
        }
        if count == 0 {
            cx.update(|cx| shot("empty.png".into(), cx));
        }
        cx.update(|cx| {
            if let Ok(review) = handle.entity(cx) {
                let review = review.read(cx);
                for (what, time) in &review.timings {
                    println!("{:>7.0} ms  {what}", time.as_secs_f64() * 1000.0);
                }
                review.print_progress();
            }
            cx.quit()
        });
    })
    .detach();
}

#[cfg(not(feature = "capture"))]
pub fn run(_: Options, _: Arc<Context>, _: PrRef, cx: &mut App) {
    eprintln!("{}", t("capture.feature_required"));
    cx.quit();
}

#[cfg(test)]
mod tests {
    use super::validate_marks;
    use hunk_review_core::i18n::{set_test_locale, t};

    #[test]
    fn preflight_checks_every_mark() {
        set_test_locale("ja");
        let counts = [Some(2), Some(1), None, Some(0)];
        assert_eq!(validate_marks(&[(0, 1), (1, 0)], &counts, None), Ok(()));
        for (file, hunk, error) in [
            (
                4,
                0,
                "\u{30d5}\u{30a1}\u{30a4}\u{30eb}\u{304c}\u{7121}\u{3044}: 4:0",
            ),
            (1, 1, "hunk \u{304c}\u{7121}\u{3044}: 1:1"),
            (2, 0, "hunk \u{304c}\u{7121}\u{3044}: 2:0"),
            (3, 0, "hunk \u{304c}\u{7121}\u{3044}: 3:0"),
        ] {
            assert_eq!(
                validate_marks(&[(0, 1), (file, hunk)], &counts, None),
                Err(error.into())
            );
        }
    }

    #[test]
    fn preflight_checks_marks_load_before_writing() {
        set_test_locale("ja");
        let label = t("review.marks_load_failed");
        let error = Some(label);
        assert_eq!(
            validate_marks(&[(0, 0)], &[Some(1)], error),
            Err(format!("{label}: 0:0"))
        );
        assert_eq!(validate_marks(&[], &[Some(1)], error), Ok(()));
    }
}
