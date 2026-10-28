//! perl-logicnav: a GUI that shows the logic of a perl program as truth
//! tables, next to its OpTree and source.
//!
//! ```text
//! perl-logicnav some-program.pl args...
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
    ClearSelection, FocusEval, FocusNavFilter, Quit, RunOrContinue, StepLine, StepOver,
    CycleIdentity, ToggleBreakpoint, ToggleConsole, ToggleOpTree, ToggleOpTreeMode, ToggleTruthDock, Workspace,
};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("perl_logicnav=info,warn"))
        .init();
    let mut perl_args: Vec<String> = std::env::args().skip(1).collect();
    if perl_args.first().map(String::as_str) == Some("--") {
        perl_args.remove(0);
    }
    if perl_args.is_empty() || perl_args[0] == "--help" || perl_args[0] == "-h" {
        eprintln!("usage: perl-logicnav [--] [perl options] script.pl [args...]");
        std::process::exit(2);
    }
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
            KeyBinding::new("ctrl-shift-t", ToggleTruthDock, Some("Workspace")),
            KeyBinding::new("ctrl-o", ToggleOpTree, Some("Workspace")),
            KeyBinding::new("ctrl-p", ToggleConsole, Some("Workspace")),
            KeyBinding::new("ctrl-i", CycleIdentity, Some("Workspace")),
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
                |_, cx| cx.new(|cx| Workspace::new(perl_args, cx)),
            )
            .expect("open window");
        window
            .update(cx, |ws, window, cx| {
                window.focus(&ws.focus_handle(cx));
            })
            .ok();
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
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
