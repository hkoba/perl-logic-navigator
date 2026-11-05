//! Global settings, kept in `$XDG_CONFIG_HOME/perl-logicnav/config.json`
//! and written back whenever one of them changes: the source view's tab
//! width, which panels are shown, the main window's size, the defaults
//! for new truth-table windows, and the sessions used last. Nothing here
//! belongs to one program; that is a session file (`session_file.rs`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{Bounds, Pixels, Point, Size, px};
use serde::{Deserialize, Serialize};

use crate::truth_table::CellStyle;

pub const SETTINGS_VERSION: u32 = 1;
pub const MAX_RECENT: usize = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub tab_width: usize,
    pub show_optree: bool,
    pub show_console: bool,
    /// Height of the console panel, in pixels.
    pub console_h: f32,
    /// Navigator: list files from perl's library directories.
    pub show_libs: bool,
    /// The main window; only its size is used when starting.
    pub window: Option<WindowRect>,
    /// Defaults for a new truth-table window.
    pub cell_style: CellStyle,
    pub cell_texts: Option<bool>,
    /// Session files used, newest first.
    pub recent_sessions: Vec<RecentSession>,
    /// Source view: the argument spec at the first line of the current
    /// sub, and a mark on the calls that do not fit their callee.
    pub show_signatures: bool,
    /// Argument helpers (`Pkg::name`) whose bodies the argument analysis
    /// follows symbolically in place of the call; the other subs of their
    /// packages come along.
    pub symexec_helpers: Vec<String>,
}

/// The helpers followed by default: `rearrange([NAME, VALUE], @_)`,
/// `m4i_args(@_)`, `args my $x => 'Int'`.
pub const DEFAULT_HELPERS: [&str; 4] = [
    "CGI::Util::rearrange",
    "MOP4Import::Opts::m4i_args",
    "Smart::Args::args",
    "Smart::Args::args_pos",
];

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            version: SETTINGS_VERSION,
            tab_width: 4,
            show_optree: true,
            show_console: true,
            console_h: 160.,
            show_libs: false,
            window: None,
            cell_style: CellStyle::Trace,
            cell_texts: None,
            recent_sessions: Vec::new(),
            show_signatures: true,
            symexec_helpers: DEFAULT_HELPERS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// A window's place on the screen, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl WindowRect {
    pub fn from_bounds(b: Bounds<Pixels>) -> WindowRect {
        WindowRect {
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            w: f32::from(b.size.width),
            h: f32::from(b.size.height),
        }
    }

    pub fn bounds(self) -> Bounds<Pixels> {
        Bounds {
            origin: Point { x: px(self.x), y: px(self.y) },
            size: Size { width: px(self.w), height: px(self.h) },
        }
    }

    pub fn size(self) -> Size<Pixels> {
        Size { width: px(self.w), height: px(self.h) }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecentSession {
    pub path: String,
    /// Unix seconds.
    pub last_used: u64,
}

/// `$XDG_CONFIG_HOME/perl-logicnav/config.json`, else
/// `$HOME/.config/perl-logicnav/config.json`; None when neither is set.
pub fn config_path() -> Option<PathBuf> {
    config_path_in(std::env::var_os("XDG_CONFIG_HOME").as_deref(), std::env::var_os("HOME").as_deref())
}

pub fn config_path_in(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let base = match xdg {
        Some(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(home.filter(|h| !h.is_empty())?).join(".config"),
    };
    Some(base.join("perl-logicnav").join("config.json"))
}

impl Settings {
    /// The settings in `path`; the defaults when there is none (or it
    /// cannot be read: that is logged, not fatal).
    pub fn load_from(path: Option<&Path>) -> Settings {
        let Some(path) = path else { return Settings::default() };
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("{}: {e}; using the default settings", path.display());
                    Settings::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => {
                log::warn!("{}: {e}; using the default settings", path.display());
                Settings::default()
            }
        }
    }

    /// Write to `path` (creating its directory); a no-op without one.
    pub fn save_to(&self, path: Option<&Path>) -> Result<(), String> {
        let Some(path) = path else { return Ok(()) };
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomically(path, &text)
    }

    /// Put `path` at the head of the recent sessions.
    pub fn touch_recent(&mut self, path: &Path) {
        let path = path.to_string_lossy().into_owned();
        self.recent_sessions.retain(|r| r.path != path);
        let last_used = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        self.recent_sessions.insert(0, RecentSession { path, last_used });
        self.recent_sessions.truncate(MAX_RECENT);
    }
}

/// Write `text` to `path` through a temporary file next to it, so a
/// crash leaves the old file whole.
pub fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_prefers_xdg() {
        assert_eq!(
            config_path_in(Some(OsStr::new("/x")), Some(OsStr::new("/h"))),
            Some(PathBuf::from("/x/perl-logicnav/config.json"))
        );
        assert_eq!(
            config_path_in(Some(OsStr::new("")), Some(OsStr::new("/h"))),
            Some(PathBuf::from("/h/.config/perl-logicnav/config.json"))
        );
        assert_eq!(config_path_in(None, None), None);
    }

    #[test]
    fn settings_round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("perl-logicnav-settings-{}", std::process::id()));
        let path = dir.join("sub").join("config.json");
        assert_eq!(Settings::load_from(Some(&path)), Settings::default(), "missing file: defaults");
        let mut s = Settings { tab_width: 8, show_optree: false, ..Settings::default() };
        for i in 0..MAX_RECENT + 3 {
            s.touch_recent(Path::new(&format!("/p/{i}.logicnav.json")));
        }
        s.touch_recent(Path::new("/p/3.logicnav.json"));
        assert_eq!(s.recent_sessions.len(), MAX_RECENT);
        assert_eq!(s.recent_sessions[0].path, "/p/3.logicnav.json");
        assert_eq!(s.recent_sessions[1].path, format!("/p/{}.logicnav.json", MAX_RECENT + 2));
        s.save_to(Some(&path)).unwrap();
        assert_eq!(Settings::load_from(Some(&path)), s);
        // unknown fields and missing ones are fine (older / newer files)
        std::fs::write(&path, r#"{"version": 7, "tab_width": 2, "future": true}"#).unwrap();
        let s = Settings::load_from(Some(&path));
        assert_eq!((s.version, s.tab_width, s.show_optree), (7, 2, true));
        assert!(s.show_signatures && s.symexec_helpers == DEFAULT_HELPERS, "{:?}", s.symexec_helpers);
        std::fs::write(&path, r#"{"symexec_helpers": ["main::take_opts_args"], "show_signatures": false}"#).unwrap();
        let s = Settings::load_from(Some(&path));
        assert_eq!((s.show_signatures, s.symexec_helpers.as_slice()), (false, &["main::take_opts_args".to_string()][..]));
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Settings::load_from(Some(&path)), Settings::default());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(Settings::default().save_to(None), Ok(()));
    }
}
