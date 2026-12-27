//! Text of the argument-spec hint at a sub's first line and of the marks
//! on its calls: pure functions over the protocol's `ArgSpec` and
//! `CallCheck`.

use logicnav_protocol::inspect_core::passes::argspec::{ArgSpec, NamedKey, Param, Slot};
use logicnav_protocol::{CallCheck, Callee, Finding, Invocant};

/// `⟨$self, $x = 'd', %args{foo = "dflt", bar, baz?}⟩`: the parameters by
/// position, a hash parameter with the keys read through it, the calls
/// the rest is passed on to, the helper the arguments go through
/// (`⟪m4i_args⟫`) and an enforced count (`2..2`). Empty when the sub
/// reads nothing.
pub fn short(spec: &ArgSpec) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut named_done: Vec<usize> = Vec::new();
    for p in ordered_params(spec) {
        let mut text = param_text(p);
        if let Some(name) = &p.name {
            let keys: Vec<(usize, &NamedKey)> =
                spec.named.iter().enumerate().filter(|(_, n)| n.via.as_deref() == Some(name)).collect();
            if !keys.is_empty() {
                text.push_str(&key_group(keys.iter().map(|(_, n)| *n)));
                named_done.extend(keys.iter().map(|(i, _)| *i));
            }
        }
        parts.push(text);
    }
    // keys read through something that is not a parameter (a helper)
    let mut rest: Vec<(Option<&str>, Vec<&NamedKey>)> = Vec::new();
    for (i, n) in spec.named.iter().enumerate() {
        if named_done.contains(&i) {
            continue;
        }
        match rest.iter_mut().find(|(v, _)| *v == n.via.as_deref()) {
            Some((_, g)) => g.push(n),
            None => rest.push((n.via.as_deref(), vec![n])),
        }
    }
    for (via, keys) in rest {
        parts.push(format!("{}{}", via.unwrap_or(""), key_group(keys.into_iter())));
    }
    if parts.is_empty() && spec.forwards.is_empty() && spec.helpers.is_empty() && spec.checks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for h in &spec.helpers {
        out.push_str(&format!("⟪{}{}⟫ ", h.callee, if h.inlined { "" } else { "?" }));
    }
    out.push('⟨');
    out.push_str(&parts.join(", "));
    out.push('⟩');
    for f in &spec.forwards {
        out.push_str(&format!(" → {}", forward_text(&f.callee, &f.kind)));
    }
    if spec.checks.iter().any(|c| c.enforced) {
        out.push_str(&format!(" {}", arity_text(spec)));
    }
    out
}

/// The parameters by index; an `$_[n]` read is left out where a named
/// parameter holds the same slot.
fn ordered_params(spec: &ArgSpec) -> Vec<&Param> {
    let mut ps: Vec<&Param> = spec
        .params
        .iter()
        .filter(|p| {
            p.source != "elem"
                || !spec.params.iter().any(|q| q.source != "elem" && q.index == p.index && q.name.is_some())
        })
        .collect();
    ps.sort_by_key(|p| p.index);
    ps
}

fn param_text(p: &Param) -> String {
    let mut s = String::new();
    if let Some(t) = &p.typ {
        s.push_str(t);
        s.push(' ');
    }
    match (&p.name, &p.key) {
        (_, Some(k)) => s.push_str(&format!(":{k}")),
        (Some(n), None) => s.push_str(n),
        (None, None) => s.push_str(&format!("$_[{}]", p.index)),
    }
    if p.conditional {
        s.push('?');
    }
    if let Some(d) = &p.default {
        s.push_str(&format!(" = {d}"));
    }
    s
}

fn key_group<'a>(keys: impl Iterator<Item = &'a NamedKey>) -> String {
    let items: Vec<String> = keys
        .map(|n| {
            let mut s = n.key.clone();
            if !n.required && n.default.is_none() {
                s.push('?');
            }
            if let Some(d) = &n.default {
                s.push_str(&format!(" = {d}"));
            }
            s
        })
        .collect();
    format!("{{{}}}", items.join(", "))
}

fn forward_text(callee: &str, kind: &str) -> String {
    match kind {
        "goto" => format!("goto &{callee}"),
        "amper" => format!("&{callee}"),
        _ => format!("{callee}(@_)"),
    }
}

/// `2..2`, `1..`, `..3`.
pub fn arity_text(spec: &ArgSpec) -> String {
    match spec.max_arity {
        Some(m) => format!("{}..{m}", spec.min_arity),
        None => format!("{}..", spec.min_arity),
    }
}

