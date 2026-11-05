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
pub use inspect_core::passes::argspec::ArgSpec;
pub use inspect_core::passes::callsites::{CallSite, Callee, Invocant};
pub use inspect_core::passes::check::Finding;
pub use inspect_core::passes::{StmtSpan, statement_tree};

/// Version of this protocol, exchanged by `hello`.
pub const PROTOCOL_VERSION: u32 = 7;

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
    /// The op tree of a sub (or of the main program, `SubRef::Main`) with
    /// its argument spec and the checks of the calls it makes.
    SubIr(SubIrParams),
    /// `SubIr` of the main program without helpers (kept for older
    /// clients; the GUI sends `SubIr` with `SubRef::Main`).
    MainIr,
    /// The argument spec of a sub alone (for tools that check many
    /// calls). Answers [`ArgSpecResult`].
    ArgSpec(SubIrParams),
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
    /// A breakpoint described by where its line is (file key + anchor
    /// text) rather than by a bare line: placed at once if the file is
    /// compiled, else kept pending and placed when it is
    /// (`breakpoint_resolved` follows). Answers [`BreakpointSpecResult`].
    SetBreakpointSpec(BreakpointSpec),
    /// Clears a placed or a pending breakpoint.
    ClearBreakpoint(ClearBreakpointParams),
    /// Every breakpoint the worker holds, placed ones first.
    Breakpoints,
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
    /// A pending breakpoint (`set_breakpoint_spec`) was placed: its
    /// file was just compiled.
    BreakpointResolved { id: u64, file: String, line: u32 },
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
    /// Argument helpers (`Pkg::name`) whose bodies the argument analysis
    /// runs symbolically in place of the call (`CGI::Util::rearrange`,
    /// `MOP4Import::Opts::m4i_args`, …); subs of the same package come
    /// along. Used for the sub itself and for the callees it checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symexec_helpers: Vec<String>,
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
    /// How the sub takes its arguments (None for the main program).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<ArgSpec>,
    /// Every call the body makes, checked against its callee where the
    /// callee is a perl sub the worker could find.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<CallCheck>,
}

/// One call of a sub, with what is known of its callee.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallCheck {
    pub site: CallSite,
    /// The callee, when it was found: a named sub, or the method resolved
    /// through the class's MRO (`$self->m` in the sub's own package).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<SubRef>,
    /// Its argument spec; None when it is an XSUB or was not found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<ArgSpec>,
    /// What does not fit (`check_call`): too_few, too_many, unknown_key,
    /// missing_key, note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArgSpecResult {
    pub sub_ref: SubRef,
    pub args: ArgSpec,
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

/// Which file a saved location belongs to, in a form that survives a
/// restart of the program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileKey {
    /// A file perl read: its name as perl knows it (`$0`, a `%INC` value).
    Path { path: String },
    /// A string eval, `(eval N)[host:line]`: `N` changes from run to run,
    /// so it is found again by its host file, the line of the `eval` (a
    /// hint: it may have moved) and, when known, the named sub around the
    /// location.
    Eval {
        host: String,
        line: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sub: Option<String>,
    },
}

impl FileKey {
    /// The key of a file as perl names it.
    pub fn of(file: &str) -> FileKey {
        match eval_name(file) {
            Some((host, line)) => FileKey::Eval {
                host: host.to_string(),
                line,
                sub: None,
            },
            None => FileKey::Path { path: file.to_string() },
        }
    }

    pub fn display(&self) -> String {
        match self {
            FileKey::Path { path } => path.clone(),
            FileKey::Eval { host, line, sub: None } => format!("(eval)[{host}:{line}]"),
            FileKey::Eval { host, line, sub: Some(s) } => format!("(eval)[{host}:{line}] {s}"),
        }
    }
}

/// `(eval N)[host:line]` → `(host, line)`.
pub fn eval_name(name: &str) -> Option<(&str, u32)> {
    let rest = name.strip_prefix("(eval ")?;
    let inner = rest.split_once('[')?.1.strip_suffix(']')?;
    let (host, line) = inner.rsplit_once(':')?;
    Some((host, line.parse().ok()?))
}

/// A location by its text, so that it can be found again after the file
/// was edited: the lines themselves and up to [`Anchor::CONTEXT`] lines
/// each side. Lines are compared with their surrounding whitespace
/// trimmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// Where the text was (1-based) when saved.
    pub line: u32,
    /// The anchored lines (one for a breakpoint, a whole range for a
    /// truth table).
    pub text: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
}

