use crate::{dialogs, shared, windows};
use anyhow::{bail, Context, Result};
use std::{
    ffi::OsString,
    fs,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    time::Duration,
};
use velopack::{
    bundle::{load_bundle_from_file, BundleZip, Manifest},
    constants,
    file_manifest::UPDATER_FILE_NAME,
    locator::{self, VelopackLocator, STAGED_APP_DIR, STAGED_ROOT_DIR},
    process,
};

fn remove_temp_dir_timed(path: &Path) {
    if !path.exists() {
        return;
    }
    let sw = std::time::Instant::now();
    match remove_dir_all::remove_dir_all(path) {
        Ok(()) => info!("Removed temp dir {:?} in {}ms", path, sw.elapsed().as_millis()),
        Err(e) => warn!("Failed to remove temp dir {:?} after {}ms: {}", path, sw.elapsed().as_millis(), e),
    }
}

/// Removes both temp dirs, but keeps the backup of the old version if the update failed. A failed update has either
/// restored the backup to the current dir already, or could not, in which case the backup is the only copy of the app.
fn remove_temp_dirs(update_succeeded: bool, temp_path_new: Option<&Path>, temp_path_old: &Path) {
    if let Some(temp_path_new) = temp_path_new {
        remove_temp_dir_timed(temp_path_new);
    }
    if update_succeeded {
        remove_temp_dir_timed(temp_path_old);
    } else if temp_path_old.exists() {
        error!("The update failed, keeping the previous version in {:?}", temp_path_old);
    }
}

/// Moves the current dir to temp_path_old and then temp_path_new into its place.
/// If the second move fails, the old version is moved back.
fn replace_current_dir(current_dir: &Path, temp_path_old: &Path, temp_path_new: &Path, retry_delay_ms: i32) -> Result<()> {
    info!("Backing up current dir to {:?}", temp_path_old);
    shared::retry_io_ex(|| fs::rename(current_dir, temp_path_old), retry_delay_ms, 10)
        .context("Unable to start the update, because one or more running processes prevented it. Try again later, or if the issue persists, restart your computer.")?;

    info!("Replacing current dir with {:?}", temp_path_new);
    if let Err(e) = shared::retry_io_ex(|| fs::rename(temp_path_new, current_dir), retry_delay_ms, 30) {
        // restore the old version, otherwise the cleanup would delete the only copy of the app
        error!("Failed to replace current dir ({}), restoring the previous version...", e);
        if let Err(e2) = shared::retry_io_ex(|| fs::rename(temp_path_old, current_dir), retry_delay_ms, 10) {
            error!("Failed to restore the previous version ({}), it is still in {:?}", e2, temp_path_old);
            return Err(e).context(
                "Unable to complete the update, and the app was left in a broken state. You may need to re-install or repair this application manually.",
            );
        }
        info!("Restored the previous version to {:?}", current_dir);
        return Err(e).context(
            "Unable to complete the update, the previous version was restored. Try again later, or if the issue persists, restart your computer.",
        );
    }
    Ok(())
}

/// An update ready to apply.
enum Prepared<'a> {
    /// A full package, extracted to a temp dir that is then swapped with the current dir.
    Package(BundleZip<'a>),
    /// A staged update folder, whose `app` folder is swapped with the current dir.
    Staged,
}

/// Applies a full package file or a staged update folder. An update that cannot be read is deleted so the app does not
/// try it again on every start.
pub fn apply_package_impl(old_locator: &VelopackLocator, package: &Path, hook_mode: super::HookRunMode) -> Result<VelopackLocator> {
    if package.is_dir() {
        let manifest = locator::read_staged_manifest(package).map_err(|e| {
            warn!("Deleting staged update {:?} to prevent update loop: {}", package, e);
            let _ = remove_dir_all::remove_dir_all(package);
            e
        })?;
        return apply_impl(old_locator, package, manifest, Prepared::Staged, hook_mode);
    }

    let mut bundle = load_bundle_from_file(package).map_err(|e| {
        warn!("Deleting package {:?} to prevent update loop: {}", package, e);
        let _ = fs::remove_file(package);
        e
    })?;
    let manifest = bundle.read_manifest().map_err(|e| {
        warn!("Deleting package {:?} to prevent update loop: {}", package, e);
        let _ = fs::remove_file(package);
        e
    })?;
    apply_impl(old_locator, package, manifest, Prepared::Package(bundle), hook_mode)
}

