use anyhow::{bail, Result};
use std::{ffi::OsString, path::Path, process::Command as Process};
use velopack::locator::{self, LocationContext};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

pub fn start_impl(context: LocationContext, exe_name: Option<&OsString>, exe_args: Option<Vec<OsString>>) -> Result<()> {
    let locator = locator::auto_locate_app_manifest(context)?;

    // not start_package: the caller may name an exe other than the main one
    let current = locator.get_current_bin_dir();
    let exe_to_execute = match exe_name {
        Some(name) => Path::new(&current).join(name),
        None => locator.get_main_exe_path(),
    };
    if !exe_to_execute.exists() {
        bail!("Unable to find executable to start: '{:?}'", exe_to_execute);
    }

    info!("About to launch: '{:?}' in dir '{:?}'", exe_to_execute, current);

    let mut cmd = Process::new(&exe_to_execute);
    cmd.current_dir(&current);

    if let Some(args) = exe_args {
        cmd.args(args);
    }

    let cmd = cmd.spawn()?;
    let _ = unsafe { AllowSetForegroundWindow(cmd.id()) };
    Ok(())
}
