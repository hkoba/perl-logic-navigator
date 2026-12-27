//! A truth-table window: one per analysed line range, opened from the
//! source's context menu (or ctrl-shift-t). A header of column chips
//! (click to cycle shown → T only → F only → hidden), bands for the fixed
//! and hidden conditions, and the rows as a `uniform_list` fed by
//! [`TruthTable`], so only the visible rows are ever computed. Clicking a
//! row colours the source lines it depends on in the main window.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gpui::{
    Bounds, Context, Div, Entity, FocusHandle, Focusable, Hsla, ListHorizontalSizingBehavior,
    MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels, RenderImage, ScrollHandle,
    ScrollStrategy, SharedString, Task, UniformListScrollHandle, Window, anchored, canvas, deferred,
    div, img, point, prelude::*, px, uniform_list,
};
use logicnav_protocol::{Call, Identity, LogicRangeParams, LogicRangeResult};

use crate::scrollbar::{self, DragHost, ScrollbarDrag};
use crate::session::PathHighlight;
use crate::session_file::TruthSnapshot;
use crate::settings::{Settings, WindowRect};
use crate::theme::Theme;
use crate::truth_table::{CellStyle, ColState, RowArea, TruthTable, path_trace};
use crate::worker_client;
use crate::workspace::{ClearSelection, CloseTruthWindow, CycleIdentity, Workspace, panel_title, short_path};

/// A pending answer of the worker.
pub(crate) type LogicRx = futures::channel::oneshot::Receiver<Result<serde_json::Value, String>>;

/// How a new window shows its table: the global defaults, or what a
/// session saved for it (column states by condition text, display order).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TruthRestore {
    pub cell_texts: Option<bool>,
    pub cell_style: CellStyle,
    pub cols: Vec<(String, ColState)>,
    pub order: Vec<String>,
}

impl TruthRestore {
    pub fn defaults(settings: &Settings) -> TruthRestore {
        TruthRestore {
            cell_texts: settings.cell_texts,
            cell_style: settings.cell_style,
            cols: Vec::new(),
            order: Vec::new(),
        }
    }
}

/// The view of one truth-table window.
pub struct TruthWindow {
    pub(crate) ws: Entity<Workspace>,
    pub(crate) file: String,
    /// The analysed source lines (inclusive).
    pub(crate) range: (u32, u32),
    /// How conditions are identified (see `Identity`).
    pub(crate) identity: Identity,
    pub(crate) logic: Option<Result<LogicRangeResult, String>>,
    /// The table built from `logic`, with the user's column state.
    pub(crate) truth: Option<TruthTable>,
    /// The next table is built afresh instead of keeping the column states.
    pub(crate) truth_fresh: bool,
    /// The selected table row as an assignment (survives column changes).
    pub(crate) truth_selected: Option<Vec<Option<bool>>>,
    pub(crate) truth_scroll: UniformListScrollHandle,
    /// The selected-row band under the table.
    pub(crate) truth_sel_scroll: ScrollHandle,
    /// Diagonal column labels (and the hovered one's band), rendered as
    /// images keyed by scale and SVG text.
    pub(crate) header_images: HashMap<String, Arc<RenderImage>>,
    /// Column (index among the free columns) under the mouse in the
    /// diagonal header, and where the mouse is (window coordinates).
    pub(crate) header_hover: Option<usize>,
    pub(crate) header_mouse: Option<gpui::Point<Pixels>>,
    /// Cells show the condition text / `¬` text instead of T / F: forced
    /// on or off, or (`None`) whenever the headers are written out in
    /// full (few, short conditions).
    pub(crate) cell_texts: Option<bool>,
    /// What an outcome cell shows: the route's statements and the
    /// outcome, or the outcome alone.
    pub(crate) cell_style: CellStyle,
    /// Saved column states to apply to the first table that arrives.
    restore: Option<TruthRestore>,
    scrollbar_drag: Option<ScrollbarDrag>,
    focus: FocusHandle,
    pending: Option<Task<()>>,
}

impl DragHost for TruthWindow {
    fn scrollbar_drag(&mut self) -> &mut Option<ScrollbarDrag> {
        &mut self.scrollbar_drag
    }
}

impl Focusable for TruthWindow {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TruthWindow {
    pub fn new(
        ws: Entity<Workspace>,
        file: String,
        range: (u32, u32),
        identity: Identity,
        rx: Option<LogicRx>,
        restore: TruthRestore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TruthWindow {
        let (cell_texts, cell_style) = (restore.cell_texts, restore.cell_style);
        let saved_cols = (!restore.cols.is_empty() || !restore.order.is_empty()).then_some(restore);
        let mut tw = TruthWindow {
            ws,
            file,
            range,
            identity,
            logic: None,
            truth: None,
            truth_fresh: false,
            truth_selected: None,
            truth_scroll: UniformListScrollHandle::new(),
            truth_sel_scroll: ScrollHandle::new(),
            header_images: HashMap::new(),
            header_hover: None,
            header_mouse: None,
            cell_texts,
            cell_style,
            restore: saved_cols,
            scrollbar_drag: None,
            focus: cx.focus_handle(),
            pending: None,
        };
        // the main window drops this window's source colouring with it:
        // on the window manager's close, on ctrl-w (`close`), and, as a
        // backstop, when the view is released
        let owner = cx.entity_id();
        let ws = tw.ws.clone();
        window.on_window_should_close(cx, move |_, cx| {
            ws.update(cx, |ws, cx| ws.drop_path_highlight(owner, cx));
            true
        });
        cx.on_release(move |tw, cx| {
            tw.ws.update(cx, |ws, cx| ws.drop_path_highlight(owner, cx));
        })
        .detach();
        // the first request was made by the workspace: this is built
        // while it is being updated and cannot call back into it
        tw.await_logic(rx, window, cx);
        tw
    }

    /// Whether the cells currently spell the conditions (see `cell_texts`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cells_as_text(&self) -> bool {
        self.cell_texts.unwrap_or_else(|| {
            let Some(t) = &self.truth else { return false };
            let spec = t.spec();
            let w: usize = t.free_cols().iter().map(|&c| col_text(&spec.conds[c]).chars().count() + 3).sum();
            w <= MAX_HEADER_CHARS
        })
    }

