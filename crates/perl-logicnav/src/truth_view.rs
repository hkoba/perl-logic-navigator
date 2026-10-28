//! The truth-table panel: a header of column chips (click to cycle
//! shown → T only → F only → hidden), bands for the fixed and hidden
//! conditions, and the rows as a `uniform_list` fed by [`TruthTable`], so
//! only the visible rows are ever computed. Clicking a row colours the
//! source lines it depends on.

use std::sync::Arc;

use gpui::{
    Context, Div, Hsla, Image, ImageFormat, ListHorizontalSizingBehavior, MouseButton,
    MouseDownEvent, ObjectFit, ScrollStrategy, Window, div, img, point, prelude::*, px,
    uniform_list,
};
use logicnav_protocol::LogicRangeResult;

use crate::session::PathHighlight;
use crate::theme::Theme;
use crate::truth_table::{ColState, RowArea, TruthTable};
use crate::workspace::{Workspace, panel_title};

/// Longest column header; longer condition texts are cut with `…`.
const MAX_COL_CHARS: usize = 24;
/// Beyond this many characters of headers the condition texts are drawn
/// diagonally above narrow columns instead.
const MAX_HEADER_CHARS: usize = 72;
const ROW_H: f32 = 17.;
/// Height of the diagonal header.
const HEADER_H: f32 = 120.;
const FONT_PX: f32 = 12.;

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The colour as an SVG `fill`. gpui 0.2.2 copies a rasterised SVG's
/// pixels into the frame as RGBA where the frame expects BGRA, so red
/// and blue are written swapped to come out right.
fn svg_fill(c: Hsla) -> String {
    let rgba = gpui::Rgba::from(c);
    format!(
        "#{:02x}{:02x}{:02x}",
        (rgba.b * 255.).round() as u8,
        (rgba.g * 255.).round() as u8,
        (rgba.r * 255.).round() as u8
    )
}

/// One SVG with every column label rotated 45° up from its column's left
/// edge (`labels` = (x in px, text)). gpui rasterises SVG images at 1x,
/// so the SVG is drawn at twice the size and shown at half.
fn header_svg(labels: &[(f32, String)], w: f32, h: f32, color: &str, font: &str) -> String {
    const S: f32 = 2.;
    let mut out = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}">"#,
        (w * S).ceil(),
        (h * S).ceil()
    );
    let y = (h - 6.) * S;
    for (x, text) in labels {
        let x = x * S;
        out.push_str(&format!(
            r#"<text x="{x:.1}" y="{y:.1}" font-family="{}" font-size="{}" fill="{color}" transform="rotate(-45 {x:.1} {y:.1})">{}</text>"#,
            xml_escape(font),
            FONT_PX * S,
            xml_escape(text)
        ));
    }
    out.push_str("</svg>");
    out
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

