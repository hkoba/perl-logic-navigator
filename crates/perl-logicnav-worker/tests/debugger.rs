//! Run guard.pl under the debugger over the control fd (fd 3), the way
//! the GUI does: breakpoints, stop events, stack, eval in the stopped
//! frame, call_sub, stepping, runtime-defined subs, exit.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use logicnav_protocol::*;
use serde_json::Value;

struct Worker {
    child: std::process::Child,
    ctl_w: UnixStream,
    ctl_r: BufReader<UnixStream>,
    next_id: u64,
    /// Events seen while waiting for responses.
    events: Vec<EventKind>,
    program_stdout: Arc<Mutex<String>>,
}

impl Worker {
    fn start(perl_args: &[&str]) -> Worker {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let theirs_fd = theirs.into_raw_fd();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_perl-logicnav-worker"));
        cmd.arg("--ctl-fd").arg("3").arg("--").args(perl_args);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(theirs_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn worker");
        unsafe { libc::close(theirs_fd) };
        let program_stdout = Arc::new(Mutex::new(String::new()));
        let mut out = child.stdout.take().unwrap();
        let sink = program_stdout.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Worker {
            child,
            ctl_r: BufReader::new(ours.try_clone().unwrap()),
            ctl_w: ours,
            next_id: 1,
            events: Vec::new(),
            program_stdout,
        }
    }

    fn read_line(&mut self) -> Outgoing {
        let mut buf = String::new();
        let n = self.ctl_r.read_line(&mut buf).expect("read");
        assert!(n > 0, "worker closed the control connection");
        serde_json::from_str::<Outgoing>(buf.trim_end()).expect("outgoing json")
    }

    /// Send a call and return its result; events on the way are kept in
    /// `events`.
    fn call(&mut self, call: Call) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&Request { id, call }).unwrap();
        writeln!(self.ctl_w, "{line}").unwrap();
        loop {
            match self.read_line() {
                Outgoing::Response(r) => {
                    assert_eq!(r.id, id);
                    return match r.error {
                        Some(e) => Err(e.message),
                        None => Ok(r.result.unwrap_or(Value::Null)),
                    };
                }
                Outgoing::Event(e) => self.events.push(e.kind),
            }
        }
    }

    fn ok<T: serde::de::DeserializeOwned>(&mut self, call: Call) -> T {
        let v = self.call(call).expect("call succeeds");
        serde_json::from_value(v).expect("typed result")
    }

    /// The next event (responses are not expected here).
    fn event(&mut self) -> EventKind {
        match self.read_line() {
            Outgoing::Event(e) => e.kind,
            Outgoing::Response(r) => panic!("unexpected response {r:?}"),
        }
    }

    /// The program's stdout once `done` holds for it (or after 2 s).
    fn stdout_until(&self, done: impl Fn(&str) -> bool) -> String {
        let start = std::time::Instant::now();
        loop {
            let out = self.program_stdout.lock().unwrap().clone();
            if done(&out) || start.elapsed() > std::time::Duration::from_secs(2) {
                return out;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn stopped(&mut self) -> StoppedParams {
        loop {
            match self.event() {
                EventKind::Stopped(s) => return s,
                EventKind::Log { .. } | EventKind::NewSubs { .. } => continue,
                other => panic!("expected a stop, got {other:?}"),
            }
        }
    }
}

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
    let r: CallSubResult = w.ok(Call::EvalString(EvalStringParams { code: "$y".into() }));
    assert_eq!(r.values, ["1"]);
    assert_eq!(r.error, None);
    let r: CallSubResult = w.ok(Call::EvalString(EvalStringParams {
        code: "($x + 1, undef)".into(),
    }));
    assert_eq!(r.values, ["2", "undef"]);
    let r: CallSubResult = w.ok(Call::EvalString(EvalStringParams {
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
    let r: CallSubResult = w.ok(Call::EvalString(EvalStringParams {
        code: "sub dyn { 42 } 1".into(),
    }));
    assert_eq!(r.values, ["1"]);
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
    let ir: IrResult = w.ok(Call::SubIr(SubIrParams { sub_ref: anon }));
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
    let r: CallSubResult = w.ok(Call::EvalString(EvalStringParams { code: "dyn()".into() }));
    assert_eq!(r.values, ["42"]);

    assert_eq!(w.call(Call::Shutdown).unwrap(), Value::Null);
    let status = w.child.wait().expect("wait");
    assert!(status.success());
    let out = w.stdout_until(|o| o.ends_with("0\n"));
    assert_eq!(out, "log: go\nnote\nboth\n0\n", "classify(1,1), then the anonymous sub; call_sub of classify(0) printed nothing");
}

/// `$0 = ...` rewrites the process title through `PL_origargv[0]`, which
/// libperl-rs leaves dangling after `perl_parse`; the worker disarms that
/// by pinning `PL_origalen` at 1, and the SV still takes the value.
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
