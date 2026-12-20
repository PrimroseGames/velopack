use crate::shared::{self, OperationWait};
use anyhow::{bail, Result};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use velopack::{constants, locator, locator::VelopackLocator};

#[cfg(target_os = "linux")]
use super::apply_linux_impl::apply_package_impl;
#[cfg(target_os = "macos")]
use super::apply_osx_impl::apply_package_impl;
#[cfg(target_os = "windows")]
use super::apply_windows_impl::apply_package_impl;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HookRunMode {
    /// Do not run any hooks.
    None,
    /// Run all hooks (pre and post).
    All,
}

pub fn apply(
    locator: &VelopackLocator,
    restart: bool,
    wait: OperationWait,
    package: Option<&PathBuf>,
    exe_args: Option<Vec<OsString>>,
    hook_mode: HookRunMode,
) -> Result<VelopackLocator> {
    shared::operation_wait(wait);

    let packages_dir = locator.get_packages_dir();
    let package = package
        .cloned()
        .or_else(|| locator::find_latest_local_update(&packages_dir).map(|u| u.path));

    match package {
        Some(package) => {
            info!(
                "Getting ready to apply update to {} ver {}: {:?}",
                locator.get_manifest_id(),
                locator.get_manifest_version_full_string(),
                package
            );
            match apply_any_impl(locator, &package, hook_mode) {
                Ok(applied_locator) => {
                    info!(
                        "Package version {} applied successfully.",
                        applied_locator.get_manifest_version_full_string()
                    );
                    // if successful, we want to restart the new version of the app, which could have different metadata
                    if restart {
                        shared::start_package(&applied_locator, exe_args, Some(constants::HOOK_ENV_RESTART))?;
                    }
                    Ok(applied_locator)
                }
                Err(e) => {
                    if restart {
                        shared::start_package(locator, exe_args, Some(constants::HOOK_ENV_RESTART))?;
                    }
                    bail!("Error applying package: {}", e);
                }
            }
        }
        None => {
            if restart {
                shared::start_package(locator, exe_args, Some(constants::HOOK_ENV_RESTART))?;
            }
            bail!("Failed to locate an update to apply. Please provide one with the --package {{path}} argument");
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_any_impl(locator: &VelopackLocator, package: &Path, hook_mode: HookRunMode) -> Result<VelopackLocator> {
    apply_package_impl(locator, package, hook_mode)
}

/// Staged update folders are built on Windows only; one found here is unusable, so it is removed.
#[cfg(not(target_os = "windows"))]
fn apply_any_impl(locator: &VelopackLocator, package: &Path, hook_mode: HookRunMode) -> Result<VelopackLocator> {
    if package.is_dir() {
        warn!("Deleting staged update {:?}, which this platform cannot apply.", package);
        let _ = remove_dir_all::remove_dir_all(package);
        bail!("Staged update folders can only be applied on Windows.");
    }
    apply_package_impl(locator, &package.to_path_buf(), hook_mode)
}
