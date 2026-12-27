//! The truth-table model: a [`LogicSpec`] seen as a table whose rows are
//! the assignments of the *free* conditions, computed from their index
//! (nothing of size 2^n is stored), with conditions hidden, fixed to one
//! value or reordered by the user.
//!
//! Hiding a condition merges the rows that differ only in it; the outcome
//! cell of a merged row is the set of outcomes reachable over all values
//! of the hidden conditions ([`OutcomeCell`]). Fixing a condition keeps
//! only the rows with that value. The model knows nothing about gpui and
//! is unit-tested against Inspect's own table and a brute-force oracle.

use std::collections::BTreeSet;

use inspect_core::passes::logic::{CondLit, LogicSpec};
use serde::{Deserialize, Serialize};

/// Above this many free conditions the rows are not enumerated.
pub const MAX_FREE_COLS: usize = 14;
/// Node budget of the outcome-set recursion for one row.
pub const SPLIT_BUDGET: usize = 1 << 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColState {
    /// Enumerated (a column of the table).
    Shown,
    /// Only the rows where the condition is true.
    FixedTrue,
    /// Only the rows where the condition is false.
    FixedFalse,
    /// Merged away: rows differing only in this condition are one row.
    Hidden,
}

impl ColState {
    /// Shown → FixedTrue → FixedFalse → Hidden → Shown.
    pub fn next(self) -> ColState {
        match self {
            ColState::Shown => ColState::FixedTrue,
            ColState::FixedTrue => ColState::FixedFalse,
            ColState::FixedFalse => ColState::Hidden,
            ColState::Hidden => ColState::Shown,
        }
    }

    pub fn fixed(self) -> Option<bool> {
        match self {
            ColState::FixedTrue => Some(true),
            ColState::FixedFalse => Some(false),
            _ => None,
        }
    }
}

/// The outcomes a row can reach.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutcomeCell {
    /// Reachable path indices, ascending.
    pub paths: Vec<usize>,
    /// Some assignment of the hidden conditions matches no path ("-").
    pub none: bool,
    /// The budget ran out; `paths` / `none` are a lower bound.
    pub overflow: bool,
}

impl OutcomeCell {
    pub fn single(path: Option<usize>) -> OutcomeCell {
        OutcomeCell {
            paths: path.into_iter().collect(),
            none: path.is_none(),
            overflow: false,
        }
    }

    /// More than one outcome (or an unknown remainder).
    pub fn is_mixed(&self) -> bool {
        self.paths.len() + usize::from(self.none) > 1 || self.overflow
    }

    /// `Some(Some(path))` for one path, `Some(None)` for "-" only, `None`
    /// when mixed.
    pub fn only(&self) -> Option<Option<usize>> {
        if self.is_mixed() {
            None
        } else {
            Some(self.paths.first().copied())
        }
    }
}

/// What an outcome cell shows for a row with a single outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStyle {
    /// The statements executed on the route, then the outcome
    /// (`log_it("go"); note(); return "both"`).
    #[default]
    Trace,
    /// The outcome only, as `#i Lnn kind exprs`.
    Exit,
}

impl CellStyle {
    pub fn next(self) -> CellStyle {
        match self {
            CellStyle::Trace => CellStyle::Exit,
            CellStyle::Exit => CellStyle::Trace,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CellStyle::Trace => "trace",
            CellStyle::Exit => "exit",
        }
    }
}

/// One statement of a path's trace under an assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceLine {
    /// Nesting under a loop / eval header (see `StmtRef::depth`).
    pub depth: u32,
    pub line: Option<u32>,
    pub text: String,
    /// The statement's guard holds; `false` when it depends on a hidden
    /// condition.
    pub sure: bool,
}

/// The statements of path `p` that run under the partial assignment `a`
/// (`None` = hidden): those whose guard is not contradicted. A guard on
/// an unassigned condition makes the line unsure.
pub fn path_trace(spec: &LogicSpec, p: usize, a: &[Option<bool>]) -> Vec<TraceLine> {
    spec.paths[p]
        .stmts
        .iter()
        .filter_map(|s| {
            let mut sure = true;
            for l in &s.when {
                match a.get(l.cond).copied().flatten() {
                    Some(v) if v != l.value => return None,
                    Some(_) => {}
                    None => sure = false,
                }
            }
            Some(TraceLine {
                depth: s.depth,
                line: s.line,
                text: s.text.clone(),
                sure,
            })
        })
        .collect()
}

/// `kind exprs` of path `p` (`return "both"`, `fallthrough`).
pub fn outcome_text(spec: &LogicSpec, p: usize) -> String {
    let path = &spec.paths[p];
    let exprs = path.exprs.join(", ");
    if exprs.is_empty() {
        path.kind.clone()
    } else {
        format!("{} {exprs}", path.kind)
    }
}

/// How many statements every path starts with (the same unguarded
/// statements, in the same order): the common prefix of the traces,
/// shown once over the outcome column instead of in every cell.
pub fn common_prefix(spec: &LogicSpec) -> usize {
    let Some(first) = spec.paths.first() else { return 0 };
    first
        .stmts
        .iter()
        .take_while(|s| s.when.is_empty())
        .enumerate()
        .take_while(|(i, s)| spec.paths.iter().all(|p| p.stmts.get(*i) == Some(s)))
        .count()
}

