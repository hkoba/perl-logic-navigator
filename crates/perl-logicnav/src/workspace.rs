//! The one window: navigator | source + truth table | OpTree, console and
//! status bar. The workspace owns the session and drives the worker.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    App, Context, CursorStyle, Div, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, ScrollStrategy,
    SharedString, Task, UniformListScrollHandle, Window, actions, div, prelude::*, px,
    uniform_list,
};
use logicnav_protocol::{
    BreakpointParams, BreakpointResult, Call, CallSubResult, ClearBreakpointParams,
    EvalStringParams, EventKind, FileInfo, HelloParams, IrResult, LoadParams, LoadResult,
    Identity, LogicRangeParams, LogicRangeResult, PROTOCOL_VERSION, SourceParams, SourceResult,
    StackFrame, StoppedParams, SubInfo, SubIrParams, SubRef, SubsParams,
};

use crate::scrollbar::{self, ScrollbarDrag};
use crate::session::{Breakpoint, RunState, Session, SourceText};
use crate::theme::Theme;
use crate::truth_table::TruthTable;
use crate::util::{self, OpRow};
use crate::worker_client::{self, Stream, WorkerClient, WorkerMsg};

actions!(
    logicnav,
    [
        ToggleOpTreeMode,
        Quit,
        ClearSelection,
        /// Start the program, or continue from a stop.
        RunOrContinue,
        StepLine,
        StepOver,
        /// Toggle a breakpoint on the selected (or stopped) line.
        ToggleBreakpoint,
        /// Put the cursor in the `perl>` line.
        FocusEval,
        /// Put the cursor in the navigator's filter box.
        FocusNavFilter,
        /// Move the truth table between the bottom and the right of the source.
        ToggleTruthDock,
        ToggleOpTree,
        ToggleConsole,
        /// Next way of identifying conditions: strict → expr → var.
        CycleIdentity
    ]
);

/// Where the truth table sits relative to the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dock {
    Bottom,
    Right,
}

/// The sash between the source and the truth table being dragged.
#[derive(Debug, Clone, Copy)]
struct SashDrag {
    start: Point<Pixels>,
    size: Pixels,
}

const SASH_W: f32 = 6.;
const MIN_TRUTH: f32 = 120.;
const MIN_SOURCE: f32 = 160.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpTreeMode {
    Tree,
    Exec,
}

pub struct Workspace {
    pub session: Session,
    focus: FocusHandle,
    /// The `perl>` input line.
    eval_focus: FocusHandle,
    nav_filter_focus: FocusHandle,
    /// A scrollbar thumb being dragged.
    scrollbar_drag: Option<ScrollbarDrag>,
    source_scroll: UniformListScrollHandle,
    nav_scroll: UniformListScrollHandle,
    optree_scroll: UniformListScrollHandle,
    pub(crate) truth_scroll: UniformListScrollHandle,
    /// The selected-row band under the table.
    pub(crate) truth_sel_scroll: ScrollHandle,
    console_scroll: ScrollHandle,
    /// The table built from `session.logic`, with the user's column state.
    pub(crate) truth: Option<TruthTable>,
    /// The next table is built afresh instead of keeping the column states.
    pub(crate) truth_fresh: bool,
    /// The selected table row as an assignment (survives column changes).
    pub(crate) truth_selected: Option<Vec<Option<bool>>>,
    pub(crate) truth_dock: Dock,
    /// Diagonal column labels of the truth table (and the hovered one's
    /// band), rendered as SVG images keyed by the SVG text.
    pub(crate) header_images: HashMap<String, std::sync::Arc<gpui::RenderImage>>,
    /// Column (index among the free columns) under the mouse in the
    /// diagonal header, and where the mouse is (window coordinates).
    pub(crate) header_hover: Option<usize>,
    pub(crate) header_mouse: Option<gpui::Point<gpui::Pixels>>,
    /// Height of the table when docked at the bottom.
    truth_h: Pixels,
    /// Width of the table when docked at the right.
    truth_w: Pixels,
    pub(crate) show_optree: bool,
    pub(crate) show_console: bool,
    /// How the truth table identifies conditions (see `Identity`).
    pub(crate) identity: Identity,
    sash_drag: Option<SashDrag>,
    pub(crate) optree_mode: OpTreeMode,
    pub(crate) optree_rows: Arc<Vec<OpRow>>,
    collapsed: HashSet<u32>,
    _pump: Option<Task<()>>,
    pending_logic: Option<Task<()>>,
    pending_ir: Option<Task<()>>,
    drag_anchor: Option<u32>,
}

impl Workspace {
    pub fn new(perl_args: Vec<String>, cx: &mut Context<Self>) -> Workspace {
        Workspace::with_env(perl_args, Vec::new(), cx)
    }

    /// `env` is added to the environment perl runs in (`--env K=V`).
    pub fn with_env(perl_args: Vec<String>, env: Vec<(String, String)>, cx: &mut Context<Self>) -> Workspace {
        let (tx, rx) = mpsc::unbounded::<WorkerMsg>();
        let mut session = Session::new(perl_args.clone());
        match WorkerClient::spawn(&perl_args, &env, tx) {
            Ok(w) => session.worker = Some(w),
            Err(e) => {
                session.status = format!("cannot start worker: {e}");
                session.run_state = RunState::Gone;
            }
        }
        let mut ws = Workspace {
            session,
            focus: cx.focus_handle(),
            eval_focus: cx.focus_handle(),
            nav_filter_focus: cx.focus_handle(),
            scrollbar_drag: None,
            source_scroll: UniformListScrollHandle::new(),
            nav_scroll: UniformListScrollHandle::new(),
            optree_scroll: UniformListScrollHandle::new(),
            truth_scroll: UniformListScrollHandle::new(),
            truth_sel_scroll: ScrollHandle::new(),
            console_scroll: ScrollHandle::new(),
            truth: None,
            truth_fresh: false,
            truth_selected: None,
            truth_dock: Dock::Bottom,
            header_images: HashMap::new(),
            header_hover: None,
            header_mouse: None,
            truth_h: px(320.),
            truth_w: px(460.),
            show_optree: false,
            show_console: true,
            identity: Identity::Strict,
            sash_drag: None,
            optree_mode: OpTreeMode::Tree,
            optree_rows: Arc::new(Vec::new()),
            collapsed: HashSet::new(),
            _pump: None,
            pending_logic: None,
            pending_ir: None,
            drag_anchor: None,
        };
        ws._pump = Some(cx.spawn(async move |this, cx| {
            let mut rx = rx;
            while let Some(msg) = rx.next().await {
                if this.update(cx, |ws, cx| ws.on_worker_msg(msg, cx)).is_err() {
                    break;
                }
            }
        }));
        if ws.session.worker.is_some() {
            ws.start(cx);
        }
        ws
    }

