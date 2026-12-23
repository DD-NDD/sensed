//! `sensed-run` — Windows profile-pinning game wrapper using Named Pipe IPC.

#![allow(unsafe_code)]

use clap::Parser;
use std::io;
use std::process::{Command, ExitCode};
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, ReadFile, WriteFile};

const PIPE_NAME: &str = r"\\.\pipe\sensed";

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

fn send_ipc_best_effort(cmd: &str) -> io::Result<String> {
    let mut wide: Vec<u16> = PIPE_NAME.encode_utf16().collect();
    wide.push(0);
    // SAFETY: `wide` is null-terminated UTF-16 valid for the call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let payload = format!("{cmd}\n");
    let mut written: u32 = 0;
    let ok = unsafe {
        WriteFile(
            handle,
            payload.as_ptr(),
            u32::try_from(payload.len()).unwrap_or(0),
            &raw mut written,
            null_mut(),
        )
    };
    let mut buf = [0_u8; 4096];
    let mut read_n: u32 = 0;
    if ok != 0 {
        let _ = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                u32::try_from(buf.len()).unwrap_or(4096),
                &raw mut read_n,
                null_mut(),
            )
        };
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf8_lossy(&buf[..read_n as usize])
        .trim()
        .to_owned())
}

pub fn main() -> ExitCode {
    let args = Args::parse();
    let my_pid = std::process::id();
    if let Some(ref slug) = args.profile {
        let _ = send_ipc_best_effort(&format!("profile.pin {slug} {my_pid}"));
    }

    let mut child = match Command::new(&args.cmd[0]).args(&args.cmd[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("sensed-run: failed to spawn {}: {e}", args.cmd[0]);
            if args.profile.is_some() {
                let _ = send_ipc_best_effort(&format!("profile.unpin {my_pid}"));
            }
            return ExitCode::from(127);
        }
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => break Err(e),
        }
    };

    if args.profile.is_some() {
        let _ = send_ipc_best_effort(&format!("profile.unpin {my_pid}"));
    }

    match status {
        Ok(s) => ExitCode::from(u8::try_from(s.code().unwrap_or(1).clamp(0, 255)).unwrap_or(1)),
        Err(e) => {
            eprintln!("sensed-run: failed waiting for {}: {e}", args.cmd[0]);
            ExitCode::from(1)
        }
    }
}