/// The common prefix as one line (no outcome).
pub fn common_text(spec: &LogicSpec, n: usize) -> String {
    match spec.paths.first() {
        Some(p) if n > 0 => render_lines(&path_trace(spec, 0, &vec![None; spec.conds.len()])[..n.min(p.stmts.len())], 0),
        _ => String::new(),
    }
}

/// Statements joined by `; `, the body under a header in braces, unsure
/// statements marked `?`. The first `skip` lines are left out (they are
/// shown elsewhere): a body they opened starts the text with `{`.
fn render_lines(lines: &[TraceLine], skip: usize) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for (i, l) in lines.iter().enumerate() {
        let emit = i >= skip;
        while depth > l.depth {
            // a body opened before the first emitted line is not closed
            // in the text either
            if i > skip {
                out.push_str(" }");
            }
            depth -= 1;
        }
        if emit {
            if i == skip {
                out.push_str(&"{ ".repeat(depth as usize));
            } else if out.ends_with('{') {
                out.push(' ');
            } else if !out.is_empty() {
                out.push_str("; ");
            }
            if !l.sure {
                out.push('?');
            }
            out.push_str(&l.text);
        }
        if lines.get(i + 1).is_some_and(|n| n.depth > l.depth) {
            if emit {
                out.push_str(" {");
            }
            depth += 1;
        }
    }
    while depth > 0 {
        out.push_str(" }");
        depth -= 1;
    }
    out
}

/// The trace of path `p` under `a` as one line, without its first `skip`
/// statements (the common prefix): the statements, then the outcome
/// unless it is a plain fall-through.
pub fn trace_text(spec: &LogicSpec, p: usize, a: &[Option<bool>], skip: usize) -> String {
    let mut out = render_lines(&path_trace(spec, p, a), skip);
    let path = &spec.paths[p];
    if path.kind != "fallthrough" || !path.exprs.is_empty() {
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&outcome_text(spec, p));
    }
    out
}

/// Rows to leave out, by outcome. A mixed row stays while one of its
/// outcomes is visible.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutcomeFilter {
    pub hide_paths: BTreeSet<usize>,
    pub hide_none: bool,
}

impl OutcomeFilter {
    pub fn is_empty(&self) -> bool {
        self.hide_paths.is_empty() && !self.hide_none
    }

    fn hides(&self, c: &OutcomeCell) -> bool {
        if c.overflow {
            return false;
        }
        c.paths.iter().all(|p| self.hide_paths.contains(p)) && (!c.none || self.hide_none)
    }
}

/// What the row area can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowArea {
    Rows(usize),
    TooManyFree { free: usize, max: usize },
    NoConds,
}

/// What a selected row refers to in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowHighlight {
    pub row: u32,
    /// Partial assignment over all conditions (`None` = hidden).
    pub inputs: Vec<Option<bool>>,
    /// Conditions the reachable paths depend on.
    pub conds: Vec<usize>,
    pub outcome: OutcomeCell,
    /// Lines of those conditions' sites (ascending, unique).
    pub cond_lines: Vec<u32>,
    /// Lines of the statements on the reachable routes.
    pub stmt_lines: Vec<u32>,
    /// `(path, line)` of each reachable outcome that has a line.
    pub outcome_lines: Vec<(usize, u32)>,
}

pub struct TruthTable {
    spec: LogicSpec,
    /// Per condition (`spec.conds` order).
    state: Vec<ColState>,
    /// Display order: a permutation of the condition indices. Hidden and
    /// fixed columns keep their slot so showing them again restores it.
    order: Vec<usize>,
    /// Shown conditions in display order (derived).
    free: Vec<usize>,
    filter: OutcomeFilter,
    /// Lazily filled outcome per row; `1 << free.len()` long once used.
    memo: Vec<Option<OutcomeCell>>,
    /// Rows passing the filter, built on first use when a filter is set.
    filtered_rows: Option<Vec<u32>>,
    /// Statements every path starts with (see [`common_prefix`]).
    common: usize,
}

impl TruthTable {
    /// Every condition shown, in `spec.conds` order.
    pub fn new(spec: LogicSpec) -> TruthTable {
        let n = spec.conds.len();
        let common = common_prefix(&spec);
        let mut t = TruthTable {
            spec,
            state: vec![ColState::Shown; n],
            order: (0..n).collect(),
            free: Vec::new(),
            filter: OutcomeFilter::default(),
            memo: Vec::new(),
            filtered_rows: None,
            common,
        };
        t.recompute();
        t
    }

    /// The statements every route starts with, as one line (empty when
    /// the routes have no common prefix).
    pub fn common_text(&self) -> String {
        common_text(&self.spec, self.common)
    }

    /// A table for `spec` that keeps the column states and the relative
    /// order of `old` for the conditions with the same text.
    pub fn rebuild_keeping(old: &TruthTable, spec: LogicSpec) -> TruthTable {
        let mut t = TruthTable::new(spec);
        let old_slot = |text: &str| -> Option<usize> {
            let c = old.spec.conds.iter().position(|x| x == text)?;
            old.order.iter().position(|&o| o == c)
        };
        let mut keyed: Vec<(usize, usize)> = (0..t.spec.conds.len())
            .map(|c| (old_slot(&t.spec.conds[c]).unwrap_or(usize::MAX), c))
            .collect();
        keyed.sort();
        t.order = keyed.into_iter().map(|(_, c)| c).collect();
        for (c, text) in t.spec.conds.iter().enumerate() {
            if let Some(oc) = old.spec.conds.iter().position(|x| x == text) {
                t.state[c] = old.state[oc];
            }
        }
        t.filter = old.filter.clone();
        t.recompute();
        t
    }

