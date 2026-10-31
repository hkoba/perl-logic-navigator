//! Values of the program for the console: [`describe`] turns an SV into
//! a [`PerlValue`], keeping each referent alive under a handle so that
//! [`expand`] can list its elements later (the way a browser console
//! drills into an object).
//!
//! Nothing here may run perl code: a `die` in it would `longjmp` over
//! these frames (there is no JMPENV of ours; at a stop it would land in
//! `perl_run` and the nested serve loop would never return). So this
//! module reads flags and bodies only — no `sv_2pv` on a reference
//! (overloaded `""`), no `av_fetch` / `hv_iternext` on a tied container,
//! no `newSVsv` (get-magic on the source). Tied scalars are shown as
//! such; other get-magic (`$1`, `$!`) is core and cannot die.

use std::collections::HashMap;
use std::ffi::{CStr, c_int, c_void};

use libperl_rs::{Perl, Sv, SvKind, svtype};
use libperl_rs::{self as sys, thx};
use logicnav_protocol::{ExpandResult, ExpandValueParams, PerlValue, ValueEntry};

use crate::calls::Scope;
use crate::index::Index;

/// Elements shown in a container's preview.
const PREVIEW_ELEMS: usize = 5;
/// Characters of a preview line.
const PREVIEW_CHARS: usize = 200;
/// Characters of a string value.
const STR_CHARS: usize = 2000;

/// The referents handed out to the GUI, each holding one reference
/// count until released. No `Drop`: the interpreter must still exist
/// when the counts are given back, so the session releases explicitly.
#[derive(Default)]
pub struct ValueTable {
    handles: HashMap<u64, *mut sys::SV>,
    next: u64,
}

impl ValueTable {
    fn register(&mut self, referent: *mut sys::SV) -> u64 {
        unsafe { libperl_rs::sv_refcnt_inc(referent) };
        self.next += 1;
        self.handles.insert(self.next, referent);
        self.next
    }

    pub fn get(&self, handle: u64) -> Option<*mut sys::SV> {
        self.handles.get(&handle).copied()
    }

    /// Give the counts back (which may run `DESTROY`: perl guards that
    /// with its own eval).
    pub fn release(&mut self, perl: &Perl, handles: &[u64]) {
        let my_perl = perl.as_ptr();
        let scope = Scope::enter(my_perl);
        for h in handles {
            if let Some(p) = self.handles.remove(h) {
                unsafe { sys::SvREFCNT_dec(my_perl, p as *mut c_void) };
            }
        }
        scope.leave();
    }

    pub fn release_all(&mut self, perl: &Perl) {
        let all: Vec<u64> = self.handles.keys().copied().collect();
        self.release(perl, &all);
    }
}

/// Where references get their handles; `None` describes without
/// keeping anything (`call_sub` results, internal evals).
pub struct Registry<'a> {
    pub table: &'a mut ValueTable,
    pub index: &'a mut Index,
}

/// Describe the SV `p` (null = undef). With a registry, references get
/// handles; without, they are described as text.
pub fn describe(perl: &Perl, p: *mut sys::SV, mut reg: Option<&mut Registry>) -> PerlValue {
    if p.is_null() {
        return PerlValue::Undef;
    }
    unsafe {
        if sys::SvROK(p) != 0 {
            let r = sys::SvRV(p);
            return match reg.as_deref_mut() {
                Some(reg) => describe_ref(perl, r, reg),
                None => PerlValue::Other { text: ref_text(perl, r) },
            };
        }
    }
    scalar(perl, p)
}

/// A reference without a handle: `Foo=HASH(0x…) {…}`.
fn ref_text(perl: &Perl, r: *mut sys::SV) -> String {
    let name = ref_name(perl, r);
    let preview = preview(perl, r, None);
    if preview.is_empty() { name } else { format!("{name} {preview}") }
}

