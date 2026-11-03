//! The debugger half of the worker: a Rust `DB::DB`, breakpoints, stepping
//! and the call stack.
//!
//! The program is compiled with `PERLDBf_LINE`, so every statement is a
//! `dbstate` op. `pp_dbstate` calls `DB::DB` only when the op carries the
//! breakpoint flag (`OPf_SPECIAL`, what `%DB::dbline` magic sets) or
//! `$DB::single` / `$DB::signal` / `$DB::trace` is set, so an idle
//! debugger costs nothing per statement.
//!
//! `DB::DB` here is an XSUB registered after `perl_parse` (replacing the
//! empty stub from the worker's `PERL5DB` preamble). It reaches the
//! [`Session`] through a thread-local raw pointer: the session's own
//! frames are below us on the C stack (inside `perl_run`), and perl may
//! `longjmp` through all of it on `exit`, so nothing with a destructor
//! that matters may live in these frames.

#![allow(non_snake_case)] // `DB`: the trampoline keeps the perl-side name

use std::cell::Cell;
use std::ffi::{CStr, CString};
use std::mem::ManuallyDrop;

use inspect_capture::subs;
use libperl_rs::{Cop, Cv, Perl, perl_call, xs_sub};
use libperl_rs::{self as sys, thx};
use logicnav_protocol::{StackFrame, SubRef};

use crate::index::Index;
use crate::session::Session;

thread_local! {
    /// The session the hooks report to (set by [`install`]; the session
    /// lives in `main`'s frame for the life of the process).
    static SESSION: Cell<*mut Session> = const { Cell::new(std::ptr::null_mut()) };
    /// Inside `perl_run`: only then is a statement a possible stop.
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    /// Set while a stop is being served: statements executed by
    /// `eval_string` / `call_sub` at a stop re-enter `DB::DB` and must
    /// not nest another stop.
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// The `PL_check[OP_LEAVEEVAL]` entry [`ck_leaveeval`] replaced.
    static NEXT_CK_LEAVEEVAL: Cell<sys::Perl_check_t> = const { Cell::new(None) };
}

pub fn set_running(on: bool) {
    RUNNING.set(on);
    BUSY.set(false);
}

/// Called by `pp_dbstate` (no arguments, `PUSHMARK` done by perl).
#[xs_sub]
fn DB(my_perl: &Perl) {
    if BUSY.get() || !RUNNING.get() {
        return;
    }
    let sess = SESSION.get();
    if sess.is_null() {
        return;
    }
    BUSY.set(true);
    // SAFETY: `SESSION` points at the session that owns this
    // interpreter; `RUNNING` is set by `Session::run_program` for the
    // duration of `perl_run`, whose frame is above the session's.
    unsafe { (*sess).on_dbstate(my_perl) };
    BUSY.set(false);
}

/// `PL_check[OP_LEAVEEVAL]`: `Perl_newPROG` builds this op once for every
/// compiled unit (a string eval, `eval_sv`, `require`, `do FILE`) after
/// every statement of the unit has its COP recorded in `@{"_<unit"}` and
/// before any of it runs. The right moment to place the breakpoints that
/// wait for the unit. Runs whatever the session is doing (compiling at a
/// stop, too), so it only touches the breakpoint tables: no requests, no
/// perl code.
unsafe extern "C" fn ck_leaveeval(my_perl: *mut sys::PerlInterpreter, o: *mut sys::OP) -> *mut sys::OP {
    let sess = SESSION.get();
    // SAFETY: see `DB`; `on_unit_compiled` reads perl state only.
    if !sess.is_null() && unsafe { (*sess).has_pending() } {
        let unit = _cstr(unsafe { thx::CopFILE(my_perl, sys::PL_compiling_ptr!(my_perl)) });
        let perl = ManuallyDrop::new(unsafe { Perl::from_raw_unchecked(my_perl) });
        unsafe { (*sess).on_unit_compiled(&perl, &unit) };
    }
    match NEXT_CK_LEAVEEVAL.get() {
        Some(next) => unsafe { next(my_perl, o) },
        None => o,
    }
}

