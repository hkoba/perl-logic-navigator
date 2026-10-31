//! Pure helpers over the IR and the console for the views.

use inspect_core::ir::{OpDetail, OpNode, SubIr};
use logicnav_protocol::PerlValue;

use crate::session::{ConsoleEntry, NodeState, ValueNode};
use crate::worker_client::Stream;

/// One displayed row of the OpTree view.
#[derive(Debug, Clone)]
pub struct OpRow {
    pub id: u32,
    pub depth: usize,
    pub label: String,
    pub line: Option<u32>,
    /// Branch target (`op_other`) in exec mode.
    pub other: Option<u32>,
    pub has_kids: bool,
    pub collapsed: bool,
}

fn op_label(n: &OpNode) -> String {
    let mut s = n.name.clone();
    if let Some(w) = &n.was {
        s.push_str(&format!("(ex-{w})"));
    }
    match &n.detail {
        OpDetail::Cop { line, .. } => s.push_str(&format!(" L{line}")),
        OpDetail::Const(lit) => s.push_str(&format!(" {}", lit_text(lit))),
        OpDetail::Gv { name, stash } => match stash {
            Some(st) => s.push_str(&format!(" *{st}::{name}")),
            None => s.push_str(&format!(" *{name}")),
        },
        OpDetail::Method { name: Some(m) } => s.push_str(&format!(" ->{m}")),
        OpDetail::Aux(a) => s.push_str(&format!(" [{a}]")),
        _ => {}
    }
    s
}

fn lit_text(lit: &inspect_core::ir::SvLit) -> String {
    use inspect_core::ir::SvLit::*;
    match lit {
        Undef => "undef".into(),
        Iv(i) => i.to_string(),
        Uv(u) => u.to_string(),
        Nv(n) => n.to_string(),
        Pv(s) => format!("{s:?}"),
        RefTo(inner) => format!("\\{}", lit_text(inner)),
        Code => "sub {...}".into(),
        Glob { name, stash } => match stash {
            Some(st) => format!("*{st}::{name}"),
            None => format!("*{name}"),
        },
        Other(o) => o.clone(),
    }
}

/// Tree mode: pre-order, children of collapsed nodes hidden.
pub fn tree_rows(ir: &SubIr, node_lines: &[Option<u32>], collapsed: &std::collections::HashSet<u32>) -> Vec<OpRow> {
    fn rec(n: &OpNode, depth: usize, node_lines: &[Option<u32>], collapsed: &std::collections::HashSet<u32>, out: &mut Vec<OpRow>) {
        let is_collapsed = collapsed.contains(&n.id);
        out.push(OpRow {
            id: n.id,
            depth,
            label: op_label(n),
            line: node_lines.get(n.id as usize).copied().flatten(),
            other: None,
            has_kids: !n.kids.is_empty(),
            collapsed: is_collapsed,
        });
        if !is_collapsed {
            for k in &n.kids {
                rec(k, depth + 1, node_lines, collapsed, out);
            }
        }
    }
    let mut out = Vec::new();
    rec(&ir.root, 0, node_lines, collapsed, &mut out);
    out
}

/// Exec mode: follow `next` from `start_id`; the branch target of a LOGOP
/// is shown next to it.
pub fn exec_rows(ir: &SubIr, node_lines: &[Option<u32>]) -> Vec<OpRow> {
    let nodes = ir.nodes();
    let by_id: std::collections::HashMap<u32, &OpNode> = nodes.iter().map(|n| (n.id, *n)).collect();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = ir.start_id;
    while let Some(id) = cur {
        if !seen.insert(id) || out.len() > nodes.len() {
            break;
        }
        let Some(n) = by_id.get(&id) else { break };
        out.push(OpRow {
            id,
            depth: 0,
            label: op_label(n),
            line: node_lines.get(id as usize).copied().flatten(),
            other: n.other,
            has_kids: false,
            collapsed: false,
        });
        cur = n.next;
    }
    // ops reachable only through `other` (branch targets of loops, etc.)
    // are appended by following their own chains
    let mut extra: Vec<u32> = out.iter().filter_map(|r| r.other).filter(|o| !seen.contains(o)).collect();
    while let Some(start) = extra.pop() {
        let mut cur = Some(start);
        while let Some(id) = cur {
            if !seen.insert(id) {
                break;
            }
            let Some(n) = by_id.get(&id) else { break };
            out.push(OpRow {
                id,
                depth: 1,
                label: op_label(n),
                line: node_lines.get(id as usize).copied().flatten(),
                other: n.other,
                has_kids: false,
                collapsed: false,
            });
            if let Some(o) = n.other {
                if !seen.contains(&o) {
                    extra.push(o);
                }
            }
            cur = n.next;
        }
    }
    out
}

