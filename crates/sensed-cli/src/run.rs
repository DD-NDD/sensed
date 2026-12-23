//! `sensed-run` — cross-platform wrapper pinning a `sensed` profile around a game.

#[cfg(unix)]
mod unix_run;
#[cfg(windows)]
mod win_run;

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    {
        unix_run::main()
    }
    #[cfg(windows)]
    {
        win_run::main()
    }
}
