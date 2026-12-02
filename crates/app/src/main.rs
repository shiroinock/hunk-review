//! hunk-review: a GitHub PR, every file in full, in tabs.
//!
//!   hunk-review <PR> [--theme system|paper|ink] [--clone <path>]
//!       <PR>: owner/repo#123, https://github.com/owner/repo/pull/123, or 123 inside a clone
//!   hunk-review --clean [--dry-run]    古い worktree の掃除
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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use gpui::{App, AppContext, Bounds, WindowAppearance, WindowBounds, WindowOptions, px, size};
use hunk_review_core::cleanup::{self, RunOptions};
use hunk_review_core::config::{self, Config, Dirs};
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
    local_clone: Option<PathBuf>,
    clean: bool,
    dry_run: bool,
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
    let mut local_clone = None;
    let mut clean = false;
    let mut dry_run = false;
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
            "--clone" => local_clone = Some(value()?.into()),
            "--clean" => clean = true,
            "--dry-run" => dry_run = true,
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
    if clean && (target.is_some() || theme.is_some() || capture.is_some() || local_clone.is_some())
    {
        return Err("--clean に指定できるのは --dry-run だけ".into());
    }
    if !clean && dry_run {
        return Err("--dry-run には --clean が要る".into());
    }
    if !clean && target.is_none() {
        return Err(usage());
    }
    Ok(Args {
        target,
        theme,
        capture,
        local_clone,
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
    let args = args()?;
    let dirs = Dirs::from_env().map_err(|e| format!("{e:#}"))?;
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
    let mut cx = Context::new(dirs, config).map_err(|e| format!("{e:#}"))?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let pr = cx
        .target(args.target.as_deref().ok_or_else(usage)?, &cwd)
        .map_err(|e| format!("{e:#}"))?;
    if let Some(path) = args.local_clone {
        cx.config.clones.insert(pr.repo_arg(), path);
    }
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
        Gh::new(&runner, &config.gh.wrapper).ok()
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
        eprintln!("シグナルの準備失敗: {error:#}");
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
