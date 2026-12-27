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

#[cfg(not(target_os = "linux"))]
fn apply_any_impl(locator: &VelopackLocator, package: &Path, hook_mode: HookRunMode) -> Result<VelopackLocator> {
    apply_package_impl(locator, package, hook_mode)
}

/// Staged update folders are not built for an AppImage; one found here is unusable, so it is removed.
#[cfg(target_os = "linux")]
fn apply_any_impl(locator: &VelopackLocator, package: &Path, hook_mode: HookRunMode) -> Result<VelopackLocator> {
    if package.is_dir() {
        warn!("Deleting staged update {:?}, which this platform cannot apply.", package);
        let _ = remove_dir_all::remove_dir_all(package);
        bail!("Staged update folders can only be applied on Windows and macOS.");
    }
    apply_package_impl(locator, &package.to_path_buf(), hook_mode)
}

/// Deletes an applied update: a staged folder wherever it is, a package only from the packages directory.
#[cfg(not(target_os = "linux"))]
pub(crate) fn remove_applied_update(packages_dir: &Path, update_path: &Path) {
    let result = if update_path.is_dir() {
        remove_dir_all::remove_dir_all(update_path)
    } else if update_path
        .parent()
        .is_some_and(|p| same_file::is_same_file(p, packages_dir).unwrap_or(false))
    {
        std::fs::remove_file(update_path)
    } else {
        info!("Leaving {:?} in place, it is not in the packages directory.", update_path);
        return;
    };
    match result {
        Ok(()) => info!("Removed the applied update {:?}", update_path),
        Err(e) => warn!("Failed to remove the applied update {:?}: {}", update_path, e),
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_remove_applied_update_only_removes_packages_from_the_packages_dir() {
        let base = std::env::temp_dir().join(format!("velopack_remove_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let packages = base.join("packages");
        let elsewhere = base.join("elsewhere");
        fs::create_dir_all(&packages).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let in_packages = packages.join("App-2.0.0-full.nupkg");
        let outside = elsewhere.join("App-2.0.0-full.nupkg");
        let staged = packages.join("App-3.0.0-full.staged");
        fs::write(&in_packages, "pkg").unwrap();
        fs::write(&outside, "pkg").unwrap();
        fs::create_dir_all(staged.join(velopack::locator::STAGED_APP_DIR)).unwrap();
        fs::write(staged.join(velopack::locator::STAGED_APP_DIR).join("App"), "app").unwrap();

        remove_applied_update(&packages, &in_packages);
        remove_applied_update(&packages, &outside);
        remove_applied_update(&packages, &staged);
        assert!(!in_packages.exists());
        assert!(outside.exists());
        assert!(!staged.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
