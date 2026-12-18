// Without this, Windows would open a console beside the window.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    twinhold_link::cli::main()
}