impl Workspace {
    /// A new analysis result: rebuild the table, keeping the column state
    /// for conditions with the same text; drop the row selection.
    pub(crate) fn set_logic(&mut self, r: Result<LogicRangeResult, String>) {
        self.truth = match &r {
            Ok(res) => Some(match self.truth.take() {
                Some(old) => TruthTable::rebuild_keeping(&old, res.range.logic.clone()),
                None => TruthTable::new(res.range.logic.clone()),
            }),
            Err(_) => None,
        };
        self.session.logic = Some(r);
        self.truth_selected = None;
        self.session.path_highlight = None;
        self.truth_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.truth_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(0.)));
    }

    pub(crate) fn clear_logic(&mut self) {
        self.session.logic = None;
        self.truth = None;
        self.truth_selected = None;
        self.session.path_highlight = None;
    }

    pub(crate) fn truth_cycle_col(&mut self, cond: usize, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.cycle_state(cond);
            self.truth_relocate_selection();
            cx.notify();
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn truth_set_col(&mut self, cond: usize, state: ColState, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.set_state(cond, state);
            self.truth_relocate_selection();
            cx.notify();
        }
    }

    pub(crate) fn truth_show_all(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.truth {
            t.show_all();
            self.truth_relocate_selection();
            cx.notify();
        }
    }

    /// After a column change, keep the selection if its assignment is
    /// still a row; otherwise drop it.
    fn truth_relocate_selection(&mut self) {
        let row = match (&self.truth, &self.truth_selected) {
            (Some(t), Some(a)) => t.row_of(a),
            _ => None,
        };
        self.apply_truth_highlight(row);
    }

    /// Select (or, clicked again, deselect) row `r` and colour its lines.
    pub(crate) fn select_truth_row(&mut self, r: u32, cx: &mut Context<Self>) {
        let Some(t) = &self.truth else { return };
        let same = self
            .truth_selected
            .as_ref()
            .is_some_and(|a| t.row_of(a) == Some(r));
        self.apply_truth_highlight(if same { None } else { Some(r) });
        if let Some(h) = &self.session.path_highlight {
            if let Some(&l) = h.outcome_lines.iter().min() {
                self.reveal_line(l);
            }
        }
        cx.notify();
    }

    fn apply_truth_highlight(&mut self, row: Option<u32>) {
        let (Some(t), Some(r)) = (&mut self.truth, row) else {
            self.truth_selected = None;
            self.session.path_highlight = None;
            return;
        };
        let h = t.highlight(r);
        self.truth_selected = Some(h.inputs.clone());
        self.session.path_highlight = Some(PathHighlight {
            cond_lines: h.cond_lines.iter().copied().collect(),
            stmt_lines: h.stmt_lines.iter().copied().collect(),
            outcome_lines: h.outcome_lines.iter().map(|(_, l)| *l).collect(),
        });
    }

    pub(crate) fn render_truth_table(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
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

        let mut title = String::from("Truth table");
        let mut info: Option<String> = None;
        match (&self.session.logic, self.session.selection_range()) {
            (None, None) => info = Some("Select lines in the source to see their logic.".into()),
            (None, Some(_)) => info = Some("…".into()),
            (Some(Err(e)), _) => info = Some(e.clone()),
            (Some(Ok(r)), _) => {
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
        let full_width: usize = texts.iter().map(|t| t.chars().count() + 3).sum();
        let diagonal = full_width > MAX_HEADER_CHARS;
        let widths: Vec<usize> = if diagonal {
            vec![1; free.len()]
        } else {
            texts.iter().map(|t| t.chars().count().max(1)).collect()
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
        let selected_lines: Vec<(String, Option<u32>)> = match selected_row {
            Some(r) => {
                let h = table.highlight(r);
                let mut out = Vec::new();
                for &p in &h.outcome.paths {
                    out.push((table.path_label(p), spec.paths[p].line));
                    for s in &spec.paths[p].stmts {
                        let l = s.line.map(|l| format!("L{l} ")).unwrap_or_default();
                        out.push((format!("    {l}{}", s.text), s.line));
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
            .when(shrunk, |d| {
                d.child(
                    div()
                        .id("truth-show-all")
                        .px_1()
                        .rounded_sm()
                        .bg(chip_bg)
                        .text_color(fg)
                        .cursor_pointer()
                        .hover(|d| d.text_color(accent))
                        .on_click(cx.listener(|ws, _, _, cx| ws.truth_show_all(cx)))
                        .child("show all columns"),
                )
            })
            .child(div().flex_1())
            .child("click a column or chip: all → T only → F only → hidden")
            .overflow_hidden();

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
            div()
                .id(("truth-col", j))
                .debug_selector(move || format!("truth-col-{j}"))
                .flex_shrink_0()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                        if e.modifiers.control || e.button == MouseButton::Right {
                            if let Some(l) = site_line {
                                ws.reveal_line(l);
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
            // column's left edge, drawn as one SVG image under the hit strips
            let mut x = 0f32;
            let mut labels = Vec::new();
            let mut cells = Vec::new();
            for (j, (&c, &w)) in free.iter().zip(&widths).enumerate() {
                let cell_w = advance * (w + 3) as f32;
                labels.push((x + advance * 0.5, texts[j].clone()));
                cells.push(
                    col_click(j, c)
                        .w(px(cell_w))
                        .h_full()
                        .hover(|d| d.bg(gpui::hsla(0., 0., 1., 0.1))),
                );
                x += cell_w;
            }
            let total = x + HEADER_H;
            let svg = header_svg(&labels, total, HEADER_H, &svg_fill(accent), &mono);
            let image = match &self.header_image {
                Some((key, image)) if *key == svg => image.clone(),
                _ => {
                    let image = Arc::new(Image::from_bytes(ImageFormat::Svg, svg.clone().into_bytes()));
                    self.header_image = Some((svg, image.clone()));
                    image
                }
            };
            div()
                .relative()
                .h(px(HEADER_H))
                .w(px(total))
                .ml(x_offset)
                .child(
                    img(image)
                        .absolute()
                        .left_0()
                        .bottom_0()
                        .w(px(total))
                        .h(px(HEADER_H))
                        .object_fit(ObjectFit::Fill),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .bottom_0()
                        .h_full()
                        .flex()
                        .children(cells)
                        .child(
                            div()
                                .h_full()
                                .flex()
                                .items_end()
                                .text_color(accent)
                                .child("outcome"),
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
                .child(div().child("outcome"))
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
                                .map(|(v, w)| pad(if *v { "T" } else { "F" }, *w))
                                .collect();
                            let cell = table.outcome(r).clone();
                            let label = table.cell_label(&cell);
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
                                ws.reveal_line(l);
                                cx.notify();
                            }
                        }))
                        .child(label)
                })),
        };

        // ---- the selected row's outcomes and side effects
        let selected_band = (!selected_lines.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .max_h(px(4. * ROW_H + 22.))
                .px_2()
                .border_t_1()
                .border_color(border)
                .text_size(px(11.))
                .child(div().text_color(muted).child("selected row:"))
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
                                        ws.reveal_line(l);
                                        cx.notify();
                                    })),
                                None => base,
                            }
                        }),
                )
        });

        panel
            .child(title_row)
            .children(fixed_band)
            .children(hidden_band)
            .child(div().px_2().overflow_hidden().child(header))
            .child(
                div()
                    .px_2()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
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
    fn header_svg_escapes_and_scales() {
        let svg = header_svg(
            &[(0., "$a < 1".into()), (28.8, "$h{\"k\"} && $b".into())],
            300.,
            HEADER_H,
            "#f7a27a",
            "Adwaita Mono",
        );
        assert!(svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="240">"#));
        assert!(svg.contains("$a &lt; 1</text>"));
        assert!(svg.contains("$h{&quot;k&quot;} &amp;&amp; $b</text>"));
        assert!(svg.contains(r#"transform="rotate(-45 57.6 228.0)""#), "{svg}");
        assert_eq!(svg.matches("<text").count(), 2);
    }

    #[test]
    fn svg_fill_swaps_red_and_blue() {
        assert_eq!(svg_fill(gpui::rgb(0x7aa2f7).into()), "#f7a27a");
    }
}