    /// The OS window title (ASCII only, see `main`).
    pub(crate) fn window_title(&self) -> String {
        let (lo, hi) = self.range;
        match &self.logic {
            Some(Ok(r)) => format!(
                "Truth table: {} L{}-{} ({})",
                r.target_name,
                r.range.lines.0,
                r.range.lines.1,
                short_path(&self.file)
            ),
            _ => format!("Truth table: {} L{lo}-{hi}", short_path(&self.file)),
        }
    }

    /// What a session file keeps of this window.
    pub(crate) fn snapshot(&self, window: &Window) -> TruthSnapshot {
        let cols = match (&self.truth, &self.restore) {
            (Some(t), _) => t.column_texts(),
            (None, Some(r)) => {
                let mut cols = r.cols.clone();
                for text in &r.order {
                    if !cols.iter().any(|(c, _)| c == text) {
                        cols.push((text.clone(), ColState::Shown));
                    }
                }
                cols
            }
            (None, None) => Vec::new(),
        };
        TruthSnapshot {
            file: self.file.clone(),
            range: self.range,
            identity: self.identity,
            cell_texts: self.cell_texts,
            cell_style: self.cell_style,
            cols,
            window: Some(WindowRect::from_bounds(window.bounds())),
        }
    }

    /// The request for this window's table (and identity).
    pub(crate) fn params(file: &str, range: (u32, u32), identity: Identity) -> LogicRangeParams {
        LogicRangeParams {
            file: file.to_string(),
            start: range.0,
            end: range.1,
            identity,
        }
    }

    /// Ask the worker for the table of this window's range.
    fn request_logic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let params = Self::params(&self.file, self.range, self.identity);
        let rx = self.ws.update(cx, |ws, _| ws.call(Call::LogicRange(params)));
        self.await_logic(rx, window, cx);
    }

    /// Show the answer to a request when it arrives.
    fn await_logic(&mut self, rx: Option<LogicRx>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rx) = rx else {
            self.logic = Some(Err("the worker is gone".into()));
            return;
        };
        self.pending = Some(cx.spawn_in(window, async move |this, cx| {
            let r: Result<LogicRangeResult, String> = worker_client::typed(rx).await;
            this.update_in(cx, |tw, window, cx| {
                tw.set_logic(r, cx);
                window.set_window_title(&tw.window_title());
                cx.notify();
            })
            .ok();
        }));
    }

    fn cycle_identity(&mut self, _: &CycleIdentity, window: &mut Window, cx: &mut Context<Self>) {
        self.set_identity(self.identity.next(), window, cx);
    }

    /// Change how conditions are identified and ask for the table again.
    pub(crate) fn set_identity(&mut self, identity: Identity, window: &mut Window, cx: &mut Context<Self>) {
        if self.identity != identity {
            self.identity = identity;
            self.truth_fresh = true;
            self.request_logic(window, cx);
            cx.notify();
        }
    }

    fn clear_row(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_truth_highlight(None, cx);
        cx.notify();
    }

    fn close(&mut self, _: &CloseTruthWindow, window: &mut Window, cx: &mut Context<Self>) {
        self.push_highlight(None, None, cx);
        window.remove_window();
    }

    /// The cell chips set the defaults for new windows (saved globally).
    fn push_defaults(&mut self, cx: &mut Context<Self>) {
        let (texts, style) = (self.cell_texts, self.cell_style);
        self.ws.update(cx, |ws, _| ws.set_truth_defaults(texts, style));
    }

    /// Show `line` of this window's file in the main window.
    fn reveal(&mut self, line: u32, cx: &mut Context<Self>) {
        let file = self.file.clone();
        self.ws.update(cx, |ws, cx| ws.open_file(file, Some(line), cx));
    }

    /// Colour the source lines of the selected row in the main window.
    fn push_highlight(&mut self, hl: Option<PathHighlight>, reveal: Option<u32>, cx: &mut Context<Self>) {
        let (owner, file) = (cx.entity_id(), self.file.clone());
        self.ws.update(cx, |ws, cx| ws.show_path_highlight(owner, &file, hl, reveal, cx));
    }

    fn with_scrollbar(
        &mut self,
        inner: impl IntoElement,
        handle: ScrollHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        scrollbar::with_scrollbar(self, inner, handle, window, cx)
    }
}

impl Render for TruthWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let (bg, fg, ui_font) = (t.bg, t.fg, t.ui_font.clone());
        div()
            .id("truth-window")
            .key_context("TruthWindow")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::cycle_identity))
            .on_action(cx.listener(Self::clear_row))
            .on_action(cx.listener(Self::close))
            .on_mouse_move(cx.listener(|tw, e: &MouseMoveEvent, _, cx| scrollbar::drag_move(tw, e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|tw, _, _, cx| scrollbar::drag_up(tw, cx)))
            .flex()
            .flex_col()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .font_family(ui_font)
            .text_size(px(13.))
            .child(self.render_panel(window, cx))
    }
}

/// Longest column header; longer condition texts are cut with `…`.
const MAX_COL_CHARS: usize = 24;
/// Beyond this many characters of headers the condition texts are drawn
/// diagonally above narrow columns instead.
const MAX_HEADER_CHARS: usize = 72;
const ROW_H: f32 = 17.;
/// Height of the diagonal header.
const HEADER_H: f32 = 120.;
const FONT_PX: f32 = 12.;
/// Gap between the table's bottom edge and the labels' baseline.
const BASELINE_UP: f32 = 6.;
/// Margin around the hovered label's band, in the overlay image.
const HOVER_PAD: f32 = 12.;
/// The band behind a label reaches this far above and below the baseline.
const BAND_UP: f32 = FONT_PX + 1.;
const BAND_DOWN: f32 = 5.;
/// Distinct header images kept (gpui retains every image it was given,
/// so the cache is cleared and the assets released beyond this).
const MAX_HEADER_IMAGES: usize = 64;

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The colour as an SVG `fill`.
fn svg_fill(c: Hsla) -> String {
    let rgba = gpui::Rgba::from(c);
    format!(
        "#{:02x}{:02x}{:02x}",
        (rgba.r * 255.).round() as u8,
        (rgba.g * 255.).round() as u8,
        (rgba.b * 255.).round() as u8
    )
}

