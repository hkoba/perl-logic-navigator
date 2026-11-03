//! Everything the GUI knows about the loaded program. Plain data owned by
//! the workspace; the views read it during render.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use gpui::SharedString;
use logicnav_protocol::{
    BreakpointSpec, FileInfo, IrResult, PerlValue, StackFrame, StoppedParams, SubInfo, SubRef,
};

use crate::worker_client::{Stream, WorkerClient};

pub struct SourceText {
    pub lines: Vec<SharedString>,
    pub cop_lines: HashSet<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Idle,
    /// Compiled; `perl_run` not started.
    Loaded,
    /// Inside `perl_run`; the worker answers only at the next stop.
    Running,
    Stopped,
    Exited(i32),
    Gone,
}

impl RunState {
    pub fn label(&self) -> String {
        match self {
            RunState::Idle => "starting".into(),
            RunState::Loaded => "loaded".into(),
            RunState::Running => "running".into(),
            RunState::Stopped => "stopped".into(),
            RunState::Exited(c) => format!("exited {c}"),
            RunState::Gone => "worker gone".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breakpoint {
    pub id: u64,
    /// For a pending one: the key's display form.
    pub file: String,
    /// The line the worker put it on (snapped to a statement); for a
    /// pending one, the line the spec was saved at.
    pub line: u32,
    /// The saved spec it was restored from, if any.
    pub spec: Option<BreakpointSpec>,
    /// Not placed yet: its file is not compiled (the worker places it
    /// when that happens).
    pub pending: bool,
}

impl Breakpoint {
    pub fn placed(id: u64, file: String, line: u32) -> Breakpoint {
        Breakpoint {
            id,
            file,
            line,
            spec: None,
            pending: false,
        }
    }
}

/// Source lines a selected truth-table row refers to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathHighlight {
    pub cond_lines: HashSet<u32>,
    pub stmt_lines: HashSet<u32>,
    pub outcome_lines: HashSet<u32>,
}

/// A line of the console: program output, or an eval result whose
/// references can be expanded in place.
#[derive(Debug, Clone)]
pub struct ConsoleEntry {
    pub id: u64,
    pub stream: Stream,
    pub text: SharedString,
    /// An eval's values; the entry shows one row per value when any of
    /// them is a reference, else `text` alone.
    pub values: Vec<ValueNode>,
    /// Every handle the worker holds for this entry (the values and all
    /// the elements fetched under them), released when the entry goes.
    pub handles: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ValueNode {
    pub value: PerlValue,
    pub state: NodeState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeState {
    /// Not a container.
    Leaf,
    Collapsed,
    /// The first page is on its way.
    Loading,
    Expanded {
        entries: Vec<(String, ValueNode)>,
        /// Elements in all (`entries` holds the pages fetched so far).
        total: usize,
        /// The next page is on its way.
        loading_more: bool,
        /// Folded again by a click (the elements are kept).
        shown: bool,
    },
    Failed(String),
}

impl ValueNode {
    pub fn new(value: PerlValue) -> ValueNode {
        let state = if value.expandable() { NodeState::Collapsed } else { NodeState::Leaf };
        ValueNode { value, state }
    }

    pub fn handle(&self) -> Option<u64> {
        match &self.value {
            PerlValue::Ref { handle, .. } => Some(*handle),
            _ => None,
        }
    }
}

pub struct Session {
    /// perl's arguments (shown in the window title; saved in a session).
    pub perl_args: Vec<String>,
    /// Environment added for perl (`--env`).
    pub env: Vec<(String, String)>,
    /// The directory the worker runs in (perl's relative paths, `$0`).
    pub cwd: PathBuf,
    pub worker: Option<WorkerClient>,
    pub status: String,
    pub run_state: RunState,
    pub perl_version: Option<String>,
    pub main_file: Option<String>,
    pub files: Vec<FileInfo>,
    pub sources: HashMap<String, Arc<SourceText>>,
    pub subs: Vec<SubInfo>,
    pub current_file: Option<String>,
    pub current_sub: Option<SubRef>,
    pub ir: Option<Arc<IrResult>>,
    /// Selected line range (1-based, anchor and head).
    pub selection: Option<(u32, u32)>,
    /// Lines of the row selected in a truth-table window.
    pub path_highlight: Option<PathHighlight>,
    pub selected_op: Option<u32>,
    pub console: Vec<ConsoleEntry>,
    next_console_id: u64,
    /// Bumped on every change to `console`, for the rows cache.
    pub console_gen: u64,
    pub breakpoints: Vec<Breakpoint>,
    /// The current stop, while `run_state == Stopped`.
    pub stopped: Option<StoppedParams>,
    /// Where the program stopped last (file, line), stopped or not.
    pub last_stop: Option<(String, u32)>,
    pub stack: Vec<StackFrame>,
    /// Text in the `perl>` input line.
    pub eval_input: String,
    /// Navigator: show files from perl's library directories.
    pub show_libs: bool,
    /// Navigator: substring filter on file labels and sub names.
    pub nav_filter: String,
}

impl Session {
    pub fn new(perl_args: Vec<String>) -> Session {
        Session {
            perl_args,
            env: Vec::new(),
            cwd: std::env::current_dir().unwrap_or_default(),
            worker: None,
            status: "starting worker…".into(),
            run_state: RunState::Idle,
            perl_version: None,
            main_file: None,
            files: Vec::new(),
            sources: HashMap::new(),
            subs: Vec::new(),
            current_file: None,
            current_sub: None,
            ir: None,
            selection: None,
            path_highlight: None,
            selected_op: None,
            console: Vec::new(),
            next_console_id: 0,
            console_gen: 0,
            breakpoints: Vec::new(),
            stopped: None,
            last_stop: None,
            stack: Vec::new(),
            eval_input: String::new(),
            show_libs: false,
            nav_filter: String::new(),
        }
    }

    pub fn breakpoint_at(&self, file: &str, line: u32) -> Option<&Breakpoint> {
        self.breakpoints.iter().find(|b| !b.pending && b.file == file && b.line == line)
    }

    pub fn pending_breakpoints(&self) -> usize {
        self.breakpoints.iter().filter(|b| b.pending).count()
    }

    /// The stop line, if it is in the current file.
    pub fn stop_line_here(&self) -> Option<u32> {
        let s = self.stopped.as_ref()?;
        (self.current_file.as_deref() == Some(s.file.as_str())).then_some(s.line)
    }

    pub fn selection_range(&self) -> Option<(u32, u32)> {
        self.selection.map(|(a, h)| (a.min(h), a.max(h)))
    }

    pub fn current_source(&self) -> Option<&Arc<SourceText>> {
        self.sources.get(self.current_file.as_deref()?)
    }

    pub fn subs_in(&self, file: &str) -> impl Iterator<Item = &SubInfo> {
        self.subs.iter().filter(move |s| s.file.as_deref() == Some(file))
    }

    pub fn sub_by_ref(&self, r: &SubRef) -> Option<&SubInfo> {
        self.subs.iter().find(|s| &s.sub_ref == r)
    }

    /// Source line of a node of the current IR.
    pub fn op_line(&self, id: u32) -> Option<u32> {
        self.ir.as_ref()?.node_lines.get(id as usize).copied().flatten()
    }

    /// Append text, one entry per line (rows have a fixed height);
    /// returns the handles of the entries dropped to make room (the
    /// oldest 1000 past 5000 lines), for the worker to release.
    pub fn push_console(&mut self, stream: Stream, text: String) -> Vec<u64> {
        let mut dropped = Vec::new();
        for line in text.trim_end_matches('\n').split('\n') {
            dropped.extend(self.push_entry(stream, line.to_string(), Vec::new()));
        }
        dropped
    }

    pub fn push_entry(&mut self, stream: Stream, text: String, values: Vec<ValueNode>) -> Vec<u64> {
        self.next_console_id += 1;
        let handles = values.iter().filter_map(ValueNode::handle).collect();
        self.console.push(ConsoleEntry { id: self.next_console_id, stream, text: text.into(), values, handles });
        self.console_gen += 1;
        if self.console.len() > 5000 {
            self.console.drain(..1000).flat_map(|e| e.handles).collect()
        } else {
            Vec::new()
        }
    }

    pub fn console_entry_mut(&mut self, id: u64) -> Option<&mut ConsoleEntry> {
        let ix = self.console.iter().rposition(|e| e.id == id)?;
        self.console.get_mut(ix)
    }

    /// The node at `path` of entry `id`: the value index, then the
    /// element index at each expanded level.
    pub fn node_mut(&mut self, id: u64, path: &[usize]) -> Option<&mut ValueNode> {
        let entry = self.console_entry_mut(id)?;
        let (first, rest) = path.split_first()?;
        let mut node = entry.values.get_mut(*first)?;
        for &i in rest {
            node = match &mut node.state {
                NodeState::Expanded { entries, .. } => &mut entries.get_mut(i)?.1,
                _ => return None,
            };
        }
        Some(node)
    }

    /// Whether a console line reads exactly `text`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn console_has(&self, text: &str) -> bool {
        self.console.iter().any(|e| e.text.as_ref() == text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(handle: u64) -> ValueNode {
        ValueNode::new(PerlValue::Ref {
            handle,
            addr: handle,
            reftype: "ARRAY".into(),
            class: None,
            len: Some(1),
            preview: String::new(),
            sub_ref: None,
        })
    }

    #[test]
    fn draining_old_entries_returns_their_handles() {
        let mut s = Session::new(Vec::new());
        for i in 1..=5000u64 {
            assert!(s.push_entry(Stream::Stdout, "x".into(), vec![r(i)]).is_empty());
        }
        let dropped = s.push_entry(Stream::Stdout, "y".into(), Vec::new());
        assert_eq!(dropped.len(), 1000);
        assert_eq!((dropped[0], dropped[999]), (1, 1000));
        assert_eq!(s.console.len(), 4001);
        assert_eq!(s.console[0].id, 1001);
        // handles fetched under a value belong to its entry too
        let id = s.console[0].id;
        s.node_mut(id, &[0]).unwrap().state = NodeState::Expanded {
            entries: vec![("0".into(), r(77))],
            total: 1,
            loading_more: false,
            shown: true,
        };
        assert!(s.node_mut(id, &[0, 0]).is_some());
        assert!(s.node_mut(id, &[0, 1]).is_none());
        assert!(s.node_mut(id, &[1]).is_none());
    }
}
