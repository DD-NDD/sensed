//! `sensed-tray` — cross-platform minimal tray indicator for `sensed`.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![allow(missing_docs, clippy::used_underscore_binding)]

mod icon;
mod ipc;
#[cfg(unix)]
mod unix_tray;
mod update;
#[cfg(windows)]
mod win_tray;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(unix_tray::main())
    }
    #[cfg(windows)]
    {
        win_tray::main()
    }
}