/// `Class=TYPE(0xaddr)`, as perl stringifies a reference.
fn ref_name(perl: &Perl, r: *mut sys::SV) -> String {
    let addr = r as usize;
    match class_of(r) {
        Some(c) => format!("{c}={}({addr:#x})", reftype(perl, r)),
        None => format!("{}({addr:#x})", reftype(perl, r)),
    }
}

fn reftype(perl: &Perl, r: *mut sys::SV) -> String {
    unsafe {
        let p = thx::Perl_sv_reftype(perl.as_ptr(), r, 0);
        if p.is_null() { "?".into() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
    }
}

/// The class of a blessed referent.
fn class_of(r: *mut sys::SV) -> Option<String> {
    unsafe {
        if sys::SvOBJECT(r) == 0 {
            return None;
        }
        // SvSTASH is valid on blessed bodies only
        let stash = sys::SvSTASH(r);
        if stash.is_null() {
            return None;
        }
        let name = sys::HvNAME(stash);
        if name.is_null() { None } else { Some(CStr::from_ptr(name).to_string_lossy().into_owned()) }
    }
}

/// A non-reference scalar.
fn scalar(perl: &Perl, p: *mut sys::SV) -> PerlValue {
    let sv = unsafe { Sv::from_raw_unchecked(p) };
    unsafe {
        match sv.kind() {
            SvKind::Glob(gv) => {
                return PerlValue::Other { text: format!("*{}", gv.qualified_name().unwrap_or_default()) };
            }
            SvKind::Array(_) => return PerlValue::Other { text: "ARRAY".into() },
            SvKind::Hash(_) => return PerlValue::Other { text: "HASH".into() },
            SvKind::Code(_) => return PerlValue::Other { text: "CODE".into() },
            SvKind::Regexp(_) => return PerlValue::Other { text: regexp_text(p) },
            SvKind::Other(t, _) => return PerlValue::Other { text: format!("{t:?}") },
            SvKind::Scalar(_) | SvKind::Ref(_) => {}
        }
        if sys::SvGMAGICAL(p) != 0 {
            if !sys::SvTIED_mg(p, b'q' as c_int).is_null() {
                return PerlValue::Other { text: "tied SCALAR".into() };
            }
            // core get-magic ($1, $!, pos): fetch, cannot die
            let _ = sv.pv(perl);
        }
        if sys::SvOK(p) == 0 {
            return PerlValue::Undef;
        }
        if sys::SvIOK(p) != 0 && sys::SvPOK(p) == 0 {
            let text = if sys::SvUOK(p) { sys::SvUVX(p).to_string() } else { sys::SvIVX(p).to_string() };
            return PerlValue::Num { text };
        }
        if sys::SvNOK(p) != 0 && sys::SvPOK(p) == 0 {
            // perl's own %g formatting
            return PerlValue::Num { text: String::from_utf8_lossy(sv.pv(perl)).into_owned() };
        }
        if sys::SvPOK(p) != 0 {
            let bytes = std::slice::from_raw_parts(sys::SvPVX_const(p) as *const u8, sys::SvCUR(p));
            let text = decode(bytes, sys::SvUTF8(p) != 0);
            return PerlValue::Str { text: clip(&text, STR_CHARS) };
        }
        PerlValue::Other { text: String::from_utf8_lossy(sv.pv(perl)).into_owned() }
    }
}

fn decode(bytes: &[u8], utf8: bool) -> String {
    if utf8 { String::from_utf8_lossy(bytes).into_owned() } else { bytes.iter().map(|&b| b as char).collect() }
}

/// `text` cut to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}… ({} chars)", &text[..i], text.chars().count()),
        None => text.to_string(),
    }
}

