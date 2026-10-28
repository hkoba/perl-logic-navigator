//! Everything the GUI knows about the loaded program. Plain data owned by
//! the workspace; the views read it during render.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::SharedString;
use logicnav_protocol::{FileInfo, IrResult, LogicRangeResult, StackFrame, StoppedParams, SubInfo, SubRef};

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
    pub file: String,
    /// The line the worker put it on (snapped to a statement).
    pub line: u32,
}

/// Source lines a selected truth-table row refers to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathHighlight {
    pub cond_lines: HashSet<u32>,
    pub stmt_lines: HashSet<u32>,
    pub outcome_lines: HashSet<u32>,
}

pub struct Session {
    /// perl's arguments (shown in the window title).
    #[allow(dead_code)]
    pub perl_args: Vec<String>,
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
    pub logic: Option<Result<LogicRangeResult, String>>,
    /// Lines of the selected truth-table row (see `Workspace::select_truth_row`).
    pub path_highlight: Option<PathHighlight>,
    pub selected_op: Option<u32>,
    pub console: Vec<(Stream, SharedString)>,
    pub breakpoints: Vec<Breakpoint>,
    /// The current stop, while `run_state == Stopped`.
    pub stopped: Option<StoppedParams>,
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
            logic: None,
            path_highlight: None,
            selected_op: None,
            console: Vec::new(),
            breakpoints: Vec::new(),
            stopped: None,
            stack: Vec::new(),
            eval_input: String::new(),
            show_libs: false,
            nav_filter: String::new(),
        }
    }

    pub fn breakpoint_at(&self, file: &str, line: u32) -> Option<&Breakpoint> {
        self.breakpoints.iter().find(|b| b.file == file && b.line == line)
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

    pub fn push_console(&mut self, stream: Stream, text: String) {
        self.console.push((stream, text.into()));
        if self.console.len() > 5000 {
            self.console.drain(..1000);
        }
    }
}
