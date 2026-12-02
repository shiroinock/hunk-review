//! hunk-review: a GitHub PR, every file in full, in tabs.
//!
//!   hunk-review <PR> [--theme system|paper|ink]
//!       <PR>: owner/repo#123, https://github.com/owner/repo/pull/123, or 123 inside a clone
//!   hunk-review <PR> --capture <dir>   PNGs of the window (feature capture), then quits
//!       --capture-mark <file>:<hunk>   mark a hunk before capture (zero-based, repeatable)
//!
//! Settings: $XDG_CONFIG_HOME/hunk-review/config.toml. Clones and worktrees:
//! $XDG_CACHE_HOME/hunk-review. Log and marks: $XDG_STATE_HOME/hunk-review.
mod capture;
mod diff_mode;
mod history;
mod jump;
mod lsp_worker;
mod review;
mod review_progress;
mod scroll_anchor;

use std::sync::Arc;

use gpui::{App, AppContext, Bounds, WindowAppearance, WindowBounds, WindowOptions, px, size};
use hunk_review_core::config::{self, Config, Dirs};
use hunk_review_core::pr::PrRef;
use hunk_review_core::session::Context;
use lievre_gpui::core::theme::{Mode, Theme, ThemeSetting};
use lievre_gpui::tokens::SCHEMES;
use lievre_gpui::ui::LievreTheme;

use crate::review::Review;

struct Args {
    target: String,
    theme: Option<ThemeSetting>,
    capture: Option<capture::Options>,
}

fn usage() -> String {
    include_str!("main.rs")
        .lines()
        .take_while(|l| l.starts_with("//!"))
        .map(|l| l.trim_start_matches("//!").strip_prefix(' ').unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

fn args() -> Result<Args, String> {
    let mut target = None;
    let mut theme = None;
    let mut capture = None;
    #[cfg(feature = "capture")]
    let mut marks = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} に値が要る"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            "--theme" => {
                let v = value()?;
                theme = Some(
                    ThemeSetting::parse(&v)
                        .ok_or(format!("--theme {v} は system・paper・ink のどれか"))?,
                );
            }
            "--capture" => capture = Some(value()?.into()),
            #[cfg(feature = "capture")]
            "--capture-mark" => marks.push(capture::parse_mark(&value()?)?),
            _ if arg.starts_with('-') && arg.len() > 1 && !arg.starts_with("-#") => {
                return Err(format!("知らない引数 {arg}"));
            }
            _ if target.is_none() => target = Some(arg),
            _ => return Err(format!("PR は1つだけ: {arg}")),
        }
    }
    #[cfg(feature = "capture")]
    let capture = match capture {
        Some(dir) => Some(capture::Options { dir, marks }),
        None if marks.is_empty() => None,
        None => return Err("--capture-mark には --capture が要る".into()),
    };
    Ok(Args {
        target: target.ok_or_else(usage)?,
        theme,
        capture,
    })
}

pub fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

/// Follows the OS appearance while open, unless the theme is fixed.
pub fn follow_appearance(window: &mut gpui::Window, setting: ThemeSetting) {
    window
        .observe_window_appearance(move |window, cx| {
            if setting == ThemeSetting::System {
                cx.global_mut::<LievreTheme>().0.mode =
                    setting.resolve(is_dark(window.appearance()));
                cx.refresh_windows();
            }
        })
        .detach();
}

fn setup() -> Result<(Arc<Context>, PrRef, ThemeSetting, Option<capture::Options>), String> {
    let args = args()?;
    let dirs = Dirs::from_env().map_err(|e| format!("{e:#}"))?;
    let config = Config::load(&dirs.config_file()).map_err(|e| format!("{e:#}"))?;
    let theme = args.theme.unwrap_or(match config.ui.theme {
        config::Theme::System => ThemeSetting::System,
        config::Theme::Paper => ThemeSetting::Fixed(Mode::Paper),
        config::Theme::Ink => ThemeSetting::Fixed(Mode::Ink),
    });
    let cx = Context::new(dirs, config).map_err(|e| format!("{e:#}"))?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let pr = cx
        .target(&args.target, &cwd)
        .map_err(|e| format!("{e:#}"))?;
    Ok((Arc::new(cx), pr, theme, args.capture))
}

fn main() {
    if let Err(error) = lsp_worker::install_signals() {
        eprintln!("シグナルの準備失敗: {error:#}");
        std::process::exit(2);
    }
    let (context, pr, theme, capture) = match setup() {
        Ok(s) => s,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_app_quit(|_| {
            lsp_worker::shutdown_all();
            std::future::ready(())
        })
        .detach();
        lievre_gpui::ui::load_fonts(cx);
        lievre_gpui::ui::code_view::init(cx);
        let mode = theme.resolve(is_dark(cx.window_appearance()));
        cx.set_global(LievreTheme(Theme::new(SCHEMES[0].clone(), mode)));
        if let Some(dir) = capture {
            capture::run(dir, context, pr, cx);
            return;
        }
        let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(format!("hunk-review · {}", pr.short()).into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                follow_appearance(window, theme);
                cx.new(|cx| Review::new(context, pr, true, cx))
            },
        )
        .expect("窓を開けない");
        cx.activate(true);
    });
}