    fn recompute(&mut self) {
        self.free = self
            .order
            .iter()
            .copied()
            .filter(|&c| self.state[c] == ColState::Shown)
            .collect();
        self.memo = Vec::new();
        self.filtered_rows = None;
    }

    pub fn spec(&self) -> &LogicSpec {
        &self.spec
    }

    /// Columns in display order with their state.
    pub fn columns(&self) -> impl Iterator<Item = (usize, ColState)> + '_ {
        self.order.iter().map(|&c| (c, self.state[c]))
    }

    /// Columns in display order as `(condition text, state)`.
    pub fn column_texts(&self) -> Vec<(String, ColState)> {
        self.columns().map(|(c, s)| (self.spec.conds[c].clone(), s)).collect()
    }

    /// Restore saved column states (by condition text) and a display
    /// order (condition texts, first to last); conditions not named keep
    /// their state and follow in `spec.conds` order.
    pub fn apply_saved(&mut self, cols: &[(String, ColState)], order: &[String]) {
        for (text, state) in cols {
            if let Some(c) = self.spec.conds.iter().position(|x| x == text) {
                self.state[c] = *state;
            }
        }
        if !order.is_empty() {
            let mut keyed: Vec<(usize, usize)> = self
                .order
                .iter()
                .map(|&c| (order.iter().position(|t| *t == self.spec.conds[c]).unwrap_or(usize::MAX), c))
                .collect();
            keyed.sort();
            self.order = keyed.into_iter().map(|(_, c)| c).collect();
        }
        self.recompute();
    }

    #[allow(dead_code)] // column reordering / outcome filter UI to come
    pub fn state(&self, cond: usize) -> ColState {
        self.state[cond]
    }

    pub fn set_state(&mut self, cond: usize, s: ColState) {
        if self.state[cond] != s {
            self.state[cond] = s;
            self.recompute();
        }
    }

    pub fn cycle_state(&mut self, cond: usize) {
        self.set_state(cond, self.state[cond].next());
    }

    /// Move the column at display slot `from` to slot `to`.
    #[allow(dead_code)] // column reordering / outcome filter UI to come
    pub fn move_col(&mut self, from: usize, to: usize) {
        if from < self.order.len() && to < self.order.len() && from != to {
            let c = self.order.remove(from);
            self.order.insert(to, c);
            self.recompute();
        }
    }

    pub fn show_all(&mut self) {
        self.state.iter_mut().for_each(|s| *s = ColState::Shown);
        self.recompute();
    }

    /// Shown conditions in display order (one bit of the row index each).
    pub fn free_cols(&self) -> &[usize] {
        &self.free
    }

    pub fn fixed_cols(&self) -> impl Iterator<Item = (usize, bool)> + '_ {
        self.order
            .iter()
            .filter_map(|&c| self.state[c].fixed().map(|v| (c, v)))
    }

    pub fn hidden_cols(&self) -> impl Iterator<Item = usize> + '_ {
        self.order
            .iter()
            .copied()
            .filter(|&c| self.state[c] == ColState::Hidden)
    }

    fn enumerable(&self) -> bool {
        !self.spec.conds.is_empty() && self.free.len() <= MAX_FREE_COLS
    }

    fn all_rows(&self) -> usize {
        1usize << self.free.len()
    }

    pub fn rows(&mut self) -> RowArea {
        if self.spec.conds.is_empty() {
            return RowArea::NoConds;
        }
        if !self.enumerable() {
            return RowArea::TooManyFree {
                free: self.free.len(),
                max: MAX_FREE_COLS,
            };
        }
        self.ensure_filter();
        RowArea::Rows(match &self.filtered_rows {
            Some(v) => v.len(),
            None => self.all_rows(),
        })
    }

    /// Row index of the `display_ix`-th row after filtering.
    pub fn row_at(&mut self, display_ix: usize) -> u32 {
        self.ensure_filter();
        match &self.filtered_rows {
            Some(v) => v[display_ix],
            None => display_ix as u32,
        }
    }

    fn ensure_filter(&mut self) {
        if self.filtered_rows.is_some() || self.filter.is_empty() || !self.enumerable() {
            return;
        }
        let mut keep = Vec::new();
        let filter = self.filter.clone();
        for r in 0..self.all_rows() as u32 {
            if !filter.hides(self.outcome(r)) {
                keep.push(r);
            }
        }
        self.filtered_rows = Some(keep);
    }

    /// Values of the free columns in display order for row `r` (the first
    /// column is the most significant bit).
    pub fn inputs(&self, r: u32) -> Vec<bool> {
        let k = self.free.len();
        (0..k).map(|j| (r >> (k - 1 - j)) & 1 == 1).collect()
    }

    /// Partial assignment over all conditions for row `r`.
    pub fn assignment(&self, r: u32) -> Vec<Option<bool>> {
        let mut a: Vec<Option<bool>> = self.state.iter().map(|s| s.fixed()).collect();
        for (j, v) in self.inputs(r).into_iter().enumerate() {
            a[self.free[j]] = Some(v);
        }
        a
    }

    /// The row with assignment `a`, if the current columns have one: every
    /// free condition must be assigned and no fixed one contradicted.
    pub fn row_of(&self, a: &[Option<bool>]) -> Option<u32> {
        if a.len() != self.state.len() {
            return None;
        }
        for (c, s) in self.state.iter().enumerate() {
            if let (Some(f), Some(v)) = (s.fixed(), a[c]) {
                if f != v {
                    return None;
                }
            }
        }
        let k = self.free.len();
        let mut r = 0u32;
        for (j, &c) in self.free.iter().enumerate() {
            if a[c]? {
                r |= 1 << (k - 1 - j);
            }
        }
        Some(r)
    }

    /// Outcome set of row `r` (memoised).
    pub fn outcome(&mut self, r: u32) -> &OutcomeCell {
        if self.memo.is_empty() {
            self.memo = vec![None; self.all_rows()];
        }
        if self.memo[r as usize].is_none() {
            let a = self.assignment(r);
            self.memo[r as usize] = Some(outcomes_of(&self.spec, &a, SPLIT_BUDGET));
        }
        self.memo[r as usize].as_ref().unwrap()
    }

    #[allow(dead_code)] // column reordering / outcome filter UI to come
    pub fn filter(&self) -> &OutcomeFilter {
        &self.filter
    }

    #[allow(dead_code)] // column reordering / outcome filter UI to come
    pub fn set_filter(&mut self, f: OutcomeFilter) {
        if self.filter != f {
            self.filter = f;
            self.filtered_rows = None;
        }
    }

    pub fn highlight(&mut self, r: u32) -> RowHighlight {
        let inputs = self.assignment(r);
        let outcome = self.outcome(r).clone();
        let spec = &self.spec;
        let mut conds = BTreeSet::new();
        let mut stmt_lines = BTreeSet::new();
        let mut outcome_lines = Vec::new();
        for &p in &outcome.paths {
            let path = &spec.paths[p];
            conds.extend(path.when.iter().map(|l| l.cond));
            stmt_lines.extend(path_trace(spec, p, &inputs).iter().filter_map(|s| s.line));
            if let Some(l) = path.line {
                outcome_lines.push((p, l));
            }
        }
        let cond_lines: BTreeSet<u32> = conds
            .iter()
            .flat_map(|&c| spec.cond_sites.get(c).into_iter().flatten())
            .filter_map(|s| s.line)
            .collect();
        RowHighlight {
            row: r,
            inputs,
            conds: conds.into_iter().collect(),
            outcome,
            cond_lines: cond_lines.into_iter().collect(),
            stmt_lines: stmt_lines.into_iter().collect(),
            outcome_lines,
        }
    }

    /// `#i L7 return 0`, as `examples/truth_table.pl` prints an outcome.
    pub fn path_label(&self, i: usize) -> String {
        path_label(&self.spec, i)
    }

    /// The text of row `r`'s outcome cell: a single path in the given
    /// style (its trace under the row's assignment, or its label), `-`
    /// for no path, `#1 | #3 | -` when mixed, ` ?` appended on overflow.
    pub fn cell_label(&mut self, r: u32, style: CellStyle) -> String {
        let c = self.outcome(r).clone();
        let mut s = match c.only() {
            Some(Some(p)) => match style {
                CellStyle::Trace => trace_text(&self.spec, p, &self.assignment(r), self.common),
                CellStyle::Exit => self.path_label(p),
            },
            Some(None) => "-".to_string(),
            None => {
                let mut parts: Vec<String> = c.paths.iter().map(|p| format!("#{p}")).collect();
                if c.none {
                    parts.push("-".into());
                }
                parts.join(" | ")
            }
        };
        if c.overflow {
            s.push_str(" ?");
        }
        s
    }
}

