//! Request dispatch over one embedded interpreter.
//!
//! ```text
//! Unloaded --load--> Loaded --run / step--> Running <--continue / step-- Stopped
//!                                             |  ^-- DB::DB ------------'
//!                                             '--perl_run returns--> Exited
//! ```
//!
//! Requests are read by [`Session::serve`] from the top level and, while
//! the program is stopped, by the same loop nested inside `DB::DB` (see
//! `perldb.rs`). A `continue` / `step` answers, then returns from the
//! nested loop so perl goes on.

use std::collections::BTreeMap;
use std::time::Instant;

use inspect_capture::dbsrc;
use inspect_core::passes::{self, logic};
use libperl_rs::{Cv, Op, Perl, perl_call};
use logicnav_protocol::{
    BreakpointParams, BreakpointResult, Call, ClearBreakpointParams, EventKind, FileInfo, FileKind,
    HelloResult, IrResult, LoadParams, LoadResult, LogLevel, LogicRangeParams, LogicRangeResult,
    PROTOCOL_VERSION, PerlInfo, Request, Response, SourceOrigin, SourceParams, SourceResult,
    StopReason, StoppedParams, SubRef, SubsParams,
};
use serde_json::Value;

use crate::calls;
use crate::index::Index;
use crate::perldb;
use crate::transport::Transport;
use crate::values::{self, Registry, ValueTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Unloaded,
    /// `perl_parse` done with this return code (0 = compiled).
    Loaded(i32),
    Running,
    Stopped,
    Exited(i32),
}

/// What the serve loop does after answering a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Nothing,
    /// Call `perl_run`.
    Run,
    /// Return from the nested loop into perl.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Line,
    /// Stop at the next statement whose sub depth is at most this.
    Over(u32),
}

struct Breakpoint {
    id: u64,
    file: String,
    line: u32,
    op: *mut libperl_rs::OP,
}

pub struct Session {
    /// perl's arguments from the worker's command line (after `--`).
    argv: Vec<String>,
    transport: Transport,
    perl: Option<Perl>,
    main_file: Option<String>,
    index: Index,
    /// Referents handed to the GUI by `eval_string` / `expand_value`.
    values: ValueTable,
    /// perl's library directories (`%Config`), longest first.
    lib_dirs: Vec<(String, FileKind)>,
    phase: Phase,
    after: After,
    breakpoints: Vec<Breakpoint>,
    next_breakpoint: u64,
    step: Option<Step>,
    /// The program was started with a step: the first stop is `entry`.
    entry_pending: bool,
}

impl Session {
    pub fn new(argv: Vec<String>, transport: Transport) -> Session {
        Session {
            argv,
            transport,
            perl: None,
            main_file: None,
            index: Index::default(),
            values: ValueTable::default(),
            lib_dirs: Vec::new(),
            phase: Phase::Unloaded,
            after: After::Nothing,
            breakpoints: Vec::new(),
            next_breakpoint: 1,
            step: None,
            entry_pending: false,
        }
    }

    /// Serve requests until `shutdown` or EOF.
    pub fn serve(&mut self) {
        self.serve_loop(false);
    }

