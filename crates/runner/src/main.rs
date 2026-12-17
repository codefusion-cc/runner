//! The CodeFusion Runner: the service of one host (`daemon`, `enroll`, `check`, `install`, `uninstall`), `version`,
//! `image verify` and `image install`, `macos-image install`, `vm` (the vm-host of one job) and `boot-proof`, on
//! macOS and on Linux. On Linux, a machine's monitor runs through the hidden `vm-sandbox`, and `vmm` names the
//! monitor the build carries.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod app_key;
mod commands;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod config;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod console_settings;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hidden;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod holds;
#[cfg(target_os = "macos")]
mod launchd;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod manager;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod release_update;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod update;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod vm;

use std::process::ExitCode;

fn main() -> ExitCode {
    // A core dump would put the secrets this process holds on disk: none, of it or of what it starts, and none can
    // be allowed again. The unit and the agent's list say so too.
    if let Err(error) = cf_secret::no_core_dumps() {
        eprintln!("codefusion-runner: core dumps could not be turned off: {error}");
    }
    #[cfg(target_os = "linux")]
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        if args
            .first()
            .is_some_and(|first| first == cf_vmm_ch::sandbox::SUBCOMMAND)
        {
            let code = cf_vmm_ch::sandbox::main(&args[1..]);
            return ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX));
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(code) = commands::on_machine(&args) {
        return code;
    }
    match commands::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("codefusion-runner: {message}");
            ExitCode::FAILURE
        }
    }
}
