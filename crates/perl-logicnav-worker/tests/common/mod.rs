//! A worker started over the control fd (fd 3), the way the GUI does.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use logicnav_protocol::*;
use serde_json::Value;

pub struct Worker {
    pub child: std::process::Child,
    ctl_w: UnixStream,
    ctl_r: BufReader<UnixStream>,
    next_id: u64,
    /// Events seen while waiting for responses.
    pub events: Vec<EventKind>,
    program_stdout: Arc<Mutex<String>>,
}

impl Worker {
    pub fn start(perl_args: &[&str]) -> Worker {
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

    pub fn read_line(&mut self) -> Outgoing {
        let mut buf = String::new();
        let n = self.ctl_r.read_line(&mut buf).expect("read");
        assert!(n > 0, "worker closed the control connection");
        serde_json::from_str::<Outgoing>(buf.trim_end()).expect("outgoing json")
    }

    /// Send a call and return its result; events on the way are kept in
    /// `events`.
    pub fn call(&mut self, call: Call) -> Result<Value, String> {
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

    pub fn ok<T: serde::de::DeserializeOwned>(&mut self, call: Call) -> T {
        let v = self.call(call).expect("call succeeds");
        serde_json::from_value(v).expect("typed result")
    }

    /// The next event (responses are not expected here).
    pub fn event(&mut self) -> EventKind {
        match self.read_line() {
            Outgoing::Event(e) => e.kind,
            Outgoing::Response(r) => panic!("unexpected response {r:?}"),
        }
    }

    /// The program's stdout once `done` holds for it (or after 2 s).
    pub fn stdout_until(&self, done: impl Fn(&str) -> bool) -> String {
        let start = std::time::Instant::now();
        loop {
            let out = self.program_stdout.lock().unwrap().clone();
            if done(&out) || start.elapsed() > std::time::Duration::from_secs(2) {
                return out;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub fn stopped(&mut self) -> StoppedParams {
        loop {
            match self.event() {
                EventKind::Stopped(s) => return s,
                EventKind::Log { .. } | EventKind::NewSubs { .. } | EventKind::BreakpointResolved { .. } => continue,
                other => panic!("expected a stop, got {other:?}"),
            }
        }
    }

    /// The next `breakpoint_resolved`; a stop before it is a failure.
    pub fn resolved(&mut self) -> (u64, String, u32) {
        loop {
            match self.event() {
                EventKind::BreakpointResolved { id, file, line } => return (id, file, line),
                EventKind::Log { .. } | EventKind::NewSubs { .. } => continue,
                other => panic!("expected a breakpoint to resolve, got {other:?}"),
            }
        }
    }

    pub fn exited(&mut self) -> i32 {
        loop {
            match self.event() {
                EventKind::Exited { code } => return code,
                EventKind::Log { .. } | EventKind::NewSubs { .. } => continue,
                other => panic!("expected the exit, got {other:?}"),
            }
        }
    }
}

