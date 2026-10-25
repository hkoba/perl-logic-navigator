//! NDJSON over one bidirectional fd (or stdin/stdout with `--stdio`).
//!
//! A reader thread turns incoming lines into channel messages so the main
//! thread, which owns the interpreter, can block on the channel (also from
//! inside a debugger hook later).

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};

use logicnav_protocol::{Event, EventKind, LogLevel, Outgoing, Response};

pub enum Incoming {
    Line(String),
    Eof,
}

pub struct Transport {
    rx: Receiver<Incoming>,
    out: Mutex<Box<dyn Write + Send>>,
}

impl Transport {
    /// Protocol on `fd` (read and written through two dups of it).
    pub fn from_fd(fd: RawFd) -> io::Result<Transport> {
        let rfd = unsafe { libc::dup(fd) };
        let wfd = unsafe { libc::dup(fd) };
        if rfd < 0 || wfd < 0 {
            return Err(io::Error::last_os_error());
        }
        let reader = unsafe { File::from_raw_fd(rfd) };
        let writer = unsafe { File::from_raw_fd(wfd) };
        Ok(Self::new(Box::new(reader), Box::new(writer)))
    }

    /// Protocol on stdin / stdout (for driving the worker by hand; the
    /// program's own output then interleaves with the protocol).
    pub fn stdio() -> Transport {
        Self::new(Box::new(io::stdin()), Box::new(io::stdout()))
    }

    fn new(reader: Box<dyn io::Read + Send>, writer: Box<dyn Write + Send>) -> Transport {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("logicnav-reader".into())
            .spawn(move || {
                let mut lines = BufReader::new(reader).lines();
                while let Some(Ok(line)) = lines.next() {
                    if tx.send(Incoming::Line(line)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Incoming::Eof);
            })
            .expect("spawn reader thread");
        Transport {
            rx,
            out: Mutex::new(writer),
        }
    }

    /// Next request line, blocking. `None` at EOF (the GUI went away).
    pub fn recv(&self) -> Option<String> {
        match self.rx.recv() {
            Ok(Incoming::Line(l)) => Some(l),
            Ok(Incoming::Eof) | Err(_) => None,
        }
    }

    pub fn send(&self, msg: &Outgoing) {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let line = serde_json::to_string(msg).expect("serializable message");
        // A broken pipe means the GUI is gone; the main loop sees EOF next.
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }

    pub fn respond(&self, resp: Response) {
        self.send(&Outgoing::Response(resp));
    }

    pub fn event(&self, kind: EventKind) {
        self.send(&Outgoing::Event(Event { kind }));
    }

    pub fn log(&self, level: LogLevel, text: impl Into<String>) {
        self.event(EventKind::Log {
            level,
            text: text.into(),
        });
    }
}
