//! A session file: what the user set up for one program, written next to
//! the program as `<script>.logicnav.json` on `ctrl-s` (never on its own)
//! and restored by `perl-logicnav --session`: perl's arguments and
//! environment, the working directory, the breakpoints and the
//! truth-table windows with their column states.
//!
//! Locations are saved as [`Anchor`]s (the lines' text with two lines of
//! context) under a [`FileKey`], so they are found again after the program
//! was edited, and so that a breakpoint in code that is loaded or
//! `eval`ed while running can be placed when that code is compiled.

use std::path::{Path, PathBuf};

use gpui::SharedString;
use logicnav_protocol::{
    Anchor, BreakpointSpec, FileInfo, FileKey, Identity, SubInfo, SubRef, eval_name, relocate, relocate_exact,
};
use serde::{Deserialize, Serialize};

use crate::session::Session;
use crate::settings::{WindowRect, write_atomically};
use crate::truth_table::{CellStyle, ColState};

pub const SESSION_VERSION: u32 = 1;
pub const SESSION_SUFFIX: &str = ".logicnav.json";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionDoc {
    pub version: u32,
    pub perl_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
    pub breakpoints: Vec<BreakpointSpec>,
    pub truth_tables: Vec<SavedTruth>,
    /// Where the program was stopped (or had stopped last) when saved:
    /// restored as a one-shot breakpoint, so that a run gets back there
    /// — and into the generated code the truth tables below may need.
    pub stop: Option<BreakpointSpec>,
}

/// A truth-table window: the analysed range and how it was shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTruth {
    pub key: FileKey,
    /// `line` = the range's first line, `text` = all its lines.
    pub anchor: Anchor,
    #[serde(default)]
    pub identity: Identity,
    #[serde(default)]
    pub cell_texts: Option<bool>,
    #[serde(default)]
    pub cell_style: CellStyle,
    /// Per condition, by its text.
    #[serde(default)]
    pub cols: Vec<SavedCol>,
    /// The conditions in display order.
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub window: Option<WindowRect>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedCol {
    pub cond: String,
    pub state: ColState,
}

/// `<script>.logicnav.json`.
pub fn path_for_script(script: &str) -> PathBuf {
    PathBuf::from(format!("{script}{SESSION_SUFFIX}"))
}

/// A `--session` argument: the session file itself, or the script it
/// belongs to.
pub fn resolve_session_arg(arg: &str) -> PathBuf {
    if arg.ends_with(SESSION_SUFFIX) {
        PathBuf::from(arg)
    } else {
        path_for_script(arg)
    }
}

pub fn load(path: &Path) -> Result<SessionDoc, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: SessionDoc = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if doc.version > SESSION_VERSION {
        return Err(format!(
            "{}: written by a newer perl-logicnav (session version {}, this one reads {SESSION_VERSION})",
            path.display(),
            doc.version
        ));
    }
    Ok(doc)
}

pub fn save(path: &Path, doc: &SessionDoc) -> Result<(), String> {
    let text = serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?;
    write_atomically(path, &text)
}

/// The key of `file` for a location on `line` of it: an eval's key names
/// the named sub around the line, when there is one.
pub fn file_key(file: &str, line: u32, subs: &[SubInfo]) -> FileKey {
    match eval_name(file) {
        Some((host, eval_line)) => FileKey::Eval {
            host: host.to_string(),
            line: eval_line,
            sub: subs
                .iter()
                .filter(|s| s.file.as_deref() == Some(file) && s.lines.is_some_and(|(a, b)| (a..=b).contains(&line)))
                .find_map(|s| match &s.sub_ref {
                    SubRef::Named { name } => Some(name.clone()),
                    _ => None,
                }),
        },
        None => FileKey::Path { path: file.to_string() },
    }
}