fn slot_text(s: &Slot) -> String {
    match s {
        Slot::Front(n) => format!("$_[{n}]"),
        Slot::Back(n) => format!("$_[-{}]", n + 1),
        Slot::Rest(n) => format!("@_[{n}..]"),
        Slot::Key(k) => format!("{{{k}}}"),
        Slot::Count => "scalar(@_)".into(),
        Slot::Unknown => "?".into(),
    }
}

fn at_line(line: Option<u32>) -> String {
    line.map(|l| format!("  L{l}")).unwrap_or_default()
}

/// The hint's tooltip: the short form, then every parameter with the
/// slots it may hold, the keys, the forwards, the helpers, the checks
/// and the notes, one per line.
pub fn details(spec: &ArgSpec) -> Vec<String> {
    let mut out = vec![short(spec)];
    out.push(format!(
        "style {}, {} argument(s){}",
        spec.style,
        arity_text(spec),
        spec.invocant_guess.as_ref().map(|i| format!(", invocant {i}")).unwrap_or_default()
    ));
    for p in ordered_params(spec) {
        let alts: Vec<String> = p.alts.iter().map(slot_text).collect();
        let from = if alts.is_empty() { String::new() } else { format!(" ← {}", alts.join(" | ")) };
        let cond = if p.conditional { " (on some paths)" } else { "" };
        out.push(format!("{}{from}{cond}{}", param_text(p), at_line(p.line)));
    }
    for n in &spec.named {
        let mut s = format!("{}{{{}}}", n.via.as_deref().unwrap_or(""), n.key);
        if let Some(d) = &n.default {
            s.push_str(&format!(" = {d}"));
        } else if n.required {
            s.push_str(" (required)");
        }
        if let Some(t) = &n.typ {
            s.push_str(&format!(" : {t}"));
        }
        if !n.aliases.is_empty() {
            s.push_str(&format!(" (also {})", n.aliases.join(", ")));
        }
        out.push(format!("{s}{}", at_line(n.line)));
    }
    for f in &spec.forwards {
        out.push(format!("→ {} from $_[{}]{}", forward_text(&f.callee, &f.kind), f.from, at_line(f.line)));
    }
    for h in &spec.helpers {
        let how = match (&h.inlined, &h.note) {
            (true, _) => "followed".to_string(),
            (false, Some(n)) => format!("not followed: {n}"),
            (false, None) => "not followed".to_string(),
        };
        out.push(format!("⟪{}⟫ {how}{}", h.callee, at_line(h.line)));
    }
    for c in &spec.checks {
        let n = c.n.map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let what = if c.enforced { "dies otherwise" } else { "returns otherwise" };
        out.push(format!("@_ {} {n} ({what}){}", c.cmp, at_line(c.line)));
    }
    for n in &spec.notes {
        out.push(n.clone());
    }
    out
}

/// The mark in front of a call: `!` when something is wrong, `?` when it
/// could not be checked (the arguments are passed on), none when it fits
/// or nothing is known.
pub fn mark(c: &CallCheck) -> Option<char> {
    if c.findings.iter().any(|f| f.kind != "note") {
        Some('!')
    } else if !c.findings.is_empty() {
        Some('?')
    } else {
        None
    }
}

/// The callee as called: `strict2`, `$o->meth`, `SUPER::new`, `&$cb`.
pub fn callee_text(c: &Callee) -> String {
    match c {
        Callee::Named { name } => name.strip_prefix("main::").unwrap_or(name).to_string(),
        Callee::Method { name, invocant } => match invocant {
            Invocant::Class(c) => format!("{c}->{name}"),
            Invocant::SelfVar(v) | Invocant::Expr(v) => format!("{v}->{name}"),
        },
        Callee::Super { name } => format!("SUPER::{name}"),
        Callee::Dynamic(s) => s.clone(),
    }
}