    /// `nested`: called from `DB::DB` while the program is stopped; a
    /// resume returns to perl, and losing the GUI ends the process (the
    /// perl frames above cannot be unwound).
    fn serve_loop(&mut self, nested: bool) {
        loop {
            let Some(line) = self.transport.recv() else {
                if nested {
                    std::process::exit(0);
                }
                return;
            };
            if line.trim().is_empty() {
                continue;
            }
            let req: Request = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    // Without an id there is nothing to answer; log it.
                    let id = serde_json::from_str::<Value>(&line)
                        .ok()
                        .and_then(|v| v.get("id")?.as_u64());
                    match id {
                        Some(id) => self.transport.respond(Response::err(id, format!("bad request: {e}"))),
                        None => self.transport.log(LogLevel::Error, format!("bad request line: {e}")),
                    }
                    continue;
                }
            };
            let shutdown = matches!(req.call, Call::Shutdown);
            let resp = match self.dispatch(req.call) {
                Ok(v) => Response {
                    id: req.id,
                    result: Some(v),
                    error: None,
                },
                Err(e) => {
                    self.after = After::Nothing;
                    Response::err(req.id, e)
                }
            };
            self.transport.respond(resp);
            if shutdown {
                if nested {
                    std::process::exit(0);
                }
                return;
            }
            match std::mem::replace(&mut self.after, After::Nothing) {
                After::Nothing => {}
                After::Run => self.run_program(),
                After::Resume => {
                    if nested {
                        return;
                    }
                }
            }
        }
    }

    fn dispatch(&mut self, call: Call) -> Result<Value, String> {
        fn ok<T: serde::Serialize>(v: T) -> Result<Value, String> {
            serde_json::to_value(v).map_err(|e| e.to_string())
        }
        match call {
            Call::Hello(p) => {
                if p.protocol_version != PROTOCOL_VERSION {
                    return Err(format!(
                        "protocol version {} not supported (worker speaks {PROTOCOL_VERSION})",
                        p.protocol_version
                    ));
                }
                ok(HelloResult {
                    protocol_version: PROTOCOL_VERSION,
                    perl: PerlInfo {
                        version: libperl_rs::PERL_VERSION.to_string(),
                        threaded: cfg!(perl_useithreads),
                    },
                    pid: std::process::id(),
                    perldb_bits: dbsrc::PERLDB_BITS,
                    argv: self.argv.clone(),
                })
            }
            Call::Load(p) => ok(self.load(p)?),
            Call::Files => ok(self.files()?),
            Call::Source(p) => ok(self.source(p)?),
            Call::Subs(p) => ok(self.subs(p)?),
            Call::SubIr(p) => ok(self.ir(p.sub_ref)?),
            Call::MainIr => ok(self.ir(SubRef::Main)?),
            Call::LogicRange(p) => ok(self.logic_range(p)?),
            Call::Shutdown => {
                let Session { perl, values, .. } = self;
                if let Some(perl) = perl {
                    values.release_all(perl);
                }
                ok(Value::Null)
            }
            Call::Run => {
                self.require_startable()?;
                self.after = After::Run;
                ok(Value::Null)
            }
            Call::Continue => {
                let perl = self.require_stopped()?;
                perldb::set_single(perl, 0);
                self.step = None;
                self.after = After::Resume;
                ok(Value::Null)
            }
            Call::StepLine => {
                self.start_step(Step::Line)?;
                ok(Value::Null)
            }
            Call::StepOver => {
                let depth = self.perl.as_ref().map(perldb::sub_depth).unwrap_or(0);
                self.start_step(Step::Over(depth))?;
                ok(Value::Null)
            }
            Call::SetBreakpoint(p) => ok(self.set_breakpoint(p)?),
            Call::ClearBreakpoint(p) => ok(self.clear_breakpoint(p)?),
            Call::CallSub(p) => {
                let perl = self.require_callable()?;
                let r = calls::call_sub(perl, &p.name, &p.args)?;
                self.after_perl_call();
                ok(r)
            }
            Call::EvalString(p) => {
                self.require_callable()?;
                let Session { perl: Some(perl), values: table, index, .. } = self else { unreachable!() };
                let mut reg = Registry { table, index };
                let r = calls::eval_string(perl, &p.code, |sv| values::describe(perl, sv, Some(&mut reg)));
                self.after_perl_call();
                ok(r)
            }
            Call::ExpandValue(p) => {
                self.require_callable()?;
                let Session { perl: Some(perl), values: table, index, .. } = self else { unreachable!() };
                let r = values::expand(perl, &mut Registry { table, index }, &p)?;
                self.after_perl_call();
                ok(r)
            }
            Call::ReleaseValues(p) => {
                self.require_callable()?;
                let Session { perl: Some(perl), values, .. } = self else { unreachable!() };
                values.release(perl, &p.handles);
                self.after_perl_call();
                ok(Value::Null)
            }
            Call::Stack => {
                let perl = self.perl.as_ref().ok_or("program not loaded (send `load` first)")?;
                ok(perldb::stack(perl, &mut self.index))
            }
        }
    }

    fn perl(&self) -> Result<&Perl, String> {
        self.perl.as_ref().ok_or_else(|| "program not loaded (send `load` first)".to_string())
    }

    // ---------------------------------------------------------- debugger

    fn require_startable(&self) -> Result<&Perl, String> {
        match self.phase {
            Phase::Unloaded => Err("program not loaded (send `load` first)".into()),
            Phase::Loaded(0) => self.perl(),
            Phase::Loaded(rc) => Err(format!("the program did not compile (perl_parse rc={rc})")),
            Phase::Running | Phase::Stopped => Err("the program is already running".into()),
            Phase::Exited(_) => Err("the program has exited; start a new worker to run it again".into()),
        }
    }

    fn require_stopped(&self) -> Result<&Perl, String> {
        match self.phase {
            Phase::Stopped => self.perl(),
            _ => Err("the program is not stopped".into()),
        }
    }

    /// Calls into the program are possible whenever the interpreter is
    /// not busy running it: compiled, stopped, or finished.
    fn require_callable(&self) -> Result<&Perl, String> {
        match self.phase {
            Phase::Unloaded => Err("program not loaded (send `load` first)".into()),
            Phase::Loaded(rc) if rc != 0 => Err(format!("the program did not compile (perl_parse rc={rc})")),
            Phase::Running => Err("the program is running".into()),
            _ => self.perl(),
        }
    }

    fn start_step(&mut self, step: Step) -> Result<(), String> {
        match self.phase {
            Phase::Stopped => {
                let perl = self.perl()?;
                perldb::set_single(perl, 1);
                self.step = Some(step);
                self.after = After::Resume;
            }
            _ => {
                let perl = self.require_startable()?;
                perldb::set_single(perl, 1);
                self.step = Some(step);
                self.entry_pending = true;
                self.after = After::Run;
            }
        }
        Ok(())
    }

    /// `perl_run`, with `DB::DB` reporting to this session.
    fn run_program(&mut self) {
        let Some(my_perl) = self.perl.as_ref().map(|p| p.as_ptr()) else { return };
        self.phase = Phase::Running;
        perldb::set_session(self as *mut Session);
        let rc = unsafe { libperl_rs::perl_run(my_perl) };
        perldb::set_session(std::ptr::null_mut());
        self.phase = Phase::Exited(rc);
        self.step = None;
        self.entry_pending = false;
        if let Some(perl) = &self.perl {
            perldb::flush_stdio(perl);
        }
        self.notify_sub_changes();
        self.transport.event(EventKind::Exited { code: rc });
    }

    /// `DB::DB`: decide whether this statement is a stop; if so, serve
    /// requests until a resume.
    pub(crate) fn on_dbstate(&mut self, perl: &Perl) {
        let cop = libperl_rs::PL_curcop!(perl.as_ptr()) as *const libperl_rs::OP;
        let depth = perldb::sub_depth(perl);
        let reason = if perldb::has_break_flag(cop) {
            Some(StopReason::Breakpoint)
        } else {
            match self.step {
                Some(Step::Line) => Some(StopReason::Step),
                Some(Step::Over(d)) if depth <= d => Some(StopReason::Step),
                Some(Step::Over(_)) => None,
                // the program set $DB::single itself
                None if perldb::single(perl) != 0 => Some(StopReason::Step),
                None => None,
            }
        };
        let Some(mut reason) = reason else { return };
        if self.entry_pending {
            reason = StopReason::Entry;
            self.entry_pending = false;
        }
        self.step = None;
        perldb::set_single(perl, 0);
        perldb::flush_stdio(perl);
        self.phase = Phase::Stopped;
        self.notify_sub_changes();
        let (file, line) = perldb::current_position(perl);
        let sub_ref = perldb::current_cv(perl)
            .and_then(|cv| perldb::describe_cv(perl, &mut self.index, cv).0);
        self.transport.event(EventKind::Stopped(StoppedParams {
            reason,
            file,
            line,
            sub_ref,
            depth,
        }));
        self.serve_loop(true);
        self.phase = Phase::Running;
    }

    fn after_perl_call(&mut self) {
        if let Some(perl) = &self.perl {
            perldb::flush_stdio(perl);
        }
        self.notify_sub_changes();
    }

    /// Tell the GUI about subs that appeared or disappeared.
    fn notify_sub_changes(&mut self) {
        let Some(perl) = self.perl.as_ref() else { return };
        if let Some((added, removed)) = self.index.refresh_diff(perl) {
            self.transport.event(EventKind::NewSubs { added, removed });
        }
    }

    fn set_breakpoint(&mut self, p: BreakpointParams) -> Result<BreakpointResult, String> {
        let perl = self.require_callable()?;
        let (line, op) = perldb::line_cop(perl, &p.file, p.line)
            .ok_or_else(|| format!("no statement at or after {}:{}", p.file, p.line))?;
        if let Some(b) = self.breakpoints.iter().find(|b| b.op == op) {
            return Ok(BreakpointResult { id: b.id, line: b.line });
        }
        perldb::set_break_flag(op, true);
        let id = self.next_breakpoint;
        self.next_breakpoint += 1;
        self.breakpoints.push(Breakpoint {
            id,
            file: p.file,
            line,
            op,
        });
        Ok(BreakpointResult { id, line })
    }

    fn clear_breakpoint(&mut self, p: ClearBreakpointParams) -> Result<Value, String> {
        let pos = self
            .breakpoints
            .iter()
            .position(|b| b.id == p.id)
            .ok_or_else(|| format!("no breakpoint {}", p.id))?;
        let b = self.breakpoints.remove(pos);
        if !self.breakpoints.iter().any(|o| o.op == b.op) {
            perldb::set_break_flag(b.op, false);
        }
        let _ = &b.file;
        Ok(Value::Null)
    }

    // ------------------------------------------------------------ loading

    fn load(&mut self, p: LoadParams) -> Result<LoadResult, String> {
        if self.perl.is_some() {
            return Err("already loaded; start a new worker to reload".into());
        }
        let argv = p.argv.unwrap_or_else(|| self.argv.clone());
        let mut args = vec!["perl-logicnav-worker".to_string()];
        args.extend(argv);

        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.extend(p.env);
        if env.contains_key("PERL5DB") {
            self.transport.log(
                LogLevel::Warn,
                "PERL5DB in the environment is replaced by the worker's debugger preamble",
            );
        }
        env.remove("PERL5DB");
        let mut envp: Vec<String> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        envp.push(dbsrc::perl5db_env(dbsrc::PERLDB_BITS));

        let started = Instant::now();
        let mut perl = Perl::new();
        dbsrc::perldb_prepare(&perl, dbsrc::PERLDB_BITS);
        let rc = perl.parse(&args, &envp);
        let main_file = if rc == 0 {
            perl.get_sv("0", 0)
                .map(|sv| String::from_utf8_lossy(sv.pv(&perl)).into_owned())
        } else {
            None
        };
        self.main_file = main_file.clone();
        self.perl = Some(perl);
        self.phase = Phase::Loaded(rc);
        let files = if rc == 0 {
            let perl = self.perl.as_ref().expect("just set");
            perldb::install(perl);
            self.lib_dirs = lib_dirs(perl);
            self.index.refresh(perl);
            self.files()?
        } else {
            Vec::new()
        };
        Ok(LoadResult {
            rc,
            main_file,
            files,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// `%INC` as path → key.
    fn inc_map(&self) -> Result<BTreeMap<String, String>, String> {
        let perl = self.perl()?;
        let name = c"main::INC";
        let hv = perl_call!(perl.as_ptr(), Perl_get_hv(name.as_ptr(), 0));
        let mut out = BTreeMap::new();
        if hv.is_null() {
            return Ok(out);
        }
        let hv = unsafe { libperl_rs::Hv::from_raw_unchecked(hv) };
        for (k, v) in hv.iter(perl) {
            let key = String::from_utf8_lossy(k).into_owned();
            let path = String::from_utf8_lossy(v.pv(perl)).into_owned();
            out.insert(path, key);
        }
        Ok(out)
    }

    fn files(&self) -> Result<Vec<FileInfo>, String> {
        let perl = self.perl()?;
        let inc = self.inc_map()?;
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut push = |path: String, out: &mut Vec<FileInfo>| {
            if !seen.insert(path.clone()) {
                return;
            }
            out.push(FileInfo {
                is_main: self.main_file.as_deref() == Some(path.as_str()),
                has_source: dbsrc::has_source(perl, &path),
                inc_key: inc.get(&path).cloned(),
                kind: self.file_kind(&path),
                path,
            });
        };
        if let Some(m) = &self.main_file {
            push(m.clone(), &mut out);
        }
        for f in dbsrc::known_files(perl) {
            push(f, &mut out);
        }
        for path in inc.keys() {
            push(path.clone(), &mut out);
        }
        Ok(out)
    }

    fn source(&self, p: SourceParams) -> Result<SourceResult, String> {
        let perl = self.perl()?;
        let (lines, origin) = match dbsrc::file_source_lines(perl, &p.file) {
            Some(src) => (
                src.into_iter()
                    .skip(1)
                    .map(|l| l.unwrap_or_default().trim_end_matches(['\n', '\r']).to_string())
                    .collect::<Vec<_>>(),
                SourceOrigin::Interpreter,
            ),
            None => {
                let text = std::fs::read_to_string(&p.file)
                    .map_err(|e| format!("{}: {e}", p.file))?;
                (text.lines().map(String::from).collect(), SourceOrigin::Disk)
            }
        };
        let mut cop_lines = std::collections::BTreeSet::new();
        for s in &self.index.subs {
            if s.file.as_deref() == Some(p.file.as_str()) && !s.xsub {
                collect_cop_lines(perl, s.cv.root_op(), &mut cop_lines);
            }
        }
        for e in self.index.anon.values() {
            if e.file.as_deref() == Some(p.file.as_str()) {
                collect_cop_lines(perl, e.cv.root_op(), &mut cop_lines);
            }
        }
        if self.main_file.as_deref() == Some(p.file.as_str()) {
            let root = libperl_rs::PL_main_root!(perl.as_ptr());
            collect_cop_lines(perl, Op::from_raw(root), &mut cop_lines);
        }
        Ok(SourceResult {
            file: p.file,
            lines,
            origin,
            cop_lines: cop_lines.into_iter().collect(),
        })
    }

    fn subs(&mut self, p: SubsParams) -> Result<Vec<logicnav_protocol::SubInfo>, String> {
        let perl = self.perl.as_ref().ok_or("program not loaded (send `load` first)")?;
        self.index.refresh(perl);
        Ok(self
            .index
            .unique_subs(p.file.as_deref())
            .into_iter()
            .map(Index::sub_info)
            .collect())
    }

    /// Library or program, by the longest library directory prefix. An
    /// eval's `(eval N)[file:line]` is classified by `file`.
    fn file_kind(&self, path: &str) -> FileKind {
        let path = eval_host_file(path).unwrap_or(path);
        self.lib_dirs
            .iter()
            .find(|(dir, _)| path.strip_prefix(dir.as_str()).is_some_and(|rest| rest.starts_with('/')))
            .map(|(_, k)| *k)
            .unwrap_or_default()
    }

    fn capture(&self, r: &SubRef) -> Result<inspect_capture::Captured, String> {
        let perl = self.perl()?;
        match self.index.resolve(perl, r)? {
            None => inspect_capture::capture_main_full(perl),
            Some(cv) => inspect_capture::capture_sub_full(perl, cv),
        }
    }

    fn ir(&mut self, r: SubRef) -> Result<IrResult, String> {
        let captured = self.capture(&r)?;
        let anon_refs = self.index.register_anons(&r, &captured);
        let ir = captured.ir;
        Ok(IrResult {
            node_lines: passes::node_lines(&ir),
            statement_tree: passes::statement_tree(&ir),
            anon_refs,
            sub_ref: r,
            ir,
        })
    }

    fn logic_range(&mut self, p: LogicRangeParams) -> Result<LogicRangeResult, String> {
        let (lo, hi) = (p.start.min(p.end), p.start.max(p.end));
        let (target, target_name) = match self.index.target_for(&p.file, lo, hi) {
            Some(t) => t,
            None if self.main_file.as_deref() == Some(p.file.as_str()) => {
                (SubRef::Main, "main program".to_string())
            }
            None => return Err(format!("no sub of {} covers lines {lo}-{hi}", p.file)),
        };
        let captured = self.capture(&target)?;
        self.index.register_anons(&target, &captured);
        let opts = logic::LogicOpts { identity: p.identity, full_trace: true, ..Default::default() };
        let range = logic::analyze_logic_range_with(&captured.ir, lo..=hi, &opts).map_err(|e| e.to_string())?;
        Ok(LogicRangeResult {
            target,
            target_name,
            range,
        })
    }
}

/// `(eval N)[file:line]` → `file`.
fn eval_host_file(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("(eval ")?;
    let inner = rest.split_once('[')?.1.strip_suffix(']')?;
    Some(inner.rsplit_once(':')?.0)
}

/// perl's library directories from `%Config`, longest first so that a
/// nested directory (`archlib` under `privlib`) wins the prefix match.
fn lib_dirs(perl: &Perl) -> Vec<(String, FileKind)> {
    const KEYS: [(&str, FileKind); 6] = [
        ("privlibexp", FileKind::Core),
        ("archlibexp", FileKind::Core),
        ("sitelibexp", FileKind::Site),
        ("sitearchexp", FileKind::Site),
        ("vendorlibexp", FileKind::Vendor),
        ("vendorarchexp", FileKind::Vendor),
    ];
    let code = format!(
        "require Config; join qq(\n), map {{ $Config::Config{{$_}} // '' }} qw({})",
        KEYS.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(" ")
    );
    let r = calls::eval_string(perl, &code, |sv| values::describe(perl, sv, None));
    let Some(text) = r.values.first().map(|v| v.display()) else { return Vec::new() };
    let mut out: Vec<(String, FileKind)> = text
        .lines()
        .zip(KEYS.iter())
        .filter(|(dir, _)| !dir.is_empty())
        .map(|(dir, (_, kind))| (dir.trim_end_matches('/').to_string(), *kind))
        .collect();
    out.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
    out.dedup();
    out
}

/// Every COP line under `root` (tree order).
fn collect_cop_lines(perl: &Perl, root: Option<Op>, out: &mut std::collections::BTreeSet<u32>) {
    let mut stack: Vec<Op> = root.into_iter().collect();
    while let Some(o) = stack.pop() {
        if let Some(cop) = o.as_cop(perl) {
            let l = cop.line();
            if l > 0 {
                out.insert(l);
            }
        }
        if (o.flags() as u32 & libperl_rs::OPf_KIDS) != 0 {
            stack.extend(o.kids());
        }
    }
}

#[allow(dead_code)]
fn _cv_is_copy(c: Cv) -> Cv {
    c
}
