//! Run guard.pl under the debugger over the control fd (fd 3), the way
//! the GUI does: breakpoints, stop events, stack, eval in the stopped
//! frame, call_sub, stepping, runtime-defined subs, exit.

mod common;

use common::Worker;
use logicnav_protocol::*;
use serde_json::Value;

fn named(n: &str) -> SubRef {
    SubRef::Named { name: n.into() }
}

#[test]
fn breakpoints_steps_and_evals() {
    let script = format!("{}/../../examples/perl/guard.pl", env!("CARGO_MANIFEST_DIR"));
    let mut w = Worker::start(&[&script, "1", "1"]);
    let _: HelloResult = w.ok(Call::Hello(HelloParams {
        protocol_version: PROTOCOL_VERSION,
    }));
    assert!(w.call(Call::Run).is_err(), "run before load");
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);
    assert!(w.call(Call::Continue).is_err(), "continue while not stopped");

    // a breakpoint on a line without a statement snaps to the next one
    let bp: BreakpointResult = w.ok(Call::SetBreakpoint(BreakpointParams {
        file: script.clone(),
        line: 12,
    }));
    assert_eq!(bp.line, 13, "`}}` on line 12 → `done();` on 13");
    w.ok::<Value>(Call::ClearBreakpoint(ClearBreakpointParams { id: bp.id }));
    assert!(w.call(Call::ClearBreakpoint(ClearBreakpointParams { id: bp.id })).is_err());
    let bp: BreakpointResult = w.ok(Call::SetBreakpoint(BreakpointParams {
        file: script.clone(),
        line: 10,
    }));
    assert_eq!(bp.line, 10);
    assert!(
        w.call(Call::SetBreakpoint(BreakpointParams {
            file: script.clone(),
            line: 999,
        }))
        .unwrap_err()
        .contains("no statement")
    );

    // run → breakpoint
    w.ok::<Value>(Call::Run);
    let s = w.stopped();
    assert_eq!(s.reason, StopReason::Breakpoint);
    assert_eq!(s.file, script);
    assert_eq!(s.line, 10);
    assert_eq!(s.depth, 1);
    assert_eq!(s.sub_ref, Some(named("main::classify")));
    assert!(w.call(Call::Run).is_err(), "run while stopped");

    let stack: Vec<StackFrame> = w.ok(Call::Stack);
    assert_eq!(stack.len(), 2, "{stack:?}");
    assert_eq!((stack[0].name.as_str(), stack[0].line, stack[0].depth), ("main::classify", 10, 1));
    assert_eq!(stack[0].sub_ref, Some(named("main::classify")));
    assert_eq!((stack[1].name.as_str(), stack[1].line, stack[1].depth), ("main", 26, 0));

    // eval in the stopped frame sees its lexicals
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams { code: "$y".into() }));
    assert_eq!(r.values, [PerlValue::Str { text: "1".into() }], "an argv string");
    assert_eq!(r.error, None);
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams {
        code: "($x + 1, undef)".into(),
    }));
    assert_eq!(r.values, [PerlValue::Num { text: "2".into() }, PerlValue::Undef]);
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams {
        code: "die qq(boom\\n)".into(),
    }));
    assert_eq!(r.error.as_deref(), Some("boom\n"));

    // call_sub while stopped (its own dbstate ops do not nest a stop)
    let r: CallSubResult = w.ok(Call::CallSub(CallSubParams {
        name: "main::classify".into(),
        args: vec!["0".into()],
    }));
    assert_eq!(r.values, ["none"]);
    let r: CallSubResult = w.ok(Call::CallSub(CallSubParams {
        name: "main::classify".into(),
        args: vec!["1 +".into()],
    }));
    assert!(r.error.as_deref().unwrap_or("").starts_with("argument `1 +`"), "{r:?}");
    assert!(w
        .call(Call::CallSub(CallSubParams {
            name: "main::nope".into(),
            args: vec![],
        }))
        .unwrap_err()
        .contains("no sub named"));

    // a sub defined at runtime is announced
    w.events.clear();
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams {
        code: "sub dyn { 42 } 1".into(),
    }));
    assert_eq!(r.values[0].display(), "1");
    let added = w.events.iter().find_map(|e| match e {
        EventKind::NewSubs { added, .. } => Some(added.clone()),
        _ => None,
    });
    let added = added.expect("new_subs event");
    let dyn_sub = added.iter().find(|s| s.name == "dyn").expect("main::dyn announced");
    assert!(dyn_sub.file.as_deref().unwrap_or("").starts_with("(eval "), "{dyn_sub:?}");
    let files: Vec<FileInfo> = w.ok(Call::Files);
    assert!(files.iter().any(|f| f.path.starts_with("(eval ") && f.has_source), "{files:?}");

    // step into note(), over its body back into classify, then over the return
    w.ok::<Value>(Call::StepLine);
    let s = w.stopped();
    assert_eq!((s.reason, s.line, s.depth), (StopReason::Step, 18, 2), "inside note()");
    assert_eq!(s.sub_ref, Some(named("main::note")));
    w.ok::<Value>(Call::StepOver);
    let s = w.stopped();
    assert_eq!((s.reason, s.line, s.depth), (StopReason::Step, 11, 1), "back in classify");
    w.ok::<Value>(Call::StepOver);
    let s = w.stopped();
    assert_eq!((s.reason, s.line, s.depth), (StopReason::Step, 27, 0), "back in main after the return");
    assert_eq!(s.sub_ref, None);

    // a breakpoint inside the anonymous sub
    let bp: BreakpointResult = w.ok(Call::SetBreakpoint(BreakpointParams {
        file: script.clone(),
        line: 23,
    }));
    assert_eq!(bp.line, 23);
    w.ok::<Value>(Call::Continue);
    let s = w.stopped();
    assert_eq!((s.reason, s.line, s.depth), (StopReason::Breakpoint, 23, 1));
    let anon = s.sub_ref.clone().expect("anon sub ref");
    assert!(matches!(anon, SubRef::Cv { .. }), "{anon:?}");
    let stack: Vec<StackFrame> = w.ok(Call::Stack);
    assert!(stack[0].name.starts_with("sub {...} at "), "{:?}", stack[0]);
    let ir: IrResult = w.ok(Call::SubIr(SubIrParams { sub_ref: anon, symexec_helpers: vec![] }));
    assert_eq!(ir.ir.lines, Some((22, 23)));
    // the program's output so far reached the pipe (flushed at the stop)
    let out = w.stdout_until(|o| o.contains("both\n"));
    assert!(out.contains("log: go\n") && out.contains("both\n"), "stdout so far: {out:?}");

    // run to the end
    w.ok::<Value>(Call::Continue);
    let code = loop {
        match w.event() {
            EventKind::Exited { code } => break code,
            EventKind::Log { .. } | EventKind::NewSubs { .. } => continue,
            other => panic!("expected exit, got {other:?}"),
        }
    };
    assert_eq!(code, 0);
    assert!(w.call(Call::Run).unwrap_err().contains("exited"));
    // the interpreter is still there for calls
    let r: EvalResult = w.ok(Call::EvalString(EvalStringParams { code: "dyn()".into() }));
    assert_eq!(r.values[0].display(), "42");

    assert_eq!(w.call(Call::Shutdown).unwrap(), Value::Null);
    let status = w.child.wait().expect("wait");
    assert!(status.success());
    let out = w.stdout_until(|o| o.ends_with("0\n"));
    assert_eq!(out, "log: go\nnote\nboth\n0\n", "classify(1,1), then the anonymous sub; call_sub of classify(0) printed nothing");
}