/// The mark's tooltip: the call and its callee's spec, then the findings.
pub fn call_lines(c: &CallCheck) -> Vec<String> {
    let argc = match c.site.argc.max {
        Some(m) if m == c.site.argc.min => format!("{m}"),
        Some(m) => format!("{}..{m}", c.site.argc.min),
        None => format!("{}..", c.site.argc.min),
    };
    let mut out = vec![format!(
        "{}  {} argument(s) → {}",
        callee_text(&c.site.callee),
        argc,
        c.spec.as_ref().map(short).filter(|s| !s.is_empty()).unwrap_or_else(|| "⟨⟩".into())
    )];
    out.extend(c.findings.iter().map(|Finding { kind, message }| format!("{kind}: {message}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicnav_protocol::inspect_core::passes::argspec::{ArityCheck, Forward, HelperUse};
    use logicnav_protocol::inspect_core::passes::callsites::{Arity, CallSite};

    fn spec() -> ArgSpec {
        serde_json::from_value(serde_json::json!({
            "style": "unpack", "min_arity": 0, "max_arity": null, "invocant_guess": "$self",
            "params": [
                {"name": "$self", "index": 0, "source": "unpack", "alts": [{"front": 0}], "line": 18},
                {"name": "%args", "index": 1, "source": "unpack", "alts": [{"rest": 1}], "line": 18}
            ],
            "named": [
                {"key": "foo", "via": "%args", "default": "\"dflt\"", "line": 19},
                {"key": "bar", "via": "%args", "required": true, "line": 20},
                {"key": "baz", "via": "%args", "line": 21}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn short_form() {
        let s = spec();
        assert_eq!(short(&s), "⟨$self, %args{foo = \"dflt\", bar, baz?}⟩");
        let d = details(&s);
        assert_eq!(d[0], short(&s));
        assert_eq!(d[1], "style unpack, 0.. argument(s), invocant $self");
        assert_eq!(d[2], "$self ← $_[0]  L18");
        assert_eq!(d[4], "%args{foo} = \"dflt\"  L19");
        assert_eq!(d[5], "%args{bar} (required)  L20");
        // nothing read: no hint
        let none: ArgSpec = serde_json::from_value(serde_json::json!({
            "style": "none", "min_arity": 0, "max_arity": null, "params": [], "invocant_guess": null
        }))
        .unwrap();
        assert_eq!(short(&none), "");
    }

    #[test]
    fn elems_defaults_forwards_checks_and_helpers() {
        let mut s: ArgSpec = serde_json::from_value(serde_json::json!({
            "style": "positional", "min_arity": 2, "max_arity": 2, "invocant_guess": null,
            "params": [
                {"name": "$_[1]", "index": 1, "source": "elem", "alts": [{"front": 1}]},
                {"name": "$opts", "index": 1, "source": "elem", "alts": [{"front": 1}], "conditional": true},
                {"name": null, "index": 0, "source": "elem", "alts": [{"front": 0}]},
                {"name": "$d", "index": 2, "source": "shift", "default": "'dd'", "alts": [{"front": 2}, {"back": 0}]}
            ]
        }))
        .unwrap();
        assert_eq!(short(&s), "⟨$_[0], $_[1], $opts?, $d = 'dd'⟩");
        s.checks.push(ArityCheck { line: Some(29), cmp: "==".into(), n: Some(2), enforced: true });
        s.forwards.push(Forward { callee: "other".into(), line: Some(36), kind: "rest".into(), from: 1 });
        s.forwards.push(Forward { callee: "x".into(), line: None, kind: "goto".into(), from: 0 });
        s.helpers.push(HelperUse { callee: "take_opts_args".into(), line: Some(54), inlined: true, note: None });
        assert_eq!(short(&s), "⟪take_opts_args⟫ ⟨$_[0], $_[1], $opts?, $d = 'dd'⟩ → other(@_) → goto &x 2..2");
        let d = details(&s);
        assert!(d.contains(&"$d = 'dd' ← $_[2] | $_[-1]".to_string()), "{d:?}");
        assert!(d.contains(&"@_ == 2 (dies otherwise)  L29".to_string()), "{d:?}");
        assert!(d.contains(&"⟪take_opts_args⟫ followed  L54".to_string()), "{d:?}");
    }

    #[test]
    fn marks_and_call_lines() {
        let site = CallSite {
            node: 1,
            line: Some(67),
            callee: Callee::Named { name: "main::strict2".into() },
            args: vec![],
            argc: Arity { min: 1, max: Some(1) },
            pairs: None,
            pairs_from: 0,
            forwards_args: false,
            kind: "call".into(),
            line_seq: 0,
        };
        let mut c = CallCheck { site, target: None, spec: Some(spec()), findings: vec![] };
        assert_eq!(mark(&c), None);
        c.findings.push(Finding { kind: "note".into(), message: "passes @_ on".into() });
        assert_eq!(mark(&c), Some('?'));
        c.findings.push(Finding { kind: "too_few".into(), message: "1 passed, 2 expected".into() });
        assert_eq!(mark(&c), Some('!'));
        let l = call_lines(&c);
        assert_eq!(l[0], "strict2  1 argument(s) → ⟨$self, %args{foo = \"dflt\", bar, baz?}⟩");
        assert_eq!(l[2], "too_few: 1 passed, 2 expected");
        c.site.callee = Callee::Method { name: "new".into(), invocant: Invocant::Class("Klass".into()) };
        c.site.argc = Arity { min: 0, max: None };
        c.spec = None;
        assert_eq!(call_lines(&c)[0], "Klass->new  0.. argument(s) → ⟨⟩");
    }
}
