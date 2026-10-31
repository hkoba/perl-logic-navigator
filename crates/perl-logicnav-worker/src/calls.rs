//! Calling into the program: `call_sub` and `eval_string`.
//!
//! Hand-rolled `ENTER / SAVETMPS / PUSHMARK / call_sv / FREETMPS / LEAVE`
//! (the pattern of PartialEval's `callback.rs`). Everything runs under
//! `G_EVAL`, so a `die` comes back as `error`; an `exit` does not: it
//! longjmps to `perl_run` (or ends the worker when nothing is running).

use libperl_rs::Perl;
use libperl_rs::{self as sys, thx};
use logicnav_protocol::{CallSubResult, EvalResult, PerlValue};

use crate::values;

/// `$@` if it is non-empty.
pub fn errsv(perl: &Perl) -> Option<String> {
    let sv = perl.get_sv("@", 0)?;
    let msg = sv.pv(perl);
    if msg.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(msg).into_owned())
    }
}

unsafe fn push_mark(my_perl: *mut sys::PerlInterpreter) {
    unsafe {
        let mpp = sys::PL_markstack_ptr_ptr!(my_perl);
        *mpp = (*mpp).add(1);
        let mut mp = *mpp;
        if mp == sys::PL_markstack_max!(my_perl) {
            thx::Perl_markstack_grow(my_perl);
            mp = *mpp;
        }
        *mp = sys::PL_stack_sp!(my_perl).offset_from(sys::PL_stack_base!(my_perl)) as sys::Stack_off_t;
    }
}

unsafe fn push_sv(my_perl: *mut sys::PerlInterpreter, sv: *mut sys::SV) {
    unsafe {
        let sp = sys::PL_stack_sp!(my_perl);
        if sp.add(1) > sys::PL_stack_max!(my_perl) {
            let base = sys::PL_stack_base!(my_perl);
            let n = sp.offset_from(base);
            thx::Perl_stack_grow(my_perl, sp, base.offset(n), 1);
        }
        let sp = sys::PL_stack_sp!(my_perl).add(1);
        *sp = sv;
        *sys::PL_stack_sp_ptr!(my_perl) = sp;
    }
}

/// Take `count` values off the stack, each through `describe` (they are
/// still alive: the caller's scope has not freed its temps yet).
unsafe fn pop_values(perl: &Perl, count: isize, mut describe: impl FnMut(*mut sys::SV) -> PerlValue) -> Vec<PerlValue> {
    let my_perl = perl.as_ptr();
    let mut out = Vec::with_capacity(count.max(0) as usize);
    unsafe {
        let sp = sys::PL_stack_sp!(my_perl);
        for i in (0..count).rev() {
            out.push(describe(*sp.offset(-i)));
        }
        if count > 0 {
            *sys::PL_stack_sp_ptr!(my_perl) = sp.offset(-count);
        }
    }
    out
}

/// `ENTER; SAVETMPS` … `FREETMPS; LEAVE` around a call into perl.
pub(crate) struct Scope(*mut sys::PerlInterpreter);

impl Scope {
    pub(crate) fn enter(my_perl: *mut sys::PerlInterpreter) -> Scope {
        unsafe {
            thx::Perl_push_scope(my_perl);
            thx::Perl_savetmps(my_perl);
        }
        Scope(my_perl)
    }

    /// `FREETMPS; LEAVE` — explicit, not in `Drop`: a longjmp through
    /// this frame must not run it.
    pub(crate) fn leave(self) {
        unsafe {
            if sys::PL_tmps_ix!(self.0) > sys::PL_tmps_floor!(self.0) {
                thx::Perl_free_tmps(self.0);
            }
            thx::Perl_pop_scope(self.0);
        }
        std::mem::forget(self);
    }
}

/// `eval` one expression to a mortal copy of its scalar value.
unsafe fn eval_arg(perl: &Perl, expr: &str) -> Result<*mut sys::SV, String> {
    let my_perl = perl.as_ptr();
    unsafe {
        let code = thx::Perl_newSVpvn(my_perl, expr.as_ptr() as *const _, expr.len());
        thx::Perl_sv_2mortal(my_perl, code);
        let n = thx::Perl_eval_sv(my_perl, code, sys::G_SCALAR as sys::I32);
        if let Some(e) = errsv(perl) {
            pop_values(perl, n, |_| PerlValue::Undef);
            return Err(e);
        }
        let sp = sys::PL_stack_sp!(my_perl);
        let v = if n >= 1 { *sp } else { libperl_rs::sv_undef_ptr(my_perl) };
        let copy = thx::Perl_newSVsv(my_perl, v);
        thx::Perl_sv_2mortal(my_perl, copy);
        if n > 0 {
            *sys::PL_stack_sp_ptr!(my_perl) = sp.offset(-n);
        }
        Ok(copy)
    }
}

/// Call `name` with `args` (perl expressions) in list context.
pub fn call_sub(perl: &Perl, name: &str, args: &[String]) -> Result<CallSubResult, String> {
    let cv = crate::perldb::find_cv(perl, name).ok_or_else(|| format!("no sub named {name}"))?;
    let my_perl = perl.as_ptr();
    let scope = Scope::enter(my_perl);
    let mut argv = Vec::with_capacity(args.len());
    for a in args {
        match unsafe { eval_arg(perl, a) } {
            Ok(sv) => argv.push(sv),
            Err(e) => {
                scope.leave();
                return Ok(CallSubResult {
                    values: Vec::new(),
                    error: Some(format!("argument `{a}`: {e}")),
                });
            }
        }
    }
    let result = unsafe {
        push_mark(my_perl);
        for sv in argv {
            push_sv(my_perl, sv);
        }
        let n = thx::Perl_call_sv(
            my_perl,
            cv.as_ptr() as *mut sys::SV,
            (sys::G_LIST | sys::G_EVAL) as sys::I32,
        );
        let error = errsv(perl);
        let values = pop_values(perl, n, |sv| values::describe(perl, sv, None));
        CallSubResult { values: values.iter().map(PerlValue::display).collect(), error }
    };
    scope.leave();
    Ok(result)
}

/// `eval` a string in list context. `describe` sees each returned SV
/// before the temps are freed (so it can take a count on a referent).
pub fn eval_string(perl: &Perl, code: &str, describe: impl FnMut(*mut sys::SV) -> PerlValue) -> EvalResult {
    let my_perl = perl.as_ptr();
    let scope = Scope::enter(my_perl);
    let result = unsafe {
        let sv = thx::Perl_newSVpvn(my_perl, code.as_ptr() as *const _, code.len());
        thx::Perl_sv_2mortal(my_perl, sv);
        let n = thx::Perl_eval_sv(my_perl, sv, sys::G_LIST as sys::I32);
        let error = errsv(perl);
        let values = pop_values(perl, n, describe);
        EvalResult { values, error }
    };
    scope.leave();
    result
}
