//! The main window: navigator | source | OpTree, console and
//! status bar. The workspace owns the session and drives the worker.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    App, Bounds, Context, Div, EntityId, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, ScrollStrategy,
    SharedString, Task, TitlebarOptions, UniformListScrollHandle, Window, WindowBounds, WindowHandle,
    WindowOptions, actions, anchored, deferred, div, prelude::*, px, size, uniform_list,
};
use logicnav_protocol::{
    BreakpointParams, BreakpointResult, BreakpointSpec, BreakpointSpecResult, Call, ClearBreakpointParams,
    EvalResult, EvalStringParams, EventKind, ExpandResult, ExpandValueParams, FileInfo, HelloParams, IrResult,
    LoadParams, LoadResult, Identity, PROTOCOL_VERSION, ReleaseValuesParams, SourceParams, SourceResult,
    StackFrame, StoppedParams, SubInfo, SubIrParams, SubRef, SubsParams,
};

use crate::scrollbar::{self, DragHost, ScrollbarDrag};
use crate::session::{PathHighlight, Breakpoint, NodeState, RunState, Session, SourceText, ValueNode};
use crate::session_file::{self, SavedTruth, SessionDoc, TruthSnapshot};
use crate::settings::{Settings, WindowRect};
use crate::theme::Theme;
use crate::truth_table::CellStyle;
use crate::sigs;
use crate::truth_view::{LinesTip, TruthRestore, TruthWindow};
use crate::util::{self, ConsoleRow, OpRow, RowClick, RowKind};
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
        /// Open a truth-table window for the selected lines.
        OpenTruthTable,
        /// Close the truth-table window the key was pressed in.
        CloseTruthWindow,
        ToggleOpTree,
        ToggleConsole,
        /// Next way of identifying conditions: strict → expr → var (in a
        /// truth-table window).
        CycleIdentity,
        /// Tab width of the source view: 8 → 4 → 2 → 8.
        CycleTabWidth,
        /// Write the session file (`<script>.logicnav.json`).
        SaveSession,
        /// Move the selection of the active pane (stack, navigator,
        /// source, OpTree) up / down one row.
        CursorUp,
        CursorDown,
        /// Source: extend the selection by a line.
        ExtendUp,
        ExtendDown,
        /// Navigator / OpTree: fold (or go to the parent), unfold (or go
        /// to the first child).
        CursorLeft,
        CursorRight
    ]
);

/// The panel cursor keys act on: the last one clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pane {
    Stack,
    Nav,
    Source,
    OpTree,
}

/// A row of the navigator, by what it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NavKey {
    File(String),
    Sub(SubRef),
}

/// Tab widths the source view cycles through.
pub(crate) const TAB_WIDTHS: [usize; 3] = [8, 4, 2];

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
    /// The stack trace above the navigator, while stopped.
    stack_scroll: ScrollHandle,
    optree_scroll: UniformListScrollHandle,
    console_scroll: UniformListScrollHandle,
    /// The console's rows, rebuilt when `session.console_gen` moves.
    console_rows: Arc<Vec<ConsoleRow>>,
    console_rows_gen: Option<u64>,
    /// Height of the console panel; its title row is a sash.
    pub(crate) console_h: Pixels,
    /// A sash drag in progress: the mouse's y and the height at its start.
    console_sash: Option<(Pixels, Pixels)>,
    /// The truth-table windows opened from this one (closed ones are
    /// pruned when the list is next used).
    pub(crate) truth_windows: Vec<WindowHandle<TruthWindow>>,
    /// The truth-table window whose selected row colours the source.
    highlight_owner: Option<EntityId>,
    /// The source's context menu: where it is, and the line it was opened on.
    pub(crate) context_menu: Option<(Point<Pixels>, u32)>,
    pub(crate) show_optree: bool,
    pub(crate) show_console: bool,
    /// Columns per tab in the source view (see `TAB_WIDTHS`).
    pub(crate) tab_width: usize,
    /// Files whose subs are listed in the navigator; the others show
    /// their name only. A file joins when it is shown; click / the
    /// cursor keys fold and unfold.
    pub(crate) nav_expanded: HashSet<String>,
    /// The panel the cursor keys move in.
    pub(crate) pane: Pane,
    /// A navigator row the cursor keys landed on that is not the current
    /// sub (a file name); `None` means the current sub's row.
    nav_cursor: Option<NavKey>,
    /// The stack frame shown last (0 = the stop).
    stack_cursor: usize,
    pub(crate) optree_mode: OpTreeMode,
    pub(crate) optree_rows: Arc<Vec<OpRow>>,
    collapsed: HashSet<u32>,
    _pump: Option<Task<()>>,
    pending_ir: Option<Task<()>>,
    drag_anchor: Option<u32>,
    /// The global settings and where they are written (None: nowhere,
    /// as in tests).
    pub(crate) settings: Settings,
    settings_path: Option<PathBuf>,
    /// The session file this workspace was started from (and saves to).
    pub(crate) session_path: Option<PathBuf>,
    /// A session to restore once the program is loaded.
    restore: Option<SessionDoc>,
    /// Saved truth tables whose file is not loaded (or found) yet; tried
    /// again whenever the file list changes.
    pub(crate) pending_truths: Vec<SavedTruth>,
    /// The session's saved stop, as loaded (written back until a stop of
    /// this run replaces it).
    saved_stop: Option<BreakpointSpec>,
    /// The one-shot breakpoint restoring the saved stop, until it is hit.
    pub(crate) resume_bp: Option<u64>,
    truth_restoring: bool,
    /// The file list changed while a retry was running: run another.
    truth_retry_wanted: bool,
}

/// What a workspace starts from.
pub struct Launch {
    pub perl_args: Vec<String>,
    /// Added to the environment perl runs in (`--env K=V`).
    pub env: Vec<(String, String)>,
    /// The worker's working directory (a session's); None: ours.
    pub cwd: Option<PathBuf>,
    /// A session file and its contents, to restore.
    pub session: Option<(PathBuf, SessionDoc)>,
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
}

impl Launch {
    pub fn new(perl_args: Vec<String>) -> Launch {
        Launch {
            perl_args,
            env: Vec::new(),
            cwd: None,
            session: None,
            settings: Settings::default(),
            settings_path: None,
        }
    }
}

impl Workspace {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(perl_args: Vec<String>, cx: &mut Context<Self>) -> Workspace {
        Workspace::launch(Launch::new(perl_args), cx)
    }

