//! Pure helpers over the IR for the views.

use inspect_core::ir::{OpDetail, OpNode, SubIr};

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