/// `$0 = ...` rewrites the process title through `PL_origargv[0]`;
/// libperl-rs < 0.4.6 left that dangling after `perl_parse` (segfault).
#[test]
fn assigning_dollar_zero_does_not_crash() {
    let mut w = Worker::start(&["-e", r#"my $str = "foo" x 50; $0 = $str; print "0=$0\n";"#]);
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);
    assert_eq!(w.call(Call::Run).unwrap(), Value::Null);
    let code = match w.event() {
        EventKind::Exited { code } => code,
        other => panic!("expected exited, got {other:?}"),
    };
    assert_eq!(code, 0);
    let out = w.stdout_until(|o| o.ends_with("\n"));
    assert_eq!(out, format!("0={}\n", "foo".repeat(50)));
    assert_eq!(w.call(Call::Shutdown).unwrap(), Value::Null);
    assert!(w.child.wait().expect("wait").success());
}

fn anchor(line: u32, text: &str) -> Anchor {
    Anchor {
        line,
        text: vec![text.to_string()],
        before: vec![],
        after: vec![],
    }
}

/// Breakpoints given by spec wait for their file: a run-time `require`,
/// a string eval defining a named sub, one with top-level code only. They
/// are placed when the unit is compiled, before it runs, without a stop
/// in between; a moved anchor is found again; a spec can name a file by
/// another spelling of its path.
#[test]
fn pending_specs_resolve_at_load() {
    let dir = format!("{}/../../examples/perl", env!("CARGO_MANIFEST_DIR"));
    let script = format!("{dir}/dynamic.pl");
    let mut w = Worker::start(&[&script]);
    let _: HelloResult = w.ok(Call::Hello(HelloParams {
        protocol_version: PROTOCOL_VERSION,
    }));
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);
    let path = |p: &str| FileKey::Path { path: p.to_string() };
    let eval_key = |line: u32, sub: Option<&str>| FileKey::Eval {
        host: script.clone(),
        line,
        sub: sub.map(String::from),
    };

    // nothing of this is compiled yet: all pending
    let a: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: path(&format!("{dir}/lib/Dyn.pm")),
        anchor: anchor(7, "my $m = $n * 2;"),
        once: false,
    }));
    assert_eq!(a.resolved, None);
    let b: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: eval_key(32, Some("main::evsub")),
        anchor: anchor(3, "    my $w = $v + 1;"),
        once: false,
    }));
    assert_eq!(b.resolved, None);
    let c: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: eval_key(34, None),
        anchor: anchor(3, "$f->(4);"),
        once: false,
    }));
    assert_eq!(c.resolved, None);
    let d: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: path(&format!("{dir}/lib/Nope.pm")),
        anchor: anchor(1, "package Nope;"),
        once: false,
    }));
    let list: Vec<BreakpointInfo> = w.ok(Call::Breakpoints);
    assert_eq!(list.len(), 4);
    assert!(list.iter().all(|i| i.location.is_none() && i.spec.is_some()), "{list:?}");
    // a pending one clears like any other
    w.ok::<Value>(Call::ClearBreakpoint(ClearBreakpointParams { id: d.id }));
    assert!(w.call(Call::ClearBreakpoint(ClearBreakpointParams { id: d.id })).is_err());

    // the require compiles Dyn.pm: the breakpoint lands before it runs
    w.ok::<Value>(Call::Run);
    let (id, dyn_file, line) = w.resolved();
    assert_eq!((id, line), (a.id, 7));
    assert!(dyn_file.ends_with("/lib/Dyn.pm"), "{dyn_file}");
    let s = w.stopped();
    assert_eq!((s.file.as_str(), s.line, s.reason), (dyn_file.as_str(), 7, StopReason::Breakpoint));
    assert_eq!(s.sub_ref, Some(named("Dyn::twice")));
    let out = w.stdout_until(|o| o.contains("loading\n"));
    assert_eq!(out, "loading\n", "no stop before the require");

    // now the file is known: another spelling of its path resolves at once,
    // and the anchor is found two lines away from where it was saved
    let e: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: path(&format!("{dir}/lib/../lib/Dyn.pm")),
        anchor: anchor(9, "my $m = $n * 2;"),
        once: false,
    }));
    assert_eq!(
        e.resolved,
        Some(Location {
            file: dyn_file.clone(),
            line: 7
        })
    );
    w.ok::<Value>(Call::ClearBreakpoint(ClearBreakpointParams { id: e.id }));
    let list: Vec<BreakpointInfo> = w.ok(Call::Breakpoints);
    let placed: Vec<u64> = list.iter().filter(|i| i.location.is_some()).map(|i| i.id).collect();
    let pending: Vec<u64> = list.iter().filter(|i| i.location.is_none()).map(|i| i.id).collect();
    assert_eq!((placed, pending), (vec![a.id], vec![b.id, c.id]));

    // the eval defining evsub: placed at compile time, hit when evsub runs
    w.ok::<Value>(Call::Continue);
    let (id, ev_file, line) = w.resolved();
    assert_eq!((id, line), (b.id, 3));
    assert!(ev_file.starts_with("(eval ") && ev_file.ends_with(&format!(")[{script}:32]")), "{ev_file}");
    let s = w.stopped();
    assert_eq!((s.file.as_str(), s.line), (ev_file.as_str(), 3));
    assert_eq!(s.sub_ref, Some(named("main::evsub")));

    // the eval with top-level code only: placed before its body runs
    w.ok::<Value>(Call::Continue);
    let (id, ev_file, line) = w.resolved();
    assert_eq!((id, line), (c.id, 3));
    assert!(ev_file.ends_with(&format!(")[{script}:34]")), "{ev_file}");
    let s = w.stopped();
    assert_eq!((s.file.as_str(), s.line), (ev_file.as_str(), 3));

    w.ok::<Value>(Call::Continue);
    assert_eq!(w.exited(), 0);
    let out = w.stdout_until(|o| o.contains("7\n"));
    assert_eq!(out, "loading\n10\n4\n7\n");
    let list: Vec<BreakpointInfo> = w.ok(Call::Breakpoints);
    assert_eq!(list.len(), 3, "all three placed; none pending: {list:?}");
    w.ok::<Value>(Call::Shutdown);
    w.child.wait().unwrap();
}

