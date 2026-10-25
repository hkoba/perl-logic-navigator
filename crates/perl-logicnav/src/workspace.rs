//! The one window: navigator | source + truth table | OpTree, console and
//! status bar. The workspace owns the session and drives the worker.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    App, Context, FocusHandle, Focusable, MouseButton, MouseDownEvent, MouseMoveEvent,
    ScrollHandle, ScrollStrategy, SharedString, Task, UniformListScrollHandle, Window, actions,
    div, prelude::*, px, uniform_list,
};
use logicnav_protocol::{
    Call, EventKind, FileInfo, HelloParams, IrResult, LoadParams, LoadResult, LogicRangeParams,
    LogicRangeResult, PROTOCOL_VERSION, SourceParams, SourceResult, SubInfo, SubIrParams,
    SubRef, SubsParams,
};

use crate::session::{RunState, Session, SourceText};
use crate::theme::Theme;
use crate::util::{self, OpRow};
use crate::worker_client::{self, Stream, WorkerClient, WorkerMsg};

actions!(logicnav, [ToggleOpTreeMode, Quit, ClearSelection]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpTreeMode {
    Tree,
    Exec,
}

pub struct Workspace {
    pub session: Session,
    focus: FocusHandle,
    source_scroll: UniformListScrollHandle,
    nav_scroll: UniformListScrollHandle,
    optree_scroll: UniformListScrollHandle,
    truth_scroll: ScrollHandle,
    console_scroll: ScrollHandle,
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
        let (tx, rx) = mpsc::unbounded::<WorkerMsg>();
        let mut session = Session::new(perl_args.clone());
        match WorkerClient::spawn(&perl_args, tx) {
            Ok(w) => session.worker = Some(w),
            Err(e) => {
                session.status = format!("cannot start worker: {e}");
                session.run_state = RunState::Gone;
            }
        }
        let mut ws = Workspace {
            session,
            focus: cx.focus_handle(),
            source_scroll: UniformListScrollHandle::new(),
            nav_scroll: UniformListScrollHandle::new(),
            optree_scroll: UniformListScrollHandle::new(),
            truth_scroll: ScrollHandle::new(),
            console_scroll: ScrollHandle::new(),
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
                self.session.status = format!("program exited with {code}");
            }
            WorkerMsg::Event(EventKind::NewSubs { .. }) => self.refresh_subs(cx),
            WorkerMsg::Event(EventKind::Stopped(s)) => {
                self.session.run_state = RunState::Stopped;
                self.session.status = format!("stopped at {}:{}", s.file, s.line);
            }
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
            self.session.logic = None;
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
            self.session.logic = None;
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
                }))
            });
            let Ok(Some(rx)) = rx else { return };
            let r: Result<LogicRangeResult, String> = worker_client::typed(rx).await;
            this.update(cx, |ws, cx| {
                // only if the selection is still the one asked about
                if ws.session.selection_range() == Some((lo, hi)) {
                    ws.session.logic = Some(r);
                    ws.truth_scroll.set_offset(gpui::point(px(0.), px(0.)));
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.session.selection = None;
        self.session.logic = None;
        self.pending_logic = None;
        cx.notify();
    }

    // ------------------------------------------------------------ render

    fn nav_rows(&self) -> Vec<NavRow> {
        let mut rows = Vec::new();
        let mut files: Vec<&FileInfo> = self.session.files.iter().collect();
        files.sort_by_key(|f| (!f.is_main, f.inc_key.is_some(), f.path.clone()));
        for f in files {
            let mut subs: Vec<&SubInfo> = self.session.subs_in(&f.path).filter(|s| !s.xsub).collect();
            subs.sort_by_key(|s| (s.lines.map(|l| l.0).unwrap_or(0), s.name.clone()));
            if !f.is_main && subs.is_empty() {
                continue;
            }
            rows.push(NavRow::File {
                path: f.path.clone(),
                label: f.inc_key.clone().unwrap_or_else(|| short_path(&f.path)),
                is_main: f.is_main,
            });
            if f.is_main {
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

    fn render_navigator(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (panel_bg, fg, muted, accent, selection_bg, border) =
            (t.panel_bg, t.fg, t.muted_fg, t.accent, t.selection_bg, t.border);
        let rows = Arc::new(self.nav_rows());
        let current_sub = self.session.current_sub.clone();
        let current_file = self.session.current_file.clone();
        let count = rows.len();
        div()
            .flex()
            .flex_col()
            .w(px(280.))
            .h_full()
            .bg(panel_bg)
            .border_r_1()
            .border_color(border)
            .child(panel_title("Files & subs", muted))
            .child(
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
                .flex_1()
                .text_size(px(12.)),
            )
    }

    fn render_source(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, gutter_fg, cop_bg, sel_bg, op_bg, border, muted) =
            (t.mono_font.clone(), t.fg, t.gutter_fg, t.cop_line_bg, t.selection_bg, t.current_op_bg, t.border, t.muted_fg);
        let src = self.session.current_source().cloned();
        let count = src.as_ref().map(|s| s.lines.len()).unwrap_or(0);
        let sel = self.session.selection_range();
        let op_line = self.session.selected_op.and_then(|id| self.session.op_line(id));
        let title = match &self.session.current_file {
            Some(f) => f.clone(),
            None => "(no file)".into(),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(panel_title(&title, muted))
            .child(
                uniform_list(
                    "source",
                    count,
                    cx.processor(move |_ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        let Some(src) = &src else { return out };
                        for ix in range {
                            let line = ix as u32 + 1;
                            let in_sel = sel.is_some_and(|(a, b)| a <= line && line <= b);
                            let bg = if in_sel {
                                Some(sel_bg)
                            } else if op_line == Some(line) {
                                Some(op_bg)
                            } else if src.cop_lines.contains(&line) {
                                Some(cop_bg)
                            } else {
                                None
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
                                        div()
                                            .w(px(52.))
                                            .flex_shrink_0()
                                            .pr_2()
                                            .text_color(gutter_fg)
                                            .child(div().w_full().flex().justify_end().child(line.to_string())),
                                    )
                                    .child(div().text_color(fg).child(text)),
                            );
                        }
                        out
                    }),
                )
                .track_scroll(self.source_scroll.clone())
                .flex_1()
                .font_family(mono)
                .text_size(px(13.))
                .border_b_1()
                .border_color(border),
            )
    }

    fn render_optree(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, muted, accent, sel_bg, border, panel_bg) =
            (t.mono_font.clone(), t.fg, t.muted_fg, t.accent, t.selection_bg, t.border, t.panel_bg);
        let rows = self.optree_rows.clone();
        let selected = self.session.selected_op;
        let mode = self.optree_mode;
        let count = rows.len();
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
            .child(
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
                .flex_1()
                .font_family(mono)
                .text_size(px(12.)),
            )
    }

    fn render_truth_table(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (mono, fg, muted, accent, border, panel_bg) =
            (t.mono_font.clone(), t.fg, t.muted_fg, t.accent, t.border, t.panel_bg);
        let mut title = String::from("Truth table");
        let mut lines: Vec<(SharedString, Option<u32>)> = Vec::new();
        match (&self.session.logic, self.session.selection_range()) {
            (None, None) => lines.push(("Select lines in the source to see their logic.".into(), None)),
            (None, Some(_)) => lines.push(("…".into(), None)),
            (Some(Err(e)), _) => lines.push((format!("{e}").into(), None)),
            (Some(Ok(r)), _) => {
                let rl = &r.range;
                title = format!(
                    "Truth table — {} L{}-{}{}{}",
                    r.target_name,
                    rl.lines.0,
                    rl.lines.1,
                    if rl.snapped { " (snapped to whole statements)" } else { "" },
                    if rl.in_block_of.is_some() { " [inside a block]" } else { "" },
                );
                lines = truth_table_lines(&rl.logic);
            }
        }
        div()
            .flex()
            .flex_col()
            .h(px(240.))
            .bg(panel_bg)
            .border_t_1()
            .border_color(border)
            .child(panel_title(&title, muted))
            .child(
                div()
                    .id("truth")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.truth_scroll)
                    .px_2()
                    .font_family(mono)
                    .text_size(px(12.))
                    .text_color(fg)
                    .children(lines.into_iter().enumerate().map(|(i, (text, line))| {
                        let base = div().id(i).h(px(17.)).whitespace_nowrap().child(text);
                        match line {
                            Some(l) => base
                                .cursor_pointer()
                                .hover(|d| d.text_color(accent))
                                .on_click(cx.listener(move |ws, _, _, cx| {
                                    ws.reveal_line(l);
                                    cx.notify();
                                })),
                            None => base,
                        }
                    })),
            )
    }

    fn render_console(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(
                div()
                    .id("console")
                    .flex_1()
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
            )
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let s = &self.session;
        let left = s.status.clone();
        let right = format!(
            "perl {}  worker pid {}  {:?}",
            s.perl_version.as_deref().unwrap_or("?"),
            s.worker.as_ref().map(|w| w.pid).unwrap_or(0),
            s.run_state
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
enum NavRow {
    File { path: String, label: String, is_main: bool },
    Sub { r: SubRef, label: String },
}

fn short_path(p: &str) -> String {
    std::path::Path::new(p)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

fn panel_title(title: &str, color: gpui::Hsla) -> impl IntoElement {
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

/// The table as `examples/truth_table.pl` prints it, one line per entry,
/// with the source line a row refers to (for click-to-reveal).
fn truth_table_lines(l: &inspect_core::passes::logic::LogicSpec) -> Vec<(SharedString, Option<u32>)> {
    let outcome = |i: usize, p: &inspect_core::passes::logic::PathOutcome| {
        let exprs = p.exprs.join(", ");
        let what = if exprs.is_empty() { p.kind.clone() } else { format!("{} {exprs}", p.kind) };
        match p.line {
            Some(l) => format!("#{i} L{l} {what}"),
            None => format!("#{i} {what}"),
        }
    };
    let mut out: Vec<(SharedString, Option<u32>)> = Vec::new();
    if l.conds.is_empty() {
        out.push(("no conditions; outcomes:".into(), None));
        for (i, p) in l.paths.iter().enumerate() {
            out.push((format!("  {}", outcome(i, p)).into(), p.line));
        }
    } else if let Some(table) = &l.table {
        let w: Vec<usize> = l.conds.iter().map(|c| c.chars().count().max(1)).collect();
        let header: Vec<String> = l.conds.iter().zip(&w).map(|(c, w)| format!("{c:<w$}")).collect();
        out.push((format!("{} | outcome", header.join(" | ")).into(), None));
        out.push((format!("{}-+--------", w.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("-+-")).into(), None));
        for row in table {
            let cells: Vec<String> = row
                .inputs
                .iter()
                .zip(&w)
                .map(|(v, w)| format!("{:<w$}", if *v { "T" } else { "F" }))
                .collect();
            let (o, line) = match row.path {
                Some(i) => (outcome(i, &l.paths[i]), l.paths[i].line),
                None => ("-".to_string(), None),
            };
            out.push((format!("{} | {o}", cells.join(" | ")).into(), line));
        }
    } else {
        out.push((format!("{} conditions exceed the truth-table limit; paths:", l.conds.len()).into(), None));
        for (i, p) in l.paths.iter().enumerate() {
            let when: Vec<String> = p
                .when
                .iter()
                .map(|lit| format!("{}{}", if lit.value { "" } else { "!" }, l.conds[lit.cond]))
                .collect();
            let when = if when.is_empty() { "(always)".to_string() } else { when.join(" && ") };
            out.push((format!("  {:<44} when {when}", outcome(i, p)).into(), p.line));
        }
    }
    let with: Vec<usize> = (0..l.paths.len()).filter(|i| !l.paths[*i].stmts.is_empty()).collect();
    if !with.is_empty() {
        out.push(("".into(), None));
        out.push(("paths with side effects:".into(), None));
        for i in with {
            let p = &l.paths[i];
            out.push((format!("  {}", outcome(i, p)).into(), p.line));
            for s in &p.stmts {
                let line = s.line.map(|l| format!("L{l} ")).unwrap_or_default();
                out.push((format!("      {line}{}", s.text).into(), s.line));
            }
        }
    }
    out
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (bg, fg, ui_font) = (t.bg, t.fg, t.ui_font.clone());
        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::toggle_optree_mode))
            .on_action(cx.listener(Self::clear_selection))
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
                    .child(self.render_navigator(cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_source(cx))
                            .child(self.render_truth_table(cx)),
                    )
                    .child(self.render_optree(cx)),
            )
            .child(self.render_console(cx))
            .child(self.render_status(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inspect_core::passes::logic::{CondLit, LogicSpec, PathOutcome, StmtRef, TableRow};

    fn spec() -> LogicSpec {
        LogicSpec {
            conds: vec!["$x".into(), "$y".into()],
            paths: vec![
                PathOutcome {
                    line: Some(3),
                    kind: "return".into(),
                    exprs: vec!["0".into()],
                    when: vec![CondLit { cond: 0, value: false }],
                    stmts: vec![],
                },
                PathOutcome {
                    line: Some(7),
                    kind: "fallthrough".into(),
                    exprs: vec![],
                    when: vec![CondLit { cond: 0, value: true }, CondLit { cond: 1, value: true }],
                    stmts: vec![StmtRef { line: Some(6), text: "note()".into() }],
                },
            ],
            table: Some(vec![
                TableRow { inputs: vec![false, false], path: Some(0) },
                TableRow { inputs: vec![false, true], path: Some(0) },
                TableRow { inputs: vec![true, false], path: None },
                TableRow { inputs: vec![true, true], path: Some(1) },
            ]),
        }
    }

    #[test]
    fn table_lines_follow_truth_table_pl() {
        let lines: Vec<(String, Option<u32>)> = truth_table_lines(&spec())
            .into_iter()
            .map(|(s, l)| (s.to_string(), l))
            .collect();
        assert_eq!(lines[0], ("$x | $y | outcome".to_string(), None));
        assert_eq!(lines[1], ("---+----+--------".to_string(), None));
        assert_eq!(lines[2], ("F  | F  | #0 L3 return 0".to_string(), Some(3)));
        assert_eq!(lines[4], ("T  | F  | -".to_string(), None));
        assert_eq!(lines[5], ("T  | T  | #1 L7 fallthrough".to_string(), Some(7)));
        assert_eq!(lines[7].0, "paths with side effects:");
        assert_eq!(lines[8], ("  #1 L7 fallthrough".to_string(), Some(7)));
        assert_eq!(lines[9], ("      L6 note()".to_string(), Some(6)));
    }

    #[test]
    fn too_many_conds_lists_paths() {
        let mut s = spec();
        s.table = None;
        let lines = truth_table_lines(&s);
        assert!(lines[0].0.contains("exceed"));
        assert!(lines[1].0.contains("when !$x"));
        assert!(lines[2].0.contains("when $x && $y"));
    }
}