fn apply_impl(
    old_locator: &VelopackLocator,
    update_path: &Path,
    new_app_manifest: Manifest,
    prepared: Prepared,
    hook_mode: super::HookRunMode,
) -> Result<VelopackLocator> {
    let root_path = old_locator.get_root_dir();
    let new_locator = old_locator.clone_self_with_new_manifest(&new_app_manifest);

    if !windows::is_directory_writable(&root_path) {
        if process::is_current_process_elevated() {
            bail!("The root directory is not writable & process is already admin. The update cannot continue.");
        }
        relaunch_elevated(old_locator, update_path)?;
        return Ok(new_locator);
    }

    // Acquire exclusive lock AFTER the self-elevation check. If we acquired it before,
    // the non-elevated parent would hold the lock while waiting for the elevated child,
    // which would also try to acquire the lock — causing a deadlock.
    let _mutex = old_locator.try_get_exclusive_lock()?;

    let old_version = old_locator.get_manifest_version();
    let new_version = new_locator.get_manifest_version();

    info!("Applying update {} to current: {}", new_version, old_version);

    if !crate::windows::prerequisite::prompt_and_install_all_missing(
        &new_app_manifest.title,
        &new_version.to_string(),
        &new_app_manifest.runtime_dependencies,
        Some(&old_version),
    )? {
        bail!("Stopping apply. Pre-requisites are missing and user cancelled.");
    }

    let current_dir = old_locator.get_current_bin_dir();
    let temp_path_old = old_locator.get_temp_dir_rand16();
    let temp_path_new = match prepared {
        Prepared::Package(_) => Some(old_locator.get_temp_dir_rand16()),
        Prepared::Staged => None,
    };
    let new_dir = temp_path_new.clone().unwrap_or_else(|| update_path.join(STAGED_APP_DIR));

    if let Prepared::Staged = prepared {
        check_same_volume(&new_dir, &current_dir)?;
    }

    // open a dialog showing progress...
    let reporter = dialogs::progress::show_apply_progress(&new_locator.get_manifest_title(), &new_locator.get_manifest_version_full_string());

    let action: Result<()> = (|| {
        if let Some(temp_root) = temp_path_old.parent() {
            fs::create_dir_all(temp_root)?;
        }

        // first, extract a package to temp_path_new; a staged update is ready as it is
        if let Prepared::Package(bundle) = &prepared {
            fs::create_dir_all(&new_dir)?;
            bundle
                .extract_lib_contents_to_path(&new_dir, |p| {
                    reporter.set_progress(p);
                })
                .map_err(|e| {
                    warn!("Deleting package {:?} to prevent update loop: {}", update_path, e);
                    let _ = fs::remove_file(update_path);
                    e
                })?;
        }

        reporter.set_indeterminate();

        // second, run application hooks (but don't care if it fails)
        if hook_mode == super::HookRunMode::All {
            crate::windows::run_hook(old_locator, constants::HOOK_CLI_OBSOLETE, 15);
        } else {
            info!("Skipping --veloapp-obsolete hook.");
        }

        // third, we try _REALLY HARD_ to stop the package
        let _ = shared::force_stop_package(&root_path);
        // fourth, we move the current dir to temp_path_old, and fifth, we move the new version into its place
        replace_current_dir(&current_dir, &temp_path_old, &new_dir, 1000)?;

        // from this point on, we're past the point of no return and should not bail
        // sixth, we write the uninstall entry
        if !old_locator.get_is_portable() {
            if let Err(e) = crate::windows::registry::update_uninstall_entry(old_locator, &new_locator) {
                warn!("Failed to update uninstall entry ({}).", e);
            }
        } else {
            info!("Skipping uninstall entry for portable app.");
        }

        // seventh, we run the post-install hooks
        if hook_mode == super::HookRunMode::All {
            crate::windows::run_hook(&new_locator, constants::HOOK_CLI_UPDATED, 15);
        } else {
            info!("Skipping --veloapp-updated hook.");
        }

        // update application shortcuts
        // should try and remove the temp dirs before recalculating the shortcuts,
        // because windows may try to use the "Distributed Link Tracking and Object Identifiers (DLT) service"
        // to update the shortcut to point at the temp/renamed location
        if let Some(temp_path_new) = &temp_path_new {
            remove_temp_dir_timed(temp_path_new);
        }
        remove_temp_dir_timed(&temp_path_old);

        if !old_locator.get_is_portable() {
            crate::windows::create_or_update_manifest_lnks(&new_locator, Some(old_locator));
        }

        // done!
        info!("Update applied successfully.");

        sync_update_exe_to_root(&root_path);

        // Sync stub executable(s) to root directory.
        match &prepared {
            Prepared::Package(bundle) => {
                let _ = bundle.extract_stubs_to_dir(&root_path);
            }
            Prepared::Staged => copy_staged_root_files(&update_path.join(STAGED_ROOT_DIR), &root_path),
        }

        Ok(())
    })();

    reporter.close();
    remove_temp_dirs(action.is_ok(), temp_path_new.as_deref(), &temp_path_old);
    action?;
    remove_applied_update(&old_locator.get_packages_dir(), update_path);
    Ok(new_locator)
}