/// Two evals of the same text (one at compile time, one while running):
/// a spec naming the sub of the second waits for it instead of landing in
/// the first.
#[test]
fn eval_spec_waits_for_its_sub() {
    let script = format!("{}/../../examples/perl/eval_subs.pl", env!("CARGO_MANIFEST_DIR"));
    let mut w = Worker::start(&[&script]);
    let _: HelloResult = w.ok(Call::Hello(HelloParams {
        protocol_version: PROTOCOL_VERSION,
    }));
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);
    let early = load
        .files
        .iter()
        .find(|f| f.path.starts_with("(eval ") && f.path.ends_with(":17]"))
        .expect("the compile-time eval");
    let key = |sub: &str| FileKey::Eval {
        host: script.clone(),
        line: 17,
        sub: Some(sub.to_string()),
    };
    let anchor = anchor(2, "    my ($x) = @_;");
    // the same text is in `early`'s eval already: not good enough
    let late: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: key("main::late"),
        anchor: anchor.clone(),
        once: false,
    }));
    assert_eq!(late.resolved, None);
    let e: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: key("main::early"),
        anchor,
        once: false,
    }));
    assert_eq!(e.resolved.map(|l| l.file), Some(early.path.clone()));
    w.ok::<Value>(Call::ClearBreakpoint(ClearBreakpointParams { id: e.id }));

    w.ok::<Value>(Call::Run);
    let (id, file, line) = w.resolved();
    assert_eq!((id, line), (late.id, 2));
    assert_ne!(file, early.path);
    let s = w.stopped();
    assert_eq!((s.file.as_str(), s.line), (file.as_str(), 2));
    assert_eq!(s.sub_ref, Some(named("main::late")));
    w.ok::<Value>(Call::Continue);
    assert_eq!(w.exited(), 0);
    w.ok::<Value>(Call::Shutdown);
    w.child.wait().unwrap();
}