fn svg_options() -> &'static resvg::usvg::Options<'static> {
    static OPTIONS: OnceLock<resvg::usvg::Options<'static>> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        let mut o = resvg::usvg::Options::default();
        o.fontdb_mut().load_system_fonts();
        o
    })
}

/// The SVG rasterised at `scale` device pixels per SVG unit, as straight
/// alpha BGRA (what gpui's image atlas takes). Drawn into a box of the
/// SVG's size in logical pixels, it lands on the screen pixel for pixel;
/// gpui's own SVG images are rasterised at 2x and resampled, which blurs
/// small rotated text.
fn rasterize(svg: &str, scale: f32) -> Option<Arc<RenderImage>> {
    use resvg::tiny_skia::{Pixmap, Transform};
    let tree = resvg::usvg::Tree::from_str(svg, svg_options()).ok()?;
    let size = tree.size();
    let (w, h) = (
        (size.width() * scale).ceil() as u32,
        (size.height() * scale).ceil() as u32,
    );
    let mut pixmap = Pixmap::new(w, h)?;
    resvg::render(&tree, Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let mut data = pixmap.take();
    for p in data.chunks_exact_mut(4) {
        p.swap(0, 2);
        // tiny-skia premultiplies; gpui wants straight alpha
        if p[3] > 0 && p[3] < 255 {
            let a = p[3] as f32 / 255.;
            for c in &mut p[..3] {
                *c = (*c as f32 / a).round().min(255.) as u8;
            }
        }
    }
    let buffer = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, data)?;
    let frames: smallvec::SmallVec<[image::Frame; 1]> =
        smallvec::smallvec![image::Frame::new(buffer)];
    Some(Arc::new(RenderImage::new(frames)))
}

fn svg_text_attrs(font: &str, fill: &str, bold: bool) -> String {
    format!(
        r#"font-family="{}" font-size="{FONT_PX}" font-weight="{}" fill="{fill}""#,
        xml_escape(font),
        if bold { "bold" } else { "normal" }
    )
}

/// One SVG with every column label rotated 45° up from its column's left
/// edge (`labels` = (x in px, text)). The SVG is in logical pixels; gpui
/// rasterises it at 2x itself.
fn header_svg(labels: &[(f32, String)], w: f32, h: f32, color: &str, font: &str) -> String {
    let mut out = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}">"#,
        w.ceil(),
        h.ceil()
    );
    let y = h - BASELINE_UP;
    // bold: at 45° the thin strokes of the regular weight anti-alias
    // into a grey that is hard to read
    let attrs = svg_text_attrs(font, color, true);
    for (x, text) in labels {
        out.push_str(&format!(
            r#"<text x="{x:.1}" y="{y:.1}" {attrs} transform="rotate(-45 {x:.1} {y:.1})">{}</text>"#,
            xml_escape(text)
        ));
    }
    out.push_str("</svg>");
    out
}

/// The hovered column's label again, bold on a band, as an overlay the
/// size of the header; its origin sits `HOVER_PAD` from the left edge.
fn hover_svg(text: &str, advance: f32, h: f32, color: &str, band: &str, font: &str) -> String {
    let (ox, oy) = (HOVER_PAD, h - BASELINE_UP);
    let len = text.chars().count() as f32 * advance;
    let attrs = svg_text_attrs(font, color, true);
    format!(
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}">"#,
            r#"<g transform="rotate(-45 {ox:.1} {oy:.1})">"#,
            r#"<rect x="{rx:.1}" y="{ry:.1}" width="{rw:.1}" height="{rh:.1}" rx="3" fill="{band}"/>"#,
            r#"<text x="{ox:.1}" y="{oy:.1}" {attrs}>{text}</text></g></svg>"#
        ),
        w = (h + 2. * HOVER_PAD).ceil(),
        h = h.ceil(),
        ox = ox,
        oy = oy,
        band = band,
        attrs = attrs,
        rx = ox - 5.,
        ry = oy - BAND_UP,
        rw = len + 10.,
        rh = BAND_UP + BAND_DOWN,
        text = xml_escape(text),
    )
}

/// Which column's label band a point of the diagonal header is in (`x`,
/// `y` from the header's top-left corner; `n` equal columns `cell_w`
/// wide). The bands run up-right at 45°, so sliding the point down-left
/// to the baseline gives its place `u` along it, and the band of column
/// `j` is centred at `j * cell_w + band_center` there.
fn diag_col_at(x: f32, y: f32, n: usize, cell_w: f32, advance: f32) -> Option<usize> {
    let u = x - (HEADER_H - BASELINE_UP - y);
    let j = ((u - band_center(advance)) / cell_w).round();
    (j >= 0. && j < n as f32).then(|| j as usize)
}

/// Along the baseline, the middle of a label's band relative to its
/// column's left edge: the text starts half an advance in, and the band's
/// extent across the text (`BAND_UP` above, `BAND_DOWN` below) projects
/// onto the baseline direction at 45°, scaled by √2.
fn band_center(advance: f32) -> f32 {
    advance * 0.5 + (BAND_DOWN - BAND_UP) * 0.5 * std::f32::consts::SQRT_2
}

/// The box every tooltip is drawn in (monospace, panel colours).
pub(crate) fn tip_box(t: &Theme) -> Div {
    div()
        .bg(t.panel_bg)
        .border_1()
        .border_color(t.border)
        .rounded_sm()
        .px_2()
        .py_1()
        .font_family(t.mono_font.clone())
        .text_size(px(FONT_PX))
        .text_color(t.fg)
}