    /// `env` is added to the environment perl runs in (`--env K=V`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_env(perl_args: Vec<String>, env: Vec<(String, String)>, cx: &mut Context<Self>) -> Workspace {
        Workspace::launch(Launch { env, ..Launch::new(perl_args) }, cx)
    }

    pub fn launch(l: Launch, cx: &mut Context<Self>) -> Workspace {
        let Launch { perl_args, env, cwd, session: saved, settings, settings_path } = l;
        let (tx, rx) = mpsc::unbounded::<WorkerMsg>();
        let mut session = Session::new(perl_args.clone());
        session.env = env.clone();
        if let Some(d) = &cwd {
            session.cwd = d.clone();
        }
        session.show_libs = settings.show_libs;
        match WorkerClient::spawn(&perl_args, &env, cwd.as_deref(), tx) {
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
            stack_scroll: ScrollHandle::new(),
            optree_scroll: UniformListScrollHandle::new(),
            console_scroll: UniformListScrollHandle::new(),
            console_rows: Arc::new(Vec::new()),
            console_rows_gen: None,
            console_h: px(settings.console_h),
            console_sash: None,
            truth_windows: Vec::new(),
            highlight_owner: None,
            context_menu: None,
            pane: Pane::Source,
            nav_cursor: None,
            stack_cursor: 0,
            show_optree: settings.show_optree,
            show_console: settings.show_console,
            tab_width: settings.tab_width,
            nav_expanded: HashSet::new(),
            optree_mode: OpTreeMode::Tree,
            optree_rows: Arc::new(Vec::new()),
            collapsed: HashSet::new(),
            _pump: None,
            pending_ir: None,
            drag_anchor: None,
            session_path: saved.as_ref().map(|(p, _)| p.clone()),
            restore: saved.map(|(_, doc)| doc),
            settings,
            settings_path,
            pending_truths: Vec::new(),
            saved_stop: None,
            resume_bp: None,
            truth_restoring: false,
            truth_retry_wanted: false,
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
                self.console_push(Stream::Stderr, format!("[worker {level:?}] {text}"));
            }
            WorkerMsg::Event(EventKind::Exited { code }) => {
                self.session.run_state = RunState::Exited(code);
                self.session.stopped = None;
                self.session.stack.clear();
                self.session.status = format!("program exited with {code}");
                self.retry_pending_truths(cx);
            }
            WorkerMsg::Event(EventKind::BreakpointResolved { id, file, line }) => {
                if let Some(b) = self.session.breakpoints.iter_mut().find(|b| b.id == id) {
                    b.file = file.clone();
                    b.line = line;
                    b.pending = false;
                }
                let what = if self.resume_bp == Some(id) { "the saved stop" } else { "breakpoint" };
                self.session.status = format!("{what} placed at {}:{line}", short_path(&file));
            }
            WorkerMsg::Event(EventKind::NewSubs { added, removed }) => {
                let names: Vec<String> = added.iter().map(|s| format!("{}::{}", s.package, s.name)).collect();
                if !names.is_empty() {
                    self.console_push(Stream::Stderr, format!("[new subs] {}", names.join(" ")));
                }
                if !removed.is_empty() {
                    self.console_push(Stream::Stderr, format!("[subs gone] {}", removed.len()));
                }
                self.refresh_subs(cx);
                self.refresh_files(cx);
            }
            WorkerMsg::Event(EventKind::Stopped(s)) => self.on_stopped(s, cx),
            WorkerMsg::Output(stream, text) => {
                self.console_push(stream, text);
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

    pub(crate) fn call(&self, call: Call) -> Option<futures::channel::oneshot::Receiver<Result<serde_json::Value, String>>> {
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
                        if let Some(doc) = ws.restore.take() {
                            ws.restore_session(doc, cx);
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
                    Ok(s) => {
                        ws.session.subs = s;
                        ws.retry_pending_truths(cx);
                    }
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
            self.context_menu = None;
            self.drag_anchor = None;
        }
        self.session.current_file = Some(file.clone());
        // a shown file lists its subs (until folded)
        self.nav_expanded.insert(file.clone());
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
                        ws.store_source(s);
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
        self.nav_cursor = None;
        let Some(rx) = self.call(self.ir_call(&r)) else { return };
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

    /// The request for a sub's op tree, argument spec and call checks,
    /// with the helpers from the settings.
    fn ir_call(&self, r: &SubRef) -> Call {
        Call::SubIr(SubIrParams {
            sub_ref: r.clone(),
            symexec_helpers: self.settings.symexec_helpers.clone(),
        })
    }

    /// Whether `ir` is of the file shown (the main program's tree names
    /// no file: it is the main file).
    fn ir_is_current_file(&self, ir: &IrResult) -> bool {
        let file = ir.ir.file.as_deref().or(if ir.sub_ref == SubRef::Main { self.session.main_file.as_deref() } else { None });
        file.is_some() && file == self.session.current_file.as_deref()
    }

    /// The argument-spec hint of the current sub, with the line of the
    /// current file it goes on (the sub's first line) and its tooltip.
    pub(crate) fn signature_hint(&self) -> Option<(u32, String, Vec<String>)> {
        if !self.settings.show_signatures {
            return None;
        }
        let ir = self.session.ir.as_ref()?;
        if !self.ir_is_current_file(ir) {
            return None;
        }
        let spec = ir.args.as_ref()?;
        let text = sigs::short(spec);
        if text.is_empty() {
            return None;
        }
        Some((self.sub_head_line(ir)?, text, sigs::details(spec)))
    }

    /// The line the hint goes on: the `sub` line when it is found just
    /// above the first statement (the tree knows only the statements'
    /// lines), else the first statement's.
    fn sub_head_line(&self, ir: &IrResult) -> Option<u32> {
        let first = ir.ir.lines?.0;
        let name = match &ir.sub_ref {
            SubRef::Named { name } => name.rsplit("::").next().map(String::from),
            _ => None,
        };
        let src = self.session.current_source()?;
        let is_head = |line: u32| {
            let text = src.lines.get(line as usize - 1).map(|l| l.trim_start()).unwrap_or("");
            match &name {
                Some(n) => text.starts_with("sub ") && text[4..].trim_start().starts_with(n.as_str()),
                None => text.contains("sub ") || text.contains("sub{") || text.contains("sub("),
            }
        };
        Some((first.saturating_sub(4).max(1)..=first).rev().find(|&l| is_head(l)).unwrap_or(first))
    }

    /// The marked calls of the current sub, by line of the current file:
    /// the mark (`!` / `?`) and the tooltip lines of every marked call on
    /// that line.
    pub(crate) fn call_marks(&self) -> std::collections::HashMap<u32, (char, Vec<String>)> {
        let mut out: std::collections::HashMap<u32, (char, Vec<String>)> = Default::default();
        if !self.settings.show_signatures {
            return out;
        }
        let Some(ir) = &self.session.ir else { return out };
        if !self.ir_is_current_file(ir) {
            return out;
        }
        for c in &ir.calls {
            let (Some(line), Some(m)) = (c.site.line, sigs::mark(c)) else { continue };
            let e = out.entry(line).or_insert((m, Vec::new()));
            if m == '!' {
                e.0 = '!';
            }
            e.1.extend(sigs::call_lines(c));
        }
        out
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
        self.context_menu = None;
        cx.notify();
    }

    /// Right click: select the line unless it is in the selection, and
    /// open the context menu there.
    fn on_source_right_click(&mut self, line: u32, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let inside = self.session.selection_range().is_some_and(|(a, b)| a <= line && line <= b);
        if !inside {
            self.session.selection = Some((line, line));
            self.sync_sub_to_selection(cx);
        }
        self.drag_anchor = None;
        self.context_menu = Some((e.position, line));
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
            self.nav_cursor = None;
            let Some(rx) = self.call(self.ir_call(&target)) else { return };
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

    fn clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.session.selection = None;
        self.context_menu = None;
        cx.notify();
    }

    // ------------------------------------------------ truth-table windows

    fn open_truth_table(&mut self, _: &OpenTruthTable, _: &mut Window, cx: &mut Context<Self>) {
        self.open_truth_window(Identity::Strict, cx);
    }

    /// Open a truth-table window for the selected lines of the current file.
    pub(crate) fn open_truth_window(&mut self, identity: Identity, cx: &mut Context<Self>) {
        self.context_menu = None;
        let (Some(file), Some(range)) = (self.session.current_file.clone(), self.session.selection_range()) else {
            self.session.status = "select lines in the source first".into();
            cx.notify();
            return;
        };
        let restore = TruthRestore::defaults(&self.settings);
        self.open_truth_at(file, range, identity, restore, None, cx);
    }

    /// Open a truth-table window for `range` of `file`, shown as `restore`
    /// says, at `bounds` (or centred).
    fn open_truth_at(
        &mut self,
        file: String,
        range: (u32, u32),
        identity: Identity,
        restore: TruthRestore,
        bounds: Option<Bounds<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let ws = cx.entity();
        let rx = self.call(Call::LogicRange(TruthWindow::params(&file, range, identity)));
        let title = format!("Truth table: {} L{}-{}", short_path(&file), range.0, range.1);
        let bounds = bounds.unwrap_or_else(|| Bounds::centered(None, size(px(900.), px(520.)), cx));
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| TruthWindow::new(ws, file, range, identity, rx, restore, window, cx)),
        );
        match opened {
            Ok(handle) => {
                handle
                    .update(cx, |tw, window, cx| {
                        window.focus(&tw.focus_handle(cx));
                        window.activate_window();
                    })
                    .ok();
                self.truth_windows.retain(|h| h.is_active(cx).is_some());
                self.truth_windows.push(handle);
            }
            Err(e) => self.session.status = format!("cannot open a window: {e}"),
        }
        cx.notify();
    }

    /// A truth-table window (`owner`) selected a row: colour its lines,
    /// showing `file` at `reveal` when given. `None` clears the colouring
    /// if it is that window's.
    pub(crate) fn show_path_highlight(
        &mut self,
        owner: EntityId,
        file: &str,
        hl: Option<PathHighlight>,
        reveal: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        match hl {
            Some(hl) => {
                self.highlight_owner = Some(owner);
                self.session.path_highlight = Some(hl);
                if self.session.current_file.as_deref() != Some(file) {
                    self.open_file(file.to_string(), reveal, cx);
                } else if let Some(l) = reveal {
                    self.reveal_line(l);
                }
            }
            None => self.drop_path_highlight(owner, cx),
        }
        cx.notify();
    }

    pub(crate) fn drop_path_highlight(&mut self, owner: EntityId, cx: &mut Context<Self>) {
        if self.highlight_owner == Some(owner) {
            self.highlight_owner = None;
            self.session.path_highlight = None;
            cx.notify();
        }
    }

    /// The source's context menu, drawn over everything at the mouse.
    fn render_context_menu(&mut self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (at, line) = self.context_menu?;
        let t = Theme::get(cx);
        let (fg, muted, border, bg, chip_bg, ui_font) =
            (t.fg, t.muted_fg, t.border, t.panel_bg, t.chip_bg, t.ui_font.clone());
        let item = |id: &'static str, label: String, enabled: bool| {
            div()
                .id(id)
                .debug_selector(move || format!("menu-{id}"))
                .px_3()
                .py_0p5()
                .whitespace_nowrap()
                .text_color(if enabled { fg } else { muted })
                .when(enabled, |d| d.cursor_pointer().hover(|d| d.bg(chip_bg)))
                .child(label)
        };
        let range = self.session.selection_range().unwrap_or((line, line));
        let lines = if range.0 == range.1 {
            format!("L{}", range.0)
        } else {
            format!("L{}-{}", range.0, range.1)
        };
        let has_bp = self
            .session
            .current_file
            .as_deref()
            .is_some_and(|f| self.session.breakpoint_at(f, line).is_some());
        let menu = div()
            .id("context-menu")
            .occlude()
            .on_mouse_down_out(cx.listener(|ws, _, _, cx| {
                ws.context_menu = None;
                cx.notify();
            }))
            .flex()
            .flex_col()
            .py_1()
            .bg(bg)
            .border_1()
            .border_color(border)
            .rounded_sm()
            .shadow_md()
            .font_family(ui_font)
            .text_size(px(12.))
            .child(div().px_3().py_0p5().text_color(muted).child(format!("Truth table of {lines}")))
            .child(
                item("truth-strict", "  strict".into(), true)
                    .on_click(cx.listener(|ws, _, _, cx| ws.open_truth_window(Identity::Strict, cx))),
            )
            .child(
                item("truth-expr", "  by expression".into(), true)
                    .on_click(cx.listener(|ws, _, _, cx| ws.open_truth_window(Identity::Expr, cx))),
            )
            .child(
                item("truth-var", "  by variable".into(), true)
                    .on_click(cx.listener(|ws, _, _, cx| ws.open_truth_window(Identity::Var, cx))),
            )
            .child(div().my_1().border_t_1().border_color(border))
            .child(
                item(
                    "breakpoint",
                    if has_bp { format!("Clear breakpoint at L{line}") } else { format!("Breakpoint at L{line}") },
                    true,
                )
                .on_click(cx.listener(move |ws, _, _, cx| {
                    ws.context_menu = None;
                    ws.toggle_breakpoint(line, cx);
                })),
            );
        Some(
            deferred(
                anchored()
                    .position(at)
                    .snap_to_window_with_margin(px(4.))
                    .child(menu),
            )
            .with_priority(3),
        )
    }

    // ---------------------------------------------------------- debugger

    fn refresh_files(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.call(Call::Files) else { return };
        cx.spawn(async move |this, cx| {
            let files: Result<Vec<FileInfo>, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                if let Ok(f) = files {
                    ws.session.files = f;
                    ws.retry_pending_truths(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Keep a fetched source.
    fn store_source(&mut self, s: SourceResult) {
        self.session.sources.insert(
            s.file,
            Arc::new(SourceText {
                lines: s.lines.into_iter().map(SharedString::from).collect(),
                cop_lines: s.cop_lines.into_iter().collect(),
            }),
        );
    }

    // ------------------------------------------------------------ sessions

    /// Set up what a session file saved: breakpoints by spec (the worker
    /// places them now or when their file is compiled) and truth-table
    /// windows (opened when their file and range are found).
    fn restore_session(&mut self, doc: SessionDoc, cx: &mut Context<Self>) {
        for spec in doc.breakpoints {
            self.restore_breakpoint(spec, cx);
        }
        self.pending_truths = doc.truth_tables;
        self.retry_pending_truths(cx);
        if let Some(stop) = doc.stop {
            self.saved_stop = Some(stop.clone());
            self.restore_stop(stop, cx);
        }
        if let Some(path) = self.session_path.clone() {
            self.settings.touch_recent(&path);
            self.save_settings();
            self.session.status = format!("session restored from {}", path.display());
            if self.saved_stop.is_some() {
                self.session.status += "; a run stops where it was saved";
            }
        }
    }

    /// The saved stop becomes a one-shot breakpoint, kept apart from the
    /// user's.
    fn restore_stop(&mut self, stop: BreakpointSpec, cx: &mut Context<Self>) {
        let spec = BreakpointSpec { once: true, ..stop };
        let Some(rx) = self.call(Call::SetBreakpointSpec(spec)) else { return };
        cx.spawn(async move |this, cx| {
            let r: Result<BreakpointSpecResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match r {
                    Ok(b) => ws.resume_bp = Some(b.id),
                    Err(e) => ws.session.status = format!("restoring the saved stop failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn restore_breakpoint(&mut self, spec: BreakpointSpec, cx: &mut Context<Self>) {
        let Some(rx) = self.call(Call::SetBreakpointSpec(spec.clone())) else { return };
        cx.spawn(async move |this, cx| {
            let r: Result<BreakpointSpecResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match r {
                    Ok(b) => {
                        let (file, line, pending) = match &b.resolved {
                            Some(l) => (l.file.clone(), l.line, false),
                            None => (spec.key.display(), spec.anchor.line, true),
                        };
                        ws.session.breakpoints.push(Breakpoint { id: b.id, file, line, spec: Some(spec), pending });
                    }
                    Err(e) => ws.session.status = format!("restoring a breakpoint failed: {e}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open the saved truth tables whose file is loaded now: their source
    /// is fetched if needed and the saved range found in it; the rest
    /// wait for the next change of the file list.
    fn retry_pending_truths(&mut self, cx: &mut Context<Self>) {
        if self.truth_restoring {
            self.truth_retry_wanted = true;
            return;
        }
        if self.pending_truths.is_empty() {
            return;
        }
        let todo = std::mem::take(&mut self.pending_truths);
        self.truth_restoring = true;
        cx.spawn(async move |this, cx| {
            let mut later = Vec::new();
            for saved in todo {
                let candidates: Vec<String> = this
                    .update(cx, |ws, _| {
                        let s = &ws.session;
                        let mut stack_files: Vec<String> = s.stack.iter().map(|f| f.file.clone()).collect();
                        stack_files.extend(s.stopped.as_ref().map(|st| st.file.clone()));
                        session_file::candidate_files(&saved.key, &s.files, &s.subs, &stack_files, &s.cwd)
                    })
                    .unwrap_or_default();
                let exact = matches!(saved.key, logicnav_protocol::FileKey::Eval { .. });
                let mut found = None;
                for file in candidates {
                    let rx = this
                        .update(cx, |ws, _| {
                            (!ws.session.sources.contains_key(&file))
                                .then(|| ws.call(Call::Source(SourceParams { file: file.clone() })))
                                .flatten()
                        })
                        .ok()
                        .flatten();
                    if let Some(rx) = rx {
                        let src: Result<SourceResult, String> = worker_client::typed(rx).await;
                        if let Ok(src) = src {
                            this.update(cx, |ws, _| ws.store_source(src)).ok();
                        }
                    }
                    let range = this
                        .update(cx, |ws, _| {
                            ws.session
                                .sources
                                .get(&file)
                                .and_then(|src| session_file::relocate_range(&src.lines, &saved.anchor, exact))
                        })
                        .ok()
                        .flatten();
                    if let Some(range) = range {
                        found = Some((file, range));
                        break;
                    }
                }
                match found {
                    Some((file, range)) => {
                        this.update(cx, |ws, cx| ws.open_saved_truth(&saved, file, range, cx)).ok();
                    }
                    None => later.push(saved),
                }
            }
            this.update(cx, |ws, cx| {
                ws.pending_truths.extend(later);
                ws.truth_restoring = false;
                if std::mem::take(&mut ws.truth_retry_wanted) {
                    ws.retry_pending_truths(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_saved_truth(&mut self, saved: &SavedTruth, file: String, range: (u32, u32), cx: &mut Context<Self>) {
        let restore = TruthRestore {
            cell_texts: saved.cell_texts,
            cell_style: saved.cell_style,
            cols: saved.cols.iter().map(|c| (c.cond.clone(), c.state)).collect(),
            order: saved.order.clone(),
        };
        self.open_truth_at(file, range, saved.identity, restore, saved.window.map(WindowRect::bounds), cx);
    }

    /// Where this session is saved: the file it came from, else next to
    /// the program.
    pub(crate) fn session_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.session_path {
            return Some(p.clone());
        }
        let main = self.session.main_file.as_deref().filter(|m| *m != "-e" && *m != "-")?;
        Some(self.session.cwd.join(session_file::path_for_script(main)))
    }

    /// ctrl-s: write the session file, after fetching the sources of
    /// breakpoint files the GUI has not shown (their anchors need them).
    fn save_session(&mut self, _: &SaveSession, _: &mut Window, cx: &mut Context<Self>) {
        if self.session.run_state == RunState::Idle || self.session.main_file.is_none() {
            self.session.status = "nothing to save yet".into();
            cx.notify();
            return;
        }
        let missing: Vec<String> = self
            .session
            .breakpoints
            .iter()
            .filter(|b| !b.pending && !self.session.sources.contains_key(&b.file))
            .map(|b| b.file.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            self.write_session(cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            for file in missing {
                let rx = this.update(cx, |ws, _| ws.call(Call::Source(SourceParams { file }))).ok().flatten();
                let Some(rx) = rx else { continue };
                let src: Result<SourceResult, String> = worker_client::typed(rx).await;
                if let Ok(src) = src {
                    this.update(cx, |ws, _| ws.store_source(src)).ok();
                }
            }
            this.update(cx, |ws, cx| ws.write_session(cx)).ok();
        })
        .detach();
    }

    /// The open truth-table windows' state.
    fn truth_snapshots(&mut self, cx: &mut Context<Self>) -> Vec<TruthSnapshot> {
        self.truth_windows.retain(|h| h.is_active(cx).is_some());
        let mut out = Vec::new();
        for h in &self.truth_windows {
            match h.update(cx, |tw, window, _| tw.snapshot(window)) {
                Ok(s) => out.push(s),
                Err(e) => log::warn!("a truth-table window could not be read: {e}"),
            }
        }
        out
    }

    fn write_session(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.session_path() else {
            self.session.status = "no script file to save the session next to".into();
            cx.notify();
            return;
        };
        let snaps = self.truth_snapshots(cx);
        let doc = session_file::capture(&self.session, &snaps, &self.pending_truths, self.saved_stop.as_ref());
        match session_file::save(&path, &doc) {
            Ok(()) => {
                self.session.status = format!("session saved: {}", path.display());
                self.session_path = Some(path.clone());
                self.settings.touch_recent(&path);
                self.save_settings();
            }
            Err(e) => self.session.status = format!("saving the session failed: {e}"),
        }
        cx.notify();
    }

    // ------------------------------------------------------------ settings

    /// A setting shown in this window changed: write them all.
    fn settings_changed(&mut self) {
        self.settings.tab_width = self.tab_width;
        self.settings.show_optree = self.show_optree;
        self.settings.show_console = self.show_console;
        self.settings.console_h = f32::from(self.console_h);
        self.settings.show_libs = self.session.show_libs;
        self.save_settings();
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save_to(self.settings_path.as_deref()) {
            log::warn!("settings not saved: {e}");
            self.session.status = format!("settings not saved: {e}");
        }
    }

    /// The truth-table cell chips set the defaults for new windows.
    pub(crate) fn set_truth_defaults(&mut self, cell_texts: Option<bool>, cell_style: CellStyle) {
        if (self.settings.cell_texts, self.settings.cell_style) != (cell_texts, cell_style) {
            self.settings.cell_texts = cell_texts;
            self.settings.cell_style = cell_style;
            self.save_settings();
        }
    }

    /// The main window's place, remembered when it closes.
    pub fn remember_window(&mut self, bounds: Bounds<Pixels>) {
        self.settings.window = Some(WindowRect::from_bounds(bounds));
        self.save_settings();
    }

    /// ctrl-q in this window: remember its place, then quit (from outside
    /// the window's update: X11 cannot quit from inside it).
    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_window(window.bounds());
        cx.spawn(async move |_, cx| {
            cx.update(|cx| cx.quit()).ok();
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
                                ws.session.breakpoints.push(Breakpoint::placed(b.id, file, b.line));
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
        self.session.status = match s.reason {
            logicnav_protocol::StopReason::Resume => {
                self.resume_bp = None;
                format!("stopped at {}:{}, where the session was saved", short_path(&s.file), s.line)
            }
            reason => format!("stopped at {}:{} ({reason:?})", short_path(&s.file), s.line),
        };
        self.session.last_stop = Some((s.file.clone(), s.line));
        self.session.stopped = Some(s.clone());
        self.stack_cursor = 0;
        let target = s.sub_ref.clone().unwrap_or(SubRef::Main);
        if self.session.current_sub.as_ref() != Some(&target) || self.session.ir.is_none() {
            self.select_sub(target, cx);
        }
        self.open_file(s.file.clone(), Some(s.line), cx);
        self.highlight_stop();
        // files compiled since (evals, requires) may be new to the list
        self.refresh_files(cx);
        if let Some(rx) = self.call(Call::Stack) {
            cx.spawn(async move |this, cx| {
                let r: Result<Vec<StackFrame>, String> = worker_client::typed(rx).await;
                this.update(cx, |ws, cx| {
                    if let Ok(frames) = r {
                        ws.session.stack = frames;
                        // the frames' anonymous subs are known to the
                        // worker now: tables in them can open
                        ws.retry_pending_truths(cx);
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
        &mut self,
        inner: impl IntoElement,
        handle: ScrollHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        scrollbar::with_scrollbar(self, inner, handle, window, cx)
    }

    fn on_root_mouse_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        scrollbar::drag_move(self, e, cx);
        if let Some((y0, h0)) = self.console_sash {
            if e.pressed_button != Some(MouseButton::Left) {
                self.console_sash = None;
                return;
            }
            let max = window.viewport_size().height * 0.5;
            let mut h = h0 + (y0 - e.position.y);
            if h < px(60.) {
                h = px(60.);
            }
            if h > max {
                h = max;
            }
            if h != self.console_h {
                self.console_h = h;
                cx.notify();
            }
        }
    }

    fn on_root_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        scrollbar::drag_up(self, cx);
        if self.console_sash.take().is_some() {
            self.settings_changed();
        }
    }

    // ------------------------------------------------------------ console

    /// Append a console line, releasing the values of the lines it pushed
    /// out, and keep the end in view.
    fn console_push(&mut self, stream: Stream, text: String) {
        let dropped = self.session.push_console(stream, text);
        self.release_values(dropped);
        self.console_follow();
    }

    fn release_values(&mut self, handles: Vec<u64>) {
        if !handles.is_empty() {
            // fire and forget: the answer is null
            drop(self.call(Call::ReleaseValues(ReleaseValuesParams { handles })));
        }
    }

    /// Scroll the console to its last row (at the next layout).
    fn console_follow(&mut self) {
        let n = util::console_rows(&self.session.console).len();
        if n > 0 {
            self.console_scroll.scroll_to_item(n - 1, ScrollStrategy::Bottom);
        }
    }

    /// Scroll console row `ix` into view.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn console_reveal_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.console_scroll.scroll_to_item(ix, ScrollStrategy::Center);
        cx.notify();
    }

    /// A click on console row `ix`: expand / collapse a value, or fetch
    /// the next page of one.
    pub(crate) fn click_console_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.console_rows.get(ix).cloned() else { return };
        match row.kind {
            RowKind::Text => {}
            RowKind::Value { path, click: Some(RowClick::Expand), .. } => {
                let Some(node) = self.session.node_mut(row.entry, &path) else { return };
                let Some(handle) = node.handle() else { return };
                let fetch = if let NodeState::Expanded { shown, .. } = &mut node.state {
                    // folded earlier: its elements are still here
                    *shown = true;
                    false
                } else {
                    node.state = NodeState::Loading;
                    true
                };
                self.session.console_gen += 1;
                if fetch {
                    self.expand_node(row.entry, path, handle, 0, cx);
                } else {
                    cx.notify();
                }
            }
            RowKind::Value { path, click: Some(RowClick::Collapse), .. } => {
                if let Some(node) = self.session.node_mut(row.entry, &path) {
                    if let NodeState::Expanded { shown, .. } = &mut node.state {
                        *shown = false;
                    }
                }
                self.session.console_gen += 1;
                cx.notify();
            }
            RowKind::Value { click: None, .. } => {}
            RowKind::More { path, handle, offset, .. } => {
                if let Some(node) = self.session.node_mut(row.entry, &path) {
                    if let NodeState::Expanded { loading_more, .. } = &mut node.state {
                        if *loading_more {
                            return;
                        }
                        *loading_more = true;
                    }
                }
                self.session.console_gen += 1;
                self.expand_node(row.entry, path, handle, offset, cx);
            }
        }
    }

    /// Fetch a page of the elements of the value at `path` of console
    /// entry `id`.
    fn expand_node(&mut self, id: u64, path: Vec<usize>, handle: u64, offset: usize, cx: &mut Context<Self>) {
        const PAGE: usize = 100;
        if matches!(self.session.run_state, RunState::Running) {
            self.session.status = "the program is running; the value is listed at the next stop".into();
        }
        cx.notify();
        let Some(rx) = self.call(Call::ExpandValue(ExpandValueParams { handle, offset, limit: PAGE })) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let r: Result<ExpandResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                let new_handles: Vec<u64> = match &r {
                    Ok(r) => r.entries.iter().filter_map(|e| match e.value {
                        logicnav_protocol::PerlValue::Ref { handle, .. } => Some(handle),
                        _ => None,
                    }).collect(),
                    Err(_) => Vec::new(),
                };
                if let Some(node) = ws.session.node_mut(id, &path) {
                    match r {
                        Ok(r) => {
                            let page: Vec<(String, ValueNode)> =
                                r.entries.into_iter().map(|e| (e.key, ValueNode::new(e.value))).collect();
                            match &mut node.state {
                                NodeState::Expanded { entries, total, loading_more, .. } if offset > 0 => {
                                    entries.extend(page);
                                    *total = r.total;
                                    *loading_more = false;
                                }
                                state => {
                                    *state = NodeState::Expanded {
                                        entries: page,
                                        total: r.total,
                                        loading_more: false,
                                        shown: true,
                                    };
                                }
                            }
                        }
                        Err(e) => match &mut node.state {
                            NodeState::Expanded { loading_more, .. } => *loading_more = false,
                            state => *state = NodeState::Failed(e),
                        },
                    }
                    if let Some(entry) = ws.session.console_entry_mut(id) {
                        entry.handles.extend(new_handles);
                    }
                } else {
                    // the entry is gone: nothing holds these any more
                    ws.release_values(new_handles);
                }
                ws.session.console_gen += 1;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cycle_tab_width(&mut self, _: &CycleTabWidth, _: &mut Window, cx: &mut Context<Self>) {
        let i = TAB_WIDTHS.iter().position(|w| *w == self.tab_width).unwrap_or(0);
        self.tab_width = TAB_WIDTHS[(i + 1) % TAB_WIDTHS.len()];
        self.settings_changed();
        cx.notify();
    }

    fn toggle_optree(&mut self, _: &ToggleOpTree, _: &mut Window, cx: &mut Context<Self>) {
        self.show_optree = !self.show_optree;
        self.settings_changed();
        cx.notify();
    }

    fn toggle_console(&mut self, _: &ToggleConsole, _: &mut Window, cx: &mut Context<Self>) {
        self.show_console = !self.show_console;
        self.settings_changed();
        cx.notify();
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
        self.console_push(Stream::Stdout, format!("perl> {code}"));
        let Some(rx) = self.call(Call::EvalString(EvalStringParams { code })) else { return };
        cx.spawn(async move |this, cx| {
            let r: Result<EvalResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                match r {
                    Ok(EvalResult { error: Some(e), .. }) => {
                        ws.console_push(Stream::Stderr, format!("!! {}", e.trim_end()))
                    }
                    Ok(EvalResult { values, .. }) => {
                        let text = format!("=> {}", values.iter().map(|v| v.display()).collect::<Vec<_>>().join(", "));
                        let nodes = values.into_iter().map(ValueNode::new).collect();
                        let dropped = ws.session.push_entry(Stream::Stdout, text, nodes);
                        ws.release_values(dropped);
                        ws.console_follow();
                    }
                    Err(e) => ws.console_push(Stream::Stderr, format!("!! {e}")),
                }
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
        let has_selection = self.session.selection.is_some() && self.session.current_file.is_some();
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
            .child(button("Truth table (ctrl-shift-t)", has_selection, Box::new(OpenTruthTable)))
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
    /// A click on a file row: a folded file unfolds and opens; an unfolded
    /// one folds (the current file stays listed, see `nav_rows`).
    /// A click on a file name: unfold it and show the file, or fold it.
    pub(crate) fn toggle_nav_file(&mut self, path: &str, folded: bool, cx: &mut Context<Self>) {
        if folded {
            self.open_file(path.to_string(), Some(1), cx);
        } else {
            self.nav_expanded.remove(path);
        }
        self.nav_cursor = Some(NavKey::File(path.to_string()));
        cx.notify();
    }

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
            // files start folded: their name only, until shown or
            // unfolded; a filter lists every match regardless
            let folded = needle.is_empty() && !self.nav_expanded.contains(&f.path);
            rows.push(NavRow::File {
                path: f.path.clone(),
                label,
                folded,
            });
            if folded {
                continue;
            }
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

    /// Show frame `i` of the stack: its sub and the line it is at (the
    /// call site, for outer frames).
    pub(crate) fn show_frame(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(f) = self.session.stack.get(i).cloned() else { return };
        self.stack_cursor = i;
        self.stack_scroll.scroll_to_item(i);
        if let Some(r) = f.sub_ref.clone().or_else(|| (f.depth == 0).then_some(SubRef::Main)) {
            if self.session.current_sub.as_ref() != Some(&r) {
                self.select_sub(r, cx);
            }
        }
        self.open_file(f.file.clone(), Some(f.line), cx);
        cx.notify();
    }

    // ------------------------------------------------------- cursor keys

    /// The pane a cursor key acts on: the navigator while its filter has
    /// the focus, none while the `perl>` line has it.
    fn key_pane(&self, window: &Window) -> Option<Pane> {
        if self.eval_focus.is_focused(window) {
            None
        } else if self.nav_filter_focus.is_focused(window) {
            Some(Pane::Nav)
        } else {
            Some(self.pane)
        }
    }

    fn cursor_up(&mut self, _: &CursorUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(-1, false, window, cx);
    }

    fn cursor_down(&mut self, _: &CursorDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(1, false, window, cx);
    }

    fn extend_up(&mut self, _: &ExtendUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(-1, true, window, cx);
    }

    fn extend_down(&mut self, _: &ExtendDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(1, true, window, cx);
    }

    fn cursor_left(&mut self, _: &CursorLeft, window: &mut Window, cx: &mut Context<Self>) {
        match self.key_pane(window) {
            Some(Pane::Nav) => self.nav_fold(false, cx),
            Some(Pane::OpTree) => self.optree_fold(false, cx),
            _ => {}
        }
    }

    fn cursor_right(&mut self, _: &CursorRight, window: &mut Window, cx: &mut Context<Self>) {
        match self.key_pane(window) {
            Some(Pane::Nav) => self.nav_fold(true, cx),
            Some(Pane::OpTree) => self.optree_fold(true, cx),
            _ => {}
        }
    }

    /// Move the active pane's selection by `delta` rows; `extend` grows
    /// the source selection instead of moving it.
    pub(crate) fn move_cursor(&mut self, delta: i64, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.key_pane(window) {
            Some(Pane::Stack) => self.stack_step(delta, cx),
            Some(Pane::Nav) => self.nav_step(delta, cx),
            Some(Pane::Source) => self.source_step(delta, extend, cx),
            Some(Pane::OpTree) => self.optree_step(delta, cx),
            None => {}
        }
    }

    /// Clicking a panel makes it the one the cursor keys act on.
    fn activate_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        self.pane = pane;
        if !self.focus.is_focused(window) {
            window.focus(&self.focus);
        }
        cx.notify();
    }

    fn stack_step(&mut self, delta: i64, cx: &mut Context<Self>) {
        let n = self.session.stack.len();
        if n == 0 {
            return;
        }
        let i = (self.stack_cursor as i64 + delta).clamp(0, n as i64 - 1) as usize;
        self.show_frame(i, cx);
    }

    /// The navigator row shown as selected: where the cursor keys last
    /// landed, else the current sub (or file).
    pub(crate) fn nav_highlight(&self) -> Option<NavKey> {
        if let Some(k) = &self.nav_cursor {
            return Some(k.clone());
        }
        if let Some(r) = &self.session.current_sub {
            return Some(NavKey::Sub(r.clone()));
        }
        self.session.current_file.clone().map(NavKey::File)
    }

    fn nav_index(rows: &[NavRow], key: &NavKey) -> Option<usize> {
        rows.iter().position(|r| match (r, key) {
            (NavRow::File { path, .. }, NavKey::File(p)) => path == p,
            (NavRow::Sub { r, .. }, NavKey::Sub(k)) => r == k,
            _ => false,
        })
    }

    /// Land on navigator row `ix`: a sub becomes current, a file name
    /// just takes the cursor (unfolding is `right`, showing is a click).
    fn nav_goto(&mut self, rows: &[NavRow], ix: usize, cx: &mut Context<Self>) {
        match &rows[ix] {
            NavRow::File { path, .. } => self.nav_cursor = Some(NavKey::File(path.clone())),
            NavRow::Sub { r, .. } => {
                let r = r.clone();
                if self.session.current_sub.as_ref() != Some(&r) {
                    self.select_sub(r, cx);
                } else {
                    self.nav_cursor = None;
                }
            }
        }
        scrollbar::keep_item_visible(&self.nav_scroll, ix);
        cx.notify();
    }

    fn nav_step(&mut self, delta: i64, cx: &mut Context<Self>) {
        let rows = self.nav_rows();
        if rows.is_empty() {
            return;
        }
        let last = rows.len() as i64 - 1;
        let ix = match self.nav_highlight().and_then(|k| Self::nav_index(&rows, &k)) {
            Some(i) => (i as i64 + delta).clamp(0, last),
            None if delta > 0 => 0,
            None => last,
        };
        self.nav_goto(&rows, ix as usize, cx);
    }

    /// `right` unfolds a file (then enters it), `left` folds it; on a sub,
    /// `left` goes up to its file.
    fn nav_fold(&mut self, open: bool, cx: &mut Context<Self>) {
        let rows = self.nav_rows();
        let Some(ix) = self.nav_highlight().and_then(|k| Self::nav_index(&rows, &k)) else { return };
        match &rows[ix] {
            NavRow::File { path, folded, .. } => {
                if open && *folded {
                    self.nav_expanded.insert(path.clone());
                    self.nav_cursor = Some(NavKey::File(path.clone()));
                } else if open {
                    if matches!(rows.get(ix + 1), Some(NavRow::Sub { .. })) {
                        self.nav_goto(&rows, ix + 1, cx);
                    }
                } else if !*folded {
                    self.nav_expanded.remove(path);
                    self.nav_cursor = Some(NavKey::File(path.clone()));
                }
            }
            NavRow::Sub { .. } => {
                if !open {
                    if let Some(p) = rows[..ix].iter().rposition(|r| matches!(r, NavRow::File { .. })) {
                        self.nav_goto(&rows, p, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// Move the selected line (`extend`: its head only) by `delta`.
    fn source_step(&mut self, delta: i64, extend: bool, cx: &mut Context<Self>) {
        let Some(n) = self.session.current_source().map(|s| s.lines.len() as i64) else { return };
        if n == 0 {
            return;
        }
        let (anchor, head) = match self.session.selection {
            Some(s) => s,
            None => {
                // from the stop or the selected op's line; else into the
                // file from the end the key points away from
                let from = self
                    .session
                    .stop_line_here()
                    .or_else(|| self.session.selected_op.and_then(|id| self.session.op_line(id)))
                    .map(|l| l as i64)
                    .unwrap_or(if delta > 0 { 0 } else { n + 1 });
                (from as u32, from as u32)
            }
        };
        let line = (head as i64 + delta).clamp(1, n) as u32;
        if extend {
            self.session.selection = Some((anchor, line));
        } else {
            self.session.selection = Some((line, line));
            if let Some(ir) = &self.session.ir {
                if let Some(id) = util::first_op_on_line(&ir.node_lines, line) {
                    self.session.selected_op = Some(id);
                    self.reveal_selected_op();
                }
            }
        }
        self.drag_anchor = None;
        self.context_menu = None;
        self.sync_sub_to_selection(cx);
        scrollbar::keep_item_visible(&self.source_scroll, line as usize - 1);
        cx.notify();
    }

    fn optree_index(&self) -> Option<usize> {
        let id = self.session.selected_op?;
        self.optree_rows.iter().position(|r| r.id == id)
    }

    fn optree_goto(&mut self, ix: usize, cx: &mut Context<Self>) {
        let id = self.optree_rows[ix].id;
        self.select_op(id, false, cx);
        scrollbar::keep_item_visible(&self.optree_scroll, ix);
    }

    fn optree_step(&mut self, delta: i64, cx: &mut Context<Self>) {
        if self.optree_rows.is_empty() {
            return;
        }
        let last = self.optree_rows.len() as i64 - 1;
        let ix = match self.optree_index() {
            Some(i) => (i as i64 + delta).clamp(0, last),
            None if delta > 0 => 0,
            None => last,
        };
        self.optree_goto(ix as usize, cx);
    }

    /// Tree mode: `right` expands the op (then enters it), `left`
    /// collapses it, or goes up to its parent.
    fn optree_fold(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.optree_mode != OpTreeMode::Tree {
            return;
        }
        let Some(ix) = self.optree_index() else { return };
        let r = self.optree_rows[ix].clone();
        if open {
            if r.has_kids && r.collapsed {
                self.collapsed.remove(&r.id);
                self.rebuild_optree();
            } else if r.has_kids {
                self.optree_goto(ix + 1, cx);
            }
        } else if r.has_kids && !r.collapsed {
            self.collapsed.insert(r.id);
            self.rebuild_optree();
        } else if let Some(p) = self.optree_rows[..ix].iter().rposition(|p| p.depth + 1 == r.depth) {
            self.optree_goto(p, cx);
        }
        cx.notify();
    }

    /// The stack trace, above the navigator while the program is stopped:
    /// the stop itself first, then each caller at its call site.
    fn render_stack(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        if self.session.stopped.is_none() || self.session.stack.is_empty() {
            return None;
        }
        let t = Theme::get(cx);
        let (fg, muted, accent, selection_bg, border) = (t.fg, t.muted_fg, t.accent, t.selection_bg, t.border);
        let current_file = self.session.current_file.clone();
        let current_sub = self.session.current_sub.clone();
        let cursor = self.stack_cursor;
        let active = self.pane == Pane::Stack;
        let rows: Vec<gpui::Stateful<Div>> = self
            .session
            .stack
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let here = i == cursor
                    && current_file.as_deref() == Some(f.file.as_str())
                    && (f.sub_ref.as_ref() == current_sub.as_ref()
                        || (f.sub_ref.is_none() && current_sub == Some(SubRef::Main)));
                let label = if i == 0 {
                    format!("▶ {}  {}:{}", f.name, short_path(&f.file), f.line)
                } else {
                    format!("caller({i}) {}  {}:{}", f.name, short_path(&f.file), f.line)
                };
                div()
                    .id(("stack", i))
                    .debug_selector(move || format!("stack-{i}"))
                    .w_full()
                    .px_2()
                    .pl(px(8.))
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_color(if i == 0 { accent } else { fg })
                    .when(here, |d| d.bg(selection_bg))
                    .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.06)))
                    .cursor_pointer()
                    .child(label)
                    .on_click(cx.listener(move |ws, _, _, cx| ws.show_frame(i, cx)))
            })
            .collect();
        let list = div()
            .id("stack-list")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.stack_scroll)
            .children(rows);
        Some(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .max_h(px(6. * 22. + 22.))
                .border_b_1()
                .border_color(border)
                .text_size(px(12.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|ws, _, window, cx| ws.activate_pane(Pane::Stack, window, cx)),
                )
                .child(panel_title("Stack", if active { accent } else { muted }))
                .child(self.with_scrollbar(list, self.stack_scroll.clone(), window, cx)),
        )
    }

    fn render_navigator(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (panel_bg, fg, muted, accent, selection_bg, border, mono) =
            (t.panel_bg, t.fg, t.muted_fg, t.accent, t.selection_bg, t.border, t.mono_font.clone());
        let rows = Arc::new(self.nav_rows());
        let highlight = self.nav_highlight();
        let active = self.pane == Pane::Nav;
        let count = rows.len();
        let show_libs = self.session.show_libs;
        let lib_files = self.session.files.iter().filter(|f| f.kind.is_library()).count();
        let filter = self.session.nav_filter.clone();
        let filter_focused = self.nav_filter_focus.is_focused(window);
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(panel_title("Files & subs", if active { accent } else { muted }))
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
                        ws.settings_changed();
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
                    ws.pane = Pane::Nav;
                    // not the pane's handler: it would take the focus back
                    cx.stop_propagation();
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
            .children(self.render_stack(window, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|ws, _, window, cx| ws.activate_pane(Pane::Nav, window, cx)),
                    )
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
                                        NavRow::File { path, label, folded, .. } => (
                                            if *folded { format!("▸ {label}") } else { format!("▾ {label}") },
                                            0.,
                                            highlight == Some(NavKey::File(path.clone())),
                                            true,
                                        ),
                                        NavRow::Sub { r, label } => (
                                            label.clone(),
                                            18.,
                                            highlight == Some(NavKey::Sub(r.clone())),
                                            false,
                                        ),
                                    };
                                    let el = div()
                                        .id(ix)
                                        .debug_selector(move || format!("nav-{ix}"))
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
                                            NavRow::File { path, folded, .. } => {
                                                ws.toggle_nav_file(path, *folded, cx);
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
                    )),
            )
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
        // line → pending?
        let bp_lines: std::collections::HashMap<u32, bool> = match &self.session.current_file {
            Some(f) => self
                .session
                .breakpoints
                .iter()
                .filter(|b| &b.file == f)
                .map(|b| (b.line, b.pending))
                .collect(),
            None => Default::default(),
        };
        let title = match &self.session.current_file {
            Some(f) => f.clone(),
            None => "(no file)".into(),
        };
        let sig = self.signature_hint();
        let marks = self.call_marks();
        let (mark_err, mark_warn) = (t.breakpoint_fg, t.accent);
        let tab = self.tab_width;
        let title_color = if self.pane == Pane::Source { t.accent } else { muted };
        let can_save = self.session.run_state != RunState::Idle;
        let title_row = div()
            .flex()
            .items_center()
            .justify_between()
            .child(panel_title(&title, title_color))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id("source-save")
                            .debug_selector(|| "source-save".into())
                            .px_2()
                            .text_size(px(11.))
                            .text_color(if can_save { muted } else { t.button_disabled_fg })
                            .whitespace_nowrap()
                            .when(can_save, |d| {
                                d.cursor_pointer()
                                    .hover(|d| d.text_color(fg))
                                    .on_click(|_, window, cx| window.dispatch_action(Box::new(SaveSession), cx))
                            })
                            .child("save session (ctrl-s)"),
                    )
                    .child(
                        div()
                            .id("source-tab")
                            .debug_selector(|| "source-tab".into())
                            .px_2()
                            .mr_1()
                            .text_size(px(11.))
                            .text_color(muted)
                            .cursor_pointer()
                            .whitespace_nowrap()
                            .hover(|d| d.text_color(fg))
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(CycleTabWidth), cx))
                            .child(format!("tab: {tab}")),
                    ),
            );
        let source_base = self.source_scroll.0.borrow().base_handle.clone();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, _, window, cx| ws.activate_pane(Pane::Source, window, cx)),
            )
            .child(title_row)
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
                            let has_bp = bp_lines.contains_key(&line);
                            let marker = if bp_lines.get(&line) == Some(&true) {
                                "○"
                            } else if has_bp {
                                "●"
                            } else if stop_line == Some(line) {
                                "▶"
                            } else {
                                ""
                            };
                            let text: SharedString = util::expand_tabs(&src.lines[ix], tab).into();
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
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                                            ws.on_source_right_click(line, e, cx)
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
                                    .child(
                                        // a call that does not fit its callee: hover for why
                                        div()
                                            .id(("call-mark", ix))
                                            .w(px(14.))
                                            .h_full()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .when_some(marks.get(&line), |d, (m, lines)| {
                                                let tip: Vec<SharedString> = lines.iter().map(|l| l.clone().into()).collect();
                                                d.debug_selector(|| format!("call-mark-{line}"))
                                                    .text_color(if *m == '!' { mark_err } else { mark_warn })
                                                    .cursor_pointer()
                                                    .child(m.to_string())
                                                    .tooltip(move |_, cx| {
                                                        let lines = tip.clone();
                                                        cx.new(|_| LinesTip { lines, muted_rest: false }).into()
                                                    })
                                            }),
                                    )
                                    .child(div().text_color(fg).child(text))
                                    .when_some(
                                        sig.as_ref().filter(|(l, _, _)| *l == line),
                                        |d, (_, short, lines)| {
                                            let short: SharedString = short.clone().into();
                                            let tip: Vec<SharedString> = lines.iter().map(|l| l.clone().into()).collect();
                                            d.child(
                                                div()
                                                    .id(("sig-hint", ix))
                                                    .debug_selector(|| format!("sig-hint-{line}"))
                                                    .ml_6()
                                                    .text_color(muted)
                                                    .cursor_default()
                                                    .child(short)
                                                    .tooltip(move |_, cx| {
                                                        let lines = tip.clone();
                                                        cx.new(|_| LinesTip { lines, muted_rest: true }).into()
                                                    }),
                                            )
                                        },
                                    ),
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
        let title_color = if self.pane == Pane::OpTree { accent } else { muted };
        div()
            .flex()
            .flex_col()
            .w(px(420.))
            .h_full()
            .bg(panel_bg)
            .border_l_1()
            .border_color(border)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, _, window, cx| ws.activate_pane(Pane::OpTree, window, cx)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(panel_title(&title, title_color))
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
        let (mono, fg, muted, accent, border, bg) = (t.mono_font.clone(), t.fg, t.muted_fg, t.accent, t.border, t.bg);
        let err_color = gpui::hsla(0.02, 0.7, 0.65, 1.);
        if self.console_rows_gen != Some(self.session.console_gen) {
            self.console_rows = Arc::new(util::console_rows(&self.session.console));
            self.console_rows_gen = Some(self.session.console_gen);
        }
        let rows = self.console_rows.clone();
        let count = rows.len();
        let console_base = self.console_scroll.0.borrow().base_handle.clone();
        // the title row is a sash: drag it to resize the panel
        let title = div()
            .id("console-sash")
            .debug_selector(|| "console-sash".into())
            .cursor(gpui::CursorStyle::ResizeRow)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|ws, e: &MouseDownEvent, _, cx| {
                    ws.console_sash = Some((e.position.y, ws.console_h));
                    cx.notify();
                }),
            )
            .child(panel_title("Program output", muted));
        div()
            .flex()
            .flex_col()
            .h(self.console_h)
            .flex_shrink_0()
            .bg(bg)
            .border_t_1()
            .border_color(border)
            .child(title)
            .child(self.with_scrollbar(
                uniform_list(
                    "console",
                    count,
                    cx.processor(move |_ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        for ix in range {
                            let r = &rows[ix];
                            let base = if r.stream == Stream::Stderr { err_color } else { fg };
                            let (clickable, selector, value_color, error) = match &r.kind {
                                RowKind::Text => (false, None, base, None),
                                RowKind::Value { path, is_ref, click, error } => (
                                    click.is_some(),
                                    Some(format!(
                                        "value-{}-{}",
                                        r.entry,
                                        path.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(".")
                                    )),
                                    if *is_ref { accent } else { base },
                                    error.clone(),
                                ),
                                RowKind::More { path, .. } => (
                                    true,
                                    Some(format!(
                                        "more-{}-{}",
                                        r.entry,
                                        path.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(".")
                                    )),
                                    accent,
                                    None,
                                ),
                            };
                            let mut row = div()
                                .id(ix)
                                .h(px(18.))
                                .w_full()
                                .pl(px(8. + 14. * r.depth as f32))
                                .flex()
                                .items_center()
                                .whitespace_nowrap()
                                .when_some(selector, |d, s| d.debug_selector(move || s.clone()))
                                .when(clickable, |d| {
                                    d.cursor_pointer()
                                        .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.06)))
                                        .on_click(cx.listener(move |ws, _, _, cx| ws.click_console_row(ix, cx)))
                                })
                                .child(div().w(px(12.)).flex_shrink_0().text_color(accent).child(r.marker))
                                .when(!r.key.is_empty(), |d| {
                                    d.child(div().text_color(muted).child(r.key.clone()))
                                })
                                .child(div().text_color(value_color).child(r.text.clone()));
                            if let Some(e) = error {
                                row = row.child(div().ml_2().text_color(err_color).child(format!("!! {e}")));
                            }
                            out.push(row);
                        }
                        out
                    }),
                )
                .track_scroll(self.console_scroll.clone())
                .size_full()
                .font_family(mono)
                .text_size(px(12.)),
                console_base,
                window,
                cx,
            ))
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let s = &self.session;
        let left = s.status.clone();
        let pending = s.pending_breakpoints();
        let args = match &s.ir {
            Some(ir) if ir.args.is_some() || !ir.calls.is_empty() => {
                let flagged = ir.calls.iter().filter(|c| sigs::mark(c).is_some()).count();
                format!(
                    "args {}  calls {}{}  ",
                    ir.args.as_ref().map(|a| format!("{} {}", a.style, sigs::arity_text(a))).unwrap_or_else(|| "-".into()),
                    ir.calls.len(),
                    if flagged > 0 { format!(" ({flagged} marked)") } else { String::new() }
                )
            }
            _ => String::new(),
        };
        let right = format!(
            "{args}perl {}  worker pid {}  {}  breakpoints {}{}",
            s.perl_version.as_deref().unwrap_or("?"),
            s.worker.as_ref().map(|w| w.pid).unwrap_or(0),
            s.run_state.label(),
            s.breakpoints.len(),
            if pending > 0 { format!(" ({pending} pending)") } else { String::new() }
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
    File { path: String, label: String, folded: bool },
    Sub { r: SubRef, label: String },
}

/// Base name of a path; an eval's `(eval N)[/long/path/F.pm:L]` keeps its
/// shape with the inner path shortened.
pub(crate) fn short_path(p: &str) -> String {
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
            .on_action(cx.listener(Self::open_truth_table))
            .on_action(cx.listener(Self::toggle_optree))
            .on_action(cx.listener(Self::toggle_console))
            .on_action(cx.listener(Self::cycle_tab_width))
            .on_action(cx.listener(Self::save_session))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::cursor_up))
            .on_action(cx.listener(Self::cursor_down))
            .on_action(cx.listener(Self::extend_up))
            .on_action(cx.listener(Self::extend_down))
            .on_action(cx.listener(Self::cursor_left))
            .on_action(cx.listener(Self::cursor_right))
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
                            .child(self.render_source(window, cx)),
                    )
                    .when(self.show_optree, |d| d.child(self.render_optree(window, cx))),
            )
            .child(self.render_eval_line(window, cx))
            .when(self.show_console, |d| d.child(self.render_console(window, cx)))
            .child(self.render_status(cx))
            .children(self.render_context_menu(cx))
    }
}

impl DragHost for Workspace {
    fn scrollbar_drag(&mut self) -> &mut Option<ScrollbarDrag> {
        &mut self.scrollbar_drag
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
