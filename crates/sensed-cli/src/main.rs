//! `sensed` — cross-platform `DualSense` bridge daemon and control CLI.

#[cfg(unix)]
mod unix_main;
#[cfg(windows)]
mod win_main;

fn main() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        unix_main::main()
    }
    #[cfg(windows)]
    {
        win_main::main()
    }
}