/// The full condition text (and its line): the tooltip of a column.
fn tip_div(text: SharedString, line: Option<u32>, t: &Theme) -> Div {
    tip_box(t)
        .child(text)
        .when_some(line, |d, l| d.child(div().text_color(t.muted_fg).child(format!("L{l}"))))
}

/// A tooltip of several lines (the first one in the normal colour, the
/// rest muted when `muted_rest`).
pub(crate) struct LinesTip {
    pub lines: Vec<SharedString>,
    pub muted_rest: bool,
}

impl Render for LinesTip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let muted = t.muted_fg;
        let rest = self.muted_rest;
        tip_box(t).children(self.lines.iter().enumerate().map(|(i, l)| {
            div().whitespace_nowrap().when(rest && i > 0, |d| d.text_color(muted)).child(l.clone())
        }))
    }
}

/// gpui tooltip view of a plain header column.
struct CondTip {
    text: SharedString,
    line: Option<u32>,
}

impl Render for CondTip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        tip_div(self.text.clone(), self.line, Theme::get(cx))
    }
}

/// The identity mode as shown on its chip.
fn identity_label(i: Identity) -> &'static str {
    match i {
        Identity::Strict => "strict",
        Identity::Expr => "by expression",
        Identity::Var => "by variable",
    }
}

/// A cell: `T` / `F`, or with `text` the condition and its negation.
/// A cell: `T` / `F`, or the condition's text and, when false, its
/// negation: the opposite comparison when there is one (`$x >= 0`),
/// else `¬text`.
fn cell_text(value: bool, text: Option<(&str, Option<&str>)>) -> String {
    match (text, value) {
        (None, true) => "T".into(),
        (None, false) => "F".into(),
        (Some((t, _)), true) => t.to_string(),
        (Some((_, Some(neg))), false) => neg.to_string(),
        (Some((t, None)), false) => format!("¬{t}"),
    }
}

fn col_text(cond: &str) -> String {
    let n = cond.chars().count();
    if n <= MAX_COL_CHARS {
        cond.to_string()
    } else {
        let mut s: String = cond.chars().take(MAX_COL_CHARS - 1).collect();
        s.push('…');
        s
    }
}

fn pad(s: &str, w: usize) -> String {
    format!("{s:<w$}")
}

