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
    /// The sub (or main) whose tree holds the `anoncode` constant.
    #[allow(dead_code)]
    pub parent: SubRef,
}

#[derive(Default)]
pub struct Index {
    pub subs: Vec<SubInfo>,
    pub anon: HashMap<usize, AnonEntry>,
}

impl Index {
    pub fn refresh(&mut self, perl: &Perl) {
        self.subs = subs::list_subs(perl);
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
                        parent: parent.clone(),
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
            SubRef::Named { name } => subs::find_cv(perl, name)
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
