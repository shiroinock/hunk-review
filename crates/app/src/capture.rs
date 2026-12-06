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
    pub thread: Option<usize>,
    pub compose: Option<(usize, usize)>,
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

#[cfg(feature = "capture")]
pub fn parse_compose(value: &str) -> Result<(usize, usize), String> {
    parse_mark(value).map_err(|_| t_args("capture.invalid_compose", &[("value", &value)]))
}

#[cfg(any(feature = "capture", test))]
pub fn parse_thread(value: &str) -> Result<usize, String> {
    value
        .parse()
        .map_err(|_| t_args("capture.invalid_thread", &[("value", &value)]))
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
pub fn run(
    Options {
        dir,
        marks,
        thread,
        compose,
    }: Options,
    session: Arc<Context>,
    pr: PrRef,
    cx: &mut App,
) {
    use std::time::{Duration, Instant};

    use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, point, px, size};
    use lievre_gpui::core::theme::Mode;
    use lievre_gpui::ui::LievreTheme;

    use crate::review::{Review, State};

    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|error| panic!("{}: {error:?}", t("capture.create_dir")));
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
        .unwrap_or_else(|error| panic!("{}: {error:?}", t("main.open_window")));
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
        let wait_for_view_within =
            async |cx: &mut gpui::AsyncApp, ready: fn(&Review) -> bool, limit: Duration| {
                let deadline = Instant::now() + limit;
                loop {
                    let ready = cx.update(|cx| {
                        let _ = cx.update_window(any, |_, window, cx| window.draw(cx).clear(cx));
                        handle.entity(cx).is_ok_and(|review| ready(review.read(cx)))
                    });
                    if ready || Instant::now() >= deadline {
                        break ready;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                }
            };
        let wait_for_view = async |cx: &mut gpui::AsyncApp, ready: fn(&Review) -> bool| {
            wait_for_view_within(cx, ready, Duration::from_secs(15)).await
        };
        let shot = |name: String, cx: &mut App| {
            let path = dir.join(name);
            cx.update_window(any, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.refresh();
                window.draw(cx).clear(cx);
                window
                    .render_to_image()
                    .unwrap_or_else(|error| panic!("{}: {error:?}", t("capture.render_failed")))
                    .save(&path)
                    .unwrap_or_else(|error| panic!("{}: {error:?}", t("capture.write_png")));
            })
            .ok();
            println!("{}", path.display());
        };
        let shot_both = |stem: &str, cx: &mut App| {
            for mode in [Mode::Paper, Mode::Ink] {
                cx.global_mut::<LievreTheme>().0.mode = mode;
                shot(format!("{stem}-{}.png", mode.name()), cx);
            }
        };
        wait(cx).await;
        let count = cx.update(|cx| -> Result<usize, String> {
            let Ok(review) = handle.entity(cx) else {
                validate_marks(&marks, &[], None)?;
                return Ok(0);
            };
            let current = review.read(cx);
            if (!marks.is_empty() || thread.is_some() || compose.is_some())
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
        if !wait_for_view(cx, Review::capture_comments_settled).await {
            eprintln!("{}", t("capture.comments_timeout"));
        }
        let mut comparison_limit = Duration::from_secs(15);
        let mut warned_timeout = false;
        for i in 0..count {
            cx.update(|cx| {
                if let Ok(review) = handle.entity(cx) {
                    review.update(cx, |this, cx| this.open_file(i, cx));
                }
            });
            wait(cx).await;
            // After a comparison timed out, the next file waits only briefly; a file
            // that settles in time restores the full wait. The warning prints once.
            if wait_for_view_within(cx, Review::capture_file_settled, comparison_limit).await {
                comparison_limit = Duration::from_secs(15);
            } else {
                if !warned_timeout {
                    eprintln!("{}", t("capture.comments_timeout"));
                    warned_timeout = true;
                }
                comparison_limit = Duration::from_secs(2);
            }
            cx.update(|cx| shot_both(&format!("{i:02}"), cx));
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
        if let Some(index) = thread {
            let unavailable = || t_args("capture.thread_unavailable", &[("thread", &index)]);
            let opened = if wait_for_view(cx, Review::capture_comments_settled).await {
                cx.update(|cx| {
                    let review = handle.entity(cx).map_err(|_| unavailable())?;
                    review.update(cx, |review, cx| review.open_capture_thread(index, cx))
                })
            } else {
                Err(t("capture.comments_timeout").to_string())
            };
            let result = match opened {
                Ok(()) => {
                    wait_for_view(cx, |review| review.capture_thread_ready() != Some(false)).await;
                    // A thread opened in a diff may start loading the file's comparison; the
                    // Compare from bar names that version, so wait for the diff under it too.
                    if !wait_for_view_within(
                        cx,
                        Review::capture_file_settled,
                        Duration::from_secs(15),
                    )
                    .await
                        && !warned_timeout
                    {
                        eprintln!("{}", t("capture.comments_timeout"));
                    }
                    cx.update(|cx| {
                        handle
                            .entity(cx)
                            .ok()
                            .filter(|review| review.read(cx).capture_thread_ready() == Some(true))
                            .ok_or_else(unavailable)
                            .map(|_| shot_both(&format!("thread-{index}"), cx))
                    })
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                eprintln!("{error}");
                crate::lsp_worker::shutdown_all();
                std::process::exit(2);
            }
        }
        if let Some((file, hunk)) = compose {
            let opened = cx.update(|cx| {
                let Ok(review) = handle.entity(cx) else {
                    return false;
                };
                let counts = review.read(cx).capture_hunk_counts();
                if validate_marks(&[(file, hunk)], &counts, None).is_err() {
                    return false;
                }
                review.update(cx, |this, cx| this.open_file(file, cx));
                true
            });
            let composed = opened
                && wait_for_view(cx, Review::capture_file_settled).await
                && cx.update(|cx| {
                    handle.entity(cx).is_ok_and(|review| {
                        review.update(cx, |this, cx| this.capture_compose(hunk, cx))
                    })
                });
            if composed {
                cx.update(|cx| {
                    shot_both(&format!("{file:02}-compose-{hunk}"), cx);
                    if let Ok(review) = handle.entity(cx) {
                        review.update(cx, |this, cx| {
                            this.capture_cancel_compose(cx);
                            this.capture_open_send(cx);
                        });
                    }
                });
            }
            if !composed || !wait_for_view(cx, Review::capture_send_ready).await {
                eprintln!("{}", t("capture.compose_unavailable"));
                crate::lsp_worker::shutdown_all();
                std::process::exit(2);
            }
            cx.update(|cx| shot_both("send-confirmation", cx));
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
    use super::{parse_thread, validate_marks};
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

    #[test]
    fn capture_thread_numbers_are_zero_based() {
        assert_eq!(parse_thread("0"), Ok(0));
        assert_eq!(parse_thread("2"), Ok(2));
        for invalid in ["", "-1", "0:2", "first"] {
            assert!(parse_thread(invalid).is_err());
        }
    }
}
