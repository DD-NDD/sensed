//! `sensed-run` — multi-game wrapper pinning a `sensed` profile around a launched command.
//!
//! Pins the profile via Unix IPC before spawning the child process, waits for
//! completion, forwards `SIGINT`/`SIGTERM`, and always unpins cleanly on exit.

#![deny(unsafe_code)]

use clap::Parser;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

static SIGNALLED: AtomicBool = AtomicBool::new(false);
static RECEIVED_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_signal(sig: libc::c_int) {
    let _ = RECEIVED_SIGNAL.compare_exchange(0, sig, Ordering::AcqRel, Ordering::Acquire);
    SIGNALLED.store(true, Ordering::Release);
}

#[allow(unsafe_code)]
fn install_signal_handlers() {
    // SAFETY: Signal handler only performs lock-free atomic flag/signal stores.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
        libc::sigemptyset(&raw mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sensed-run",
    about = "Pin a sensed profile while running a game"
)]
struct Args {
    /// Profile slug to pin for the lifetime of the launched command.
    #[arg(long)]
    profile: Option<String>,
    /// Command and arguments to execute.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    cmd: Vec<String>,
}

fn ipc_socket_path_from(xdg_runtime_dir: Option<&str>) -> PathBuf {
    if let Some(rt) = xdg_runtime_dir
        && !rt.is_empty()
    {
        return PathBuf::from(rt).join("sensed").join("control.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/sensed-{uid}")).join("control.sock")
}

fn ipc_socket_path() -> PathBuf {
    ipc_socket_path_from(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
}

fn send_ipc_best_effort(cmd: &str) {
    if let Ok(mut stream) = UnixStream::connect(ipc_socket_path()) {
        let timeout = Some(Duration::from_millis(50));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        let _ = stream.write_all(cmd.as_bytes());
        let _ = stream.write_all(b"\n");
        let mut reader = BufReader::new(stream).take(1024);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
    }
}

fn forward_signal(child_id: u32, raw_sig: i32) {
    let sig = if raw_sig == libc::SIGINT {
        rustix::process::Signal::INT
    } else {
        rustix::process::Signal::TERM
    };
    if let Ok(pid_raw) = i32::try_from(child_id)
        && let Some(pid) = rustix::process::Pid::from_raw(pid_raw)
    {
        let _ = rustix::process::kill_process(pid, sig);
    }
}

fn main() -> ExitCode {
    install_signal_handlers();
    let args = Args::parse();
    let my_pid = std::process::id();
    if let Some(ref slug) = args.profile {
        send_ipc_best_effort(&format!("profile.pin {slug} {my_pid}"));
    }

    let mut child = match Command::new(&args.cmd[0]).args(&args.cmd[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("sensed-run: failed to spawn {}: {e}", args.cmd[0]);
            if args.profile.is_some() {
                send_ipc_best_effort(&format!("profile.unpin {my_pid}"));
            }
            return ExitCode::from(127);
        }
    };

    let mut forwarded_at: Option<Instant> = None;
    let grace = Duration::from_secs(5);
    let status = loop {
        if SIGNALLED.load(Ordering::Acquire) && forwarded_at.is_none() {
            let sig = RECEIVED_SIGNAL.load(Ordering::Acquire);
            forward_signal(child.id(), sig);
            forwarded_at = Some(Instant::now());
        }
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => {
                if let Some(started) = forwarded_at
                    && started.elapsed() >= grace
                {
                    let _ = child.kill();
                    break child.wait();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => break Err(e),
        }
    };

    if args.profile.is_some() {
        send_ipc_best_effort(&format!("profile.unpin {my_pid}"));
    }

    match status {
        Ok(s) => {
            let code = if let Some(c) = s.code() {
                c
            } else if let Some(sig) = s.signal() {
                128 + sig
            } else {
                let sig = RECEIVED_SIGNAL.load(Ordering::Acquire);
                if sig > 0 { 128 + sig } else { 1 }
            };
            ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
        }
        Err(e) => {
            eprintln!("sensed-run: failed waiting for {}: {e}", args.cmd[0]);
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_socket_path_uses_per_uid_tmp_when_xdg_unset() {
        let uid = rustix::process::getuid().as_raw();
        let expected = PathBuf::from(format!("/tmp/sensed-{uid}/control.sock"));
        assert_eq!(ipc_socket_path_from(None), expected);
        assert_eq!(ipc_socket_path_from(Some("")), expected);
        assert_eq!(
            ipc_socket_path_from(Some("/run/user/1000")),
            PathBuf::from("/run/user/1000/sensed/control.sock")
        );
    }
}
