//! The truth-table panel: a header of column chips (click to cycle
//! shown → T only → F only → hidden), bands for the fixed and hidden
//! conditions, and the rows as a `uniform_list` fed by [`TruthTable`], so
//! only the visible rows are ever computed. Clicking a row colours the
//! source lines it depends on.

use gpui::{
    Context, Div, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, ScrollStrategy,
    Window, div, point, prelude::*, px, uniform_list,
};
use logicnav_protocol::LogicRangeResult;

use crate::session::PathHighlight;
use crate::theme::Theme;
use crate::truth_table::{ColState, RowArea, TruthTable};
use crate::workspace::{Workspace, panel_title};

/// Longest column header; longer condition texts are cut with `…`.
const MAX_COL_CHARS: usize = 24;
/// Beyond this many characters of headers the columns are numbered and
/// the conditions listed in a legend instead.
const MAX_HEADER_CHARS: usize = 72;
const ROW_H: f32 = 17.;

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
            .font_family(mono)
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
        let compact = full_width > MAX_HEADER_CHARS;
        let labels: Vec<String> = if compact {
            (1..=free.len()).map(|j| j.to_string()).collect()
        } else {
            texts.clone()
        };
        let widths: Vec<usize> = labels.iter().map(|t| t.chars().count().max(1)).collect();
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
        let legend_band = compact.then(|| {
            band("columns:")
                .flex_wrap()
                .children(free.iter().enumerate().map(|(j, &c)| {
                    let site_line = spec
                        .cond_sites
                        .get(c)
                        .and_then(|s| s.first())
                        .and_then(|s| s.line);
                    chip(("legend", j), format!("{} {}", j + 1, spec.conds[c]), fg).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |ws, e: &MouseDownEvent, _, cx| {
                            if e.modifiers.control {
                                if let Some(l) = site_line {
                                    ws.reveal_line(l);
                                    cx.notify();
                                }
                            } else {
                                ws.truth_cycle_col(c, cx);
                            }
                        }),
                    )
                }))
        });
        let hidden_band = (!hidden.is_empty()).then(|| {
            band("hidden:").children(hidden.iter().map(|&c| {
                chip(("hidden", c), spec.conds[c].clone(), muted)
                    .on_click(cx.listener(move |ws, _, _, cx| ws.truth_cycle_col(c, cx)))
            }))
        });

        // ---- header: one chip per free column, same text metrics as the rows
        let header = div()
            .flex()
            .h(px(ROW_H))
            .ml(x_offset)
            .whitespace_nowrap()
            .text_color(accent)
            .children(free.iter().zip(&widths).enumerate().map(|(j, (&c, &w))| {
                let text = labels[j].clone();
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
                    .hover(|d| d.bg(chip_bg))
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
                    .child(format!("{} | ", pad(&text, w)))
            }))
            .child(div().child("outcome"));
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
            .children(legend_band)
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