/// The referent `r` of a reference, with a handle.
fn describe_ref(perl: &Perl, r: *mut sys::SV, reg: &mut Registry) -> PerlValue {
    let handle = reg.table.register(r);
    let sv = unsafe { Sv::from_raw_unchecked(r) };
    let len = unsafe {
        match sv.kind() {
            SvKind::Array(_) if sys::SvRMAGICAL(r) == 0 => Some((sys::AvFILLp(r as *const sys::AV) + 1).max(0) as usize),
            SvKind::Hash(_) if sys::SvRMAGICAL(r) == 0 => Some(sys::HvUSEDKEYS(perl.as_ptr(), r)),
            _ => None,
        }
    };
    let sub_ref = match sv.kind() {
        SvKind::Code(cv) => crate::perldb::describe_cv(perl, reg.index, cv).0,
        _ => None,
    };
    PerlValue::Ref {
        handle,
        addr: r as usize as u64,
        reftype: reftype(perl, r),
        class: class_of(r),
        len,
        preview: preview(perl, r, Some(reg)),
        sub_ref,
    }
}

/// One line of the referent's contents.
fn preview(perl: &Perl, r: *mut sys::SV, reg: Option<&mut Registry>) -> String {
    let my_perl = perl.as_ptr();
    let sv = unsafe { Sv::from_raw_unchecked(r) };
    let text = unsafe {
        match sv.kind() {
            SvKind::Array(av) => {
                if sys::SvRMAGICAL(r) != 0 {
                    "tied ARRAY".to_string()
                } else {
                    let n = (sys::AvFILLp(av.as_ptr()) + 1).max(0) as usize;
                    let mut parts: Vec<String> = (0..n.min(PREVIEW_ELEMS))
                        .map(|i| {
                            let pp = thx::Perl_av_fetch(my_perl, av.as_ptr(), i as isize, 0);
                            short(perl, if pp.is_null() { std::ptr::null_mut() } else { *pp })
                        })
                        .collect();
                    if n > PREVIEW_ELEMS {
                        parts.push("…".into());
                    }
                    format!("[{}]", parts.join(", "))
                }
            }
            SvKind::Hash(hv) => {
                if sys::SvRMAGICAL(r) != 0 {
                    "tied HASH".to_string()
                } else {
                    let entries = hash_entries(perl, hv.as_ptr());
                    let mut parts: Vec<String> = entries
                        .iter()
                        .take(PREVIEW_ELEMS)
                        .map(|(k, v)| format!("{}: {}", key_text(k), short(perl, *v)))
                        .collect();
                    if entries.len() > PREVIEW_ELEMS {
                        parts.push("…".into());
                    }
                    format!("{{{}}}", parts.join(", "))
                }
            }
            SvKind::Code(cv) => {
                let mut index = Index::default();
                let index = match reg {
                    Some(reg) => &mut *reg.index,
                    None => &mut index,
                };
                let (sub_ref, name) = crate::perldb::describe_cv(perl, index, cv);
                let named = matches!(sub_ref, Some(logicnav_protocol::SubRef::Named { .. }));
                if cv.is_xsub() {
                    format!("{name} (xsub)")
                } else if named {
                    match (cv.file(), inspect_capture::cv_lines(perl, cv)) {
                        (Some(f), Some((a, b))) => format!("{name} ({}:{a}-{b})", basename(&f)),
                        (Some(f), None) => format!("{name} ({})", basename(&f)),
                        _ => name,
                    }
                } else {
                    name
                }
            }
            SvKind::Glob(gv) => format!("*{}", gv.qualified_name().unwrap_or_default()),
            SvKind::Regexp(_) => regexp_text(r),
            // a reference to a reference: `\\1`
            SvKind::Ref(inner) => format!("\\\\{}", short(perl, inner.as_ptr())),
            SvKind::Scalar(_) => format!("\\{}", short(perl, r)),
            SvKind::Other(t, _) => {
                if t == svtype::SVt_PVIO {
                    let fp = sys::IoIFP(r);
                    if fp.is_null() { "closed".into() } else { format!("fileno {}", sys::PerlIO_fileno(my_perl, fp)) }
                } else {
                    String::new()
                }
            }
        }
    };
    clip_preview(&text)
}