    // ------------------------------------------------------------ worker

    fn on_worker_msg(&mut self, msg: WorkerMsg, cx: &mut Context<Self>) {
        match msg {
            WorkerMsg::Response(r) => {
                if let Some(w) = &self.session.worker {
                    w.on_response(r);
                }
            }
            WorkerMsg::Event(EventKind::Log { level, text }) => {
                self.session
                    .push_console(Stream::Stderr, format!("[worker {level:?}] {text}"));
            }
            WorkerMsg::Event(EventKind::Exited { code }) => {
                self.session.run_state = RunState::Exited(code);
                self.session.stopped = None;
                self.session.stack.clear();
                self.session.status = format!("program exited with {code}");
            }
            WorkerMsg::Event(EventKind::NewSubs { added, removed }) => {
                let names: Vec<String> = added.iter().map(|s| format!("{}::{}", s.package, s.name)).collect();
                if !names.is_empty() {
                    self.session.push_console(Stream::Stderr, format!("[new subs] {}", names.join(" ")));
                }
                if !removed.is_empty() {
                    self.session.push_console(Stream::Stderr, format!("[subs gone] {}", removed.len()));
                }
                self.refresh_subs(cx);
                self.refresh_files(cx);
            }
            WorkerMsg::Event(EventKind::Stopped(s)) => self.on_stopped(s, cx),
            WorkerMsg::Output(stream, text) => {
                self.session.push_console(stream, text);
                self.console_scroll.scroll_to_bottom();
            }
            WorkerMsg::Gone(detail) => {
                if let Some(w) = &self.session.worker {
                    w.fail_all(&detail);
                }
                self.session.run_state = RunState::Gone;
                self.session.status = format!("worker gone: {detail}");
            }
        }
        cx.notify();
    }

    fn call(&self, call: Call) -> Option<futures::channel::oneshot::Receiver<Result<serde_json::Value, String>>> {
        self.session.worker.as_ref().map(|w| w.call(call))
    }

