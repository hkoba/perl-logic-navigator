//! Argument specs and call checks served with `sub_ir`: how the sub takes
//! its arguments (`inspect_core::passes::argspec`, with the configured
//! helpers run symbolically) and, for every call its body makes, the
//! callee's spec and what does not fit (`passes::check`).

use std::collections::HashMap;

use inspect_capture::symsrc::PerlSource;
use inspect_capture::{packages, subs};
use inspect_core::ir::SubIr;
use inspect_core::passes::callsites::{self, Callee, Invocant};
use inspect_core::passes::symexec::Limits;
use inspect_core::passes::{argspec, check};
use libperl_rs::Perl;
use logicnav_protocol::{ArgSpec, CallCheck, SubRef};

use crate::index::Index;

/// The argument spec of `ir`, with the bodies of `helpers` (and of the
/// subs of their packages) inlined.
pub fn arg_spec(perl: &Perl, ir: &SubIr, helpers: &[String]) -> ArgSpec {
    let src = PerlSource::new(perl, helpers);
    argspec::analyze_args_with(ir, &src, &Limits::default())
}

/// Every call in `ir`, each checked against its callee's spec when the
/// callee is a perl sub that can be found: a named sub by its name, a
/// method through the MRO of its class (`$self->m` is looked up in the
/// sub's own package, `SUPER::m` in its parents).
pub fn call_checks(perl: &Perl, index: &Index, ir: &SubIr, helpers: &[String]) -> Vec<CallCheck> {
    let src = PerlSource::new(perl, helpers);
    let limits = Limits::default();
    let pkg = ir.package.as_deref().unwrap_or("main");
    // by qualified name: a sub called several times is analyzed once
    let mut found: HashMap<String, Option<Option<ArgSpec>>> = HashMap::new();
    callsites::call_sites(ir)
        .into_iter()
        .map(|site| {
            let (name, is_method) = match &site.callee {
                Callee::Named { name } => (Some(name.clone()), false),
                Callee::Method { name, invocant } => {
                    let class = match invocant {
                        Invocant::Class(c) => c.as_str(),
                        Invocant::SelfVar(_) | Invocant::Expr(_) => pkg,
                    };
                    (resolve_method(perl, class, name, false), true)
                }
                Callee::Super { name } => (resolve_method(perl, pkg, name, true), true),
                Callee::Dynamic(_) => (None, false),
            };
            let hit = name.and_then(|n| {
                let spec = found
                    .entry(n.clone())
                    .or_insert_with(|| callee_spec(perl, index, &n, &src, &limits))
                    .clone()?;
                Some((SubRef::Named { name: n }, spec))
            });
            let (target, spec) = match hit {
                Some((t, s)) => (Some(t), s),
                None => (None, None),
            };
            let findings = spec
                .as_ref()
                .map(|s| check::check_call(s, &site, is_method))
                .unwrap_or_default();
            CallCheck {
                site,
                target,
                spec,
                findings,
            }
        })
        .collect()
}

/// `Some(spec)` for a perl sub, `Some(None)` for an XSUB (no body to
/// read), `None` when no sub of that name exists.
fn callee_spec(
    perl: &Perl,
    index: &Index,
    name: &str,
    src: &PerlSource,
    limits: &Limits,
) -> Option<Option<ArgSpec>> {
    let cv = index
        .resolve(perl, &SubRef::Named { name: name.to_string() })
        .ok()
        .flatten()?;
    if cv.is_xsub() {
        return Some(None);
    }
    let ir = inspect_capture::capture_sub(perl, cv).ok()?;
    Some(Some(argspec::analyze_args_with(&ir, src, limits)))
}

/// The qualified name of the sub `class->name` resolves to, through the
/// class's linear MRO (then `UNIVERSAL`); `parents_only` skips the class
/// itself (`SUPER::name`).
fn resolve_method(perl: &Perl, class: &str, name: &str, parents_only: bool) -> Option<String> {
    let mut linear = packages::inheritance(perl, class)
        .map(|i| i.linear_isa)
        .unwrap_or_else(|| vec![class.to_string()]);
    linear.push("UNIVERSAL".into());
    linear
        .iter()
        .skip(usize::from(parents_only))
        .map(|p| format!("{p}::{name}"))
        .find(|q| subs::find_cv(perl, q).is_some())
}
