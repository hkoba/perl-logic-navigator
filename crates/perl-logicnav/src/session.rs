//! Everything the GUI knows about the loaded program. Plain data owned by
//! the workspace; the views read it during render.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::SharedString;
use logicnav_protocol::{FileInfo, IrResult, LogicRangeResult, SubInfo, SubRef};

use crate::worker_client::{Stream, WorkerClient};

pub struct SourceText {
    pub lines: Vec<SharedString>,
    pub cop_lines: HashSet<u32>,
}

/// `Running` / `Stopped` are set by the debugger events (phase 5).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Loaded,
    Running,
    Stopped,
    Exited(i32),
    Gone,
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
    pub selected_op: Option<u32>,
    pub console: Vec<(Stream, SharedString)>,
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
            selected_op: None,
            console: Vec::new(),
        }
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