fn relaunch_elevated(old_locator: &VelopackLocator, update_path: &Path) -> Result<()> {
    let root_path = old_locator.get_root_dir();
    info!("Re-launching as administrator to update in {:?}", root_path);

    let packages_dir = old_locator.get_packages_dir();
    let args: Vec<OsString> = vec![
        "apply".into(),
        "--norestart".into(),
        "--package".into(),
        update_path.into(),
        "--rootDir".into(),
        root_path.into(),
        "--packageDir".into(),
        packages_dir.into(),
    ];
    let exe_path = std::env::current_exe()?;
    let work_dir: Option<String> = None; // same as this process
                                         // NB: show_window must be true for dialogs to be shown
                                         // https://learn.microsoft.com/en-us/windows/win32/api/commctrl/nf-commctrl-taskdialogindirect#remarks
    let process_handle = process::run_process_as_admin(&exe_path, args, work_dir, true)?;

    info!(
        "Waiting (up to 10 minutes) for elevated process (pid: {}) to exit...",
        process_handle.pid()
    );
    let result = process::wait_for_process_to_exit(process_handle, Some(Duration::from_secs(10 * 60)))?;

    match result {
        process::WaitResult::WaitTimeout => {
            bail!("Elevated process has not exited within 10 minutes. (TIMEOUT)");
        }
        process::WaitResult::ExitCode(code) => {
            if code != 0 {
                bail!("Elevated process has exited with ERROR: {}.", code);
            } else {
                info!("Elevated process has run successfully.");
            }
        }
        process::WaitResult::NoWaitRequired => {
            info!("Elevated process has not required waiting.");
        }
    }
    Ok(())
}

/// Copies this Update.exe to the install root when running from somewhere else.
fn sync_update_exe_to_root(root_path: &Path) {
    let default_update_exe = &root_path.join(UPDATER_FILE_NAME);
    let current_update_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            warn!("Failed to get current Update.exe path ({}), skipping default path sync", e);
            return;
        }
    };

    if !current_update_exe.exists() {
        warn!("Current Update.exe path does not exist, skipping default path sync (this shouldn't happen)");
        return;
    }

    match (
        default_update_exe.exists(),
        same_file::is_same_file(default_update_exe, &current_update_exe),
    ) {
        (true, Ok(true)) => {
            info!("Update.exe is already in the correct location: {:?}", current_update_exe);
        }
        (false, _) | (_, Ok(false)) => {
            info!(
                "Running from non-default location. Attempting to update default Update.exe at: {:?}",
                default_update_exe
            );
            match std::fs::copy(&current_update_exe, default_update_exe) {
                Ok(_) => info!("Successfully updated default Update.exe"),
                Err(e) => warn!("Failed to update default Update.exe: {} (non-fatal)", e),
            }
        }
        (_, Err(e)) => {
            warn!("Failed to compare Update.exe locations: {} (non-fatal)", e);
        }
    }
}

