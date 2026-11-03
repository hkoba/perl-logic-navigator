//! The worker process seen from the GUI: spawn it with the control socket
//! on fd 3 and its stdio piped into the console, read everything it says
//! on a thread, and match responses to pending calls.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;

use futures::channel::{mpsc, oneshot};
use logicnav_protocol::{Call, EventKind, Outgoing, Request, Response};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// What the reader threads deliver to the UI.
pub enum WorkerMsg {
    Response(Response),
    Event(EventKind),
    Output(Stream, String),
    /// The control connection closed (`detail` says how).
    Gone(String),
}

type Pending = Rc<RefCell<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct WorkerClient {
    child: Child,
    ctl_w: UnixStream,
    pending: Pending,
    next_id: Cell<u64>,
    pub pid: u32,
}

/// Where the worker binary is: `$LOGICNAV_WORKER`, else next to this
/// executable.
pub fn worker_path() -> PathBuf {
    if let Ok(p) = std::env::var("LOGICNAV_WORKER") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let mut p = std::env::current_exe().unwrap_or_default();
    p.set_file_name("perl-logicnav-worker");
    p
}

impl WorkerClient {
    /// Start the worker on `perl_args`, with `env` added to its (and so
    /// perl's) environment, in `cwd` when given.
    pub fn spawn(
        perl_args: &[String],
        env: &[(String, String)],
        cwd: Option<&std::path::Path>,
        tx: mpsc::UnboundedSender<WorkerMsg>,
    ) -> anyhow::Result<WorkerClient> {
        let (ours, theirs) = UnixStream::pair()?;
        let theirs_fd = theirs.into_raw_fd();
        let path = worker_path();
        let mut cmd = Command::new(&path);
        cmd.arg("--ctl-fd").arg("3").arg("--").args(perl_args);
        cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                // dup2 clears FD_CLOEXEC on the target fd
                if libc::dup2(theirs_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("cannot start {}: {e}", path.display()))?;
        unsafe { libc::close(theirs_fd) };
        let pid = child.id();

        // control: responses and events
        let ctl_r = ours.try_clone()?;
        let tx_ctl = tx.clone();
        std::thread::Builder::new()
            .name("worker-ctl".into())
            .spawn(move || {
                let mut lines = BufReader::new(ctl_r).lines();
                while let Some(Ok(line)) = lines.next() {
                    let msg = match serde_json::from_str::<Outgoing>(&line) {
                        Ok(Outgoing::Response(r)) => WorkerMsg::Response(r),
                        Ok(Outgoing::Event(e)) => WorkerMsg::Event(e.kind),
                        Err(e) => WorkerMsg::Event(EventKind::Log {
                            level: logicnav_protocol::LogLevel::Error,
                            text: format!("unparsable worker line: {e}: {line}"),
                        }),
                    };
                    if tx_ctl.unbounded_send(msg).is_err() {
                        return;
                    }
                }
                let _ = tx_ctl.unbounded_send(WorkerMsg::Gone("control connection closed".into()));
            })?;
        // the program's stdout / stderr
        for (stream, reader) in [
            (Stream::Stdout, child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)),
            (Stream::Stderr, child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)),
        ] {
            let Some(reader) = reader else { continue };
            let tx = tx.clone();
            std::thread::Builder::new()
                .name(format!("worker-{stream:?}"))
                .spawn(move || {
                    let mut lines = BufReader::new(reader).lines();
                    while let Some(Ok(line)) = lines.next() {
                        if tx.unbounded_send(WorkerMsg::Output(stream, line)).is_err() {
                            return;
                        }
                    }
                })?;
        }
        log::info!("worker {} started (pid {pid}, fd {})", path.display(), ours.as_raw_fd());
        Ok(WorkerClient {
            child,
            ctl_w: ours,
            pending: Rc::new(RefCell::new(HashMap::new())),
            next_id: Cell::new(1),
            pid,
        })
    }

    /// Send a request; the returned receiver resolves with its result.
    pub fn call(&self, call: Call) -> oneshot::Receiver<Result<Value, String>> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(id, tx);
        let line = serde_json::to_string(&Request { id, call }).expect("serializable request");
        let mut w = &self.ctl_w;
        if let Err(e) = w.write_all(line.as_bytes()).and_then(|_| w.write_all(b"\n")) {
            if let Some(tx) = self.pending.borrow_mut().remove(&id) {
                let _ = tx.send(Err(format!("worker write failed: {e}")));
            }
        }
        rx
    }

    /// Route a response to the call waiting for it.
    pub fn on_response(&self, resp: Response) {
        if let Some(tx) = self.pending.borrow_mut().remove(&resp.id) {
            let r = match resp.error {
                Some(e) => Err(e.message),
                None => Ok(resp.result.unwrap_or(Value::Null)),
            };
            let _ = tx.send(r);
        } else {
            log::warn!("response for unknown request {}", resp.id);
        }
    }

    /// Fail every pending call (the worker is gone).
    pub fn fail_all(&self, reason: &str) {
        for (_, tx) in self.pending.borrow_mut().drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    }
}

impl Drop for WorkerClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Await a call's typed result.
pub async fn typed<R: serde::de::DeserializeOwned>(
    rx: oneshot::Receiver<Result<Value, String>>,
) -> Result<R, String> {
    match rx.await {
        Ok(Ok(v)) => serde_json::from_value(v).map_err(|e| format!("bad result: {e}")),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("worker went away".into()),
    }
}
