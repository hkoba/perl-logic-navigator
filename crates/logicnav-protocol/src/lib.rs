//! Wire types of the perl-logicnav worker protocol.
//!
//! The GUI (`perl-logicnav`) talks to `perl-logicnav-worker` with
//! newline-delimited JSON over one bidirectional control fd: one
//! [`Request`] per line in, one [`Outgoing`] per line out. A response
//! carries the request's `id`; an event has no `id` and an `event` key.
//!
//! ```text
//! → {"id":1,"method":"hello","params":{"protocol_version":1}}
//! ← {"id":1,"result":{"protocol_version":1,"perl":{...},"pid":123,...}}
//! → {"id":2,"method":"load","params":{}}
//! ← {"id":2,"result":{"rc":0,"main_file":"t.pl","files":[...]}}
//! → {"id":3,"method":"logic_range","params":{"file":"t.pl","start":5,"end":9}}
//! ← {"id":3,"result":{"target":{"kind":"named","name":"main::f"},"logic":{...},...}}
//! ← {"event":"exited","params":{"code":0}}
//! ```
//!
//! The IR and analysis types are inspect-core's own serde types, re-used
//! verbatim ([`inspect_core::ir::SubIr`], [`logic::LogicSpec`]).
//!
//! This crate does not depend on perl, so the GUI builds without it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use inspect_core;
pub use inspect_core::ir::SubIr;
pub use inspect_core::passes::logic::{self, Identity, LogicSpec, RangeLogic};
pub use inspect_core::passes::{StmtSpan, statement_tree};

/// Version of this protocol, exchanged by `hello`.
pub const PROTOCOL_VERSION: u32 = 4;

/// One request line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// The method and its parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    Hello(HelloParams),
    /// Compile the program (`perl_parse`: BEGIN / `use` run, the main
    /// body does not). Once per worker.
    Load(LoadParams),
    /// The files the interpreter has compiled.
    Files,
    Source(SourceParams),
    Subs(SubsParams),
    SubIr(SubIrParams),
    MainIr,
    LogicRange(LogicRangeParams),
    Shutdown,
    // --- debugger -------------------------------------------------------
    // While the program runs freely the worker is inside `perl_run` and
    // reads no requests; they queue until the next `stopped` or `exited`.
    /// Start `perl_run`. Answered at once; `exited` follows when the
    /// program ends. Once per worker.
    Run,
    /// Resume from a stop until the next breakpoint.
    Continue,
    /// Resume (or start, when not yet running) and stop at the next
    /// statement, entering subs.
    StepLine,
    /// Resume (or start) and stop at the next statement at the same or a
    /// shallower sub depth.
    StepOver,
    /// Place a breakpoint on `line` of `file`, or on the next line of it
    /// that holds a statement.
    SetBreakpoint(BreakpointParams),
    ClearBreakpoint(ClearBreakpointParams),
    /// Call a named sub with arguments given as perl expressions.
    CallSub(CallSubParams),
    /// `eval` a string. At a stop it sees the lexicals of the stopped
    /// statement (like the perl debugger's own `eval`). Answers an
    /// [`EvalResult`]; references in it stay alive in the worker until
    /// released.
    EvalString(EvalStringParams),
    /// A page of the elements of a reference returned by `eval_string`
    /// (or by an earlier `expand_value`).
    ExpandValue(ExpandValueParams),
    /// Drop the worker's hold on these values.
    ReleaseValues(ReleaseValuesParams),
    /// The call stack at a stop, innermost frame first.
    Stack,
}