pub fn path_label(spec: &LogicSpec, i: usize) -> String {
    let p = &spec.paths[i];
    let what = outcome_text(spec, i);
    match p.line {
        Some(l) => format!("#{i} L{l} {what}"),
        None => format!("#{i} {what}"),
    }
}

/// Exact outcome set of the partial assignment `a` (`None` = free to
/// vary) under first-match semantics: the paths whose literals on the
/// assigned conditions agree are kept, then the remaining literals are
/// split on, always on the first literal of the first remaining path, so
/// a path without remaining literals ends a branch (the later paths are
/// unreachable there). For pairwise exclusive paths this retraces the
/// original decision tree; `budget` bounds the nodes visited.
pub fn outcomes_of(spec: &LogicSpec, a: &[Option<bool>], budget: usize) -> OutcomeCell {
    if a.iter().all(|v| v.is_some()) {
        let p = spec
            .paths
            .iter()
            .position(|p| p.when.iter().all(|l| a[l.cond] == Some(l.value)));
        return OutcomeCell::single(p);
    }
    let mut rest: Vec<(usize, Vec<CondLit>)> = Vec::new();
    'paths: for (i, p) in spec.paths.iter().enumerate() {
        let mut open = Vec::new();
        for l in &p.when {
            match a[l.cond] {
                Some(v) if v != l.value => continue 'paths,
                Some(_) => {}
                None => open.push(*l),
            }
        }
        rest.push((i, open));
    }
    let mut cell = OutcomeCell::default();
    let mut budget = budget;
    collect(&rest, &mut cell, &mut budget);
    cell.paths.sort_unstable();
    cell.paths.dedup();
    cell
}