/// The files `key` may name, among the listed ones and those the program
/// is stopped in (`stack_files`; the list may not have caught up with
/// them): the path itself (as given, or the same file by another
/// spelling relative to `cwd`); for an eval, the evals of the host file
/// — only those holding the named sub when the key names one (the same
/// text is evaluated more than once, and the one that defines the sub
/// is wanted: none until it has run), and only those on the stack when
/// it names none: an anonymous sub is known to the worker only while it
/// is on the stack.
pub fn candidate_files(
    key: &FileKey,
    files: &[FileInfo],
    subs: &[SubInfo],
    stack_files: &[String],
    cwd: &Path,
) -> Vec<String> {
    let same = |a: &str, b: &str| {
        a == b
            || match (std::fs::canonicalize(cwd.join(a)), std::fs::canonicalize(cwd.join(b))) {
                (Ok(x), Ok(y)) => x == y,
                _ => false,
            }
    };
    let holds_sub = |file: &str, name: &str| {
        subs.iter()
            .any(|s| s.file.as_deref() == Some(file) && matches!(&s.sub_ref, SubRef::Named { name: n } if n == name))
    };
    let mut names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    for f in stack_files {
        if !names.contains(&f.as_str()) {
            names.push(f);
        }
    }
    names
        .into_iter()
        .filter(|f| match key {
            FileKey::Path { path } => same(path, f),
            FileKey::Eval { host, sub, .. } => {
                eval_name(f).is_some_and(|(h, _)| same(host, h))
                    && match sub {
                        Some(name) => holds_sub(f, name),
                        None => stack_files.iter().any(|s| s == f),
                    }
            }
        })
        .map(String::from)
        .collect()
}

pub fn anchor_for(lines: &[SharedString], start: u32, end: u32) -> Option<Anchor> {
    let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    Anchor::at(&lines, start, (end.max(start) - start + 1) as usize)
}

/// Where a saved range is now; in an eval (`exact`) the whole text must
/// be there.
pub fn relocate_range(lines: &[SharedString], a: &Anchor, exact: bool) -> Option<(u32, u32)> {
    let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    let start = if exact { relocate_exact(&lines, a)? } else { relocate(&lines, a)? };
    Some((start, start + a.text.len().max(1) as u32 - 1))
}

/// What a truth-table window contributes to the session.
#[derive(Debug, Clone, PartialEq)]
pub struct TruthSnapshot {
    pub file: String,
    pub range: (u32, u32),
    pub identity: Identity,
    pub cell_texts: Option<bool>,
    pub cell_style: CellStyle,
    /// Display order.
    pub cols: Vec<(String, ColState)>,
    pub window: Option<WindowRect>,
}

