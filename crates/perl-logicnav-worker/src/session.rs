//! Request dispatch over one embedded interpreter.
//!
//! State machine: `Unloaded` → (`load`) → `Loaded`. The debugger states
//! (`Running` / `Stopped` / `Exited`) come with phase 5; until then the
//! debugger methods answer with an error.

use std::collections::BTreeMap;
use std::time::Instant;

use inspect_capture::dbsrc;
use inspect_core::passes::{self, logic};
use libperl_rs::{Cv, Op, Perl, perl_call};
use logicnav_protocol::{
    Call, FileInfo, HelloResult, IrResult, LoadParams, LoadResult, LogLevel, LogicRangeParams,
    LogicRangeResult, PROTOCOL_VERSION, PerlInfo, Request, Response, SourceOrigin, SourceParams,
    SourceResult, SubRef, SubsParams,
};
use serde_json::Value;

use crate::index::Index;
use crate::transport::Transport;

pub struct Session {
    /// perl's arguments from the worker's command line (after `--`).
    argv: Vec<String>,
    transport: Transport,
    perl: Option<Perl>,
    main_file: Option<String>,
    index: Index,
}

impl Session {
    pub fn new(argv: Vec<String>, transport: Transport) -> Session {
        Session {
            argv,
            transport,
            perl: None,
            main_file: None,
            index: Index::default(),
        }
    }

    /// Serve requests until `shutdown` or EOF.
    pub fn serve(&mut self) {
        while let Some(line) = self.transport.recv() {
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
                Err(e) => Response::err(req.id, e),
            };
            self.transport.respond(resp);
            if shutdown {
                break;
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
            Call::Shutdown => ok(Value::Null),
            Call::Run
            | Call::Continue
            | Call::StepLine
            | Call::StepOver
            | Call::SetBreakpoint(_)
            | Call::ClearBreakpoint(_)
            | Call::CallSub(_)
            | Call::EvalString(_)
            | Call::Stack => Err("not implemented yet (debugger phase)".into()),
        }
    }

    fn perl(&self) -> Result<&Perl, String> {
        self.perl.as_ref().ok_or_else(|| "program not loaded (send `load` first)".to_string())
    }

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
        let files = if rc == 0 {
            let perl = self.perl.as_ref().expect("just set");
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
            .subs
            .iter()
            .filter(|s| p.file.as_deref().is_none_or(|f| s.file.as_deref() == Some(f)))
            // the empty DB::DB from the worker's own debugger preamble
            .filter(|s| !(s.package == "DB" && s.name == "DB"))
            .map(Index::sub_info)
            .collect())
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
        let range = logic::analyze_logic_range(&captured.ir, lo..=hi).map_err(|e| e.to_string())?;
        Ok(LogicRangeResult {
            target,
            target_name,
            range,
        })
    }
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