/// Copies the launcher stubs of a staged update to the install root. Its Update.exe is skipped: the libraries put it
/// in place when the update was downloaded.
fn copy_staged_root_files(staged_root: &Path, root_path: &Path) {
    let Ok(entries) = fs::read_dir(staged_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !entry.file_type().is_ok_and(|t| t.is_file()) || name.eq_ignore_ascii_case(UPDATER_FILE_NAME) {
            continue;
        }
        let dest = root_path.join(&name);
        match shared::retry_io(|| fs::copy(entry.path(), &dest)) {
            Ok(_) => info!("Copied stub executable to {:?}", dest),
            Err(e) => warn!("Failed to copy stub executable to {:?}: {} (non-fatal)", dest, e),
        }
    }
}

/// Deletes an applied update: a staged folder wherever it is, a package only from the packages directory.
fn remove_applied_update(packages_dir: &Path, update_path: &Path) {
    let result = if update_path.is_dir() {
        remove_dir_all::remove_dir_all(update_path)
    } else if update_path
        .parent()
        .is_some_and(|p| same_file::is_same_file(p, packages_dir).unwrap_or(false))
    {
        fs::remove_file(update_path)
    } else {
        info!("Leaving {:?} in place, it is not in the packages directory.", update_path);
        return;
    };
    match result {
        Ok(()) => info!("Removed the applied update {:?}", update_path),
        Err(e) => warn!("Failed to remove the applied update {:?}: {}", update_path, e),
    }
}