impl Anchor {
    pub const CONTEXT: usize = 2;

    /// `count` lines of `lines` (line 1 first) from `line` on, with
    /// their context. None when the range is not in the file.
    pub fn at(lines: &[String], line: u32, count: usize) -> Option<Anchor> {
        let start = line.checked_sub(1)? as usize;
        let end = start.checked_add(count.max(1))?;
        if end > lines.len() {
            return None;
        }
        let before = lines[start.saturating_sub(Self::CONTEXT)..start].to_vec();
        let after = lines[end..(end + Self::CONTEXT).min(lines.len())].to_vec();
        Some(Anchor {
            line,
            text: lines[start..end].to_vec(),
            before,
            after,
        })
    }
}

/// Where `anchor` is in `lines` (line 1 first) now: at its saved line if
/// the text is still there; else the nearest place the whole text
/// matches (ties: the most context lines matching, then the earlier
/// one); else the same for the first line of the text alone.
pub fn relocate(lines: &[String], anchor: &Anchor) -> Option<u32> {
    relocate_in(lines, anchor, false)
}

/// [`relocate`] without the first-line fallback: the whole text or
/// nothing. For code that is generated (string evals), where a line
/// alone tells little.
pub fn relocate_exact(lines: &[String], anchor: &Anchor) -> Option<u32> {
    relocate_in(lines, anchor, true)
}

fn relocate_in(lines: &[String], anchor: &Anchor, exact: bool) -> Option<u32> {
    let text: Vec<&str> = anchor.text.iter().map(|s| s.trim()).collect();
    if text.first().is_none_or(|t| t.is_empty()) {
        return None;
    }
    let at = |i: usize| lines.get(i).map(|l| l.trim()).unwrap_or("");
    let full = |i: usize| i + text.len() <= lines.len() && text.iter().enumerate().all(|(k, t)| at(i + k) == *t);
    let want = anchor.line.checked_sub(1)? as usize;
    if full(want) {
        return Some(anchor.line);
    }
    let context = |i: usize| {
        let before = anchor
            .before
            .iter()
            .rev()
            .enumerate()
            .filter(|(k, s)| i.checked_sub(k + 1).is_some_and(|j| at(j) == s.trim()))
            .count();
        let after = anchor
            .after
            .iter()
            .enumerate()
            .filter(|(k, s)| at(i + text.len() + k) == s.trim())
            .count();
        before + after
    };
    let best = |matches: &dyn Fn(usize) -> bool| {
        (0..lines.len())
            .filter(|&i| matches(i))
            .min_by_key(|&i| ((i as i64 - want as i64).unsigned_abs(), usize::MAX - context(i), i))
            .map(|i| i as u32 + 1)
    };
    best(&full).or_else(|| if exact { None } else { best(&|i| at(i) == text[0]) })
}

/// A breakpoint by location: see [`Call::SetBreakpointSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakpointSpec {
    pub key: FileKey,
    pub anchor: Anchor,
    /// Gone once hit (the stop is reported as `resume`): a session's
    /// saved stop, to get back to where the program was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointSpecResult {
    pub id: u64,
    /// Where it was placed; None while pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Location>,
}

