//! The worker's table of subs: named subs from the symbol table and the
//! anonymous subs met while capturing, so that `SubRef`s from the GUI can
//! be turned back into live CVs.

use std::collections::HashMap;

use inspect_capture::subs::{self, SubInfo};
use libperl_rs::{Cv, Perl};
use logicnav_protocol::{self as proto, SubRef};

pub struct AnonEntry {
    pub cv: Cv,
    pub file: Option<String>,
    pub lines: Option<(u32, u32)>,
    /// The sub (or main) whose tree holds the `anoncode` constant, when
    /// the sub was met while capturing (not when met on the call stack).
    #[allow(dead_code)]
    pub parent: Option<SubRef>,
}

#[derive(Default)]
pub struct Index {
    pub subs: Vec<SubInfo>,
    pub anon: HashMap<usize, AnonEntry>,
    /// CVs whose stash slot has been made a glob (`ensure_globs`).
    globbed: std::collections::HashSet<usize>,
}

/// The worker's own `DB::DB` is not a sub of the program.
fn is_debugger_hook(s: &SubInfo) -> bool {
    s.package == "DB" && s.name == "DB"
}

impl Index {
    pub fn refresh(&mut self, perl: &Perl) {
        self.subs = subs::list_subs(perl);
        self.ensure_globs(perl);
    }

    /// Give every listed sub a glob. perl keeps a sub declared with `sub
    /// name {}` as a bare code ref in its stash until something asks for
    /// the glob, and a call compiled while the slot is bare holds that
    /// ref instead of a `gv` with a name: the op tree then says `<gv>`
    /// where it should say the callee. Fetching the glob (`get_cv`)
    /// upgrades the slot in place, so the same op reads as the name
    /// afterwards. Done once per CV.
    fn ensure_globs(&mut self, perl: &Perl) {
        for s in &self.subs {
            if s.home.is_none() && self.globbed.insert(s.cv_addr) {
                subs::find_cv(perl, &s.qualified_name());
            }
        }
    }

    /// Re-list the subs; what changed since the previous listing, if
    /// anything (subs defined by code run since, e.g. string evals).
    pub fn refresh_diff(&mut self, perl: &Perl) -> Option<(Vec<proto::SubInfo>, Vec<SubRef>)> {
        let old = std::mem::take(&mut self.subs);
        self.subs = subs::list_subs(perl);
        self.ensure_globs(perl);
        let key = |s: &SubInfo| (s.qualified_name(), s.cv_addr);
        let old_keys: std::collections::HashSet<_> = old.iter().map(key).collect();
        let new_keys: std::collections::HashSet<_> = self.subs.iter().map(key).collect();
        // an import / alias of a sub listed under its own name is not news
        let canonical: std::collections::HashSet<usize> =
            self.subs.iter().filter(|s| s.home.is_none()).map(|s| s.cv_addr).collect();
        let added: Vec<proto::SubInfo> = self
            .subs
            .iter()
            .filter(|s| !old_keys.contains(&key(s)) && !is_debugger_hook(s))
            .filter(|s| s.home.is_none() || !canonical.contains(&s.cv_addr))
            .map(Index::sub_info)
            .collect();
        let removed: Vec<SubRef> = old
            .iter()
            .filter(|s| !new_keys.contains(&key(s)) && !is_debugger_hook(s))
            .map(|s| SubRef::Named {
                name: s.qualified_name(),
            })
            .collect();
        if added.is_empty() && removed.is_empty() {
            None
        } else {
            Some((added, removed))
        }
    }

    /// The subs of `file` (all when `None`), one entry per CV: a sub
    /// imported into other packages is listed once, under its own name.
    pub fn unique_subs(&self, file: Option<&str>) -> Vec<&SubInfo> {
        let mut out: Vec<&SubInfo> = Vec::new();
        let mut seen: HashMap<usize, usize> = HashMap::new();
        for s in &self.subs {
            if is_debugger_hook(s) || file.is_some_and(|f| s.file.as_deref() != Some(f)) {
                continue;
            }
            match seen.get(&s.cv_addr) {
                None => {
                    seen.insert(s.cv_addr, out.len());
                    out.push(s);
                }
                Some(&i) if out[i].home.is_some() && s.home.is_none() => out[i] = s,
                Some(_) => {}
            }
        }
        out
    }