fn volume_path(path: &Path) -> Option<PathBuf> {
    let wide = velopack::wide_strings::string_to_wide(path);
    let mut buffer = vec![0u16; 1024];
    unsafe { ::windows::Win32::Storage::FileSystem::GetVolumePathNameW(wide.as_pcwstr(), &mut buffer) }.ok()?;
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

/// A staged update is moved into place by renaming, which cannot cross volumes.
pub(crate) fn check_same_volume(staged_app: &Path, current_dir: &Path) -> Result<()> {
    if let (Some(a), Some(b)) = (volume_path(staged_app), volume_path(current_dir)) {
        if !a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) {
            bail!(
                "The staged update {:?} is on volume {:?} and the app on {:?}, so it cannot be moved into place.",
                staged_app,
                a,
                b
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velopack_apply_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_app_dir(dir: &Path, version: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("pkg.version"), version).unwrap();
    }

    #[test]
    fn test_replace_current_dir_moves_new_version_into_place() {
        let base = temp_base("swap");
        let current = base.join("current");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_app_dir(&current, "old");
        make_app_dir(&tmp_new, "new");

        replace_current_dir(&current, &tmp_old, &tmp_new, 10).unwrap();

        assert_eq!(fs::read_to_string(current.join("pkg.version")).unwrap(), "new");
        assert_eq!(fs::read_to_string(tmp_old.join("pkg.version")).unwrap(), "old");
        assert!(!tmp_new.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_replace_current_dir_moves_staged_app_into_place() {
        let base = temp_base("staged");
        let current = base.join("current");
        let tmp_old = base.join("packages").join("VelopackTemp").join("tmp_old");
        let staged = base.join("packages").join("App-2.0.0-full.staged");
        make_app_dir(&current, "old");
        make_app_dir(&staged.join(STAGED_APP_DIR), "new");
        fs::create_dir_all(staged.join(STAGED_ROOT_DIR)).unwrap();
        fs::write(staged.join(STAGED_ROOT_DIR).join("App.exe"), "stub").unwrap();
        fs::create_dir_all(tmp_old.parent().unwrap()).unwrap();

        check_same_volume(&staged.join(STAGED_APP_DIR), &current).unwrap();
        replace_current_dir(&current, &tmp_old, &staged.join(STAGED_APP_DIR), 10).unwrap();

        assert_eq!(fs::read_to_string(current.join("pkg.version")).unwrap(), "new");
        assert!(!staged.join(STAGED_APP_DIR).exists());
        assert!(staged.join(STAGED_ROOT_DIR).join("App.exe").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_replace_current_dir_restores_old_version_on_failure() {
        let base = temp_base("undo");
        let current = base.join("current");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_app_dir(&current, "old");
        // tmp_new does not exist, so the second rename fails
        assert!(replace_current_dir(&current, &tmp_old, &tmp_new, 10).is_err());
        assert_eq!(fs::read_to_string(current.join("pkg.version")).unwrap(), "old");
        assert!(!tmp_old.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_replace_current_dir_restores_old_version_when_new_version_is_locked() {
        let base = temp_base("locked");
        let current = base.join("current");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_app_dir(&current, "old");
        make_app_dir(&tmp_new, "new");
        // an open file inside tmp_new blocks renaming it, as when antivirus scans the extracted files
        let locked = fs::File::open(tmp_new.join("pkg.version")).unwrap();

        assert!(replace_current_dir(&current, &tmp_old, &tmp_new, 10).is_err());
        assert_eq!(fs::read_to_string(current.join("pkg.version")).unwrap(), "old");
        assert!(!tmp_old.exists());
        assert!(tmp_new.exists(), "the new version stays where it was, so it can be applied again");

        drop(locked);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_remove_temp_dirs_keeps_backup_when_update_failed() {
        let base = temp_base("cleanup");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_app_dir(&tmp_old, "old");
        make_app_dir(&tmp_new, "new");

        remove_temp_dirs(false, Some(&tmp_new), &tmp_old);
        assert!(!tmp_new.exists());
        assert_eq!(fs::read_to_string(tmp_old.join("pkg.version")).unwrap(), "old");

        remove_temp_dirs(true, None, &tmp_old);
        assert!(!tmp_old.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_copy_staged_root_files_copies_stubs_but_not_the_updater() {
        let base = temp_base("stubs");
        let staged_root = base.join("staged").join(STAGED_ROOT_DIR);
        let root = base.join("root");
        fs::create_dir_all(&staged_root).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(staged_root.join("App.exe"), "new stub").unwrap();
        fs::write(staged_root.join("Other.exe"), "other stub").unwrap();
        fs::write(staged_root.join("Update.exe"), "new updater").unwrap();
        fs::write(root.join("App.exe"), "old stub").unwrap();
        fs::write(root.join("Update.exe"), "running updater").unwrap();

        copy_staged_root_files(&staged_root, &root);
        assert_eq!(fs::read_to_string(root.join("App.exe")).unwrap(), "new stub");
        assert_eq!(fs::read_to_string(root.join("Other.exe")).unwrap(), "other stub");
        assert_eq!(fs::read_to_string(root.join("Update.exe")).unwrap(), "running updater");

        // a staged update without a root folder copies nothing
        copy_staged_root_files(&base.join("missing"), &root);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_remove_applied_update_only_removes_packages_from_the_packages_dir() {
        let base = temp_base("remove");
        let packages = base.join("packages");
        let elsewhere = base.join("elsewhere");
        fs::create_dir_all(&packages).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let in_packages = packages.join("App-2.0.0-full.nupkg");
        let outside = elsewhere.join("App-2.0.0-full.nupkg");
        let staged = packages.join("App-3.0.0-full.staged");
        fs::write(&in_packages, "pkg").unwrap();
        fs::write(&outside, "pkg").unwrap();
        fs::create_dir_all(staged.join(STAGED_ROOT_DIR)).unwrap();
        fs::write(staged.join(STAGED_ROOT_DIR).join("App.exe"), "stub").unwrap();

        remove_applied_update(&packages, &in_packages);
        remove_applied_update(&packages, &outside);
        remove_applied_update(&packages, &staged);
        assert!(!in_packages.exists());
        assert!(outside.exists());
        assert!(!staged.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