/// The session as it is: placed breakpoints and open tables anchored to
/// the current text of their files (a file whose source the GUI has not
/// fetched is skipped: fetch it first), restored-but-pending breakpoints
/// and tables as they were loaded; the stop is the last one of this run,
/// else `loaded_stop`.
pub fn capture(
    session: &Session,
    truths: &[TruthSnapshot],
    pending_truths: &[SavedTruth],
    loaded_stop: Option<&BreakpointSpec>,
) -> SessionDoc {
    let mut breakpoints = Vec::new();
    for b in &session.breakpoints {
        if b.pending {
            breakpoints.extend(b.spec.clone());
            continue;
        }
        let anchor = session.sources.get(&b.file).and_then(|src| anchor_for(&src.lines, b.line, b.line));
        match anchor {
            Some(anchor) => breakpoints.push(BreakpointSpec {
                key: file_key(&b.file, b.line, &session.subs),
                anchor,
                once: false,
            }),
            None => match &b.spec {
                Some(spec) => breakpoints.push(spec.clone()),
                None => log::warn!("breakpoint {}:{} not saved: its source is not loaded", b.file, b.line),
            },
        }
    }
    let mut truth_tables = Vec::new();
    for t in truths {
        let Some(anchor) = session.sources.get(&t.file).and_then(|src| anchor_for(&src.lines, t.range.0, t.range.1))
        else {
            log::warn!("truth table {}:{}-{} not saved: its source is not loaded", t.file, t.range.0, t.range.1);
            continue;
        };
        truth_tables.push(SavedTruth {
            key: file_key(&t.file, t.range.0, &session.subs),
            anchor,
            identity: t.identity,
            cell_texts: t.cell_texts,
            cell_style: t.cell_style,
            cols: t.cols.iter().map(|(cond, state)| SavedCol { cond: cond.clone(), state: *state }).collect(),
            order: t.cols.iter().map(|(cond, _)| cond.clone()).collect(),
            window: t.window,
        });
    }
    truth_tables.extend(pending_truths.iter().cloned());
    let stop = session
        .last_stop
        .as_ref()
        .and_then(|(file, line)| {
            let src = session.sources.get(file)?;
            Some(BreakpointSpec {
                key: file_key(file, *line, &session.subs),
                anchor: anchor_for(&src.lines, *line, *line)?,
                once: true,
            })
        })
        .or_else(|| loaded_stop.cloned());
    SessionDoc {
        version: SESSION_VERSION,
        perl_args: session.perl_args.clone(),
        env: session.env.clone(),
        cwd: Some(session.cwd.to_string_lossy().into_owned()),
        breakpoints,
        truth_tables,
        stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Breakpoint, SourceText};
    use logicnav_protocol::FileKind;
    use std::collections::HashSet;
    use std::sync::Arc;

    #[test]
    fn paths() {
        assert_eq!(path_for_script("t/x.pl"), PathBuf::from("t/x.pl.logicnav.json"));
        assert_eq!(resolve_session_arg("t/x.pl"), PathBuf::from("t/x.pl.logicnav.json"));
        assert_eq!(resolve_session_arg("s.logicnav.json"), PathBuf::from("s.logicnav.json"));
    }

    fn sub(name: &str, file: &str, lines: (u32, u32)) -> SubInfo {
        SubInfo {
            sub_ref: SubRef::Named { name: format!("main::{name}") },
            package: "main".into(),
            name: name.into(),
            file: Some(file.into()),
            lines: Some(lines),
            xsub: false,
            home: None,
        }
    }

    #[test]
    fn keys_name_the_eval_and_its_sub() {
        let subs = [sub("evsub", "(eval 3)[t.pl:32]", (1, 5))];
        assert_eq!(file_key("t.pl", 3, &subs), FileKey::Path { path: "t.pl".into() });
        assert_eq!(
            file_key("(eval 3)[t.pl:32]", 3, &subs),
            FileKey::Eval { host: "t.pl".into(), line: 32, sub: Some("main::evsub".into()) }
        );
        assert_eq!(
            file_key("(eval 3)[t.pl:32]", 9, &subs),
            FileKey::Eval { host: "t.pl".into(), line: 32, sub: None }
        );
        let files: Vec<FileInfo> = ["t.pl", "(eval 3)[t.pl:32]", "(eval 4)[t.pl:40]", "(eval 5)[u.pl:1]"]
            .iter()
            .map(|p| FileInfo { path: p.to_string(), is_main: false, has_source: true, inc_key: None, kind: FileKind::Program })
            .collect();
        let cwd = Path::new("/nonexistent");
        // no sub named: only the evals the program is stopped in
        let anon = FileKey::Eval { host: "t.pl".into(), line: 1, sub: None };
        let stack = vec!["(eval 4)[t.pl:40]".to_string(), "t.pl".to_string()];
        assert_eq!(candidate_files(&anon, &files, &subs, &stack, cwd), vec!["(eval 4)[t.pl:40]"]);
        assert!(candidate_files(&anon, &files, &subs, &[], cwd).is_empty());
        // a stack file the list has not caught up with counts too
        let fresh = vec!["(eval 9)[t.pl:50]".to_string()];
        assert_eq!(candidate_files(&anon, &files, &subs, &fresh, cwd), vec!["(eval 9)[t.pl:50]"]);
        // a named sub picks the eval that defines it; none before it exists
        let evsub = FileKey::Eval { host: "t.pl".into(), line: 1, sub: Some("main::evsub".into()) };
        assert_eq!(candidate_files(&evsub, &files, &subs, &[], cwd), vec!["(eval 3)[t.pl:32]"]);
        assert!(candidate_files(&evsub, &files, &[], &stack, cwd).is_empty());
        assert_eq!(candidate_files(&FileKey::Path { path: "t.pl".into() }, &files, &subs, &[], cwd), vec!["t.pl"]);
        assert!(candidate_files(&FileKey::Path { path: "v.pl".into() }, &files, &subs, &[], cwd).is_empty());
    }

    fn shared(s: &str) -> Vec<SharedString> {
        s.lines().map(|l| SharedString::from(l.to_string())).collect()
    }

    #[test]
    fn ranges_relocate_as_a_whole() {
        let orig = shared("a\nif (x) {\n  b;\n}\nc\n");
        let a = anchor_for(&orig, 2, 4).unwrap();
        assert_eq!(a.text.len(), 3);
        let edited = shared("# new\n# new\na\nif (x) {\n  b;\n}\nc\n");
        assert_eq!(relocate_range(&edited, &a, false), Some((4, 6)));
        assert_eq!(relocate_range(&shared("z\n"), &a, false), None);
        let partial = shared("if (x) {\n  other;\n}\n");
        assert_eq!(relocate_range(&partial, &a, false), Some((1, 3)), "first line: good enough on disk");
        assert_eq!(relocate_range(&partial, &a, true), None, "not in an eval");
        assert!(anchor_for(&orig, 5, 9).is_none());
    }

    #[test]
    fn capture_anchors_the_placed_and_keeps_the_pending() {
        let mut session = Session::new(vec!["t.pl".into()]);
        session.sources.insert(
            "t.pl".into(),
            Arc::new(SourceText { lines: shared("one\ntwo\nthree\nfour\n"), cop_lines: HashSet::new() }),
        );
        session.breakpoints.push(Breakpoint::placed(1, "t.pl".into(), 3));
        let spec = BreakpointSpec {
            key: FileKey::Path { path: "later.pm".into() },
            anchor: Anchor { line: 9, text: vec!["x".into()], before: vec![], after: vec![] },
            once: false,
        };
        session.breakpoints.push(Breakpoint { id: 2, file: "later.pm".into(), line: 9, spec: Some(spec.clone()), pending: true });
        session.breakpoints.push(Breakpoint::placed(3, "unfetched.pm".into(), 1));
        let snap = TruthSnapshot {
            file: "t.pl".into(),
            range: (2, 3),
            identity: Identity::Var,
            cell_texts: Some(true),
            cell_style: CellStyle::Exit,
            cols: vec![("$y".into(), ColState::Hidden), ("$x".into(), ColState::Shown)],
            window: None,
        };
        let pending = SavedTruth {
            key: FileKey::Path { path: "later.pm".into() },
            anchor: Anchor { line: 1, text: vec!["x".into()], before: vec![], after: vec![] },
            identity: Identity::Strict,
            cell_texts: None,
            cell_style: CellStyle::Trace,
            cols: vec![],
            order: vec![],
            window: None,
        };
        let loaded_stop = BreakpointSpec {
            key: FileKey::Path { path: "old.pl".into() },
            anchor: Anchor { line: 1, text: vec!["y".into()], before: vec![], after: vec![] },
            once: true,
        };
        let doc = capture(&session, &[snap.clone()], std::slice::from_ref(&pending), Some(&loaded_stop));
        assert_eq!(doc.stop, Some(loaded_stop.clone()), "no stop of this run: the loaded one");
        session.last_stop = Some(("t.pl".into(), 4));
        let doc = capture(&session, &[snap], std::slice::from_ref(&pending), Some(&loaded_stop));
        let stop = doc.stop.as_ref().unwrap();
        assert_eq!((stop.once, stop.anchor.line, &stop.anchor.text[..]), (true, 4, &["four".to_string()][..]));
        assert_eq!(doc.breakpoints.len(), 2, "the unfetched one is skipped");
        assert_eq!(doc.breakpoints[0].key, FileKey::Path { path: "t.pl".into() });
        assert_eq!((doc.breakpoints[0].anchor.line, &doc.breakpoints[0].anchor.text[..]), (3, &["three".to_string()][..]));
        assert_eq!(doc.breakpoints[0].anchor.before, vec!["one".to_string(), "two".to_string()]);
        assert_eq!(doc.breakpoints[1], spec);
        assert_eq!(doc.truth_tables.len(), 2);
        let t = &doc.truth_tables[0];
        assert_eq!((t.anchor.line, t.anchor.text.len(), t.identity, t.cell_style), (2, 2, Identity::Var, CellStyle::Exit));
        assert_eq!(t.order, vec!["$y".to_string(), "$x".to_string()]);
        assert_eq!(t.cols[0], SavedCol { cond: "$y".into(), state: ColState::Hidden });
        assert_eq!(doc.truth_tables[1], pending);
        // round trip through json; a newer version is refused
        let dir = std::env::temp_dir().join(format!("perl-logicnav-session-{}", std::process::id()));
        let path = dir.join("t.pl.logicnav.json");
        save(&path, &doc).unwrap();
        assert_eq!(load(&path).unwrap(), doc);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"state\": \"hidden\"") && text.contains("\"kind\": \"path\""), "{text}");
        std::fs::write(&path, r#"{"version": 99}"#).unwrap();
        assert!(load(&path).unwrap_err().contains("newer"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