/// One entry of [`Call::Breakpoints`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakpointInfo {
    pub id: u64,
    /// None: pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// The spec it was placed from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<BreakpointSpec>,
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
    /// A one-shot breakpoint (`BreakpointSpec::once`): the point a
    /// session was saved at.
    Resume,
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
    fn sub_ir_params_helpers_are_optional() {
        let r: Request = serde_json::from_str(r#"{"id":1,"method":"sub_ir","params":{"sub_ref":{"kind":"main"}}}"#).unwrap();
        assert_eq!(
            r.call,
            Call::SubIr(SubIrParams { sub_ref: SubRef::Main, symexec_helpers: vec![] })
        );
        let r = Request {
            id: 2,
            call: Call::ArgSpec(SubIrParams {
                sub_ref: SubRef::Named { name: "main::f".into() },
                symexec_helpers: vec!["CGI::Util::rearrange".into()],
            }),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["method"], json!("arg_spec"));
        assert_eq!(v["params"]["symexec_helpers"], json!(["CGI::Util::rearrange"]));
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), r);
        // an older worker's ir result has neither args nor calls
        let ir: IrResult = serde_json::from_value(json!({
            "sub_ref": {"kind": "main"},
            "ir": {"file": null, "lines": null, "proto": null, "pad": [], "start_id": null,
                   "root": {"id": 0, "name": "leave", "op_type": 0, "class": "LISTOP", "flags": 0, "private": 0, "targ": 0}},
            "node_lines": [], "statement_tree": [], "anon_refs": []
        }))
        .unwrap();
        assert!(ir.args.is_none() && ir.calls.is_empty());
    }

    #[test]
    fn sub_ref_wire_format() {
        assert_eq!(
            serde_json::to_value(SubRef::Named { name: "main::f".into() }).unwrap(),
            json!({"kind":"named","name":"main::f"})
        );
        assert_eq!(serde_json::to_value(SubRef::Main).unwrap(), json!({"kind":"main"}));
    }

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(String::from).collect()
    }

    #[test]
    fn anchor_at_takes_context() {
        let l = lines("a\nb\nc\nd\ne\nf");
        let a = Anchor::at(&l, 3, 2).unwrap();
        assert_eq!((a.line, a.text, a.before, a.after), (3, lines("c\nd"), lines("a\nb"), lines("e\nf")));
        let a = Anchor::at(&l, 1, 1).unwrap();
        assert_eq!((a.before.len(), a.after), (0, lines("b\nc")));
        let a = Anchor::at(&l, 6, 1).unwrap();
        assert_eq!((a.before, a.after.len()), (lines("d\ne"), 0));
        assert!(Anchor::at(&l, 6, 2).is_none());
        assert!(Anchor::at(&l, 0, 1).is_none());
    }

    #[test]
    fn relocate_finds_moved_text() {
        let orig = lines("sub f {\n  my $x = 1;\n  note();\n  return $x;\n}\n");
        let a = Anchor::at(&orig, 3, 1).unwrap();
        // unchanged: the saved line
        assert_eq!(relocate(&orig, &a), Some(3));
        // two lines inserted above: found by text, whitespace ignored
        let moved = lines("# c\n# d\nsub f {\n  my $x = 1;\n      note();\n  return $x;\n}\n");
        assert_eq!(relocate(&moved, &a), Some(5));
        // several copies: the nearest to the saved line wins ...
        let dup = lines("note();\nx\nx\nnote();\nx\nx\nx\nx\nnote();\n");
        assert_eq!(relocate(&dup, &a), Some(4));
        // ... unless the context tells them apart at the same distance
        let tie = lines("note();\n  my $x = 1;\n  note();\n  return $x;\n");
        let a2 = Anchor::at(&orig, 3, 1).unwrap();
        let mut a2 = a2;
        a2.line = 2;
        assert_eq!(relocate(&tie, &a2), Some(3));
        // gone: None; a blank anchor never matches
        assert_eq!(relocate(&lines("a\nb\n"), &a), None);
        let blank = Anchor { line: 1, text: lines(" "), before: vec![], after: vec![] };
        assert_eq!(relocate(&lines(" \n \n"), &blank), None);
    }

    #[test]
    fn relocate_range_falls_back_to_its_first_line() {
        let orig = lines("if ($a) {\n  one();\n  two();\n}\n");
        let a = Anchor::at(&orig, 1, 4).unwrap();
        let edited = lines("\nif ($a) {\n  one();\n  three();\n}\n");
        assert_eq!(relocate(&edited, &a), Some(2));
        let a = Anchor::at(&orig, 2, 2).unwrap();
        assert_eq!(relocate(&edited, &a), Some(3));
        assert_eq!(relocate_exact(&edited, &a), None, "exact: the whole text or nothing");
        assert_eq!(relocate_exact(&orig, &a), Some(2));
    }

    #[test]
    fn file_key_wire_format() {
        let k = FileKey::of("(eval 7)[lib/Foo.pm:12]");
        assert_eq!(k, FileKey::Eval { host: "lib/Foo.pm".into(), line: 12, sub: None });
        assert_eq!(serde_json::to_value(&k).unwrap(), json!({"kind":"eval","host":"lib/Foo.pm","line":12}));
        let k = FileKey::of("lib/Foo.pm");
        assert_eq!(serde_json::to_value(&k).unwrap(), json!({"kind":"path","path":"lib/Foo.pm"}));
        assert_eq!(eval_name("(eval 3)[x.pl:4]"), Some(("x.pl", 4)));
        assert_eq!(eval_name("(eval 3)"), None);
        let r = Request { id: 1, call: Call::Breakpoints };
        assert_eq!(serde_json::to_value(&r).unwrap(), json!({"id":1,"method":"breakpoints"}));
    }
}
