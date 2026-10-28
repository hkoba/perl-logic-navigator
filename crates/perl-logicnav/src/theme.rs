//! Fonts and colours shared by every view.
//!
//! gpui's built-in monospace alias (`.ZedMono` = Lilex) is not installed on
//! most Linux machines, and a missing family silently falls back to a
//! proportional font. So we pick the first installed family from a
//! preference list and keep it in a [`Global`].

use gpui::{App, Global, Hsla, SharedString, hsla, rgb};

pub struct Theme {
    pub mono_font: SharedString,
    pub ui_font: SharedString,
    pub bg: Hsla,
    pub panel_bg: Hsla,
    pub fg: Hsla,
    pub muted_fg: Hsla,
    pub border: Hsla,
    pub gutter_fg: Hsla,
    pub cop_line_bg: Hsla,
    pub selection_bg: Hsla,
    pub current_op_bg: Hsla,
    pub accent: Hsla,
    /// The line the debugger stopped at.
    pub stop_line_bg: Hsla,
    pub breakpoint_fg: Hsla,
    pub button_bg: Hsla,
    pub button_disabled_fg: Hsla,
    pub scrollbar: Hsla,
    /// Background of header chips (fixed / hidden conditions).
    pub chip_bg: Hsla,
    /// Text of a truth-table row with several outcomes.
    pub mixed_fg: Hsla,
    /// Source lines of the selected truth-table row.
    pub hl_outcome_bg: Hsla,
    pub hl_cond_bg: Hsla,
    pub hl_stmt_bg: Hsla,
}

impl Global for Theme {}

const MONO_PREFERENCE: &[&str] = &[
    "Adwaita Mono",
    "Hack",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "monospace",
];

const UI_PREFERENCE: &[&str] = &["Adwaita Sans", "Cantarell", "Noto Sans", "DejaVu Sans", "sans-serif"];

fn pick_font(installed: &[String], env_var: &str, prefs: &[&'static str]) -> SharedString {
    if let Ok(name) = std::env::var(env_var) {
        if !name.is_empty() {
            return name.into();
        }
    }
    for p in prefs {
        if installed.iter().any(|f| f == p) {
            return (*p).into();
        }
    }
    prefs.last().copied().unwrap_or("monospace").into()
}

impl Theme {
    pub fn install(cx: &mut App) {
        let installed = cx.text_system().all_font_names();
        let mono_font = pick_font(&installed, "LOGICNAV_MONO_FONT", MONO_PREFERENCE);
        let ui_font = pick_font(&installed, "LOGICNAV_UI_FONT", UI_PREFERENCE);
        log::info!("fonts: mono={mono_font} ui={ui_font}");
        cx.set_global(Theme {
            mono_font,
            ui_font,
            bg: rgb(0x1e1e24).into(),
            panel_bg: rgb(0x26262e).into(),
            fg: rgb(0xe6e6e6).into(),
            muted_fg: rgb(0x9a9aa6).into(),
            border: rgb(0x3a3a46).into(),
            gutter_fg: rgb(0x6e6e7a).into(),
            cop_line_bg: hsla(0.6, 0.3, 0.25, 0.35),
            selection_bg: hsla(0.12, 0.6, 0.45, 0.45),
            current_op_bg: hsla(0.33, 0.5, 0.35, 0.5),
            accent: rgb(0x7aa2f7).into(),
            stop_line_bg: hsla(0.14, 0.75, 0.42, 0.6),
            breakpoint_fg: hsla(0.0, 0.8, 0.62, 1.),
            button_bg: rgb(0x3a3a50).into(),
            button_disabled_fg: rgb(0x5e5e6a).into(),
            scrollbar: hsla(0., 0., 1., 0.4),
            chip_bg: rgb(0x3a3a50).into(),
            mixed_fg: hsla(0.08, 0.9, 0.7, 1.),
            hl_outcome_bg: hsla(0.95, 0.7, 0.45, 0.6),
            hl_cond_bg: hsla(0.55, 0.8, 0.45, 0.55),
            hl_stmt_bg: hsla(0.75, 0.5, 0.45, 0.45),
        });
    }

    pub fn get(cx: &App) -> &Theme {
        cx.global::<Theme>()
    }
}