/// Register the XS `DB::DB` and the compile hook (after `perl_parse`).
/// The preamble's stub is redefined silently: `WARN_REDEFINE` is off for
/// the one call.
pub fn install(perl: &Perl, session: *mut Session) {
    SESSION.set(session);
    let my_perl = perl.as_ptr();
    unsafe {
        let curcop = sys::PL_curcop!(my_perl);
        let saved = (*curcop).cop_warnings;
        (*curcop).cop_warnings = &raw mut sys::PL_WARN_NONE;
        perl_call!(
            my_perl,
            Perl_newXS(c"DB::DB".as_ptr(), Some(DB), c"perl-logicnav-worker".as_ptr())
        );
        (*curcop).cop_warnings = saved;
        NEXT_CK_LEAVEEVAL.with(|next| {
            thx::Perl_wrap_op_checker(my_perl, sys::opcode::OP_LEAVEEVAL as sys::Optype, Some(ck_leaveeval), next.as_ptr())
        });
    }
}

/// `$DB::single = v` (with its set-magic).
pub fn set_single(perl: &Perl, v: sys::IV) {
    let my_perl = perl.as_ptr();
    let sv = sys::PL_DBsingle!(my_perl);
    if !sv.is_null() {
        unsafe { thx::Perl_sv_setiv_mg(my_perl, sv, v) };
    }
}

pub fn single(perl: &Perl) -> sys::IV {
    let my_perl = perl.as_ptr();
    let sv = sys::PL_DBsingle!(my_perl);
    if sv.is_null() {
        return 0;
    }
    unsafe { sys::SvIV(my_perl, sv) }
}

/// Flush perl's STDOUT / STDERR so the GUI's console is current at a stop.
pub fn flush_stdio(perl: &Perl) {
    let my_perl = perl.as_ptr();
    unsafe {
        thx::PerlIO_flush(my_perl, thx::PerlIO_stdout(my_perl));
        thx::PerlIO_flush(my_perl, thx::PerlIO_stderr(my_perl));
    }
}

/// The statement op of `line` in `file`, or of the next line with one:
/// `@{"_<file"}[line]` holds the COP's address (IOK) for lines that start
/// a statement.
pub fn line_cop(perl: &Perl, file: &str, line: u32) -> Option<(u32, *mut sys::OP)> {
    let name = CString::new(format!("main::_<{file}")).ok()?;
    let av = perl_call!(perl.as_ptr(), Perl_get_av(name.as_ptr(), 0));
    if av.is_null() {
        return None;
    }
    let av = unsafe { libperl_rs::Av::from_raw_unchecked(av) };
    let n = av.len(perl);
    for l in line.max(1) as usize..n {
        let Some(sv) = av.get(perl, l) else { continue };
        let p = sv.as_ptr();
        unsafe {
            if sys::SvIOK(p) != 0 {
                let addr = sys::SvIVX(p);
                if addr != 0 {
                    return Some((l as u32, addr as usize as *mut sys::OP));
                }
            }
        }
    }
    None
}

pub fn set_break_flag(op: *mut sys::OP, on: bool) {
    unsafe {
        if on {
            (*op).op_flags |= sys::OPf_SPECIAL as u8;
        } else {
            (*op).op_flags &= !(sys::OPf_SPECIAL as u8);
        }
    }
}

pub fn has_break_flag(op: *const sys::OP) -> bool {
    unsafe { (*op).op_flags as u32 & sys::OPf_SPECIAL != 0 }
}

/// Whether the statement op at `file:line` is still `op`: perl zeroes the
/// line's slot in `@{"_<file"}` when it frees the COP (an eval's code
/// goes when the eval's scope ends), so a mismatch means `op` is gone and
/// must not be written to.
pub fn cop_is_live(perl: &Perl, file: &str, line: u32, op: *const sys::OP) -> bool {
    line_cop(perl, file, line).is_some_and(|(l, o)| l == line && std::ptr::eq(o, op))
}

/// Where execution is: `PL_curcop` as (file, line).
pub fn current_position(perl: &Perl) -> (String, u32) {
    let cop = sys::PL_curcop!(perl.as_ptr());
    cop_position(cop)
}

fn cop_position(cop: *const sys::COP) -> (String, u32) {
    match Cop::from_raw(cop) {
        Some(c) => (c.file().unwrap_or_default(), c.line()),
        None => (String::new(), 0),
    }
}

/// Live sub frames, innermost first: the CV and the COP the frame is at
/// (`PL_curcop` for the innermost, the call site for the others). Eval
/// frames are reported with a null CV when they are `eval BLOCK`s.
struct Frame {
    kind: u32,
    cv: *mut sys::CV,
    cop: *const sys::COP,
}

