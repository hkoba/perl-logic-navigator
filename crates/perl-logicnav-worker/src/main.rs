//! perl-logicnav-worker: the process that embeds perl for perl-logicnav.
//!
//! ```text
//! perl-logicnav-worker --ctl-fd 3 -- [perl options] script.pl [args...]
//! perl-logicnav-worker --stdio   -- -e 'print 1'
//! ```
//!
//! The protocol (NDJSON, see `logicnav-protocol`) runs on the control fd,
//! so the program keeps stdin / stdout / stderr for itself. `--stdio`
//! puts the protocol on stdin / stdout instead, for driving the worker
//! from a terminal or a test.

mod argcheck;
mod calls;
mod index;
mod perldb;
mod session;
mod transport;
mod values;

use std::process::ExitCode;

use transport::Transport;

fn usage() -> ExitCode {
    eprintln!("usage: perl-logicnav-worker (--ctl-fd N | --stdio) [--] [perl args...]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut ctl_fd: Option<i32> = None;
    let mut stdio = false;
    let mut perl_args: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--" => {
                perl_args.extend(args.by_ref());
                break;
            }
            "--stdio" => stdio = true,
            "--ctl-fd" => match args.next().and_then(|v| v.parse().ok()) {
                Some(fd) => ctl_fd = Some(fd),
                None => return usage(),
            },
            _ if a.starts_with("--ctl-fd=") => match a["--ctl-fd=".len()..].parse() {
                Ok(fd) => ctl_fd = Some(fd),
                Err(_) => return usage(),
            },
            "--help" | "-h" => return usage(),
            _ => {
                perl_args.push(a);
                perl_args.extend(args.by_ref());
                break;
            }
        }
    }
    let transport = match (ctl_fd, stdio) {
        (Some(fd), false) => match Transport::from_fd(fd) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("perl-logicnav-worker: control fd {fd}: {e}");
                return ExitCode::FAILURE;
            }
        },
        (None, true) => Transport::stdio(),
        _ => return usage(),
    };
    // The debugged program may write to a closed pipe; that must not
    // kill the worker.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let mut session = session::Session::new(perl_args, transport);
    session.serve();
    ExitCode::SUCCESS
}