/// A one-shot spec (a session's saved stop) in an anonymous sub of a
/// string eval: placed when the eval compiles, hit once as a `resume`
/// stop, then gone.
#[test]
fn once_spec_stops_once_as_resume() {
    let script = format!("{}/../../examples/perl/eval_anon.pl", env!("CARGO_MANIFEST_DIR"));
    let mut w = Worker::start(&[&script]);
    let _: HelloResult = w.ok(Call::Hello(HelloParams {
        protocol_version: PROTOCOL_VERSION,
    }));
    let load: LoadResult = w.ok(Call::Load(LoadParams::default()));
    assert_eq!(load.rc, 0);
    let r: BreakpointSpecResult = w.ok(Call::SetBreakpointSpec(BreakpointSpec {
        key: FileKey::Eval {
            host: script.clone(),
            line: 9,
            sub: None,
        },
        anchor: anchor(3, "    my ($x) = @_;"),
        once: true,
    }));
    assert_eq!(r.resolved, None);
    w.ok::<Value>(Call::Run);
    let (id, file, line) = w.resolved();
    assert_eq!((id, line), (r.id, 3));
    assert!(file.ends_with(&format!(")[{script}:9]")), "{file}");
    let s = w.stopped();
    assert_eq!((s.reason, s.file.as_str(), s.line), (StopReason::Resume, file.as_str(), 3));
    assert!(matches!(s.sub_ref, Some(SubRef::Cv { .. })), "{:?}", s.sub_ref);
    let list: Vec<BreakpointInfo> = w.ok(Call::Breakpoints);
    assert!(list.is_empty(), "spent: {list:?}");
    // the second handler (same code, package Beta) does not stop
    w.ok::<Value>(Call::Continue);
    assert_eq!(w.exited(), 0);
    assert_eq!(w.stdout_until(|o| o.contains('\n')), "big small\n");
    w.ok::<Value>(Call::Shutdown);
    w.child.wait().unwrap();
}