fn frames(perl: &Perl) -> Vec<Frame> {
    let my_perl = perl.as_ptr();
    let mut out = Vec::new();
    unsafe {
        let mut cop: *const sys::COP = sys::PL_curcop!(my_perl);
        let mut si = sys::PL_curstackinfo!(my_perl);
        while !si.is_null() {
            let mut ix = (*si).si_cxix;
            while ix >= 0 {
                let cx = (*si).si_cxstack.offset(ix as isize);
                let blk = &(*cx).cx_u.cx_blk;
                let kind = blk.blku_type as u32 & sys::CXTYPEMASK;
                if kind == sys::CXt_SUB || kind == sys::CXt_EVAL || kind == sys::CXt_FORMAT {
                    let cv = match kind {
                        sys::CXt_EVAL => blk.blk_u.blku_eval.cv,
                        _ => blk.blk_u.blku_sub.cv,
                    };
                    out.push(Frame { kind, cv, cop });
                    cop = blk.blku_oldcop;
                }
                ix -= 1;
            }
            si = (*si).si_prev;
        }
        // the main program
        out.push(Frame {
            kind: u32::MAX,
            cv: std::ptr::null_mut(),
            cop,
        });
    }
    out
}

/// Number of sub frames on the context stack.
pub fn sub_depth(perl: &Perl) -> u32 {
    frames(perl)
        .iter()
        .filter(|f| f.kind == sys::CXt_SUB || f.kind == sys::CXt_FORMAT)
        .count() as u32
}

/// `SubRef` and display name of a CV; anonymous subs are added to the
/// index so the GUI can ask for their IR.
pub fn describe_cv(perl: &Perl, index: &mut Index, cv: Cv) -> (Option<SubRef>, String) {
    match cv.names(perl) {
        // `__ANON__[file:line]` under PERLDBf_NAMEANON
        Some((qualified, name)) if !name.starts_with("__ANON__") => {
            (Some(SubRef::Named { name: qualified.clone() }), qualified)
        }
        _ => {
            let addr = cv.as_ptr() as usize;
            let file = cv.file();
            let lines = inspect_capture::cv_lines(perl, cv);
            index.remember_anon(cv, file.clone(), lines);
            let at = match (&file, lines) {
                (Some(f), Some((l, _))) => format!(" at {f}:{l}"),
                (Some(f), None) => format!(" in {f}"),
                _ => String::new(),
            };
            (Some(SubRef::Cv { addr: addr as u64 }), format!("sub {{...}}{at}"))
        }
    }
}

/// The innermost sub (not eval) frame's CV.
pub fn current_cv(perl: &Perl) -> Option<Cv> {
    frames(perl)
        .into_iter()
        .find(|f| f.kind == sys::CXt_SUB || f.kind == sys::CXt_FORMAT)
        .and_then(|f| Cv::from_raw(f.cv))
}

pub fn stack(perl: &Perl, index: &mut Index) -> Vec<StackFrame> {
    let fr = frames(perl);
    let total_subs = fr
        .iter()
        .filter(|f| f.kind == sys::CXt_SUB || f.kind == sys::CXt_FORMAT)
        .count() as u32;
    let mut depth = total_subs;
    let mut out = Vec::new();
    for f in fr {
        let (file, line) = cop_position(f.cop);
        let (sub_ref, name) = if f.kind == u32::MAX {
            (None, "main".to_string())
        } else if f.kind == sys::CXt_EVAL {
            (None, "(eval)".to_string())
        } else {
            match Cv::from_raw(f.cv) {
                Some(cv) => describe_cv(perl, index, cv),
                None => (None, "?".to_string()),
            }
        };
        let is_sub = f.kind == sys::CXt_SUB || f.kind == sys::CXt_FORMAT;
        out.push(StackFrame {
            depth: if is_sub { depth } else { depth.min(total_subs) },
            name,
            sub_ref,
            file,
            line,
        });
        if is_sub {
            depth -= 1;
        }
    }
    out
}

/// A named sub's CV for `call_sub`.
pub fn find_cv(perl: &Perl, name: &str) -> Option<Cv> {
    subs::find_cv(perl, name)
}

fn _cstr(p: *const std::os::raw::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}