fn collect(paths: &[(usize, Vec<CondLit>)], acc: &mut OutcomeCell, budget: &mut usize) {
    if *budget == 0 {
        acc.overflow = true;
        return;
    }
    *budget -= 1;
    let Some((first, lits)) = paths.first() else {
        acc.none = true;
        return;
    };
    let Some(&CondLit { cond, value }) = lits.first() else {
        acc.paths.push(*first);
        return;
    };
    for b in [value, !value] {
        let sub: Vec<(usize, Vec<CondLit>)> = paths
            .iter()
            .filter(|(_, ls)| !ls.iter().any(|l| l.cond == cond && l.value != b))
            .map(|(i, ls)| (*i, ls.iter().filter(|l| l.cond != cond).copied().collect()))
            .collect();
        collect(&sub, acc, budget);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inspect_core::ir::SubIr;
    use inspect_core::passes::logic::{PathOutcome, StmtRef, analyze_logic};

    fn path(
        line: Option<u32>,
        kind: &str,
        exprs: &[&str],
        when: &[(usize, bool)],
        stmts: &[(u32, &str)],
    ) -> PathOutcome {
        PathOutcome {
            line,
            kind: kind.into(),
            exprs: exprs.iter().map(|s| s.to_string()).collect(),
            when: when
                .iter()
                .map(|&(cond, value)| CondLit { cond, value })
                .collect(),
            stmts: stmts
                .iter()
                .map(|&(l, t)| StmtRef {
                    line: Some(l),
                    text: t.into(),
                    depth: 0,
                    when: Vec::new(),
                })
                .collect(),
        }
    }

    fn stmt(line: u32, depth: u32, text: &str, when: &[(usize, bool)]) -> StmtRef {
        StmtRef {
            line: Some(line),
            text: text.into(),
            depth,
            when: when.iter().map(|&(cond, value)| CondLit { cond, value }).collect(),
        }
    }

    /// `sub { setup(); for my $it (@items) { next unless $it; tally($it) } return $n }`
    /// as a full trace: one path, with the loop body guarded by `$it`.
    fn loop_spec() -> LogicSpec {
        let mut p = path(Some(9), "return", &["$n"], &[(0, true)], &[]);
        p.stmts = vec![
            stmt(2, 0, "setup()", &[]),
            stmt(4, 0, "for my $it (@items)", &[]),
            stmt(5, 1, "next", &[(1, false)]),
            stmt(6, 1, "tally($it)", &[(1, true)]),
            stmt(8, 0, "eval", &[]),
            stmt(8, 1, "risky()", &[]),
        ];
        LogicSpec {
            conds: vec!["$x".into(), "$it".into()],
            paths: vec![path(Some(3), "return", &["0"], &[(0, false)], &[]), p],
            table: None,
            cond_sites: vec![
                vec![inspect_core::passes::logic::CondSite { node: 3, line: Some(3), neg: false, text: String::new() }],
                vec![inspect_core::passes::logic::CondSite { node: 9, line: Some(5), neg: false, text: String::new() }],
            ],
            cond_negs: vec![],
            truncated: false,
        }
    }

    /// `sub { return 0 unless $x; if ($y) { note(); return 1 } }` as a range:
    /// `$x = T, $y = F` falls off the end with no outcome.
    pub(crate) fn spec() -> LogicSpec {
        LogicSpec {
            conds: vec!["$x".into(), "$y".into()],
            paths: vec![
                path(Some(3), "return", &["0"], &[(0, false)], &[]),
                path(
                    Some(7),
                    "fallthrough",
                    &[],
                    &[(0, true), (1, true)],
                    &[(6, "note()")],
                ),
            ],
            table: None,
            cond_sites: vec![
                vec![inspect_core::passes::logic::CondSite { node: 3, line: Some(3), neg: false, text: String::new() }],
                vec![inspect_core::passes::logic::CondSite { node: 9, line: Some(5), neg: false, text: String::new() }],
            ],
            cond_negs: vec![],
            truncated: false,
        }
    }

    const GOLDENS: &[&str] = &[
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/bool_return.json"),
        include_str!(
            "../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/compound_guard.json"
        ),
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/arm_stmts.json"),
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/branches.json"),
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/ternary.json"),
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/eval_die.json"),
        include_str!("../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/range_guard.json"),
        include_str!(
            "../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/range_nested_if.json"
        ),
        include_str!(
            "../../../../perl-LibPerlRs-Inspect/t/golden/5.42-threaded/range_loop_next.json"
        ),
    ];

    fn golden_specs() -> Vec<LogicSpec> {
        GOLDENS
            .iter()
            .map(|g| {
                let ir: SubIr = serde_json::from_str(g).expect("golden deserializes");
                analyze_logic(&ir)
            })
            .filter(|s| !s.conds.is_empty())
            .collect()
    }

    /// Every full assignment consistent with `a`, first-match each.
    fn oracle(spec: &LogicSpec, a: &[Option<bool>]) -> OutcomeCell {
        let n = a.len();
        let mut cell = OutcomeCell::default();
        for mask in 0..(1u32 << n) {
            let full: Vec<bool> = (0..n).map(|i| mask >> (n - 1 - i) & 1 == 1).collect();
            if (0..n).any(|i| a[i].is_some_and(|v| v != full[i])) {
                continue;
            }
            match spec
                .paths
                .iter()
                .position(|p| p.when.iter().all(|l| full[l.cond] == l.value))
            {
                Some(p) => cell.paths.push(p),
                None => cell.none = true,
            }
        }
        cell.paths.sort_unstable();
        cell.paths.dedup();
        cell
    }

    #[test]
    fn bits_first_col_msb() {
        let t = TruthTable::new(spec());
        assert_eq!(t.inputs(0), [false, false]);
        assert_eq!(t.inputs(1), [false, true]);
        assert_eq!(t.inputs(2), [true, false]);
        assert_eq!(t.assignment(2), [Some(true), Some(false)]);
        assert_eq!(t.row_of(&[Some(true), Some(false)]), Some(2));
    }

    #[test]
    fn matches_inspect_table_on_goldens() {
        let mut checked = 0;
        for spec in golden_specs() {
            let Some(table) = spec.table.clone() else {
                continue;
            };
            let mut t = TruthTable::new(spec);
            assert_eq!(t.rows(), RowArea::Rows(table.len()));
            for (r, row) in table.iter().enumerate() {
                assert_eq!(t.inputs(r as u32), row.inputs);
                assert_eq!(*t.outcome(r as u32), OutcomeCell::single(row.path));
            }
            checked += 1;
        }
        assert!(checked >= 5, "only {checked} goldens had a table");
    }

    #[test]
    fn fixed_column_selects_half() {
        let mut t = TruthTable::new(spec());
        t.set_state(0, ColState::FixedTrue);
        assert_eq!(t.rows(), RowArea::Rows(2));
        assert_eq!(t.free_cols(), [1]);
        assert_eq!(t.assignment(0), [Some(true), Some(false)]);
        assert_eq!(*t.outcome(0), OutcomeCell::single(None));
        assert_eq!(*t.outcome(1), OutcomeCell::single(Some(1)));
        assert_eq!(t.fixed_cols().collect::<Vec<_>>(), [(0, true)]);
        assert_eq!(
            t.row_of(&[Some(false), Some(true)]),
            None,
            "contradicts the fix"
        );
    }

    #[test]
    fn hidden_column_merges_outcomes() {
        let mut t = TruthTable::new(spec());
        t.set_state(1, ColState::Hidden);
        assert_eq!(t.rows(), RowArea::Rows(2));
        assert_eq!(
            *t.outcome(0),
            OutcomeCell::single(Some(0)),
            "!$x returns whatever $y"
        );
        let mixed = t.outcome(1).clone();
        assert_eq!(
            mixed,
            OutcomeCell {
                paths: vec![1],
                none: true,
                overflow: false
            }
        );
        assert!(mixed.is_mixed());
        assert_eq!(t.cell_label(1, CellStyle::Trace), "#1 | -");
        assert_eq!(t.cell_label(1, CellStyle::Exit), "#1 | -");
        assert_eq!(t.cell_label(0, CellStyle::Exit), "#0 L3 return 0");
        assert_eq!(t.cell_label(0, CellStyle::Trace), "return 0");
        assert_eq!(t.hidden_cols().collect::<Vec<_>>(), [1]);
        t.show_all();
        assert_eq!(t.cell_label(3, CellStyle::Trace), "note()", "a plain fall-through is not spelled out");
        assert_eq!(t.cell_label(3, CellStyle::Exit), "#1 L7 fallthrough");
    }

    #[test]
    fn trace_filters_nested_guards() {
        let spec = loop_spec();
        let both = [Some(true), Some(true)];
        let traced = path_trace(&spec, 1, &both);
        let lines: Vec<(u32, &str, bool)> = traced.iter().map(|l| (l.depth, l.text.as_str(), l.sure)).collect();
        assert_eq!(
            lines,
            [(0, "setup()", true), (0, "for my $it (@items)", true), (1, "tally($it)", true), (0, "eval", true), (1, "risky()", true)],
            "the `next` route is contradicted by $it = T"
        );
        assert_eq!(
            trace_text(&spec, 1, &both, 0),
            "setup(); for my $it (@items) { tally($it) }; eval { risky() }; return $n"
        );
        assert_eq!(
            trace_text(&spec, 1, &[Some(true), Some(false)], 0),
            "setup(); for my $it (@items) { next }; eval { risky() }; return $n"
        );
        // $it hidden: both body statements, unsure
        assert_eq!(
            trace_text(&spec, 1, &[Some(true), None], 0),
            "setup(); for my $it (@items) { ?next; ?tally($it) }; eval { risky() }; return $n"
        );
        assert_eq!(trace_text(&spec, 0, &[Some(false), None], 0), "return 0");
        // skipping the prefix: a body it opened starts the text
        assert_eq!(trace_text(&spec, 1, &both, 1), "for my $it (@items) { tally($it) }; eval { risky() }; return $n");
        assert_eq!(trace_text(&spec, 1, &both, 2), "{ tally($it) }; eval { risky() }; return $n");
        assert_eq!(trace_text(&spec, 1, &both, 3), "eval { risky() }; return $n");
        assert_eq!(common_prefix(&spec), 0, "`return 0` has no statements");
        assert_eq!(TruthTable::new(spec.clone()).common_text(), "");

        let mut t = TruthTable::new(spec);
        assert_eq!(t.cell_label(3, CellStyle::Trace), "setup(); for my $it (@items) { tally($it) }; eval { risky() }; return $n");
        assert_eq!(t.highlight(3).stmt_lines, [2, 4, 6, 8], "the contradicted `next` line is not highlighted");
        t.set_state(1, ColState::Hidden);
        assert_eq!(t.highlight(1).stmt_lines, [2, 4, 5, 6, 8], "unsure lines are highlighted");
    }

    #[test]
    fn hidden_matches_bruteforce_oracle() {
        let states = [
            ColState::Shown,
            ColState::FixedTrue,
            ColState::FixedFalse,
            ColState::Hidden,
        ];
        for spec in golden_specs().into_iter().chain([spec()]) {
            let n = spec.conds.len();
            if n > 4 {
                continue;
            }
            let mut t = TruthTable::new(spec.clone());
            for combo in 0..(4usize.pow(n as u32)) {
                for c in 0..n {
                    t.set_state(c, states[(combo / 4usize.pow(c as u32)) % 4]);
                }
                let RowArea::Rows(rows) = t.rows() else {
                    panic!()
                };
                for r in 0..rows as u32 {
                    let a = t.assignment(r);
                    let got = t.outcome(r).clone();
                    assert!(!got.overflow);
                    assert_eq!(got, oracle(&spec, &a), "{:?} row {r} {a:?}", spec.conds);
                }
            }
        }
    }

    /// Specs with overlapping paths (literals dropped), where first-match
    /// ordering matters.
    #[test]
    fn random_specs_match_oracle() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |m: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % m
        };
        for _ in 0..60 {
            let n = 6 + next(3) as usize;
            let conds: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
            let paths: Vec<PathOutcome> = (0..3 + next(10))
                .map(|i| {
                    let mut when = Vec::new();
                    for _ in 0..next(5) {
                        let c = next(n as u64) as usize;
                        if !when.iter().any(|l: &CondLit| l.cond == c) {
                            when.push(CondLit {
                                cond: c,
                                value: next(2) == 1,
                            });
                        }
                    }
                    PathOutcome {
                        line: Some(i as u32),
                        kind: "return".into(),
                        exprs: vec![],
                        when,
                        stmts: vec![],
                    }
                })
                .collect();
            let spec = LogicSpec {
                conds,
                paths,
                table: None,
                cond_sites: vec![vec![]; n],
                cond_negs: vec![],
                truncated: false,
            };
            let a: Vec<Option<bool>> = (0..n)
                .map(|_| match next(3) {
                    0 => None,
                    1 => Some(false),
                    _ => Some(true),
                })
                .collect();
            let got = outcomes_of(&spec, &a, SPLIT_BUDGET);
            if !got.overflow {
                assert_eq!(
                    got,
                    oracle(&spec, &a),
                    "{a:?} {:?}",
                    spec.paths.iter().map(|p| &p.when).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn first_path_without_hidden_literals_short_circuits() {
        // path 0 is unconditional once $x is known true: path 1 never matches
        let spec = LogicSpec {
            conds: vec!["$x".into(), "$y".into()],
            paths: vec![
                path(None, "return", &[], &[(0, true)], &[]),
                path(None, "return", &[], &[(0, true), (1, true)], &[]),
            ],
            table: None,
            cond_sites: vec![vec![], vec![]],
            cond_negs: vec![],
            truncated: false,
        };
        let got = outcomes_of(&spec, &[Some(true), None], SPLIT_BUDGET);
        assert_eq!(
            got,
            OutcomeCell {
                paths: vec![0],
                none: false,
                overflow: false
            }
        );
    }

    #[test]
    fn budget_overflow_flags_cell() {
        let got = outcomes_of(&spec(), &[None, None], 1);
        assert!(got.overflow);
    }

    #[test]
    fn move_col_changes_bit_order() {
        let mut t = TruthTable::new(spec());
        t.move_col(1, 0);
        assert_eq!(t.free_cols(), [1, 0]);
        assert_eq!(
            t.assignment(1),
            [Some(true), Some(false)],
            "$y is now the high bit"
        );
        assert_eq!(t.columns().map(|(c, _)| c).collect::<Vec<_>>(), [1, 0]);
    }

    #[test]
    fn rows_too_many_free_above_cap() {
        let n = MAX_FREE_COLS + 1;
        let spec = LogicSpec {
            conds: (0..n).map(|i| format!("c{i}")).collect(),
            paths: vec![path(None, "return", &[], &[(0, true)], &[])],
            table: None,
            cond_sites: vec![vec![]; n],
            cond_negs: vec![],
            truncated: false,
        };
        let mut t = TruthTable::new(spec);
        assert_eq!(
            t.rows(),
            RowArea::TooManyFree {
                free: n,
                max: MAX_FREE_COLS
            }
        );
        t.set_state(n - 1, ColState::Hidden);
        assert_eq!(t.rows(), RowArea::Rows(1 << MAX_FREE_COLS));
        assert_eq!(t.row_at(5), 5);
        t.show_all();
        assert_eq!(
            t.rows(),
            RowArea::TooManyFree {
                free: n,
                max: MAX_FREE_COLS
            }
        );
        assert_eq!(
            TruthTable::new(LogicSpec {
                conds: vec![],
                paths: vec![],
                table: None,
                cond_sites: vec![],
                cond_negs: vec![],
                truncated: false,
            })
            .rows(),
            RowArea::NoConds
        );
    }

    #[test]
    fn filter_hides_rows_by_outcome() {
        let mut t = TruthTable::new(spec());
        t.set_filter(OutcomeFilter {
            hide_paths: BTreeSet::new(),
            hide_none: true,
        });
        assert_eq!(t.rows(), RowArea::Rows(3));
        assert_eq!((0..3).map(|i| t.row_at(i)).collect::<Vec<_>>(), [0, 1, 3]);
        t.set_filter(OutcomeFilter {
            hide_paths: [0].into(),
            hide_none: false,
        });
        assert_eq!(t.rows(), RowArea::Rows(2));
        // a mixed row stays while one member is visible
        t.set_state(1, ColState::Hidden);
        t.set_filter(OutcomeFilter {
            hide_paths: [1].into(),
            hide_none: false,
        });
        assert_eq!(t.rows(), RowArea::Rows(2));
        t.set_filter(OutcomeFilter {
            hide_paths: [1].into(),
            hide_none: true,
        });
        assert_eq!(t.rows(), RowArea::Rows(1));
    }

    #[test]
    fn memo_invalidated_on_state_change() {
        let mut t = TruthTable::new(spec());
        assert_eq!(*t.outcome(3), OutcomeCell::single(Some(1)));
        t.set_state(0, ColState::FixedFalse);
        assert_eq!(*t.outcome(1), OutcomeCell::single(Some(0)));
        t.show_all();
        assert_eq!(*t.outcome(3), OutcomeCell::single(Some(1)));
    }

    #[test]
    fn row_of_roundtrip_and_none_after_unhide() {
        let mut t = TruthTable::new(spec());
        t.set_state(1, ColState::Hidden);
        let a = t.assignment(1);
        assert_eq!(a, [Some(true), None]);
        assert_eq!(t.row_of(&a), Some(1));
        t.show_all();
        assert_eq!(t.row_of(&a), None, "$y is free again but unassigned");
        assert_eq!(t.row_of(&[Some(true), Some(true)]), Some(3));
    }

    #[test]
    fn highlight_collects_lines() {
        let mut t = TruthTable::new(spec());
        let h = t.highlight(3);
        assert_eq!(h.outcome, OutcomeCell::single(Some(1)));
        assert_eq!(h.conds, [0, 1]);
        assert_eq!(h.cond_lines, [3, 5]);
        assert_eq!(h.stmt_lines, [6]);
        assert_eq!(h.outcome_lines, [(1, 7)]);
        t.set_state(1, ColState::Hidden);
        let h = t.highlight(1);
        assert_eq!(h.outcome_lines, [(1, 7)]);
        assert_eq!(h.inputs, [Some(true), None]);
    }

    #[test]
    fn common_prefix_is_factored_out() {
        // every path starts with `setup()` and the loop header; the loop
        // body is guarded, so the prefix stops there
        let mut spec = loop_spec();
        spec.paths[0].stmts = vec![
            stmt(2, 0, "setup()", &[]),
            stmt(4, 0, "for my $it (@items)", &[]),
            stmt(5, 1, "fail()", &[(1, false)]),
        ];
        assert_eq!(common_prefix(&spec), 2);
        let mut t = TruthTable::new(spec);
        assert_eq!(t.common_text(), "setup(); for my $it (@items)");
        assert_eq!(t.cell_label(3, CellStyle::Trace), "{ tally($it) }; eval { risky() }; return $n");
        assert_eq!(t.cell_label(0, CellStyle::Trace), "{ fail() }; return 0");
        assert_eq!(t.cell_label(0, CellStyle::Exit), "#0 L3 return 0", "the exit style is untouched");
        // a fall-through with nothing of its own: an empty cell
        let mut spec = spec_fallthrough();
        spec.paths[1].stmts.clear();
        let mut t = TruthTable::new(spec);
        assert_eq!(t.cell_label(3, CellStyle::Trace), "");
    }

    fn spec_fallthrough() -> LogicSpec {
        spec()
    }

    #[test]
    fn rebuild_keeps_states_by_text() {
        let mut t = TruthTable::new(spec());
        t.set_state(0, ColState::Hidden);
        t.move_col(1, 0);
        let spec2 = LogicSpec {
            conds: vec!["$z".into(), "$x".into(), "$y".into()],
            paths: vec![],
            table: None,
            cond_sites: vec![vec![]; 3],
            cond_negs: vec![],
            truncated: false,
        };
        let t2 = TruthTable::rebuild_keeping(&t, spec2);
        assert_eq!(t2.state(1), ColState::Hidden);
        assert_eq!(t2.state(0), ColState::Shown);
        assert_eq!(
            t2.columns().map(|(c, _)| c).collect::<Vec<_>>(),
            [2, 1, 0],
            "$y, $x, then the new $z"
        );
    }

    #[test]
    fn apply_saved_by_text() {
        let mut t = TruthTable::new(spec());
        t.apply_saved(
            &[("$y".into(), ColState::FixedFalse), ("$gone".into(), ColState::Hidden)],
            &["$y".to_string(), "$gone".to_string()],
        );
        assert_eq!((t.state(0), t.state(1)), (ColState::Shown, ColState::FixedFalse));
        assert_eq!(t.columns().map(|(c, _)| c).collect::<Vec<_>>(), [1, 0], "$y first, the rest as before");
        assert_eq!(t.column_texts(), vec![("$y".to_string(), ColState::FixedFalse), ("$x".to_string(), ColState::Shown)]);
        // an empty order keeps the current one
        t.apply_saved(&[("$x".into(), ColState::Hidden)], &[]);
        assert_eq!(t.columns().map(|(c, _)| c).collect::<Vec<_>>(), [1, 0]);
        assert_eq!(t.free_cols(), &[] as &[usize]);
    }
}
