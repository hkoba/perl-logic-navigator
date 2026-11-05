//! perl-logicnav: a GUI that shows the logic of a perl program as truth
//! tables, next to its OpTree and source.
//!
//! ```text
//! perl-logicnav some-program.pl args...
//! perl-logicnav --env DEBUG=1 --env PERL5LIB=lib some-program.pl args...
//! perl-logicnav -- -Ilib -MDevel::Cover some-program.pl args...
//! perl-logicnav --session some-program.pl      # some-program.pl.logicnav.json
//! ```

mod scrollbar;
mod session;
mod session_file;
mod settings;
mod sigs;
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
use session_file::SessionDoc;
use settings::Settings;
use theme::Theme;
use workspace::{
    ClearSelection, CloseTruthWindow, CursorDown, CursorLeft, CursorRight, CursorUp, CycleIdentity, CycleTabWidth,
    ExtendDown, ExtendUp, FocusEval, FocusNavFilter, Launch, OpenTruthTable, Quit,
    RunOrContinue, SaveSession, StepLine, StepOver, ToggleBreakpoint, ToggleConsole, ToggleOpTree, ToggleOpTreeMode,
    Workspace,
};

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    perl_args: Vec<String>,
    env: Vec<(String, String)>,
    /// `--session PATH`: a session file, or the script it belongs to.
    session: Option<String>,
    /// `--recent`: list the sessions used last and exit.
    recent: bool,
}

/// Our own options come first: `--env NAME=VALUE` (repeatable) adds to
/// the environment perl runs in, `--session PATH` restores a session
/// (perl's arguments may then be left out), `--recent` lists sessions.
/// Everything from `--`, or from the first other argument, goes to perl.
/// `Err("")` asks for the usage.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<CliArgs, String> {
    let mut args = args.into_iter();
    let mut cli = CliArgs::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--" => {
                cli.perl_args.extend(args.by_ref());
                break;
            }
            "--help" | "-h" => return Err(String::new()),
            "--recent" => cli.recent = true,
            "--env" => {
                let Some(kv) = args.next() else { return Err("--env needs NAME=VALUE".into()) };
                cli.env.push(split_env(&kv)?);
            }
            _ if a.starts_with("--env=") => cli.env.push(split_env(&a["--env=".len()..])?),
            "--session" => {
                let Some(p) = args.next() else { return Err("--session needs a path".into()) };
                cli.session = Some(p);
            }
            _ if a.starts_with("--session=") => cli.session = Some(a["--session=".len()..].to_string()),
            _ => {
                cli.perl_args.push(a);
                cli.perl_args.extend(args.by_ref());
                break;
            }
        }
    }
    if cli.perl_args.is_empty() && cli.session.is_none() && !cli.recent {
        return Err(String::new());
    }
    Ok(cli)
}

/// The session `--session ARG` names: its file (made absolute) and
/// contents. A script without a session file yet starts a new session
/// that will be saved next to it.
fn session_from_arg(arg: &str) -> Result<(std::path::PathBuf, SessionDoc), String> {
    let path = session_file::resolve_session_arg(arg);
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?.join(path)
    };
    if path.is_file() {
        let doc = session_file::load(&path)?;
        return Ok((path, doc));
    }
    if !arg.ends_with(session_file::SESSION_SUFFIX) && std::path::Path::new(arg).is_file() {
        return Ok((path, SessionDoc { perl_args: vec![arg.to_string()], ..SessionDoc::default() }));
    }
    Err(format!("no session file {}", path.display()))
}

