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