/// First node (pre-order) on `line`.
pub fn first_op_on_line(node_lines: &[Option<u32>], line: u32) -> Option<u32> {
    node_lines.iter().position(|l| *l == Some(line)).map(|i| i as u32)
}

/// Display text of a source line (tabs expanded).
/// `s` with every tab expanded to the next multiple of `tab` columns.
pub fn expand_tabs(s: &str, tab: usize) -> String {
    if !s.contains('\t') {
        return s.to_string();
    }
    let tab = tab.max(1);
    let mut out = String::with_capacity(s.len() + 8);
    let mut col = 0;
    for c in s.chars() {
        if c == '\t' {
            let n = tab - col % tab;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::expand_tabs;

    #[test]
    fn tabs_expand_to_tab_stops() {
        assert_eq!(expand_tabs("a\tb", 4), "a   b");
        assert_eq!(expand_tabs("abcd\tb", 4), "abcd    b");
        assert_eq!(expand_tabs("\t\tx", 2), "    x");
        assert_eq!(expand_tabs("ab\tc", 8), "ab      c");
        assert_eq!(expand_tabs("no tabs", 4), "no tabs");
    }
}

/// Console entries shown at most.
pub const CONSOLE_ENTRIES: usize = 500;

/// One row of the console: a text line, a value (possibly expanded
/// under its parent), or the "more" line of a partly fetched container.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleRow {
    pub entry: u64,
    pub stream: Stream,
    pub depth: usize,
    /// `▸` / `▾` / `…` for an expandable value, blank otherwise.
    pub marker: &'static str,
    /// The key (`a: `, `0: `, `=> `), before the text.
    pub key: String,
    pub text: String,
    pub kind: RowKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowKind {
    Text,
    Value {
        path: Vec<usize>,
        is_ref: bool,
        /// What a click does.
        click: Option<RowClick>,
        error: Option<String>,
    },
    More {
        path: Vec<usize>,
        handle: u64,
        offset: usize,
        remaining: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowClick {
    /// Fetch the first page (also retries after a failure).
    Expand,
    Collapse,
}

/// Flatten the last [`CONSOLE_ENTRIES`] entries into rows. An eval
/// result is one row per value when any value is a reference (so it can
/// be expanded), else its text line as it is.
pub fn console_rows(entries: &[ConsoleEntry]) -> Vec<ConsoleRow> {
    let mut out = Vec::new();
    let start = entries.len().saturating_sub(CONSOLE_ENTRIES);
    for e in &entries[start..] {
        let has_ref = e.values.iter().any(|v| matches!(v.value, PerlValue::Ref { .. }));
        if !has_ref {
            out.push(ConsoleRow {
                entry: e.id,
                stream: e.stream,
                depth: 0,
                marker: "",
                key: String::new(),
                text: e.text.to_string(),
                kind: RowKind::Text,
            });
            continue;
        }
        let mut ancestors = Vec::new();
        for (i, v) in e.values.iter().enumerate() {
            let key = if i == 0 { "=> " } else { "   " };
            value_rows(e, v, key.into(), 0, vec![i], &mut ancestors, &mut out);
        }
    }
    out
}

fn value_rows(
    e: &ConsoleEntry,
    node: &ValueNode,
    key: String,
    depth: usize,
    path: Vec<usize>,
    ancestors: &mut Vec<u64>,
    out: &mut Vec<ConsoleRow>,
) {
    let (is_ref, addr, handle) = match &node.value {
        PerlValue::Ref { addr, handle, .. } => (true, Some(*addr), *handle),
        _ => (false, None, 0),
    };
    let cycle = addr.is_some_and(|a| ancestors.contains(&a));
    let expandable = node.value.expandable() && !cycle;
    // one row per value: control characters are spelled out
    let mut text = node.value.display().replace('\n', "\\n").replace('\t', "\\t").replace('\r', "\\r");
    if cycle {
        text.push_str(" (cycle)");
    }
    let (marker, click, error) = match &node.state {
        _ if !expandable => ("", None, None),
        NodeState::Leaf => ("", None, None),
        NodeState::Collapsed => ("▸", Some(RowClick::Expand), None),
        NodeState::Loading => ("…", None, None),
        NodeState::Expanded { shown: false, .. } => ("▸", Some(RowClick::Expand), None),
        NodeState::Expanded { .. } => ("▾", Some(RowClick::Collapse), None),
        NodeState::Failed(err) => ("▸", Some(RowClick::Expand), Some(err.clone())),
    };
    out.push(ConsoleRow {
        entry: e.id,
        stream: e.stream,
        depth,
        marker,
        key,
        text,
        kind: RowKind::Value { path: path.clone(), is_ref, click, error },
    });
    if let NodeState::Expanded { entries, total, loading_more, shown: true } = &node.state {
        if let Some(a) = addr {
            ancestors.push(a);
        }
        for (i, (k, child)) in entries.iter().enumerate() {
            let mut p = path.clone();
            p.push(i);
            value_rows(e, child, format!("{k}: "), depth + 1, p, ancestors, out);
        }
        if addr.is_some() {
            ancestors.pop();
        }
        if *total > entries.len() {
            let remaining = total - entries.len();
            out.push(ConsoleRow {
                entry: e.id,
                stream: e.stream,
                depth: depth + 1,
                marker: "",
                key: String::new(),
                text: if *loading_more { format!("… loading {remaining} more") } else { format!("… {remaining} more") },
                kind: RowKind::More { path: path.clone(), handle, offset: entries.len(), remaining },
            });
        }
    }
}

#[cfg(test)]
mod console_tests {
    use super::*;

    fn r(handle: u64, addr: u64, len: usize) -> PerlValue {
        PerlValue::Ref {
            handle,
            addr,
            reftype: "HASH".into(),
            class: None,
            len: Some(len),
            preview: "{…}".into(),
            sub_ref: None,
        }
    }

    fn entry(id: u64, text: &str, values: Vec<ValueNode>) -> ConsoleEntry {
        let handles = values.iter().filter_map(ValueNode::handle).collect();
        ConsoleEntry { id, stream: Stream::Stdout, text: text.to_string().into(), values, handles }
    }

    #[test]
    fn plain_results_stay_one_line() {
        let e = entry(1, "=> 42", vec![ValueNode::new(PerlValue::Num { text: "42".into() })]);
        let rows = console_rows(&[e]);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].text.as_str(), &rows[0].kind), ("=> 42", &RowKind::Text));
    }

    #[test]
    fn expanded_values_nest_with_more_and_cycles() {
        let mut root = ValueNode::new(r(1, 0x10, 3));
        let child_cycle = ValueNode::new(r(2, 0x10, 3));
        let child_other = ValueNode::new(r(3, 0x20, 0));
        root.state = NodeState::Expanded {
            entries: vec![("self".into(), child_cycle), ("o".into(), child_other)],
            total: 3,
            loading_more: false,
            shown: true,
        };
        let e = entry(7, "=> HASH(0x10) {…}", vec![root, ValueNode::new(PerlValue::Undef)]);
        let rows = console_rows(&[e]);
        let texts: Vec<(usize, &str, &str, &str)> =
            rows.iter().map(|r| (r.depth, r.marker, r.key.as_str(), r.text.as_str())).collect();
        assert_eq!(
            texts,
            [
                (0, "▾", "=> ", "HASH(0x10) {…}"),
                (1, "", "self: ", "HASH(0x10) {…} (cycle)"),
                (1, "", "o: ", "HASH(0x20) {…}"),
                (1, "", "", "… 1 more"),
                (0, "", "   ", "undef"),
            ]
        );
        assert_eq!(
            rows[0].kind,
            RowKind::Value { path: vec![0], is_ref: true, click: Some(RowClick::Collapse), error: None }
        );
        assert!(matches!(&rows[1].kind, RowKind::Value { click: None, .. }), "a cycle does not expand");
        assert!(matches!(&rows[2].kind, RowKind::Value { click: None, .. }), "an empty hash is a leaf");
        assert_eq!(rows[3].kind, RowKind::More { path: vec![0], handle: 1, offset: 2, remaining: 1 });
        assert!(matches!(&rows[4].kind, RowKind::Value { path, is_ref: false, click: None, .. } if path == &[1]));
    }

    #[test]
    fn a_folded_expansion_keeps_its_elements() {
        let mut root = ValueNode::new(r(1, 0x10, 1));
        root.state = NodeState::Expanded {
            entries: vec![("k".into(), ValueNode::new(PerlValue::Undef))],
            total: 1,
            loading_more: false,
            shown: false,
        };
        let rows = console_rows(&[entry(1, "=> …", vec![root])]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].marker, "▸");
        assert!(matches!(&rows[0].kind, RowKind::Value { click: Some(RowClick::Expand), .. }));
    }

    #[test]
    fn only_the_last_entries_are_rows() {
        let entries: Vec<ConsoleEntry> = (0..CONSOLE_ENTRIES as u64 + 10).map(|i| entry(i, "x", vec![])).collect();
        let rows = console_rows(&entries);
        assert_eq!(rows.len(), CONSOLE_ENTRIES);
        assert_eq!(rows[0].entry, 10);
    }
}