    /// Remember an anonymous sub met on the call stack.
    pub fn remember_anon(&mut self, cv: Cv, file: Option<String>, lines: Option<(u32, u32)>) {
        self.anon.entry(cv.as_ptr() as usize).or_insert(AnonEntry {
            cv,
            file,
            lines,
            parent: None,
        });
    }

    pub fn sub_info(s: &SubInfo) -> proto::SubInfo {
        proto::SubInfo {
            sub_ref: SubRef::Named {
                name: s.qualified_name(),
            },
            package: s.package.clone(),
            name: s.name.clone(),
            file: s.file.clone(),
            lines: s.lines,
            xsub: s.xsub,
            home: s.home.as_ref().map(|h| (h.package.clone(), h.name.clone())),
        }
    }

    /// Remember the anonymous subs found in a captured tree; returns
    /// their refs in `anon_subs` order.
    pub fn register_anons(
        &mut self,
        parent: &SubRef,
        captured: &inspect_capture::Captured,
    ) -> Vec<(u32, SubRef)> {
        captured
            .anon_cvs
            .iter()
            .zip(captured.ir.anon_subs.iter())
            .map(|((node_id, cv), info)| {
                let addr = cv.as_ptr() as usize;
                self.anon.insert(
                    addr,
                    AnonEntry {
                        cv: *cv,
                        file: info.file.clone(),
                        lines: info.lines,
                        parent: Some(parent.clone()),
                    },
                );
                (
                    *node_id,
                    SubRef::Cv {
                        addr: addr as u64,
                    },
                )
            })
            .collect()
    }

    /// The live CV of a ref (`Main` has none: it is captured differently).
    pub fn resolve(&self, perl: &Perl, r: &SubRef) -> Result<Option<Cv>, String> {
        match r {
            SubRef::Main => Ok(None),
            // the listing first: `get_cv` cannot see subs whose stash slot
            // is a bare code ref (constants, some imports)
            SubRef::Named { name } => self
                .subs
                .iter()
                .find(|s| s.qualified_name() == *name)
                .map(|s| s.cv)
                .or_else(|| subs::find_cv(perl, name))
                .map(Some)
                .ok_or_else(|| format!("no sub named {name}")),
            SubRef::Cv { addr } => self
                .anon
                .get(&(*addr as usize))
                .map(|e| Some(e.cv))
                .ok_or_else(|| format!("unknown anonymous sub {addr:#x}")),
        }
    }

    /// The innermost sub of `file` whose lines cover `lo..=hi` (named or
    /// anonymous); else the innermost one intersecting it.
    pub fn target_for(&self, file: &str, lo: u32, hi: u32) -> Option<(SubRef, String)> {
        let mut best: Option<(u32, SubRef, String)> = None;
        let mut consider = |span: (u32, u32), r: SubRef, name: String, rank: u32| {
            let width = span.1 - span.0;
            let key = rank * 1_000_000 + width.min(999_999);
            if best.as_ref().is_none_or(|(k, _, _)| key < *k) {
                best = Some((key, r, name));
            }
        };
        for s in &self.subs {
            if s.file.as_deref() != Some(file) {
                continue;
            }
            let Some(span) = s.lines else { continue };
            let r = SubRef::Named {
                name: s.qualified_name(),
            };
            if span.0 <= lo && hi <= span.1 {
                consider(span, r, s.qualified_name(), 0);
            } else if span.0 <= hi && lo <= span.1 {
                consider(span, r, s.qualified_name(), 1);
            }
        }
        for (addr, e) in &self.anon {
            if e.file.as_deref() != Some(file) {
                continue;
            }
            let Some(span) = e.lines else { continue };
            let r = SubRef::Cv {
                addr: *addr as u64,
            };
            let name = format!("sub {{...}} at {file}:{}", span.0);
            if span.0 <= lo && hi <= span.1 {
                consider(span, r, name, 0);
            } else if span.0 <= hi && lo <= span.1 {
                consider(span, r, name, 1);
            }
        }
        best.map(|(_, r, n)| (r, n))
    }
}
