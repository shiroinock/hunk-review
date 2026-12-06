//! hunk-review: a GitHub PR, every file in full, in tabs.
mod capture;
mod diff_mode;
mod history;
mod jump;
mod lsp_worker;
mod review;
mod review_progress;
mod scroll_anchor;

use std::sync::Arc;
use std::time::SystemTime;

use gpui::{App, AppContext, Bounds, WindowAppearance, WindowBounds, WindowOptions, px, size};
use hunk_review_core::cleanup::{self, RunOptions};
use hunk_review_core::config::{self, Config, Dirs};
use hunk_review_core::i18n::{self, t, t_args};
use hunk_review_core::pr::{Gh, PrRef};
use hunk_review_core::proc::Runner;
use hunk_review_core::repo::Git;
use hunk_review_core::session::Context;
use lievre_gpui::core::theme::{Mode, Theme, ThemeSetting};
use lievre_gpui::tokens::SCHEMES;
use lievre_gpui::ui::LievreTheme;

use crate::review::Review;

struct Args {
    target: Option<String>,
    theme: Option<ThemeSetting>,
    capture: Option<capture::Options>,
    clean: bool,
    dry_run: bool,
}

fn usage() -> String {
    t("main.usage").into()
}

fn args() -> Result<Args, String> {
    let mut target = None;
    let mut theme = None;
    let mut capture = None;
    let mut clean = false;
    let mut dry_run = false;
    #[cfg(feature = "capture")]
    let mut marks = Vec::new();
    #[cfg(feature = "capture")]
    let mut thread = None;
    #[cfg(feature = "capture")]
    let mut compose = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .ok_or_else(|| t_args("main.value_required", &[("arg", &arg)]))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            "--theme" => {
                let v = value()?;
                theme = Some(
                    ThemeSetting::parse(&v)
                        .ok_or_else(|| t_args("main.invalid_theme", &[("theme", &v)]))?,
                );
            }
            "--capture" => capture = Some(value()?.into()),
            "--clean" => clean = true,
            "--dry-run" => dry_run = true,
            #[cfg(feature = "capture")]
            "--capture-mark" => marks.push(capture::parse_mark(&value()?)?),
            #[cfg(feature = "capture")]
            "--capture-thread" => {
                if thread.is_some() {
                    return Err(t_args("main.duplicate_arg", &[("arg", &arg)]));
                }
                thread = Some(capture::parse_thread(&value()?)?);
            }
            #[cfg(feature = "capture")]
            "--capture-compose" => {
                if compose.is_some() {
                    return Err(t_args("main.duplicate_arg", &[("arg", &arg)]));
                }
                compose = Some(capture::parse_compose(&value()?)?);
            }
            _ if arg.starts_with('-') && arg.len() > 1 && !arg.starts_with("-#") => {
                return Err(t_args("main.unknown_arg", &[("arg", &arg)]));
            }
            _ if target.is_none() => target = Some(arg),
            _ => return Err(t_args("main.one_pr", &[("arg", &arg)])),
        }
    }
    #[cfg(feature = "capture")]
    let capture = match capture {
        Some(dir) => Some(capture::Options {
            dir,
            marks,
            thread,
            compose,
        }),
        None if marks.is_empty() && thread.is_none() && compose.is_none() => None,
        None => return Err(t("main.capture_required").into()),
    };
    if clean && (target.is_some() || theme.is_some() || capture.is_some()) {
        return Err(t("main.clean_options").into());
    }
    if !clean && dry_run {
        return Err(t("main.clean_required").into());
    }
    if !clean && target.is_none() {
        return Err(usage());
    }
    Ok(Args {
        target,
        theme,
        capture,
        clean,
        dry_run,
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

struct Launch {
    context: Arc<Context>,
    pr: PrRef,
    theme: ThemeSetting,
    capture: Option<capture::Options>,
}

fn setup() -> Result<Option<Launch>, String> {
    // Localize argument diagnostics while keeping help available if settings cannot be read.
    let dirs = Dirs::from_env();
    // Initialize before reading the config so that its own error is localized too.
    match &dirs {
        Ok(dirs) => i18n::init(&Config::locale_hint(&dirs.config_file()), dirs),
        Err(_) => i18n::init_without_overrides(),
    }
    let args = args()?;
    let dirs = dirs.map_err(|e| format!("{e:#}"))?;
    let config = Config::load(&dirs.config_file()).map_err(|e| format!("{e:#}"))?;
    if args.clean {
        clean(&dirs, &config, args.dry_run).map_err(|e| format!("{e:#}"))?;
        return Ok(None);
    }
    let theme = args.theme.unwrap_or(match config.ui.theme {
        config::Theme::System => ThemeSetting::System,
        config::Theme::Paper => ThemeSetting::Fixed(Mode::Paper),
        config::Theme::Ink => ThemeSetting::Fixed(Mode::Ink),
    });
    let cx = Context::new(dirs, config).map_err(|e| format!("{e:#}"))?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let pr = cx
        .target(args.target.as_deref().ok_or_else(usage)?, &cwd)
        .map_err(|e| format!("{e:#}"))?;
    Ok(Some(Launch {
        context: Arc::new(cx),
        pr,
        theme,
        capture: args.capture,
    }))
}

fn clean(dirs: &Dirs, config: &Config, dry_run: bool) -> anyhow::Result<()> {
    let runner = Runner::new(dirs)?;
    let git = Git::new(&runner)?;
    let gh = if config.cleanup.closed {
        match Gh::new(&runner, &config.gh.wrapper) {
            Ok(gh) => Some(gh),
            Err(error) => {
                runner.warn(&t_args(
                    "main.skip_closed_cleanup",
                    &[("error", &format_args!("{error:#}"))],
                ));
                None
            }
        }
    } else {
        None
    };
    cleanup::run(
        dirs,
        &config.cleanup,
        &runner,
        &git,
        gh.as_ref(),
        RunOptions {
            now: SystemTime::now(),
            dry_run,
        },
        |path, reason| {
            let path = path.display().to_string().replace(['\r', '\n'], "\\n");
            println!("{path} {reason}");
        },
    )
}

fn main() {
    let Launch {
        context,
        pr,
        theme,
        capture,
    } = match setup() {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if let Err(error) = lsp_worker::install_signals() {
        eprintln!(
            "{}",
            t_args(
                "main.signal_failed",
                &[("error", &format_args!("{error:#}"))]
            )
        );
        std::process::exit(2);
    }
    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_app_quit(|_| {
            lsp_worker::shutdown_all();
            std::future::ready(())
        })
        .detach();
        lievre_gpui::ui::load_fonts(cx);
        lievre_gpui::ui::code_view::init(cx);
        lievre_gpui::ui::textarea::init(cx);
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
        .unwrap_or_else(|error| panic!("{}: {error}", t("main.open_window")));
        cx.activate(true);
    });
}
