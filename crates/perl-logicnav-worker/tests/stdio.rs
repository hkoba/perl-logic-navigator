//! Drive the worker binary over `--stdio` with the guard.pl example.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use logicnav_protocol::*;
use serde_json::{Value, json};

struct Worker {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Worker {
    fn start(script: &str) -> Worker {
        let mut child = Command::new(env!("CARGO_BIN_EXE_perl-logicnav-worker"))
            .arg("--stdio")
            .arg("--")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn worker");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Worker {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    /// Send a call and return its result (events on the way are skipped).
    fn call(&mut self, call: Call) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&Request { id, call }).unwrap();
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut buf = String::new();
            let n = self.stdout.read_line(&mut buf).expect("read");
            assert!(n > 0, "worker closed its stdout");
            match serde_json::from_str::<Outgoing>(buf.trim_end()).expect("outgoing json") {
                Outgoing::Response(r) => {
                    assert_eq!(r.id, id);
                    return match r.error {
                        Some(e) => Err(e.message),
                        None => Ok(r.result.unwrap_or(Value::Null)),
                    };
                }
                Outgoing::Event(e) => eprintln!("event: {:?}", e.kind),
            }
        }
    }
}

fn result<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).expect("typed result")
}

#[test]
fn guard_pl_end_to_end() {
    let script = format!("{}/../../examples/perl/guard.pl", env!("CARGO_MANIFEST_DIR"));
    let mut w = Worker::start(&script);

    let hello: HelloResult = result(
        w.call(Call::Hello(HelloParams {
            protocol_version: PROTOCOL_VERSION,
        }))
        .unwrap(),
    );
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hello.argv, [script.clone()]);
    assert!(w.call(Call::Files).is_err(), "files before load is an error");

    let load: LoadResult = result(w.call(Call::Load(LoadParams::default())).unwrap());
    assert_eq!(load.rc, 0);
    assert_eq!(load.main_file.as_deref(), Some(script.as_str()));
    let main = load.files.iter().find(|f| f.is_main).expect("main file listed");
    assert!(main.has_source, "source kept by PERLDBf_SAVESRC");
    let strict = load
        .files
        .iter()
        .find(|f| f.inc_key.as_deref() == Some("strict.pm"))
        .unwrap_or_else(|| panic!("strict.pm from %INC: {:?}", load.files));
    assert_eq!(strict.kind, FileKind::Core);
    assert_eq!(main.kind, FileKind::Program);

    let src: SourceResult = result(
        w.call(Call::Source(SourceParams {
            file: script.clone(),
        }))
        .unwrap(),
    );
    assert_eq!(src.origin, SourceOrigin::Interpreter);
    assert_eq!(src.lines[4], "sub classify {");
    assert_eq!(src.lines[6], "    return \"none\" unless $x;");
    assert!(src.cop_lines.contains(&7), "cop_lines = {:?}", src.cop_lines);
    assert!(src.cop_lines.contains(&26), "main program COPs: {:?}", src.cop_lines);

    let subs: Vec<SubInfo> = result(
        w.call(Call::Subs(SubsParams {
            file: Some(script.clone()),
        }))
        .unwrap(),
    );
    let classify = subs
        .iter()
        .find(|s| s.name == "classify")
        .expect("main::classify");
    assert_eq!(classify.lines, Some((6, 14)));
    assert_eq!(classify.sub_ref, SubRef::Named { name: "main::classify".into() });

    let ir: IrResult = result(
        w.call(Call::SubIr(SubIrParams {
            sub_ref: classify.sub_ref.clone(),
            symexec_helpers: vec![],
        }))
        .unwrap(),
    );
    assert_eq!(ir.ir.lines, Some((6, 14)));
    assert_eq!(ir.node_lines.len(), ir.ir.nodes().len());
    assert!(!ir.statement_tree.is_empty());

    // the `if` block: lines 9-12
    let lr: LogicRangeResult = result(
        w.call(Call::LogicRange(LogicRangeParams {
            file: script.clone(),
            start: 9,
            end: 12,
            identity: Identity::Strict,
        }))
        .unwrap(),
    );
    assert_eq!(lr.target, classify.sub_ref);
    assert_eq!(lr.range.lines, (9, 11));
    assert!(lr.range.snapped);
    assert_eq!(lr.range.logic.conds, ["$y"]);
    let kinds: Vec<&str> = lr.range.logic.paths.iter().map(|p| p.kind.as_str()).collect();
    assert_eq!(kinds, ["return", "fallthrough"]);
    // the body after the guard: every statement on a route is recorded,
    // the unconditional `log_it("go")` included
    let lr: LogicRangeResult = result(
        w.call(Call::LogicRange(LogicRangeParams {
            file: script.clone(),
            start: 8,
            end: 14,
            identity: Identity::Strict,
        }))
        .unwrap(),
    );
    let traces: Vec<(&str, Vec<&str>)> = lr
        .range
        .logic
        .paths
        .iter()
        .map(|p| (p.kind.as_str(), p.stmts.iter().map(|s| s.text.as_str()).collect()))
        .collect();
    assert_eq!(
        traces,
        [("return", vec!["log_it(\"go\")", "note()"]), ("return", vec!["log_it(\"go\")", "done()"])]
    );

    // the main program: statements under `leave`, and the anonymous sub
    let main_ir: IrResult = result(w.call(Call::MainIr).unwrap());
    assert!(!inspect_core::passes::statements(&main_ir.ir).is_empty());
    assert_eq!(main_ir.anon_refs.len(), 1, "anon_refs = {:?}", main_ir.anon_refs);
    let anon_ref = main_ir.anon_refs[0].1.clone();
    let anon_ir: IrResult = result(
        w.call(Call::SubIr(SubIrParams {
            sub_ref: anon_ref.clone(),
            symexec_helpers: vec![],
        }))
        .unwrap(),
    );
    assert_eq!(anon_ir.ir.lines, Some((22, 23)));
    // a range inside the anonymous sub resolves to it
    let lr2: LogicRangeResult = result(
        w.call(Call::LogicRange(LogicRangeParams {
            file: script.clone(),
            start: 23,
            end: 23,
            identity: Identity::Strict,
        }))
        .unwrap(),
    );
    assert_eq!(lr2.target, anon_ref);
    assert_eq!(lr2.range.logic.conds, ["defined($z)"]);
    // a range in the main program's own statements
    let lr3: LogicRangeResult = result(
        w.call(Call::LogicRange(LogicRangeParams {
            file: script.clone(),
            start: 26,
            end: 27,
            identity: Identity::Strict,
        }))
        .unwrap(),
    );
    assert_eq!(lr3.target, SubRef::Main);
    assert!(!lr3.range.tail);

    // the debugger is exercised in tests/debugger.rs; here the program never runs
    assert!(w.call(Call::Continue).unwrap_err().contains("not stopped"));
    assert_eq!(w.call(Call::Shutdown).unwrap(), json!(null));
    let status = w.child.wait().expect("wait");
    assert!(status.success());
}