fn split_env(kv: &str) -> Result<(String, String), String> {
    match kv.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
        _ => Err(format!("--env expects NAME=VALUE, not {kv:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{CliArgs, parse_args};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn env_options_precede_perl_args() {
        let cli = parse_args(args(&["--env", "A=1", "--env=B=x=y", "-Ilib", "s.pl", "--env", "z"])).unwrap();
        assert_eq!(cli.perl_args, args(&["-Ilib", "s.pl", "--env", "z"]), "after the first perl arg everything is perl's");
        assert_eq!(cli.env, vec![("A".to_string(), "1".to_string()), ("B".to_string(), "x=y".to_string())]);
        let cli = parse_args(args(&["--", "--env", "s.pl"])).unwrap();
        assert_eq!(cli.perl_args, args(&["--env", "s.pl"]));
        assert!(cli.env.is_empty());
        assert_eq!(parse_args(args(&[])), Err(String::new()));
        assert_eq!(parse_args(args(&["--help"])), Err(String::new()));
        assert!(parse_args(args(&["--env", "NOEQ", "s.pl"])).unwrap_err().contains("NAME=VALUE"));
        assert!(parse_args(args(&["--env"])).unwrap_err().contains("NAME=VALUE"));
    }

    #[test]
    fn session_options() {
        let cli = parse_args(args(&["--session", "s.pl"])).unwrap();
        assert_eq!(cli, CliArgs { session: Some("s.pl".into()), ..CliArgs::default() });
        let cli = parse_args(args(&["--session=s.pl.logicnav.json", "--env", "A=1", "s.pl", "x"])).unwrap();
        assert_eq!(cli.session.as_deref(), Some("s.pl.logicnav.json"));
        assert_eq!(cli.perl_args, args(&["s.pl", "x"]));
        assert!(parse_args(args(&["--session"])).unwrap_err().contains("path"));
        assert!(parse_args(args(&["--recent"])).unwrap().recent);
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("perl_logicnav=info,warn"))
        .init();
    let usage = || -> ! {
        eprintln!(
            "usage: perl-logicnav [--env NAME=VALUE]... [--session PATH] [--] [perl options] script.pl [args...]\n       perl-logicnav --recent"
        );
        std::process::exit(2);
    };
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(ok) => ok,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("perl-logicnav: {msg}");
            }
            usage();
        }
    };
    let settings_path = settings::config_path();
    let settings = Settings::load_from(settings_path.as_deref());
    if cli.recent {
        for r in &settings.recent_sessions {
            println!("{}", r.path);
        }
        return;
    }
    let session = match cli.session.as_deref().map(session_from_arg) {
        Some(Ok(s)) => Some(s),
        Some(Err(msg)) => {
            eprintln!("perl-logicnav: {msg}");
            usage();
        }
        None => None,
    };
    // the command line's perl arguments replace the session's; `--env`
    // adds to the session's (the later value of a name wins)
    let perl_args = if cli.perl_args.is_empty() {
        session.as_ref().map(|(_, d)| d.perl_args.clone()).unwrap_or_default()
    } else {
        cli.perl_args
    };
    if perl_args.is_empty() {
        eprintln!("perl-logicnav: the session names no perl arguments");
        usage();
    }
    let mut env: Vec<(String, String)> = session.as_ref().map(|(_, d)| d.env.clone()).unwrap_or_default();
    for (k, v) in cli.env {
        env.retain(|(ek, _)| *ek != k);
        env.push((k, v));
    }
    let cwd = session.as_ref().and_then(|(_, d)| d.cwd.clone()).map(std::path::PathBuf::from);
    if let Some(d) = &cwd
        && !d.is_dir()
    {
        eprintln!("perl-logicnav: the session's directory {} is gone", d.display());
        std::process::exit(2);
    }
    // ASCII only: gpui's X11 backend also stores the title as a latin-1
    // WM_NAME, which some window managers show.
    let title = format!("perl-logicnav: {}", perl_args.join(" "));
    let window_size = settings.window.map(|w| w.size()).unwrap_or(size(px(1400.), px(900.)));
    let launch = Launch { perl_args, env, cwd, session, settings, settings_path };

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
            KeyBinding::new("ctrl-s", SaveSession, Some("Workspace")),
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
        let bounds = Bounds::centered(None, window_size, cx);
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
                |_, cx| cx.new(|cx| Workspace::launch(launch, cx)),
            )
            .expect("open window");
        window
            .update(cx, |ws, window, cx| {
                window.focus(&ws.focus_handle(cx));
                // the window's place is a setting, taken as it closes
                let this = cx.entity();
                window.on_window_should_close(cx, move |window, cx| {
                    let b = window.bounds();
                    this.update(cx, |ws, _| ws.remember_window(b));
                    true
                });
            })
            .ok();
        // ctrl-q from another window (the main window handles its own:
        // `Workspace::quit`, since it cannot be updated from inside its
        // own key dispatch)
        cx.on_action(move |_: &Quit, cx: &mut App| {
            window.update(cx, |ws, window, _| ws.remember_window(window.bounds())).ok();
            cx.quit();
        });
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