/// One response line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl Response {
    pub fn ok<T: Serialize>(id: u64, result: T) -> Response {
        Response {
            id,
            result: Some(serde_json::to_value(result).expect("serializable result")),
            error: None,
        }
    }

    pub fn err(id: u64, message: impl Into<String>) -> Response {
        Response {
            id,
            result: None,
            error: Some(ErrorObject {
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub message: String,
}

/// One event line (no `id`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "params", rename_all = "snake_case")]
pub enum EventKind {
    /// The worker's own diagnostics (never the program's output, which
    /// stays on the program's stdout / stderr).
    Log { level: LogLevel, text: String },
    /// `perl_run` returned (or the program called `exit`).
    Exited { code: i32 },
    /// Execution stopped at a breakpoint or after a step.
    Stopped(StoppedParams),
    /// Subs that appeared / disappeared since the last listing.
    NewSubs { added: Vec<SubInfo>, removed: Vec<SubRef> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// Anything the worker writes: a response or an event, told apart by the
/// presence of `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Outgoing {
    Response(Response),
    Event(Event),
}

// ---------------------------------------------------------------- hello

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol_version: u32,
    pub perl: PerlInfo,
    pub pid: u32,
    /// `PL_perldb` bits the worker compiles with.
    pub perldb_bits: u32,
    /// The perl arguments the worker was started with (after `--`).
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerlInfo {
    pub version: String,
    pub threaded: bool,
}

// ----------------------------------------------------------------- load

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LoadParams {
    /// perl's arguments (options, script, script arguments). `None` uses
    /// the worker's command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Environment overrides on top of the worker's own environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadResult {
    /// `perl_parse`'s return code; non-zero means a compile error (perl
    /// printed it on its stderr) and nothing further can be inspected.
    pub rc: i32,
    /// `$0` after parse: the script path, or `"-e"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_file: Option<String>,
    pub files: Vec<FileInfo>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    /// The name as perl knows it (`CvFILE`, `%INC` value, `$0`).
    pub path: String,
    pub is_main: bool,
    /// The interpreter kept its source lines (PERLDBf_SAVESRC).
    pub has_source: bool,
    /// `%INC` key (`Foo/Bar.pm`) when the file was loaded as a module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inc_key: Option<String>,
    /// Library or program file (for `(eval N)[file:line]` names: by the
    /// file the eval is in).
    #[serde(default)]
    pub kind: FileKind,
}

// --------------------------------------------------------------- source

/// Where a file comes from, by perl's library directories (`%Config`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// Not under any library directory: the program and its own modules.
    #[default]
    Program,
    /// `sitelib` / `sitearch`: modules installed by the user.
    Site,
    /// `vendorlib` / `vendorarch`: modules packaged with the system.
    Vendor,
    /// `privlib` / `archlib`: perl's own library.
    Core,
}

impl FileKind {
    pub fn is_library(self) -> bool {
        self != FileKind::Program
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceParams {
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceResult {
    pub file: String,
    /// Line 1 first (no trailing newlines).
    pub lines: Vec<String>,
    pub origin: SourceOrigin,
    /// Lines that start a statement (have a COP) in any sub of the file
    /// or in the main program, ascending.
    pub cop_lines: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOrigin {
    /// `@{"_<FILE"}` inside the interpreter (exact text perl compiled).
    Interpreter,
    /// Read from disk.
    Disk,
}

// ----------------------------------------------------------------- subs

/// How the GUI names a sub to the worker.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubRef {
    /// A named sub, `Package::name`.
    Named { name: String },
    /// The main program (`PL_main_root`).
    Main,
    /// An anonymous sub the worker has seen (in `IrResult::anon_refs`
    /// or `SubInfo`), identified by its CV address. Only addresses the
    /// worker handed out are accepted.
    Cv { addr: u64 },
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SubsParams {
    /// Only subs whose `CvFILE` is this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubInfo {
    pub sub_ref: SubRef,
    pub package: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<(u32, u32)>,
    pub xsub: bool,
    /// `(package, name)` where the sub was named, when that differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<(String, String)>,
}

// ------------------------------------------------------------------- ir

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubIrParams {
    pub sub_ref: SubRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrResult {
    pub sub_ref: SubRef,
    pub ir: SubIr,
    /// Source line of every node, by node id.
    pub node_lines: Vec<Option<u32>>,
    pub statement_tree: Vec<StmtSpan>,
    /// The anonymous subs of `ir.anon_subs` as refs the worker accepts.
    pub anon_refs: Vec<(u32, SubRef)>,
}

// ---------------------------------------------------------- logic_range

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogicRangeParams {
    pub file: String,
    pub start: u32,
    pub end: u32,
    /// When two sites are one condition (default `strict`).
    #[serde(default, skip_serializing_if = "is_strict")]
    pub identity: Identity,
}

fn is_strict(i: &Identity) -> bool {
    *i == Identity::Strict
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogicRangeResult {
    /// The sub (innermost by line range) or main program the range fell in.
    pub target: SubRef,
    pub target_name: String,
    #[serde(flatten)]
    pub range: RangeLogic,
}

// ------------------------------------------------------------- debugger

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointParams {
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointResult {
    pub id: u64,
    /// The line the breakpoint was actually placed on (the next line
    /// with a statement).
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearBreakpointParams {
    pub id: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallSubParams {
    pub name: String,
    /// Perl expressions evaluated for the arguments, in order.
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallSubResult {
    /// The returned values, stringified.
    pub values: Vec<String>,
    /// `$@` when the call died.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalStringParams {
    pub code: String,
}

/// A value of the program, as the console shows it. References are
/// handles: the worker keeps the referent alive until `release_values`,
/// and `expand_value` lists its elements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PerlValue {
    Undef,
    /// A number, as perl prints it.
    Num { text: String },
    /// A string (not quoted).
    Str { text: String },
    Ref {
        handle: u64,
        /// The referent's address: equal for the same referent.
        addr: u64,
        /// `sv_reftype`: `ARRAY`, `HASH`, `SCALAR`, `REF`, `CODE`, `GLOB`,
        /// `REGEXP`, `IO`, …
        reftype: String,
        /// The class when blessed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<String>,
        /// Elements of an array / keys of a hash (`None` when unknown:
        /// tied, or not a container).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        len: Option<usize>,
        /// One line of its contents: `[1, "a", {…}]`, `main::f (t.pl:3-9)`,
        /// `(?^i:x)`.
        preview: String,
        /// For `CODE`: the sub, for the GUI to show.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub_ref: Option<SubRef>,
    },
    /// Anything else, described: a bare glob `*main::STDOUT`, a tied
    /// scalar.
    Other { text: String },
}

impl PerlValue {
    /// Whether `expand_value` can list its elements (an empty or tied
    /// container has none to list).
    pub fn expandable(&self) -> bool {
        match self {
            PerlValue::Ref { reftype, len, .. } => match reftype.as_str() {
                "ARRAY" | "HASH" => len.is_some_and(|n| n > 0),
                "SCALAR" | "REF" | "GLOB" => true,
                _ => false,
            },
            _ => false,
        }
    }

    /// `Foo=HASH(0x…)` for a reference, as perl spells it.
    pub fn ref_name(&self) -> Option<String> {
        match self {
            PerlValue::Ref { addr, reftype, class, .. } => Some(match class {
                Some(c) => format!("{c}={reftype}({addr:#x})"),
                None => format!("{reftype}({addr:#x})"),
            }),
            _ => None,
        }
    }

    /// The value on one line: what `=> ` prints. Strings are bare, as
    /// before; a reference is its name and preview.
    pub fn display(&self) -> String {
        match self {
            PerlValue::Undef => "undef".into(),
            PerlValue::Num { text } | PerlValue::Str { text } | PerlValue::Other { text } => text.clone(),
            PerlValue::Ref { preview, .. } => {
                let name = self.ref_name().unwrap_or_default();
                if preview.is_empty() { name } else { format!("{name} {preview}") }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalResult {
    pub values: Vec<PerlValue>,
    /// `$@` when the eval died.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandValueParams {
    pub handle: u64,
    /// First element (array index, or position in the sorted keys).
    #[serde(default)]
    pub offset: usize,
    /// At most this many elements.
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValueEntry {
    /// The index, the key, `$$` (a scalar ref's referent) or a glob's
    /// slot (`SCALAR`, `ARRAY`, `HASH`, `CODE`, `IO`).
    pub key: String,
    pub value: PerlValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandResult {
    pub entries: Vec<ValueEntry>,
    /// All the elements (`entries` is one page of them).
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseValuesParams {
    pub handles: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoppedParams {
    pub reason: StopReason,
    pub file: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_ref: Option<SubRef>,
    pub depth: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Breakpoint,
    Step,
    /// First statement of the program (started with a step).
    Entry,
}

/// One frame of the call stack (result of `stack`, innermost first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackFrame {
    /// Number of sub frames below this one (`0` for the main program).
    pub depth: u32,
    /// `Pkg::name`, `sub {...}`, `(eval)` or `main`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_ref: Option<SubRef>,
    /// Where this frame currently is (for outer frames: the call site).
    pub file: String,
    pub line: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_wire_format() {
        let r = Request {
            id: 3,
            call: Call::LogicRange(LogicRangeParams {
                file: "t.pl".into(),
                start: 5,
                end: 9,
                identity: Identity::Strict,
            }),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            json!({"id":3,"method":"logic_range","params":{"file":"t.pl","start":5,"end":9}})
        );
        let back: Request = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
        // the identity mode travels as its name and defaults to strict
        let r = Request {
            id: 4,
            call: Call::LogicRange(LogicRangeParams {
                file: "t.pl".into(),
                start: 5,
                end: 9,
                identity: Identity::Var,
            }),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["params"]["identity"], json!("var"));
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), r);
        // unit variants carry no params
        let f: Request = serde_json::from_str(r#"{"id":1,"method":"files"}"#).unwrap();
        assert_eq!(f.call, Call::Files);
        assert_eq!(
            serde_json::to_value(Request { id: 1, call: Call::Files }).unwrap(),
            json!({"id":1,"method":"files"})
        );
    }

    #[test]
    fn perl_value_wire_format() {
        let v = PerlValue::Ref {
            handle: 3,
            addr: 0x1234,
            reftype: "HASH".into(),
            class: None,
            len: Some(2),
            preview: "{a: 1, b: […]}".into(),
            sub_ref: None,
        };
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(j["kind"], json!("ref"));
        assert_eq!(j["handle"], json!(3));
        assert!(j.get("class").is_none(), "{j}");
        assert!(j.get("sub_ref").is_none());
        assert_eq!(serde_json::from_value::<PerlValue>(j).unwrap(), v);
        assert_eq!(v.display(), "HASH(0x1234) {a: 1, b: […]}");
        assert!(v.expandable());
        let o = PerlValue::Ref {
            handle: 4,
            addr: 0x10,
            reftype: "ARRAY".into(),
            class: Some("Foo".into()),
            len: None,
            preview: "tied ARRAY".into(),
            sub_ref: None,
        };
        assert_eq!(o.ref_name().as_deref(), Some("Foo=ARRAY(0x10)"));
        assert!(!o.expandable(), "a tied array has no known elements");
        assert_eq!(serde_json::to_value(PerlValue::Undef).unwrap(), json!({"kind":"undef"}));
        assert_eq!(
            serde_json::to_value(PerlValue::Str { text: "a".into() }).unwrap(),
            json!({"kind":"str","text":"a"})
        );
        let r: EvalResult = serde_json::from_str(r#"{"values":[{"kind":"num","text":"42"}]}"#).unwrap();
        assert_eq!(r.values[0].display(), "42");
        assert_eq!(r.error, None);
    }

    #[test]
    fn expand_and_release_requests() {
        let r = Request {
            id: 9,
            call: Call::ExpandValue(ExpandValueParams { handle: 3, offset: 100, limit: 100 }),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["method"], json!("expand_value"));
        assert_eq!(v["params"]["offset"], json!(100));
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), r);
        let r: Request = serde_json::from_str(r#"{"id":1,"method":"expand_value","params":{"handle":1,"limit":10}}"#).unwrap();
        assert_eq!(r.call, Call::ExpandValue(ExpandValueParams { handle: 1, offset: 0, limit: 10 }));
        let r = Request { id: 2, call: Call::ReleaseValues(ReleaseValuesParams { handles: vec![1, 2] }) };
        assert_eq!(serde_json::to_value(&r).unwrap()["method"], json!("release_values"));
        let e: ExpandResult = serde_json::from_str(
            r#"{"entries":[{"key":"0","value":{"kind":"undef"}}],"total":1}"#,
        )
        .unwrap();
        assert_eq!(e.entries[0].key, "0");
        assert_eq!(e.total, 1);
    }

    #[test]
    fn outgoing_is_told_apart_by_id() {
        let resp: Outgoing =
            serde_json::from_str(r#"{"id":7,"result":{"rc":0}}"#).unwrap();
        assert!(matches!(resp, Outgoing::Response(Response { id: 7, .. })));
        let err: Outgoing = serde_json::from_str(r#"{"id":8,"error":{"message":"x"}}"#).unwrap();
        assert!(matches!(err, Outgoing::Response(Response { id: 8, error: Some(_), .. })));
        let ev: Outgoing = serde_json::from_str(r#"{"event":"exited","params":{"code":3}}"#).unwrap();
        assert_eq!(
            ev,
            Outgoing::Event(Event {
                kind: EventKind::Exited { code: 3 }
            })
        );
    }

    #[test]
    fn sub_ref_wire_format() {
        assert_eq!(
            serde_json::to_value(SubRef::Named { name: "main::f".into() }).unwrap(),
            json!({"kind":"named","name":"main::f"})
        );
        assert_eq!(serde_json::to_value(SubRef::Main).unwrap(), json!({"kind":"main"}));
    }
}