/// signatures.pl: the argument spec of a sub, the checks of the main
/// program's calls, and a local helper followed on request.
#[test]
fn signatures_pl_args_and_calls() {
    let script = format!("{}/../../examples/perl/signatures.pl", env!("CARGO_MANIFEST_DIR"));
    let mut w = Worker::start(&script);
    result::<HelloResult>(w.call(Call::Hello(HelloParams { protocol_version: PROTOCOL_VERSION })).unwrap());
    let load: LoadResult = result(w.call(Call::Load(LoadParams::default())).unwrap());
    assert_eq!(load.rc, 0);
    let sub_ir = |w: &mut Worker, name: &str, helpers: &[&str]| -> IrResult {
        let sub_ref = if name == "main" { SubRef::Main } else { SubRef::Named { name: name.into() } };
        result(
            w.call(Call::SubIr(SubIrParams {
                sub_ref,
                symexec_helpers: helpers.iter().map(|h| h.to_string()).collect(),
            }))
            .unwrap(),
        )
    };

    // my ($self, %args) = @_; $args{foo} // 'dflt'; $args{bar}; exists $args{baz}
    let opts = sub_ir(&mut w, "main::opts", &[]);
    let args = opts.args.expect("a sub has an argument spec");
    assert_eq!(args.style, "unpack");
    let names: Vec<Option<&str>> = args.params.iter().map(|p| p.name.as_deref()).collect();
    assert_eq!(names, [Some("$self"), Some("%args")]);
    let keys: Vec<(&str, Option<&str>, bool)> =
        args.named.iter().map(|n| (n.key.as_str(), n.default.as_deref(), n.required)).collect();
    assert_eq!(keys, [("foo", Some("\"dflt\""), false), ("bar", None, true), ("baz", None, false)]);
    assert!(args.named.iter().all(|n| n.via.as_deref() == Some("%args")));

    // my $sum = shift; foreach my $val (@_) { ... }
    let mysum = sub_ir(&mut w, "main::mysum", &[]);
    let names: Vec<Option<&str>> = mysum.args.as_ref().unwrap().params.iter().map(|p| p.name.as_deref()).collect();
    assert_eq!(names, [Some("$sum"), Some("@_")]);

    // the main program: no spec of its own, every call checked
    let main = sub_ir(&mut w, "main", &[]);
    assert!(main.args.is_none());
    let by_line = |line: u32| -> Vec<String> {
        main.calls
            .iter()
            .filter(|c| c.site.line == Some(line))
            .flat_map(|c| c.findings.iter().map(|f| f.kind.clone()))
            .collect()
    };
    assert_eq!(by_line(60), Vec::<String>::new(), "mysum(@list): the length is unknown");
    assert_eq!(by_line(62), ["unknown_key", "missing_key"], "opts('me', baz => 1, qux => 2)");
    assert_eq!(by_line(64), Vec::<String>::new(), "pair(1, 2, 3): $_[1] bounds nothing");
    assert_eq!(by_line(65), ["too_many"], "other(1, 2, 3)");
    assert_eq!(by_line(67), ["too_few"], "strict2(1) inside eval {{}}");
    assert_eq!(by_line(69), Vec::<String>::new(), "fwd('x', 1, 2) passes the rest on to other");
    let strict2 = main.calls.iter().find(|c| c.site.line == Some(67)).unwrap();
    assert_eq!(strict2.target, Some(SubRef::Named { name: "main::strict2".into() }));
    assert_eq!(strict2.spec.as_ref().map(|s| (s.min_arity, s.max_arity)), Some((2, Some(2))));

    // a call to a sub defined earlier in the file: perl compiled it
    // against a bare code ref in the stash, which the worker turns into
    // a glob so that the callee has a name
    let take_opts = sub_ir(&mut w, "main::take_opts", &[]);
    let helper_call = take_opts.calls.iter().find(|c| c.site.line == Some(54)).expect("take_opts_args(@_)");
    assert_eq!(helper_call.site.callee, Callee::Named { name: "main::take_opts_args".into() });
    assert_eq!(take_opts.args.as_ref().unwrap().style, "none", "without the helper nothing is known");
    // ... and followed when listed as a helper
    let take_opts = sub_ir(&mut w, "main::take_opts", &["main::take_opts_args"]);
    let args = take_opts.args.unwrap();
    assert_eq!(args.style, "helper");
    let names: Vec<Option<&str>> = args.params.iter().map(|p| p.name.as_deref()).collect();
    assert_eq!(names, [Some("$self"), Some("$opts"), Some("@rest")]);
    assert_eq!(args.helpers.iter().map(|h| (h.callee.as_str(), h.inlined)).collect::<Vec<_>>(), [("take_opts_args", true)]);
    // the main program's call to it is checked against that spec
    let main2 = sub_ir(&mut w, "main", &["main::take_opts_args"]);
    let c = main2.calls.iter().find(|c| c.site.line == Some(70)).unwrap();
    assert_eq!(c.spec.as_ref().map(|s| s.style.as_str()), Some("helper"));
    assert!(c.findings.is_empty(), "{:?}", c.findings);

    // the spec alone
    let spec: ArgSpecResult = result(
        w.call(Call::ArgSpec(SubIrParams { sub_ref: SubRef::Named { name: "main::pair".into() }, symexec_helpers: vec![] })).unwrap(),
    );
    assert_eq!((spec.args.style.as_str(), spec.args.min_arity), ("positional", 2));
    assert!(w.call(Call::ArgSpec(SubIrParams { sub_ref: SubRef::Main, symexec_helpers: vec![] })).is_err());
    assert_eq!(w.call(Call::Shutdown).unwrap(), json!(null));
    assert!(w.child.wait().expect("wait").success());
}