fn clip_preview(text: &str) -> String {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A value inside a preview: scalars quoted, references by shape.
fn short(perl: &Perl, p: *mut sys::SV) -> String {
    if p.is_null() {
        return "undef".into();
    }
    unsafe {
        if sys::SvROK(p) != 0 {
            let r = sys::SvRV(p);
            let shape = match Sv::from_raw_unchecked(r).kind() {
                SvKind::Array(_) => "[…]",
                SvKind::Hash(_) => "{…}",
                SvKind::Code(_) => "sub {...}",
                SvKind::Glob(_) => "*…",
                SvKind::Regexp(_) => "qr/…/",
                SvKind::Ref(_) | SvKind::Scalar(_) => "\\…",
                SvKind::Other(_, _) => "…",
            };
            return match class_of(r) {
                Some(c) => format!("{c} {shape}"),
                None => shape.into(),
            };
        }
    }
    match scalar(perl, p) {
        PerlValue::Undef => "undef".into(),
        PerlValue::Num { text } => text,
        PerlValue::Str { text } => quote(&text, 40),
        PerlValue::Other { text } => text,
        PerlValue::Ref { .. } => unreachable!(),
    }
}

/// `"text"` with escapes, cut to `max` characters.
fn quote(text: &str, max: usize) -> String {
    let mut out = String::from("\"");
    for (n, c) in text.chars().enumerate() {
        if n == max {
            out.push('…');
            break;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\x{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A hash key as a preview shows it: bare when it looks like an
/// identifier, quoted otherwise.
fn key_text(k: &str) -> String {
    let bare = !k.is_empty()
        && k.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !k.chars().next().is_some_and(|c| c.is_ascii_digit());
    if bare { k.to_string() } else { quote(k, 40) }
}

/// `qr//` as perl prints it, `(?^i:x)`.
fn regexp_text(rx: *mut sys::SV) -> String {
    unsafe {
        let p = sys::RX_WRAPPED(rx);
        if p.is_null() {
            return "qr//".into();
        }
        let bytes = std::slice::from_raw_parts(p as *const u8, sys::RX_WRAPLEN(rx));
        decode(bytes, sys::SvUTF8(rx) != 0)
    }
}

/// The entries of a plain (not tied) hash, keys in byte order. The
/// hash's own `each` iterator is left as it was.
unsafe fn hash_entries(perl: &Perl, hv: *mut sys::HV) -> Vec<(String, *mut sys::SV)> {
    let my_perl = perl.as_ptr();
    let mut out: Vec<(Vec<u8>, bool, *mut sys::SV)> = Vec::new();
    unsafe {
        let riter = *thx::Perl_hv_riter_p(my_perl, hv);
        let eiter = *thx::Perl_hv_eiter_p(my_perl, hv);
        thx::Perl_hv_iterinit(my_perl, hv);
        loop {
            let he = thx::Perl_hv_iternext(my_perl, hv);
            if he.is_null() {
                break;
            }
            let klen = sys::HeKLEN(he);
            if klen < 0 {
                // an SV key: only magical hashes have those
                continue;
            }
            let key = std::slice::from_raw_parts(sys::HeKEY(he) as *const u8, klen as usize).to_vec();
            out.push((key, sys::HeKUTF8(he) != 0, sys::HeVAL(he)));
        }
        thx::Perl_hv_riter_set(my_perl, hv, riter);
        thx::Perl_hv_eiter_set(my_perl, hv, eiter);
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(k, utf8, v)| (decode(&k, utf8), v)).collect()
}

/// One page of the elements of the referent behind `p.handle`.
pub fn expand(perl: &Perl, reg: &mut Registry, p: &ExpandValueParams) -> Result<ExpandResult, String> {
    let r = reg.table.get(p.handle).ok_or_else(|| format!("unknown value handle {}", p.handle))?;
    let my_perl = perl.as_ptr();
    let scope = Scope::enter(my_perl);
    let result = unsafe { expand_referent(perl, reg, r, p.offset, p.limit) };
    scope.leave();
    result
}

unsafe fn expand_referent(
    perl: &Perl,
    reg: &mut Registry,
    r: *mut sys::SV,
    offset: usize,
    limit: usize,
) -> Result<ExpandResult, String> {
    let my_perl = perl.as_ptr();
    let sv = unsafe { Sv::from_raw_unchecked(r) };
    let page = |total: usize| offset.min(total)..(offset.saturating_add(limit)).min(total);
    unsafe {
        match sv.kind() {
            SvKind::Array(av) => {
                if sys::SvRMAGICAL(r) != 0 {
                    return Err("a tied array is not listed".into());
                }
                let total = (sys::AvFILLp(av.as_ptr()) + 1).max(0) as usize;
                let entries = page(total)
                    .map(|i| {
                        let pp = thx::Perl_av_fetch(my_perl, av.as_ptr(), i as isize, 0);
                        let v = if pp.is_null() { std::ptr::null_mut() } else { *pp };
                        ValueEntry { key: i.to_string(), value: describe(perl, v, Some(reg)) }
                    })
                    .collect();
                Ok(ExpandResult { entries, total })
            }
            SvKind::Hash(hv) => {
                if sys::SvRMAGICAL(r) != 0 {
                    return Err("a tied hash is not listed".into());
                }
                let all = hash_entries(perl, hv.as_ptr());
                let total = all.len();
                let entries = all[page(total)]
                    .iter()
                    .map(|(k, v)| ValueEntry { key: k.clone(), value: describe(perl, *v, Some(reg)) })
                    .collect();
                Ok(ExpandResult { entries, total })
            }
            SvKind::Scalar(_) | SvKind::Ref(_) => {
                let entries = if offset == 0 && limit > 0 {
                    vec![ValueEntry { key: "$$".into(), value: describe(perl, r, Some(reg)) }]
                } else {
                    Vec::new()
                };
                Ok(ExpandResult { entries, total: 1 })
            }
            SvKind::Glob(gv) => {
                let g = gv.as_ptr();
                if sys::GvGP(g).is_null() {
                    return Ok(ExpandResult { entries: Vec::new(), total: 0 });
                }
                let slots: [(&str, *mut sys::SV); 5] = [
                    ("SCALAR", sys::GvSV(g)),
                    ("ARRAY", sys::GvAV(g) as *mut sys::SV),
                    ("HASH", sys::GvHV(g) as *mut sys::SV),
                    ("CODE", sys::GvCV(g) as *mut sys::SV),
                    ("IO", sys::GvIOp(g) as *mut sys::SV),
                ];
                let all: Vec<ValueEntry> = slots
                    .into_iter()
                    .filter(|(_, p)| !p.is_null())
                    .map(|(k, p)| ValueEntry { key: k.into(), value: describe_ref(perl, p, reg) })
                    .collect();
                let total = all.len();
                let entries = all.into_iter().skip(offset).take(limit).collect();
                Ok(ExpandResult { entries, total })
            }
            SvKind::Code(_) => Err("a CODE reference has no elements".into()),
            SvKind::Regexp(_) => Err("a REGEXP has no elements".into()),
            SvKind::Other(_, _) => Err(format!("a {} has no elements", reftype(perl, r))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_and_clipping() {
        assert_eq!(quote("a\"b\\c\n", 40), r#""a\"b\\c\n""#);
        assert_eq!(quote("abcdef", 3), "\"abc…\"");
        assert_eq!(quote("\u{1}", 40), "\"\\x{1}\"");
        assert_eq!(key_text("abc_1"), "abc_1");
        assert_eq!(key_text("1a"), "\"1a\"");
        assert_eq!(key_text("a b"), "\"a b\"");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "abc… (4 chars)");
        assert_eq!(decode(b"\xe9", false), "é");
        assert_eq!(decode("é".as_bytes(), true), "é");
        assert_eq!(basename("/a/b/c.pl"), "c.pl");
    }
}
