//! perl-logicnav: a GUI that shows the logic of a perl program as truth
//! tables, next to its OpTree and source.
//!
//! ```text
//! perl-logicnav some-program.pl args...
//! perl-logicnav --env DEBUG=1 --env PERL5LIB=lib some-program.pl args...
//! perl-logicnav -- -Ilib -MDevel::Cover some-program.pl args...
//! ```

mod scrollbar;
mod session;
mod theme;
mod truth_table;
mod truth_view;
#[cfg(test)]
mod ui_tests;
mod util;
mod worker_client;
mod workspace;

use gpui::{
    App, Application, Bounds, Focusable, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions,
    prelude::*, px, size,
};
use theme::Theme;
use workspace::{
    ClearSelection, CloseTruthWindow, CursorDown, CursorLeft, CursorRight, CursorUp, CycleIdentity, CycleTabWidth,
    ExtendDown, ExtendUp, FocusEval, FocusNavFilter, OpenTruthTable, Quit,
    RunOrContinue, StepLine, StepOver, ToggleBreakpoint, ToggleConsole, ToggleOpTree, ToggleOpTreeMode,
    Workspace,
};

/// Our own options come first: `--env NAME=VALUE` (repeatable) adds to
/// the environment perl runs in. Everything from `--`, or from the first
/// other argument, goes to perl. `Err("")` asks for the usage.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(Vec<String>, Vec<(String, String)>), String> {
    let mut args = args.into_iter();
    let mut env = Vec::new();
    let mut perl_args: Vec<String> = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--" => {
                perl_args.extend(args.by_ref());
                break;
            }
            "--help" | "-h" => return Err(String::new()),
            "--env" => {
                let Some(kv) = args.next() else { return Err("--env needs NAME=VALUE".into()) };
                env.push(split_env(&kv)?);
            }
            _ if a.starts_with("--env=") => env.push(split_env(&a["--env=".len()..])?),
            _ => {
                perl_args.push(a);
                perl_args.extend(args.by_ref());
                break;
            }
        }
    }
    if perl_args.is_empty() {
        return Err(String::new());
    }
    Ok((perl_args, env))
}

fn split_env(kv: &str) -> Result<(String, String), String> {
    match kv.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
        _ => Err(format!("--env expects NAME=VALUE, not {kv:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn env_options_precede_perl_args() {
        let (perl, env) = parse_args(args(&["--env", "A=1", "--env=B=x=y", "-Ilib", "s.pl", "--env", "z"])).unwrap();
        assert_eq!(perl, args(&["-Ilib", "s.pl", "--env", "z"]), "after the first perl arg everything is perl's");
        assert_eq!(env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "x=y".to_string())]);
        let (perl, env) = parse_args(args(&["--", "--env", "s.pl"])).unwrap();
        assert_eq!(perl, args(&["--env", "s.pl"]));
        assert!(env.is_empty());
        assert_eq!(parse_args(args(&[])), Err(String::new()));
        assert_eq!(parse_args(args(&["--help"])), Err(String::new()));
        assert!(parse_args(args(&["--env", "NOEQ", "s.pl"])).unwrap_err().contains("NAME=VALUE"));
        assert!(parse_args(args(&["--env"])).unwrap_err().contains("NAME=VALUE"));
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("perl_logicnav=info,warn"))
        .init();
    let (perl_args, env) = match parse_args(std::env::args().skip(1)) {
        Ok(ok) => ok,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("perl-logicnav: {msg}");
            }
            eprintln!("usage: perl-logicnav [--env NAME=VALUE]... [--] [perl options] script.pl [args...]");
            std::process::exit(2);
        }
    };
    // ASCII only: gpui's X11 backend also stores the title as a latin-1
    // WM_NAME, which some window managers show.
    let title = format!("perl-logicnav: {}", perl_args.join(" "));

    Application::new().run(move |cx: &mut App| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-t", ToggleOpTreeMode, Some("Workspace")),
            KeyBinding::new("escape", ClearSelection, Some("Workspace")),
            KeyBinding::new("f5", RunOrContinue, Some("Workspace")),
            KeyBinding::new("f10", StepOver, Some("Workspace")),
            KeyBinding::new("f11", StepLine, Some("Workspace")),
            KeyBinding::new("f9", ToggleBreakpoint, Some("Workspace")),
            KeyBinding::new("ctrl-e", FocusEval, Some("Workspace")),
            KeyBinding::new("ctrl-f", FocusNavFilter, Some("Workspace")),
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
            KeyBinding::new("ctrl-o", ToggleOpTree, Some("Workspace")),
            KeyBinding::new("ctrl-p", ToggleConsole, Some("Workspace")),
            KeyBinding::new("ctrl-shift-i", CycleTabWidth, Some("Workspace")),
            // cursor keys in the pane last clicked
            KeyBinding::new("up", CursorUp, Some("Workspace")),
            KeyBinding::new("down", CursorDown, Some("Workspace")),
            KeyBinding::new("shift-up", ExtendUp, Some("Workspace")),
            KeyBinding::new("shift-down", ExtendDown, Some("Workspace")),
            KeyBinding::new("left", CursorLeft, Some("Workspace")),
            KeyBinding::new("right", CursorRight, Some("Workspace")),
            // in a truth-table window
            KeyBinding::new("ctrl-i", CycleIdentity, Some("TruthWindow")),
            KeyBinding::new("escape", ClearSelection, Some("TruthWindow")),
            KeyBinding::new("ctrl-w", CloseTruthWindow, Some("TruthWindow")),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(title.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_, cx| cx.new(|cx| Workspace::with_env(perl_args, env, cx)),
            )
            .expect("open window");
        window
            .update(cx, |ws, window, cx| {
                window.focus(&ws.focus_handle(cx));
            })
            .ok();
        // closing the main window ends the session, truth-table windows
        // and all
        let main_id = window.window_id();
        cx.on_window_closed(move |cx| {
            if !cx.windows().iter().any(|w| w.window_id() == main_id) {
                // Not directly: on X11 the platform client is still
                // borrowed while it delivers the close, and `quit`
                // borrows it again ("RefCell already borrowed").
                cx.spawn(async move |cx| {
                    cx.update(|cx| cx.quit()).ok();
                })
                .detach();
            }
        })
        .detach();
        cx.activate(true);
    });
}
