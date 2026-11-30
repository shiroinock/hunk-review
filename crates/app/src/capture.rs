//! `--capture <dir>`: opens the PR in a window off the screen (never focused), shows each file
//! in turn, and writes what the window shows with GPUI's `Window::render_to_image`. No screen
//! recording permission is needed. Built with the feature `capture` only.
use std::path::PathBuf;
use std::sync::Arc;

use gpui::App;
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
    parse().ok_or_else(|| format!("--capture-mark が読めない: {value}"))
}

#[cfg(feature = "capture")]
pub fn run(Options { dir, marks }: Options, session: Arc<Context>, pr: PrRef, cx: &mut App) {
    use std::time::Duration;

    use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, point, px, size};
    use lievre_gpui::core::theme::Mode;
    use lievre_gpui::ui::LievreTheme;
    use lievre_gpui::ui::unified::UnifiedDiffEvent;

    use crate::review::{Review, State};

    std::fs::create_dir_all(&dir).expect("書き出し先を作れない");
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
            cx.new(|cx| Review::new(session, pr, cx))
        })
        .expect("窓を開けない");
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
                    .expect("書き出せない")
                    .save(&path)
                    .expect("PNG を書けない");
            })
            .ok();
            println!("{}", path.display());
        };
        wait(cx).await;
        let count = cx.update(|cx| {
            let Ok(review) = handle.entity(cx) else {
                return 0;
            };
            let review = review.read(cx);
            if !marks.is_empty()
                && let State::Failed(error) = &review.state
            {
                eprintln!("{error}");
                std::process::exit(2);
            }
            review.file_count()
        });
        if let Some((file, hunk)) = marks.iter().find(|&&(file, _)| file >= count) {
            eprintln!("ファイルが無い: {file}:{hunk}");
            std::process::exit(2);
        }
        for i in 0..count {
            cx.update(|cx| {
                if let Ok(review) = handle.entity(cx) {
                    review.update(cx, |this, cx| this.open_file(i, cx));
                }
            });
            wait(cx).await;
            for &(_, hunk) in marks.iter().filter(|&&(file, _)| file == i) {
                let emitted = cx.update(|cx| {
                    let Some(view) = handle.entity(cx).ok().and_then(|r| r.read(cx).shown()) else {
                        return false;
                    };
                    if hunk >= view.read(cx).viewed().len() {
                        return false;
                    }
                    view.update(cx, |_, cx| {
                        cx.emit(UnifiedDiffEvent::Viewed { hunk, viewed: true })
                    });
                    true
                });
                if !emitted {
                    eprintln!("hunk が無い: {i}:{hunk}");
                    std::process::exit(2);
                }
                let error = cx.update(|cx| {
                    handle
                        .entity(cx)
                        .ok()
                        .and_then(|r| r.read(cx).marks_error())
                });
                if let Some(error) = error {
                    eprintln!("{error}: {i}:{hunk}");
                    std::process::exit(2);
                }
            }
            for mode in [Mode::Paper, Mode::Ink] {
                cx.update(|cx| {
                    cx.global_mut::<LievreTheme>().0.mode = mode;
                    shot(format!("{i:02}-{}.png", mode.name()), cx);
                });
            }
            // The end of a long file too: nothing is cut after the last hunk.
            let long = cx.update(|cx| {
                let view = handle.entity(cx).ok()?.read(cx).shown()?;
                (view.read(cx).row_count() > 40).then_some(view)
            });
            if let Some(view) = long {
                cx.update(|cx| {
                    view.update(cx, |v, cx| v.scroll_to_line(usize::MAX, cx));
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
    eprintln!("--capture は feature capture で作ったときだけ使える(cargo run --features capture)");
    cx.quit();
}