    /// hello → load → source of the main file → subs → main IR.
    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(hello) = self.call(Call::Hello(HelloParams {
            protocol_version: PROTOCOL_VERSION,
        })) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let hello: Result<logicnav_protocol::HelloResult, String> = worker_client::typed(hello).await;
            let load = this.update(cx, |ws, cx| {
                match hello {
                    Ok(h) => {
                        ws.session.perl_version = Some(h.perl.version);
                        ws.session.status = "compiling…".into();
                    }
                    Err(e) => ws.session.status = format!("hello failed: {e}"),
                }
                cx.notify();
                ws.call(Call::Load(LoadParams::default()))
            });
            let Ok(Some(load)) = load else { return };
            let load: Result<LoadResult, String> = worker_client::typed(load).await;
            this.update(cx, |ws, cx| {
                match load {
                    Ok(l) if l.rc == 0 => {
                        ws.session.main_file = l.main_file.clone();
                        ws.session.files = l.files;
                        ws.session.run_state = RunState::Loaded;
                        ws.session.status = format!(
                            "loaded {} in {} ms",
                            l.main_file.as_deref().unwrap_or("?"),
                            l.elapsed_ms
                        );
                        if let Some(main) = l.main_file {
                            ws.open_file(main.clone(), None, cx);
                            ws.refresh_subs(cx);
                            ws.select_sub(SubRef::Main, cx);
                        }
                    }
                    Ok(l) => {
                        ws.session.status = format!("compile failed (perl_parse rc={})", l.rc);
                    }
                    Err(e) => ws.session.status = format!("load failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn refresh_subs(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.call(Call::Subs(SubsParams::default())) else { return };
        cx.spawn(async move |this, cx| {
            let subs: Result<Vec<SubInfo>, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match subs {
                    Ok(s) => ws.session.subs = s,
                    Err(e) => ws.session.status = format!("subs failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Show `file` in the source view (fetching it if needed) and reveal
    /// `line`.
    pub fn open_file(&mut self, file: String, line: Option<u32>, cx: &mut Context<Self>) {
        if self.session.current_file.as_deref() != Some(file.as_str()) {
            self.session.selection = None;
            self.clear_logic();
            self.drag_anchor = None;
        }
        self.session.current_file = Some(file.clone());
        if self.session.sources.contains_key(&file) {
            if let Some(l) = line {
                self.reveal_line(l);
            }
            cx.notify();
            return;
        }
        let Some(rx) = self.call(Call::Source(SourceParams { file: file.clone() })) else { return };
        cx.spawn(async move |this, cx| {
            let src: Result<SourceResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match src {
                    Ok(s) => {
                        ws.session.sources.insert(
                            file.clone(),
                            Arc::new(SourceText {
                                lines: s.lines.iter().map(|l| SharedString::from(util::display_line(l))).collect(),
                                cop_lines: s.cop_lines.into_iter().collect(),
                            }),
                        );
                        if let Some(l) = line {
                            ws.reveal_line(l);
                        }
                    }
                    Err(e) => ws.session.status = format!("source failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn reveal_line(&mut self, line: u32) {
        if line >= 1 {
            self.source_scroll
                .scroll_to_item((line - 1) as usize, ScrollStrategy::Center);
        }
    }

    /// Make `r` the current sub: open its file and fetch its IR.
    pub fn select_sub(&mut self, r: SubRef, cx: &mut Context<Self>) {
        if let Some(info) = self.session.sub_by_ref(&r).cloned() {
            if let Some(f) = info.file.clone() {
                self.open_file(f, info.lines.map(|l| l.0), cx);
            }
        } else if r == SubRef::Main {
            if let Some(m) = self.session.main_file.clone() {
                self.open_file(m, None, cx);
            }
        }
        self.session.current_sub = Some(r.clone());
        self.session.selected_op = None;
        let call = match r {
            SubRef::Main => Call::MainIr,
            ref other => Call::SubIr(SubIrParams {
                sub_ref: other.clone(),
            }),
        };
        let Some(rx) = self.call(call) else { return };
        self.pending_ir = Some(cx.spawn(async move |this, cx| {
            let ir: Result<IrResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match ir {
                    Ok(ir) => {
                        if ws.session.current_sub.as_ref() == Some(&ir.sub_ref) {
                            ws.session.ir = Some(Arc::new(ir));
                            ws.collapsed.clear();
                            ws.rebuild_optree();
                            ws.highlight_stop();
                        }
                    }
                    Err(e) => ws.session.status = format!("ir failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn rebuild_optree(&mut self) {
        let rows = match &self.session.ir {
            Some(ir) => match self.optree_mode {
                OpTreeMode::Tree => util::tree_rows(&ir.ir, &ir.node_lines, &self.collapsed),
                OpTreeMode::Exec => util::exec_rows(&ir.ir, &ir.node_lines),
            },
            None => Vec::new(),
        };
        self.optree_rows = Arc::new(rows);
    }

    fn toggle_optree_mode(&mut self, _: &ToggleOpTreeMode, _: &mut Window, cx: &mut Context<Self>) {
        log::debug!("toggle optree mode");
        self.optree_mode = match self.optree_mode {
            OpTreeMode::Tree => OpTreeMode::Exec,
            OpTreeMode::Exec => OpTreeMode::Tree,
        };
        self.rebuild_optree();
        self.reveal_selected_op();
        cx.notify();
    }

    fn reveal_selected_op(&mut self) {
        if let Some(id) = self.session.selected_op {
            if let Some(ix) = self.optree_rows.iter().position(|r| r.id == id) {
                self.optree_scroll.scroll_to_item(ix, ScrollStrategy::Center);
            }
        }
    }

    fn select_op(&mut self, id: u32, from_source: bool, cx: &mut Context<Self>) {
        self.session.selected_op = Some(id);
        if !from_source {
            if let Some(line) = self.session.op_line(id) {
                self.reveal_line(line);
            }
        }
        cx.notify();
    }

    // --------------------------------------------------------- selection

    fn on_source_mouse_down(&mut self, line: u32, e: &MouseDownEvent, cx: &mut Context<Self>) {
        log::debug!("source mouse down line {line} shift={}", e.modifiers.shift);
        if e.modifiers.shift {
            let anchor = self.session.selection.map(|(a, _)| a).unwrap_or(line);
            self.session.selection = Some((anchor, line));
        } else {
            self.session.selection = Some((line, line));
            self.drag_anchor = Some(line);
            if let Some(ir) = &self.session.ir {
                if let Some(id) = util::first_op_on_line(&ir.node_lines, line) {
                    self.session.selected_op = Some(id);
                    self.reveal_selected_op();
                }
            }
        }
        // the sub under the selection becomes current when it changes
        self.sync_sub_to_selection(cx);
        self.request_logic(cx);
        cx.notify();
    }

    fn on_source_mouse_move(&mut self, line: u32, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        if e.pressed_button != Some(MouseButton::Left) {
            self.drag_anchor = None;
            return;
        }
        if let Some(anchor) = self.drag_anchor {
            if self.session.selection != Some((anchor, line)) {
                self.session.selection = Some((anchor, line));
                self.request_logic(cx);
                cx.notify();
            }
        }
    }

    fn sync_sub_to_selection(&mut self, cx: &mut Context<Self>) {
        let (Some(file), Some((lo, hi))) = (self.session.current_file.clone(), self.session.selection_range()) else {
            return;
        };
        let mut best: Option<(u32, SubRef)> = None;
        for s in self.session.subs_in(&file) {
            if let Some((a, b)) = s.lines {
                if a <= lo && hi <= b {
                    let w = b - a;
                    if best.as_ref().is_none_or(|(bw, _)| w < *bw) {
                        best = Some((w, s.sub_ref.clone()));
                    }
                }
            }
        }
        let target = best.map(|(_, r)| r).unwrap_or(SubRef::Main);
        let is_main_file = self.session.main_file.as_deref() == Some(file.as_str());
        if target == SubRef::Main && !is_main_file {
            return;
        }
        if self.session.current_sub.as_ref() != Some(&target) {
            let keep_sel = self.session.selection;
            self.session.current_sub = Some(target.clone());
            self.session.selected_op = None;
            let call = match target {
                SubRef::Main => Call::MainIr,
                ref o => Call::SubIr(SubIrParams { sub_ref: o.clone() }),
            };
            let Some(rx) = self.call(call) else { return };
            self.pending_ir = Some(cx.spawn(async move |this, cx| {
                let ir: Result<IrResult, String> = worker_client::typed(rx).await;
                this.update(cx, |ws, cx| {
                    if let Ok(ir) = ir {
                        if ws.session.current_sub.as_ref() == Some(&ir.sub_ref) {
                            ws.session.ir = Some(Arc::new(ir));
                            ws.collapsed.clear();
                            ws.rebuild_optree();
                            ws.session.selection = keep_sel;
                            ws.highlight_stop();
                        }
                    }
                    cx.notify();
                })
                .ok();
            }));
        }
    }

    /// Ask the worker for the truth table of the selection, debounced.
    fn request_logic(&mut self, cx: &mut Context<Self>) {
        let (Some(file), Some((lo, hi))) = (self.session.current_file.clone(), self.session.selection_range()) else {
            self.clear_logic();
            self.pending_logic = None;
            return;
        };
        self.pending_logic = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(150)).await;
            let rx = this.update(cx, |ws, _| {
                ws.call(Call::LogicRange(LogicRangeParams {
                    file,
                    start: lo,
                    end: hi,
                    identity: ws.identity,
                }))
            });
            let Ok(Some(rx)) = rx else { return };
            let r: Result<LogicRangeResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                // only if the selection is still the one asked about
                if ws.session.selection_range() == Some((lo, hi)) {
                    ws.set_logic(r);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.session.selection = None;
        self.clear_logic();
        self.pending_logic = None;
        cx.notify();
    }

    // ---------------------------------------------------------- debugger

    fn refresh_files(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.call(Call::Files) else { return };
        cx.spawn(async move |this, cx| {
            let files: Result<Vec<FileInfo>, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                if let Ok(f) = files {
                    ws.session.files = f;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Send a resume-type request (`run`, `continue`, `step_*`).
    fn resume_with(&mut self, call: Call, what: &str, cx: &mut Context<Self>) {
        let Some(rx) = self.call(call) else { return };
        self.session.run_state = RunState::Running;
        self.session.stopped = None;
        self.session.status = format!("{what}: running…");
        let what = what.to_string();
        cx.spawn(async move |this, cx| {
            let r: Result<serde_json::Value, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                if let Err(e) = r {
                    ws.session.status = format!("{what} failed: {e}");
                    // the worker refused, so the state did not change
                    ws.session.run_state = if ws.session.stopped.is_some() {
                        RunState::Stopped
                    } else if matches!(ws.session.run_state, RunState::Running) {
                        RunState::Loaded
                    } else {
                        ws.session.run_state
                    };
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn run_or_continue(&mut self, _: &RunOrContinue, _: &mut Window, cx: &mut Context<Self>) {
        match self.session.run_state {
            RunState::Loaded => self.resume_with(Call::Run, "run", cx),
            RunState::Stopped => self.resume_with(Call::Continue, "continue", cx),
            RunState::Running => self.session.status = "the program is running".into(),
            RunState::Exited(c) => {
                self.session.status = format!("the program exited with {c}; restart perl-logicnav to run it again")
            }
            RunState::Idle | RunState::Gone => {}
        }
        cx.notify();
    }

    fn step_line(&mut self, _: &StepLine, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.session.run_state, RunState::Loaded | RunState::Stopped) {
            self.resume_with(Call::StepLine, "step", cx);
        }
    }

    fn step_over(&mut self, _: &StepOver, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.session.run_state, RunState::Loaded | RunState::Stopped) {
            self.resume_with(Call::StepOver, "next", cx);
        }
    }

    fn toggle_breakpoint_action(&mut self, _: &ToggleBreakpoint, _: &mut Window, cx: &mut Context<Self>) {
        let line = self
            .session
            .selection
            .map(|(_, head)| head)
            .or_else(|| self.session.stop_line_here());
        if let Some(line) = line {
            self.toggle_breakpoint(line, cx);
        }
    }

    /// Set or clear a breakpoint on `line` of the current file.
    pub fn toggle_breakpoint(&mut self, line: u32, cx: &mut Context<Self>) {
        let Some(file) = self.session.current_file.clone() else { return };
        if matches!(self.session.run_state, RunState::Running | RunState::Idle | RunState::Gone) {
            self.session.status = "breakpoints can be changed while the program is loaded or stopped".into();
            cx.notify();
            return;
        }
        if let Some(bp) = self.session.breakpoint_at(&file, line).cloned() {
            let Some(rx) = self.call(Call::ClearBreakpoint(ClearBreakpointParams { id: bp.id })) else { return };
            cx.spawn(async move |this, cx| {
                let r: Result<serde_json::Value, String> = worker_client::typed(rx).await;
                this.update(cx, |ws, cx| {
                    match r {
                        Ok(_) => ws.session.breakpoints.retain(|b| b.id != bp.id),
                        Err(e) => ws.session.status = format!("clear breakpoint failed: {e}"),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        } else {
            let Some(rx) = self.call(Call::SetBreakpoint(BreakpointParams {
                file: file.clone(),
                line,
            })) else {
                return;
            };
            cx.spawn(async move |this, cx| {
                let r: Result<BreakpointResult, String> = worker_client::typed(rx).await;
                this.update(cx, |ws, cx| {
                    match r {
                        Ok(b) => {
                            if !ws.session.breakpoints.iter().any(|x| x.id == b.id) {
                                ws.session.breakpoints.push(Breakpoint {
                                    id: b.id,
                                    file,
                                    line: b.line,
                                });
                            }
                            ws.session.status = format!("breakpoint at line {}", b.line);
                        }
                        Err(e) => ws.session.status = format!("set breakpoint failed: {e}"),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn on_stopped(&mut self, s: StoppedParams, cx: &mut Context<Self>) {
        self.session.run_state = RunState::Stopped;
        self.session.status = format!("stopped at {}:{} ({:?})", short_path(&s.file), s.line, s.reason);
        self.session.stopped = Some(s.clone());
        let target = s.sub_ref.clone().unwrap_or(SubRef::Main);
        if self.session.current_sub.as_ref() != Some(&target) || self.session.ir.is_none() {
            self.select_sub(target, cx);
        }
        self.open_file(s.file.clone(), Some(s.line), cx);
        self.highlight_stop();
        if let Some(rx) = self.call(Call::Stack) {
            cx.spawn(async move |this, cx| {
                let r: Result<Vec<StackFrame>, String> = worker_client::typed(rx).await;
                this.update(cx, |ws, cx| {
                    if let Ok(frames) = r {
                        ws.session.stack = frames;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    /// Select the stopped statement's op when its IR and file are shown.
    fn highlight_stop(&mut self) {
        let Some(line) = self.session.stop_line_here() else { return };
        let Some(ir) = &self.session.ir else { return };
        if let Some(id) = util::first_op_on_line(&ir.node_lines, line) {
            self.session.selected_op = Some(id);
            self.reveal_selected_op();
        }
    }

    fn focus_eval(&mut self, _: &FocusEval, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.eval_focus);
        cx.notify();
    }

    fn on_eval_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match line_edit(&mut self.session.eval_input, e) {
            LineEdit::Submit => self.submit_eval(cx),
            LineEdit::Escape => window.focus(&self.focus),
            LineEdit::Changed => {}
            LineEdit::Ignored => return, // not ours: let key bindings see it
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn focus_nav_filter(&mut self, _: &FocusNavFilter, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.nav_filter_focus);
        cx.notify();
    }

    fn on_nav_filter_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match line_edit(&mut self.session.nav_filter, e) {
            LineEdit::Submit => window.focus(&self.focus),
            LineEdit::Escape => {
                // first escape clears, second leaves
                if self.session.nav_filter.is_empty() {
                    window.focus(&self.focus);
                } else {
                    self.session.nav_filter.clear();
                }
            }
            LineEdit::Changed => {}
            LineEdit::Ignored => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // -------------------------------------------------------- scrollbars

    /// Wrap a scrolled element (sized `size_full`) with its scrollbar.
    pub(crate) fn with_scrollbar(
        &self,
        inner: impl IntoElement,
        handle: ScrollHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let color = Theme::get(cx).scrollbar;
        let active = self.scrollbar_drag.is_some();
        // The bar is drawn from the previous layout; if this frame's layout
        // changes the content or viewport, draw once more.
        let before = scrollbar::snapshot(&handle);
        let h2 = handle.clone();
        cx.on_next_frame(window, move |_, _, cx| {
            if scrollbar::snapshot(&h2) != before {
                cx.notify();
            }
        });
        let h = handle.clone();
        let bar = scrollbar::render(&handle, color, active).map(|bar| {
            bar.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                    ws.scrollbar_drag = scrollbar::begin(&h, e.position);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
        });
        div()
            .relative()
            .flex_1()
            .min_h_0()
            // keep the thumb in step with wheel scrolling
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
            .child(inner)
            .children(bar)
    }

    fn on_root_mouse_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(d) = &self.scrollbar_drag {
            if e.pressed_button == Some(MouseButton::Left) {
                d.update(e.position.y);
            } else {
                self.scrollbar_drag = None;
            }
            cx.notify();
        }
        if let Some(d) = self.sash_drag {
            if e.pressed_button == Some(MouseButton::Left) {
                let viewport = window.viewport_size();
                match self.truth_dock {
                    Dock::Bottom => {
                        let max = viewport.height - px(MIN_SOURCE);
                        self.truth_h = (d.size + d.start.y - e.position.y).clamp(px(MIN_TRUTH), max);
                    }
                    Dock::Right => {
                        let max = viewport.width - px(MIN_SOURCE);
                        self.truth_w = (d.size + d.start.x - e.position.x).clamp(px(MIN_TRUTH), max);
                    }
                }
            } else {
                self.sash_drag = None;
            }
            cx.notify();
        }
    }

    fn on_root_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.scrollbar_drag.take().is_some() | self.sash_drag.take().is_some() {
            cx.notify();
        }
    }

    fn cycle_identity(&mut self, _: &CycleIdentity, _: &mut Window, cx: &mut Context<Self>) {
        self.set_identity(self.identity.next(), cx);
    }

    /// Change how conditions are identified and ask for the table again.
    pub(crate) fn set_identity(&mut self, identity: Identity, cx: &mut Context<Self>) {
        if self.identity != identity {
            self.identity = identity;
            self.truth_fresh = true;
            self.request_logic(cx);
            cx.notify();
        }
    }

    fn toggle_truth_dock(&mut self, _: &ToggleTruthDock, _: &mut Window, cx: &mut Context<Self>) {
        self.truth_dock = match self.truth_dock {
            Dock::Bottom => Dock::Right,
            Dock::Right => Dock::Bottom,
        };
        cx.notify();
    }

    fn toggle_optree(&mut self, _: &ToggleOpTree, _: &mut Window, cx: &mut Context<Self>) {
        self.show_optree = !self.show_optree;
        cx.notify();
    }

    fn toggle_console(&mut self, _: &ToggleConsole, _: &mut Window, cx: &mut Context<Self>) {
        self.show_console = !self.show_console;
        cx.notify();
    }

    /// The draggable strip between the source and the truth table.
    fn render_sash(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (border, accent) = (t.border, t.accent);
        let dock = self.truth_dock;
        let size = match dock {
            Dock::Bottom => self.truth_h,
            Dock::Right => self.truth_w,
        };
        div()
            .id("truth-sash")
            .flex_shrink_0()
            .bg(border)
            .hover(|d| d.bg(accent))
            .when(self.sash_drag.is_some(), |d| d.bg(accent))
            .map(|d| match dock {
                Dock::Bottom => d.h(px(SASH_W)).w_full().cursor(CursorStyle::ResizeUpDown),
                Dock::Right => d.w(px(SASH_W)).h_full().cursor(CursorStyle::ResizeLeftRight),
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                    ws.sash_drag = Some(SashDrag { start: e.position, size });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    /// `eval` the input line in the worker; the result goes to the console.
    fn submit_eval(&mut self, cx: &mut Context<Self>) {
        let code = std::mem::take(&mut self.session.eval_input);
        let code = code.trim().to_string();
        if code.is_empty() {
            return;
        }
        if matches!(self.session.run_state, RunState::Running) {
            self.session.status = "the program is running; eval waits for the next stop".into();
        }
        self.session.push_console(Stream::Stdout, format!("perl> {code}"));
        self.console_scroll.scroll_to_bottom();
        let Some(rx) = self.call(Call::EvalString(EvalStringParams { code })) else { return };
        cx.spawn(async move |this, cx| {
            let r: Result<CallSubResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match r {
                    Ok(CallSubResult { error: Some(e), .. }) => {
                        ws.session.push_console(Stream::Stderr, format!("!! {}", e.trim_end()))
                    }
                    Ok(CallSubResult { values, .. }) => {
                        ws.session.push_console(Stream::Stdout, format!("=> {}", values.join(", ")))
                    }
                    Err(e) => ws.session.push_console(Stream::Stderr, format!("!! {e}")),
                }
                ws.console_scroll.scroll_to_bottom();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------ render

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (fg, muted, bg, disabled, border, accent) =
            (t.fg, t.muted_fg, t.button_bg, t.button_disabled_fg, t.border, t.accent);
        let state = self.session.run_state;
        let can_start = matches!(state, RunState::Loaded | RunState::Stopped);
        let run_label = match state {
            RunState::Stopped => "▶ Continue (F5)",
            RunState::Exited(_) => "▶ Run (exited)",
            _ => "▶ Run (F5)",
        };
        let button = |label: &'static str, enabled: bool, action: Box<dyn gpui::Action>| {
            div()
                .id(label)
                .px_2()
                .h(px(20.))
                .flex()
                .items_center()
                .rounded_sm()
                .bg(bg)
                .text_color(if enabled { fg } else { disabled })
                .when(enabled, |d| {
                    d.cursor_pointer()
                        .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.12)))
                        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
                })
                .child(label)
        };
        let toggle = |label: &'static str, on: bool, action: Box<dyn gpui::Action>| {
            div()
                .id(label)
                .px_2()
                .h(px(20.))
                .flex()
                .items_center()
                .rounded_sm()
                .bg(bg)
                .text_color(if on { accent } else { muted })
                .cursor_pointer()
                .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.12)))
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
                .child(label)
        };
        let dock_label = match self.truth_dock {
            Dock::Bottom => "Table: below (ctrl-shift-t)",
            Dock::Right => "Table: right (ctrl-shift-t)",
        };
        let stop = self.session.stopped.as_ref().map(|s| {
            let name = self
                .session
                .stack
                .first()
                .map(|f| f.name.clone())
                .unwrap_or_default();
            format!("{name} {}:{}", short_path(&s.file), s.line)
        });
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(28.))
            .px_2()
            .text_size(px(12.))
            .border_b_1()
            .border_color(border)
            .child(button(run_label, can_start, Box::new(RunOrContinue)))
            .child(button("↓ Step (F11)", can_start, Box::new(StepLine)))
            .child(button("→ Next (F10)", can_start, Box::new(StepOver)))
            .child(button("● Breakpoint (F9)", self.session.current_file.is_some(), Box::new(ToggleBreakpoint)))
            .child(div().text_color(muted).child(state.label()))
            .when_some(stop, |d, s| d.child(div().text_color(accent).child(s)))
            .child(div().flex_1())
            .child(toggle(dock_label, true, Box::new(ToggleTruthDock)))
            .child(toggle("OpTree (ctrl-o)", self.show_optree, Box::new(ToggleOpTree)))
            .child(toggle("Output (ctrl-p)", self.show_console, Box::new(ToggleConsole)))
    }

    fn render_eval_line(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, muted, border, panel_bg, accent) =
            (t.mono_font.clone(), t.fg, t.muted_fg, t.border, t.panel_bg, t.accent);
        let focused = self.eval_focus.is_focused(window);
        let text = self.session.eval_input.clone();
        div()
            .id("eval-line")
            .key_context("EvalInput")
            .track_focus(&self.eval_focus)
            .on_key_down(cx.listener(Self::on_eval_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, _, window, cx| {
                    window.focus(&ws.eval_focus);
                    cx.notify();
                }),
            )
            .flex()
            .items_center()
            .h(px(24.))
            .px_2()
            .bg(panel_bg)
            .border_t_1()
            .border_color(border)
            .font_family(mono)
            .text_size(px(12.))
            .cursor_text()
            .child(div().text_color(if focused { accent } else { muted }).child("perl> "))
            .child(div().text_color(fg).whitespace_nowrap().child(text))
            .when(focused, |d| d.child(div().w(px(7.)).h(px(14.)).bg(fg)))
            .when(!focused, |d| {
                d.child(
                    div()
                        .pl_2()
                        .text_color(muted)
                        .child("ctrl-e: eval an expression (at a stop it sees the frame's lexicals)"),
                )
            })
    }

    /// Files and subs for the navigator: library files only when
    /// `show_libs`, and only what matches `nav_filter` (a file label match
    /// keeps all of the file's subs).
    pub(crate) fn nav_rows(&self) -> Vec<NavRow> {
        let needle = self.session.nav_filter.trim().to_lowercase();
        let matches = |s: &str| needle.is_empty() || s.to_lowercase().contains(&needle);
        let mut rows = Vec::new();
        let mut files: Vec<&FileInfo> = self
            .session
            .files
            .iter()
            .filter(|f| f.is_main || self.session.show_libs || !f.kind.is_library())
            .collect();
        files.sort_by_key(|f| (!f.is_main, f.inc_key.is_some(), f.path.clone()));
        for f in files {
            let label = f.inc_key.clone().unwrap_or_else(|| short_path(&f.path));
            let file_matches = matches(&label) || matches(&f.path);
            let mut subs: Vec<&SubInfo> = self
                .session
                .subs_in(&f.path)
                .filter(|s| !s.xsub && (file_matches || matches(&s.name)))
                .collect();
            subs.sort_by_key(|s| (s.lines.map(|l| l.0).unwrap_or(0), s.name.clone()));
            let keep = if needle.is_empty() {
                f.is_main || !subs.is_empty()
            } else {
                file_matches || !subs.is_empty()
            };
            if !keep {
                continue;
            }
            rows.push(NavRow::File {
                path: f.path.clone(),
                label,
                is_main: f.is_main,
            });
            if f.is_main && (file_matches || matches("(main program)")) {
                rows.push(NavRow::Sub {
                    r: SubRef::Main,
                    label: "(main program)".into(),
                });
            }
            for s in subs {
                let label = match s.lines {
                    Some((a, _)) => format!("{}  L{a}", s.name),
                    None => s.name.clone(),
                };
                rows.push(NavRow::Sub {
                    r: s.sub_ref.clone(),
                    label,
                });
            }
        }
        rows
    }

    fn render_navigator(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (panel_bg, fg, muted, accent, selection_bg, border, mono) =
            (t.panel_bg, t.fg, t.muted_fg, t.accent, t.selection_bg, t.border, t.mono_font.clone());
        let rows = Arc::new(self.nav_rows());
        let current_sub = self.session.current_sub.clone();
        let current_file = self.session.current_file.clone();
        let count = rows.len();
        let show_libs = self.session.show_libs;
        let lib_files = self.session.files.iter().filter(|f| f.kind.is_library()).count();
        let filter = self.session.nav_filter.clone();
        let filter_focused = self.nav_filter_focus.is_focused(window);
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(panel_title("Files & subs", muted))
            .child(
                div()
                    .id("nav-libs")
                    .px_2()
                    .mr_1()
                    .text_size(px(11.))
                    .text_color(if show_libs { accent } else { muted })
                    .cursor_pointer()
                    .hover(|d| d.text_color(fg))
                    .child(if show_libs {
                        format!("✓ libs ({lib_files})")
                    } else {
                        format!("libs ({lib_files})")
                    })
                    .on_click(cx.listener(|ws, _, _, cx| {
                        ws.session.show_libs = !ws.session.show_libs;
                        cx.notify();
                    })),
            );
        let filter_line = div()
            .id("nav-filter")
            .key_context("NavFilter")
            .track_focus(&self.nav_filter_focus)
            .on_key_down(cx.listener(Self::on_nav_filter_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, _, window, cx| {
                    window.focus(&ws.nav_filter_focus);
                    cx.notify();
                }),
            )
            .flex()
            .items_center()
            .h(px(22.))
            .mx_1()
            .mb_1()
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(if filter_focused { accent } else { border })
            .font_family(mono)
            .text_size(px(11.))
            .cursor_text()
            .child(div().text_color(muted).child("/ "))
            .child(div().text_color(fg).whitespace_nowrap().child(filter.clone()))
            .when(filter_focused, |d| d.child(div().w(px(6.)).h(px(12.)).bg(fg)))
            .when(!filter_focused && filter.is_empty(), |d| {
                d.child(div().text_color(muted).child("filter files and subs (ctrl-f)"))
            });
        let nav_base = self.nav_scroll.0.borrow().base_handle.clone();
        div()
            .flex()
            .flex_col()
            .w(px(280.))
            .h_full()
            .bg(panel_bg)
            .border_r_1()
            .border_color(border)
            .child(header)
            .child(filter_line)
            .child(self.with_scrollbar(
                uniform_list(
                    "nav",
                    count,
                    cx.processor(move |_ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        for ix in range {
                            let row = rows[ix].clone();
                            let (label, indent, selected, is_header) = match &row {
                                NavRow::File { path, label, is_main } => (
                                    if *is_main { format!("▸ {label}") } else { format!("  {label}") },
                                    0.,
                                    current_file.as_deref() == Some(path.as_str()) && current_sub.is_none(),
                                    true,
                                ),
                                NavRow::Sub { r, label } => (
                                    label.clone(),
                                    18.,
                                    current_sub.as_ref() == Some(r),
                                    false,
                                ),
                            };
                            let el = div()
                                .id(ix)
                                .w_full()
                                .px_2()
                                .pl(px(8. + indent))
                                .h(px(22.))
                                .flex()
                                .items_center()
                                .whitespace_nowrap()
                                .text_color(if is_header { accent } else { fg })
                                .when(selected, |d| d.bg(selection_bg))
                                .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.06)))
                                .cursor_pointer()
                                .child(label)
                                .on_click(cx.listener(move |ws, _, _, cx| match &row {
                                    NavRow::File { path, .. } => {
                                        ws.open_file(path.clone(), Some(1), cx);
                                    }
                                    NavRow::Sub { r, .. } => ws.select_sub(r.clone(), cx),
                                }));
                            out.push(el);
                        }
                        out
                    }),
                )
                .track_scroll(self.nav_scroll.clone())
                .size_full()
                .text_size(px(12.)),
                nav_base,
                window,
                cx,
            ))
    }

    fn render_source(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, gutter_fg, cop_bg, sel_bg, op_bg, muted) =
            (t.mono_font.clone(), t.fg, t.gutter_fg, t.cop_line_bg, t.selection_bg, t.current_op_bg, t.muted_fg);
        let (stop_bg, bp_fg) = (t.stop_line_bg, t.breakpoint_fg);
        let (hl_outcome, hl_cond, hl_stmt) = (t.hl_outcome_bg, t.hl_cond_bg, t.hl_stmt_bg);
        let hl = self.session.path_highlight.clone();
        let src = self.session.current_source().cloned();
        let count = src.as_ref().map(|s| s.lines.len()).unwrap_or(0);
        let sel = self.session.selection_range();
        let op_line = self.session.selected_op.and_then(|id| self.session.op_line(id));
        let stop_line = self.session.stop_line_here();
        let bp_lines: HashSet<u32> = match &self.session.current_file {
            Some(f) => self
                .session
                .breakpoints
                .iter()
                .filter(|b| &b.file == f)
                .map(|b| b.line)
                .collect(),
            None => HashSet::new(),
        };
        let title = match &self.session.current_file {
            Some(f) => f.clone(),
            None => "(no file)".into(),
        };
        let source_base = self.source_scroll.0.borrow().base_handle.clone();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(panel_title(&title, muted))
            .child(self.with_scrollbar(
                uniform_list(
                    "source",
                    count,
                    cx.processor(move |_ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        let Some(src) = &src else { return out };
                        for ix in range {
                            let line = ix as u32 + 1;
                            let in_sel = sel.is_some_and(|(a, b)| a <= line && line <= b);
                            let hl_bg = hl.as_ref().and_then(|h| {
                                if h.outcome_lines.contains(&line) {
                                    Some(hl_outcome)
                                } else if h.cond_lines.contains(&line) {
                                    Some(hl_cond)
                                } else if h.stmt_lines.contains(&line) {
                                    Some(hl_stmt)
                                } else {
                                    None
                                }
                            });
                            let bg = if stop_line == Some(line) {
                                Some(stop_bg)
                            } else if hl_bg.is_some() {
                                hl_bg
                            } else if in_sel {
                                Some(sel_bg)
                            } else if op_line == Some(line) {
                                Some(op_bg)
                            } else if src.cop_lines.contains(&line) {
                                Some(cop_bg)
                            } else {
                                None
                            };
                            let has_bp = bp_lines.contains(&line);
                            let marker = if has_bp {
                                "●"
                            } else if stop_line == Some(line) {
                                "▶"
                            } else {
                                ""
                            };
                            let text = src.lines[ix].clone();
                            out.push(
                                div()
                                    .flex()
                                    .w_full()
                                    .h(px(18.))
                                    .items_center()
                                    .whitespace_nowrap()
                                    .debug_selector(|| format!("source-line-{line}"))
                                    .when_some(bg, |d, c| d.bg(c))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                                            ws.on_source_mouse_down(line, e, cx)
                                        }),
                                    )
                                    .on_mouse_move(cx.listener(move |ws, e: &MouseMoveEvent, _, cx| {
                                        ws.on_source_mouse_move(line, e, cx)
                                    }))
                                    .child(
                                        // gutter: click toggles a breakpoint
                                        div()
                                            .id(("gutter", ix))
                                            .w(px(64.))
                                            .h_full()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .pr_2()
                                            .cursor_pointer()
                                            .debug_selector(|| format!("gutter-{line}"))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |ws, _: &MouseDownEvent, _, cx| {
                                                    ws.toggle_breakpoint(line, cx);
                                                    cx.stop_propagation();
                                                }),
                                            )
                                            .child(
                                                div()
                                                    .w(px(14.))
                                                    .text_color(if has_bp { bp_fg } else { fg })
                                                    .child(marker),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .flex()
                                                    .justify_end()
                                                    .text_color(gutter_fg)
                                                    .child(line.to_string()),
                                            ),
                                    )
                                    .child(div().text_color(fg).child(text)),
                            );
                        }
                        out
                    }),
                )
                .track_scroll(self.source_scroll.clone())
                .size_full()
                .font_family(mono)
                .text_size(px(13.)),
                source_base,
                window,
                cx,
            ))
    }

    fn render_optree(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, muted, accent, sel_bg, border, panel_bg) =
            (t.mono_font.clone(), t.fg, t.muted_fg, t.accent, t.selection_bg, t.border, t.panel_bg);
        let rows = self.optree_rows.clone();
        let selected = self.session.selected_op;
        let mode = self.optree_mode;
        let count = rows.len();
        let optree_base = self.optree_scroll.0.borrow().base_handle.clone();
        let title = format!(
            "OpTree — {} (ctrl-t)",
            match mode {
                OpTreeMode::Tree => "tree",
                OpTreeMode::Exec => "exec",
            }
        );
        div()
            .flex()
            .flex_col()
            .w(px(420.))
            .h_full()
            .bg(panel_bg)
            .border_l_1()
            .border_color(border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(panel_title(&title, muted))
                    .child(
                        div()
                            .id("optree-mode")
                            .px_2()
                            .mr_2()
                            .text_size(px(11.))
                            .text_color(accent)
                            .cursor_pointer()
                            .child(match mode {
                                OpTreeMode::Tree => "→ exec",
                                OpTreeMode::Exec => "→ tree",
                            })
                            .on_click(cx.listener(|ws, _, window, cx| {
                                ws.toggle_optree_mode(&ToggleOpTreeMode, window, cx)
                            })),
                    ),
            )
            .child(self.with_scrollbar(
                uniform_list(
                    "optree",
                    count,
                    cx.processor(move |_ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        for ix in range {
                            let r = &rows[ix];
                            let id = r.id;
                            let marker = if mode == OpTreeMode::Tree && r.has_kids {
                                if r.collapsed { "▸ " } else { "▾ " }
                            } else {
                                "  "
                            };
                            let mut label = format!("{}#{} {}", marker, r.id, r.label);
                            if let Some(o) = r.other {
                                label.push_str(&format!("  → #{o}"));
                            }
                            if let Some(l) = r.line {
                                if mode == OpTreeMode::Exec {
                                    label.push_str(&format!("   (L{l})"));
                                }
                            }
                            let has_kids = r.has_kids;
                            out.push(
                                div()
                                    .id(ix)
                                    .w_full()
                                    .h(px(18.))
                                    .pl(px(6. + 14. * r.depth as f32))
                                    .whitespace_nowrap()
                                    .text_color(fg)
                                    .when(selected == Some(id), |d| d.bg(sel_bg))
                                    .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.06)))
                                    .cursor_pointer()
                                    .child(label)
                                    .on_click(cx.listener(move |ws, e: &gpui::ClickEvent, _, cx| {
                                        if e.click_count() >= 2 && has_kids && ws.optree_mode == OpTreeMode::Tree {
                                            if !ws.collapsed.remove(&id) {
                                                ws.collapsed.insert(id);
                                            }
                                            ws.rebuild_optree();
                                        }
                                        ws.select_op(id, false, cx);
                                    })),
                            );
                        }
                        out
                    }),
                )
                .track_scroll(self.optree_scroll.clone())
                .size_full()
                .font_family(mono)
                .text_size(px(12.)),
                optree_base,
                window,
                cx,
            ))
    }

    fn render_console(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, muted, border, bg) = (t.mono_font.clone(), t.fg, t.muted_fg, t.border, t.bg);
        let err_color = gpui::hsla(0.02, 0.7, 0.65, 1.);
        let lines: Vec<_> = self.session.console.iter().rev().take(500).rev().cloned().collect();
        div()
            .flex()
            .flex_col()
            .h(px(110.))
            .bg(bg)
            .border_t_1()
            .border_color(border)
            .child(panel_title("Program output", muted))
            .child(self.with_scrollbar(
                div()
                    .id("console")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.console_scroll)
                    .px_2()
                    .font_family(mono)
                    .text_size(px(12.))
                    .children(lines.into_iter().map(|(stream, text)| {
                        div()
                            .whitespace_nowrap()
                            .text_color(if stream == Stream::Stderr { err_color } else { fg })
                            .child(text)
                    })),
                self.console_scroll.clone(),
                window,
                cx,
            ))
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let s = &self.session;
        let left = s.status.clone();
        let right = format!(
            "perl {}  worker pid {}  {}  breakpoints {}",
            s.perl_version.as_deref().unwrap_or("?"),
            s.worker.as_ref().map(|w| w.pid).unwrap_or(0),
            s.run_state.label(),
            s.breakpoints.len()
        );
        div()
            .flex()
            .justify_between()
            .h(px(22.))
            .px_2()
            .items_center()
            .text_size(px(11.))
            .text_color(t.muted_fg)
            .bg(t.panel_bg)
            .border_t_1()
            .border_color(t.border)
            .child(left)
            .child(right)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum NavRow {
    File { path: String, label: String, is_main: bool },
    Sub { r: SubRef, label: String },
}

/// Base name of a path; an eval's `(eval N)[/long/path/F.pm:L]` keeps its
/// shape with the inner path shortened.
fn short_path(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("(eval ") {
        if let Some((n, inner)) = rest.split_once('[') {
            if let Some((file, line)) = inner.strip_suffix(']').and_then(|i| i.rsplit_once(':')) {
                return format!("(eval {n}[{}:{line}]", short_path(file));
            }
        }
        return p.to_string();
    }
    std::path::Path::new(p)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

enum LineEdit {
    Changed,
    Submit,
    Escape,
    /// Not an editing key: leave it to the key bindings.
    Ignored,
}

/// Minimal single-line editing: typed characters, backspace, ctrl-u.
fn line_edit(text: &mut String, e: &KeyDownEvent) -> LineEdit {
    let ks = &e.keystroke;
    let plain = !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform;
    match ks.key.as_str() {
        "enter" => LineEdit::Submit,
        "escape" => LineEdit::Escape,
        "backspace" => {
            text.pop();
            LineEdit::Changed
        }
        "u" if ks.modifiers.control => {
            text.clear();
            LineEdit::Changed
        }
        _ => {
            let typed = ks.key_char.clone().or_else(|| match ks.key.as_str() {
                "space" if plain => Some(" ".into()),
                k if plain && k.chars().count() == 1 => Some(k.to_string()),
                _ => None,
            });
            match typed {
                Some(t) => {
                    text.push_str(&t);
                    LineEdit::Changed
                }
                None => LineEdit::Ignored,
            }
        }
    }
}

pub(crate) fn panel_title(title: &str, color: gpui::Hsla) -> impl IntoElement {
    div()
        .h(px(22.))
        .px_2()
        .flex()
        .items_center()
        .text_size(px(11.))
        .text_color(color)
        .whitespace_nowrap()
        .child(title.to_string())
}

impl Workspace {
    #[cfg(test)]
    pub(crate) fn focus_handle_for_test(&self) -> FocusHandle {
        self.focus.clone()
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Workspace {
    /// Source and truth table, stacked or side by side.
    fn render_center(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (truth_h, truth_w) = (self.truth_h, self.truth_w);
        match self.truth_dock {
            Dock::Bottom => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(self.render_source(window, cx))
                .child(self.render_sash(cx))
                .child(div().flex_shrink_0().h(truth_h).flex().flex_col().child(self.render_truth_table(window, cx))),
            Dock::Right => div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(self.render_source(window, cx))
                .child(self.render_sash(cx))
                .child(div().flex_shrink_0().w(truth_w).flex().flex_col().child(self.render_truth_table(window, cx))),
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (bg, fg, ui_font) = (t.bg, t.fg, t.ui_font.clone());
        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::toggle_optree_mode))
            .on_action(cx.listener(Self::clear_selection))
            .on_action(cx.listener(Self::run_or_continue))
            .on_action(cx.listener(Self::step_line))
            .on_action(cx.listener(Self::step_over))
            .on_action(cx.listener(Self::toggle_breakpoint_action))
            .on_action(cx.listener(Self::focus_eval))
            .on_action(cx.listener(Self::focus_nav_filter))
            .on_action(cx.listener(Self::toggle_truth_dock))
            .on_action(cx.listener(Self::toggle_optree))
            .on_action(cx.listener(Self::toggle_console))
            .on_action(cx.listener(Self::cycle_identity))
            .on_mouse_move(cx.listener(Self::on_root_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_root_mouse_up))
            .flex()
            .flex_col()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .font_family(ui_font)
            .text_size(px(13.))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_navigator(window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_toolbar(cx))
                            .child(self.render_center(window, cx)),
                    )
                    .when(self.show_optree, |d| d.child(self.render_optree(window, cx))),
            )
            .child(self.render_eval_line(window, cx))
            .when(self.show_console, |d| d.child(self.render_console(window, cx)))
            .child(self.render_status(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_path_keeps_eval_shape() {
        assert_eq!(short_path("/a/b/Util.pm"), "Util.pm");
        assert_eq!(short_path("(eval 5)[/usr/lib/perl5/Carp.pm:116]"), "(eval 5)[Carp.pm:116]");
        assert_eq!(short_path("(eval 7)"), "(eval 7)");
        assert_eq!(short_path("-e"), "-e");
    }
}