impl TruthWindow {
    /// A new analysis result: rebuild the table, keeping the column state
    /// for conditions with the same text; drop the row selection.
    pub(crate) fn set_logic(&mut self, r: Result<LogicRangeResult, String>, cx: &mut Context<Self>) {
        let fresh = std::mem::take(&mut self.truth_fresh);
        self.truth = match &r {
            Ok(res) => Some(match self.truth.take() {
                // after an identity change the columns are different
                // conditions: start from the spec's order and states
                Some(old) if !fresh => TruthTable::rebuild_keeping(&old, res.range.logic.clone()),
                _ => {
                    let mut t = TruthTable::new(res.range.logic.clone());
                    if let Some(saved) = self.restore.take() {
                        t.apply_saved(&saved.cols, &saved.order);
                    }
                    t
                }
            }),
            Err(_) => None,
        };
        self.logic = Some(r);
        self.truth_selected = None;
        self.push_highlight(None, None, cx);
        self.truth_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.truth_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(0.)));
    }


    pub(crate) fn truth_cycle_col(&mut self, cond: usize, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.cycle_state(cond);
            self.truth_relocate_selection(cx);
            cx.notify();
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn truth_set_col(&mut self, cond: usize, state: ColState, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.set_state(cond, state);
            self.truth_relocate_selection(cx);
            cx.notify();
        }
    }

    pub(crate) fn truth_show_all(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.show_all();
            self.truth_relocate_selection(cx);
            cx.notify();
        }
    }

    /// After a column change, keep the selection if its assignment is
    /// still a row; otherwise drop it.
    fn truth_relocate_selection(&mut self, cx: &mut Context<Self>) {
        let row = match (&self.truth, &self.truth_selected) {
            (Some(t), Some(a)) => t.row_of(a),
            _ => None,
        };
        self.apply_truth_highlight(row, cx);
    }

    /// Select (or, clicked again, deselect) row `r` and colour its lines.
    pub(crate) fn select_truth_row(&mut self, r: u32, cx: &mut Context<Self>) {
        let Some(t) = &self.truth else { return };
        let same = self
            .truth_selected
            .as_ref()
            .is_some_and(|a| t.row_of(a) == Some(r));
        self.apply_truth_highlight(if same { None } else { Some(r) }, cx);
        cx.notify();
    }

    fn apply_truth_highlight(&mut self, row: Option<u32>, cx: &mut Context<Self>) {
        let (Some(t), Some(r)) = (&mut self.truth, row) else {
            self.truth_selected = None;
            self.push_highlight(None, None, cx);
            return;
        };
        let h = t.highlight(r);
        self.truth_selected = Some(h.inputs.clone());
        self.truth_sel_scroll.set_offset(point(px(0.), px(0.)));
        let hl = PathHighlight {
            cond_lines: h.cond_lines.iter().copied().collect(),
            stmt_lines: h.stmt_lines.iter().copied().collect(),
            outcome_lines: h.outcome_lines.iter().map(|(_, l)| *l).collect(),
        };
        // the main window scrolls to the row's first outcome
        let reveal = hl.outcome_lines.iter().min().copied();
        self.push_highlight(Some(hl), reveal, cx);
    }

    /// The image of an SVG at the window's scale, cached by its text.
    fn svg_image(&mut self, svg: String, window: &mut Window, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        let scale = window.scale_factor();
        let key = format!("{scale}\n{svg}");
        if let Some(image) = self.header_images.get(&key) {
            return Some(image.clone());
        }
        if self.header_images.len() >= MAX_HEADER_IMAGES {
            for (_, image) in self.header_images.drain() {
                cx.drop_image(image, Some(window));
            }
        }
        let image = rasterize(&svg, scale)?;
        self.header_images.insert(key, image.clone());
        Some(image)
    }

    fn render_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = Theme::get(cx);
        let (mono, fg, muted, accent, border, panel_bg) = (
            t.mono_font.clone(),
            t.fg,
            t.muted_fg,
            t.accent,
            t.border,
            t.panel_bg,
        );
        let (sel_bg, chip_bg, mixed_fg, warn_fg) =
            (t.selection_bg, t.chip_bg, t.mixed_fg, t.breakpoint_fg);

        let mut title = format!("Truth table — {} L{}-{}", short_path(&self.file), self.range.0, self.range.1);
        let mut info: Option<String> = None;
        match &self.logic {
            None => info = Some("…".into()),
            Some(Err(e)) => info = Some(e.clone()),
            Some(Ok(r)) => {
                let rl = &r.range;
                title = format!(
                    "Truth table — {} L{}-{}{}{}",
                    r.target_name,
                    rl.lines.0,
                    rl.lines.1,
                    if rl.snapped {
                        " (snapped to whole statements)"
                    } else {
                        ""
                    },
                    if rl.in_block_of.is_some() {
                        " [inside a block]"
                    } else {
                        ""
                    },
                );
            }
        }
        let panel = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(panel_bg)
            .border_t_1()
            .border_color(border)
            .font_family(mono.clone())
            .text_size(px(12.))
            .text_color(fg);
        let (Some(table), None) = (&mut self.truth, &info) else {
            return panel.child(panel_title(&title, muted)).child(
                div()
                    .px_2()
                    .text_color(muted)
                    .child(info.unwrap_or_default()),
            );
        };

        // ---- derived from the model, before any element borrows self
        let area = table.rows();
        let spec = table.spec().clone();
        let selected_row = self.truth_selected.as_ref().and_then(|a| table.row_of(a));
        let free: Vec<usize> = table.free_cols().to_vec();
        let texts: Vec<String> = free.iter().map(|&c| col_text(&spec.conds[c])).collect();
        let negs: Vec<Option<String>> =
            free.iter().map(|&c| spec.cond_negs.get(c).cloned().flatten().map(|t| col_text(&t))).collect();
        let full_width: usize = texts.iter().map(|t| t.chars().count() + 3).sum();
        // few, short conditions: headers in full and, unless told
        // otherwise, the condition text / ¬text in the cells (which
        // keeps the headers horizontal when forced)
        let fits = full_width <= MAX_HEADER_CHARS;
        let cell_texts = self.cell_texts.unwrap_or(fits);
        let cell_style = self.cell_style;
        let diagonal = !fits && !cell_texts;
        let widths: Vec<usize> = if diagonal {
            vec![1; free.len()]
        } else {
            texts
                .iter()
                .zip(&negs)
                .map(|(t, n)| {
                    let len = t.chars().count().max(1);
                    if !cell_texts {
                        return len;
                    }
                    // room for the negation: the opposite comparison, or `¬`
                    len.max(n.as_ref().map_or(len + 1, |n| n.chars().count()))
                })
                .collect()
        };
        // width of one character of the table's monospace text
        let advance = {
            let ts = window.text_system();
            let font_id = ts.resolve_font(&gpui::font(mono.clone()));
            ts.advance(font_id, px(FONT_PX), 'M')
                .map(|sz| f32::from(sz.width))
                .unwrap_or(FONT_PX * 0.6)
        };
        let fixed: Vec<(usize, bool)> = table.fixed_cols().collect();
        let hidden: Vec<usize> = table.hidden_cols().collect();
        let shrunk = !fixed.is_empty() || !hidden.is_empty();
        let count_label = match area {
            RowArea::Rows(n) => format!("{n} rows"),
            RowArea::TooManyFree { free, max } => format!("{free} free conditions (max {max})"),
            RowArea::NoConds => "no conditions".into(),
        };
        // the analysis hit its caps: the table lacks the dropped outcomes
        let count_label = if spec.truncated {
            format!("{count_label} (truncated: more outcomes than analyzed)")
        } else {
            count_label
        };
        let selected_lines: Vec<(String, Option<u32>)> = match selected_row {
            Some(r) => {
                let h = table.highlight(r);
                let mut out = Vec::new();
                for &p in &h.outcome.paths {
                    out.push((table.path_label(p), spec.paths[p].line));
                    for s in path_trace(&spec, p, &h.inputs) {
                        let l = s.line.map(|l| format!("L{l} ")).unwrap_or_default();
                        let q = if s.sure { "" } else { "? " };
                        let indent = "    ".repeat(s.depth as usize + 1);
                        out.push((format!("{indent}{q}{l}{}", s.text), s.line));
                    }
                }
                if h.outcome.none {
                    out.push(("- (no outcome)".into(), None));
                }
                // the other spellings of the conditions this row depends on
                for &c in &h.conds {
                    for site in spec.cond_sites.get(c).into_iter().flatten().skip(1) {
                        let at = site.line.map(|l| format!(" at L{l}")).unwrap_or_default();
                        let neg = if site.neg { " (negated)" } else { "" };
                        out.push((format!("also: {}{neg}{at}", site.text), site.line));
                    }
                }
                out
            }
            None => Vec::new(),
        };
        let x_offset = self.truth_scroll.0.borrow().base_handle.offset().x;
        // the statements every route starts with sit over the outcome column
        let outcome_head = match table.common_text() {
            t if t.is_empty() => "outcome".to_string(),
            t => format!("outcome, after: {t}"),
        };
        let base = self.truth_scroll.0.borrow().base_handle.clone();

        // ---- title line
        let title_row = div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(22.))
            .px_2()
            .text_size(px(11.))
            .text_color(muted)
            .whitespace_nowrap()
            .child(title)
            .child(div().text_color(fg).child(count_label))
            .overflow_hidden();

        // ---- controls: on their own line, wrapping, so that a narrow
        // panel never hides them
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .gap_y_1()
            .px_2()
            .pb_1()
            .text_size(px(11.))
            .text_color(muted)
            .child(
                div()
                    .id("truth-identity")
                    .debug_selector(|| "truth-identity".into())
                    .px_1()
                    .rounded_sm()
                    .bg(chip_bg)
                    .text_color(fg)
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .hover(|d| d.text_color(accent))
                    .on_click(cx.listener(|ws, _, window, cx| ws.set_identity(ws.identity.next(), window, cx)))
                    .child(format!("conds: {} (ctrl-i)", identity_label(self.identity))),
            )
            .child(
                div()
                    .id("truth-cells")
                    .debug_selector(|| "truth-cells".into())
                    .px_1()
                    .rounded_sm()
                    .bg(chip_bg)
                    .text_color(fg)
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .hover(|d| d.text_color(accent))
                    .on_click(cx.listener(move |tw, _, _, cx| {
                        tw.cell_texts = Some(!cell_texts);
                        tw.push_defaults(cx);
                        cx.notify();
                    }))
                    .child(format!(
                        "cells: {}{}",
                        if cell_texts { "cond / ¬cond" } else { "T / F" },
                        if self.cell_texts.is_none() { " (auto)" } else { "" }
                    )),
            )
            .child(
                div()
                    .id("truth-outcome")
                    .debug_selector(|| "truth-outcome".into())
                    .px_1()
                    .rounded_sm()
                    .bg(chip_bg)
                    .text_color(fg)
                    .cursor_pointer()
                    .whitespace_nowrap()
                    .hover(|d| d.text_color(accent))
                    .on_click(cx.listener(move |tw, _, _, cx| {
                        tw.cell_style = cell_style.next();
                        tw.push_defaults(cx);
                        cx.notify();
                    }))
                    .child(format!("outcome: {}", cell_style.label())),
            )
            .when(shrunk, |d| {
                d.child(
                    div()
                        .id("truth-show-all")
                        .px_1()
                        .rounded_sm()
                        .bg(chip_bg)
                        .text_color(fg)
                        .cursor_pointer()
                        .whitespace_nowrap()
                        .hover(|d| d.text_color(accent))
                        .on_click(cx.listener(|ws, _, _, cx| ws.truth_show_all(cx)))
                        .child("show all columns"),
                )
            })
            .child(div().whitespace_nowrap().child("click a column or chip: all → T only → F only → hidden"));

        // ---- fixed / hidden bands
        let chip = |id: (&'static str, usize), text: String, color: gpui::Hsla| {
            div()
                .id(id)
                .px_1()
                .rounded_sm()
                .bg(chip_bg)
                .text_color(color)
                .cursor_pointer()
                .hover(|d| d.text_color(accent))
                .child(text)
        };
        let band = |label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_h(px(20.))
                .px_2()
                .text_size(px(11.))
                .whitespace_nowrap()
                .child(div().text_color(muted).child(label))
        };
        let fixed_band = (!fixed.is_empty()).then(|| {
            band("fixed:").children(fixed.iter().map(|&(c, v)| {
                chip(
                    ("fixed", c),
                    format!("{} = {}", spec.conds[c], if v { "T" } else { "F" }),
                    fg,
                )
                .on_click(cx.listener(move |ws, _, _, cx| ws.truth_cycle_col(c, cx)))
            }))
        });
        let hidden_band = (!hidden.is_empty()).then(|| {
            band("hidden:").children(hidden.iter().map(|&c| {
                chip(("hidden", c), spec.conds[c].clone(), muted)
                    .on_click(cx.listener(move |ws, _, _, cx| ws.truth_cycle_col(c, cx)))
            }))
        });

        // ---- header: one chip per free column, same text metrics as the rows
        let col_click = |j: usize, c: usize| {
            let site_line = spec
                .cond_sites
                .get(c)
                .and_then(|s| s.first())
                .and_then(|s| s.line);
            let full: SharedString = spec.conds[c].clone().into();
            div()
                .id(("truth-col", j))
                .debug_selector(move || format!("truth-col-{j}"))
                .flex_shrink_0()
                .cursor_pointer()
                .tooltip(move |_, cx| {
                    let text = full.clone();
                    cx.new(|_| CondTip { text, line: site_line }).into()
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                        if e.modifiers.control || e.button == MouseButton::Right {
                            if let Some(l) = site_line {
                                ws.reveal(l, cx);
                                cx.notify();
                            }
                        } else {
                            ws.truth_cycle_col(c, cx);
                        }
                    }),
                )
        };
        let header: Div = if diagonal {
            // narrow columns; the condition texts go up at 45° from each
            // column's left edge, drawn as one SVG image. The labels lean
            // over the columns to their right, so the header is one hit
            // element and the mouse is mapped to a label by its diagonal
            // band (`diag_col_at`); the hovered label is drawn again, bold
            // on a band, and its full text follows the mouse.
            let n = free.len();
            let cell_w = advance * 4.;
            let labels: Vec<(f32, String)> = texts
                .iter()
                .enumerate()
                .map(|(j, t)| (j as f32 * cell_w + advance * 0.5, t.clone()))
                .collect();
            let cols: Rc<Vec<(usize, Option<u32>)>> = Rc::new(
                free.iter()
                    .map(|&c| {
                        let line = spec.cond_sites.get(c).and_then(|s| s.first()).and_then(|s| s.line);
                        (c, line)
                    })
                    .collect(),
            );
            let total = n as f32 * cell_w + HEADER_H;
            let svg = header_svg(&labels, total, HEADER_H, &svg_fill(fg), &mono);
            let image = self.svg_image(svg, window, cx);
            let hover = self.header_hover.and_then(|j| labels.get(j)).and_then(|(lx, text)| {
                let svg = hover_svg(text, advance, HEADER_H, &svg_fill(fg), &svg_fill(chip_bg), &mono);
                Some((lx - HOVER_PAD, self.svg_image(svg, window, cx)?))
            });
            let tip = self.header_hover.zip(self.header_mouse).and_then(|(j, at)| {
                let &(c, line) = cols.get(j)?;
                let tip = tip_div(spec.conds[c].clone().into(), line, Theme::get(cx));
                Some(
                    deferred(
                        anchored()
                            .position(at + point(px(14.), px(18.)))
                            .snap_to_window_with_margin(px(4.))
                            .child(tip),
                    )
                    .with_priority(1),
                )
            });
            // the header's bounds, for mapping mouse positions to columns
            let bounds: Rc<RefCell<Bounds<Pixels>>> = Rc::default();
            let col_at = {
                let bounds = bounds.clone();
                move |at: gpui::Point<Pixels>| {
                    let b = bounds.borrow();
                    let (x, y) = (f32::from(at.x - b.origin.x), f32::from(at.y - b.origin.y));
                    diag_col_at(x, y, n, cell_w, advance)
                }
            };
            div().child(
                div()
                    .id("truth-header")
                    .debug_selector(|| "truth-header".into())
                    .relative()
                    .h(px(HEADER_H))
                    .w(px(total))
                    .ml(x_offset)
                    .cursor_pointer()
                    .child(
                        canvas(
                            {
                                let bounds = bounds.clone();
                                move |b, _, _| *bounds.borrow_mut() = b
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .left_0()
                        .top_0()
                        .size_full(),
                    )
                    .children(image.map(|image| {
                        img(image)
                            .absolute()
                            .left_0()
                            .bottom_0()
                            .w(px(total))
                            .h(px(HEADER_H))
                            .object_fit(ObjectFit::Fill)
                    }))
                    .children(hover.map(|(left, image)| {
                        img(image)
                            .absolute()
                            .left(px(left))
                            .bottom_0()
                            .w(px(HEADER_H + 2. * HOVER_PAD))
                            .h(px(HEADER_H))
                            .object_fit(ObjectFit::Fill)
                    }))
                    .child(
                        div()
                            .absolute()
                            .left(px(n as f32 * cell_w))
                            .bottom_0()
                            .text_color(accent)
                            .whitespace_nowrap()
                            .child(outcome_head.clone()),
                    )
                    .children(tip)
                    .on_mouse_move({
                        let col_at = col_at.clone();
                        cx.listener(move |ws, e: &MouseMoveEvent, _, cx| {
                            let j = col_at(e.position);
                            let at = j.map(|_| e.position);
                            if ws.header_hover != j || ws.header_mouse != at {
                                ws.header_hover = j;
                                ws.header_mouse = at;
                                cx.notify();
                            }
                        })
                    })
                    .on_hover(cx.listener(|ws, hovered: &bool, _, cx| {
                        if !*hovered && (ws.header_hover.is_some() || ws.header_mouse.is_some()) {
                            ws.header_hover = None;
                            ws.header_mouse = None;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                            let Some(&(c, line)) = col_at(e.position).and_then(|j| cols.get(j)) else {
                                return;
                            };
                            if e.modifiers.control || e.button == MouseButton::Right {
                                if let Some(l) = line {
                                    ws.reveal(l, cx);
                                    cx.notify();
                                }
                            } else {
                                ws.truth_cycle_col(c, cx);
                            }
                        }),
                    ),
            )
        } else {
            div()
                .flex()
                .h(px(ROW_H))
                .ml(x_offset)
                .whitespace_nowrap()
                .text_color(accent)
                .children(free.iter().zip(&widths).enumerate().map(|(j, (&c, &w))| {
                    col_click(j, c)
                        .hover(|d| d.bg(chip_bg))
                        .child(format!("{} | ", pad(&texts[j], w)))
                }))
                .child(div().child(outcome_head.clone()))
        };
        let rule: String = {
            let mut s: String = widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .join("-+-");
            s.push_str("-+--------");
            s
        };

        // ---- rows
        let body: Div = match area {
            RowArea::Rows(n) => {
                let widths = widths.clone();
                let texts = texts.clone();
                let list = uniform_list(
                    "truth-rows",
                    n,
                    cx.processor(move |ws, range: std::ops::Range<usize>, _window, cx| {
                        let mut out = Vec::new();
                        let Some(table) = &mut ws.truth else { return out };
                        for ix in range {
                            let r = table.row_at(ix);
                            let cells: Vec<String> = table
                                .inputs(r)
                                .iter()
                                .zip(&widths)
                                .enumerate()
                                .map(|(j, (v, w))| {
                                    let text = cell_texts.then(|| (texts[j].as_str(), negs[j].as_deref()));
                                    pad(&cell_text(*v, text), *w)
                                })
                                .collect();
                            let cell = table.outcome(r).clone();
                            let label = table.cell_label(r, cell_style);
                            let color = if cell.overflow {
                                warn_fg
                            } else if cell.is_mixed() {
                                mixed_fg
                            } else if cell.none {
                                muted
                            } else {
                                fg
                            };
                            let selected = selected_row == Some(r);
                            out.push(
                                div()
                                    .id(ix)
                                    .flex()
                                    .min_w_full()
                                    .h(px(ROW_H))
                                    .whitespace_nowrap()
                                    .cursor_pointer()
                                    .debug_selector(move || format!("truth-row-{ix}"))
                                    .when(selected, |d| d.bg(sel_bg))
                                    .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.08)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |ws, _: &MouseDownEvent, _, cx| ws.select_truth_row(r, cx)),
                                    )
                                    .child(div().child(format!("{} | ", cells.join(" | "))))
                                    .child(div().text_color(color).child(label)),
                            );
                        }
                        out
                    }),
                )
                .track_scroll(self.truth_scroll.clone())
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .size_full();
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(div().h(px(ROW_H)).ml(x_offset).whitespace_nowrap().text_color(muted).child(rule))
                    .child(self.with_scrollbar(list, base, window, cx))
            }
            RowArea::TooManyFree { free, max } => div()
                .flex_1()
                .px_2()
                .text_color(muted)
                .child(format!("{free} free conditions exceed {max}: hide or fix columns to enumerate the rows.")),
            RowArea::NoConds => div()
                .flex_1()
                .px_2()
                .child("no conditions; outcomes:")
                .children((0..spec.paths.len()).map(|i| {
                    let line = spec.paths[i].line;
                    let label = crate::truth_table::path_label(&spec, i);
                    div()
                        .id(("truth-path", i))
                        .pl_2()
                        .cursor_pointer()
                        .hover(|d| d.text_color(accent))
                        .on_click(cx.listener(move |ws, _, _, cx| {
                            if let Some(l) = line {
                                ws.reveal(l, cx);
                                cx.notify();
                            }
                        }))
                        .child(label)
                })),
        };

        // ---- the selected row's outcomes and side effects: up to 45% of
        // the panel, scrolling both ways beyond that
        let selected_band = (!selected_lines.is_empty()).then(|| {
            let lines = div()
                .id("truth-sel-lines")
                .size_full()
                .overflow_scroll()
                .track_scroll(&self.truth_sel_scroll)
                .children(
                    selected_lines
                        .into_iter()
                        .enumerate()
                        .map(|(i, (text, line))| {
                            let base = div()
                                .id(("truth-sel", i))
                                .h(px(ROW_H))
                                .whitespace_nowrap()
                                .child(text);
                            match line {
                                Some(l) => base
                                    .cursor_pointer()
                                    .hover(|d| d.text_color(accent))
                                    .on_click(cx.listener(move |ws, _, _, cx| {
                                        ws.reveal(l, cx);
                                        cx.notify();
                                    })),
                                None => base,
                            }
                        }),
                );
            // shrinks before the rows do, but never below one line; the
            // rows keep at least three (the sash makes room for more)
            div()
                .flex()
                .flex_col()
                .min_h(px(ROW_H + 22.))
                .max_h(gpui::relative(0.45))
                .px_2()
                .border_t_1()
                .border_color(border)
                .text_size(px(11.))
                .child(div().flex_shrink_0().text_color(muted).child("selected row:"))
                .child(self.with_scrollbar(lines, self.truth_sel_scroll.clone(), window, cx))
        });

        panel
            .child(title_row)
            .child(controls)
            .children(fixed_band)
            .children(hidden_band)
            .child(div().px_2().flex_shrink_0().overflow_hidden().child(header))
            .child(
                div()
                    .px_2()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(3. * ROW_H))
                    .overflow_hidden()
                    .child(body),
            )
            .children(selected_band)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_svg_escapes_and_places() {
        let svg = header_svg(
            &[(0., "$a < 1".into()), (28.8, "$h{\"k\"} && $b".into())],
            300.,
            HEADER_H,
            "#f7a27a",
            "Adwaita Mono",
        );
        assert!(svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="120">"#));
        assert!(svg.contains("$a &lt; 1</text>"));
        assert!(svg.contains("$h{&quot;k&quot;} &amp;&amp; $b</text>"));
        assert!(svg.contains(r#"transform="rotate(-45 28.8 114.0)""#), "{svg}");
        assert!(svg.contains(r#"font-weight="bold""#));
        assert_eq!(svg.matches("<text").count(), 2);
    }

    #[test]
    fn hover_svg_bands_the_label() {
        let svg = hover_svg("$a < 1", 7.2, HEADER_H, "#ffffff", "#50503a", "Adwaita Mono");
        assert!(svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" width="144" height="120">"#));
        assert!(svg.contains(r#"<g transform="rotate(-45 12.0 114.0)">"#), "{svg}");
        // 6 chars × 7.2 + 10 of margin
        assert!(svg.contains(r#"<rect x="7.0" y="101.0" width="53.2" height="18.0""#), "{svg}");
        assert!(svg.contains(r#"font-weight="bold""#));
        assert!(svg.ends_with("$a &lt; 1</text></g></svg>"));
    }

    #[test]
    fn diag_col_follows_the_bands() {
        let (adv, w) = (7.2, 28.8);
        let base = HEADER_H - BASELINE_UP;
        // on the baseline at a column's left edge: that column
        assert_eq!(diag_col_at(0., base, 12, w, adv), Some(0));
        assert_eq!(diag_col_at(2. * w, base, 12, w, adv), Some(2));
        // up the first label: still the first column, though the point
        // is over the third column's cells
        assert_eq!(diag_col_at(2. * w, base - 2. * w, 12, w, adv), Some(0));
        // the last column, and beyond it
        assert_eq!(diag_col_at(11. * w, base, 12, w, adv), Some(11));
        assert_eq!(diag_col_at(12. * w + 10., base, 12, w, adv), None);
        assert_eq!(diag_col_at(0., 0., 12, w, adv), None);
    }

    #[test]
    fn cells_spell_the_condition_or_its_negation() {
        assert_eq!(cell_text(true, None), "T");
        assert_eq!(cell_text(false, None), "F");
        assert_eq!(cell_text(true, Some(("$x > 1", Some("$x <= 1")))), "$x > 1");
        assert_eq!(cell_text(false, Some(("$x > 1", Some("$x <= 1")))), "$x <= 1");
        assert_eq!(cell_text(false, Some(("$x", None))), "¬$x");
    }

    #[test]
    fn svg_fill_is_rrggbb() {
        assert_eq!(svg_fill(gpui::rgb(0x7aa2f7).into()), "#7aa2f7");
    }

    #[test]
    fn rasterize_scales_swaps_and_unpremultiplies() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="4"><rect x="0" y="0" width="5" height="4" fill="#ff8000"/><rect x="5" y="0" width="5" height="4" fill="#ff8000" fill-opacity="0.5"/></svg>"##;
        let image = rasterize(svg, 2.).unwrap();
        assert_eq!(image.size(0), gpui::size(gpui::DevicePixels(20), gpui::DevicePixels(8)));
        let bytes = image.as_bytes(0).unwrap();
        assert_eq!(&bytes[..4], &[0, 128, 255, 255], "BGRA");
        // a half-transparent pixel keeps its colour (straight alpha)
        let p = &bytes[(10 + 5) * 4..][..4];
        assert_eq!(p[3], 128);
        assert!(p[2] >= 253 && (126..=130).contains(&p[1]) && p[0] == 0, "{p:?}");
    }
}
