use crate::{dialogs, shared};
use anyhow::{bail, Result};
use std::{
    fs, io,
    path::Path,
    process::Command,
};
use velopack::{
    bundle::{self, Manifest},
    locator::{self, VelopackLocator, STAGED_APP_DIR},
};

/// Atomically exchanges two paths in a single syscall (renamex_np with RENAME_SWAP).
fn atomic_swap(a: &Path, b: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let a_c = std::ffi::CString::new(a.as_os_str().as_bytes())?;
    let b_c = std::ffi::CString::new(b.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(a_c.as_ptr(), b_c.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sets the modification and access time of the item to now. LaunchServices uses this to
/// notice that a new version of the app is present (updating registered URL schemes, etc).
fn touch(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::utimes(path_c.as_ptr(), std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Replaces the installed .app bundle with the newly extracted one, using the same strategy
/// as the Sparkle updater: a single atomic swap syscall, so there is never a moment where the
/// bundle is missing or incomplete. Replacing the bundle non-atomically lets the Dock observe
/// the app vanish, which orphans its Dock tiles and causes it to treat every updated version
/// as a new app (e.g. duplicate "Recent Applications" icons, #966).
fn replace_bundle(root_path: &Path, tmp_path_old: &Path, tmp_path_new: &Path) -> io::Result<()> {
    match atomic_swap(root_path, tmp_path_new) {
        Ok(()) => return Ok(()), // the old bundle is now in tmp_path_new, deleted by the caller
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
        Err(e) => warn!("Atomic bundle swap failed ({}), falling back to a non-atomic rename.", e),
    }
    fs::rename(root_path, tmp_path_old)?;
    if let Err(e) = fs::rename(tmp_path_new, root_path) {
        // restore the old bundle, otherwise the caller's cleanup would delete the only copy of the app
        let _ = fs::rename(tmp_path_old, root_path);
        return Err(e);
    }
    Ok(())
}

/// Puts `new_bundle` in place of the installed .app at `root_path`, asking for administrator rights when the user cannot
/// write there. On success the old bundle is in `new_bundle` or `tmp_path_old`, for the caller to delete.
fn install_bundle(root_path: &Path, tmp_path_old: &Path, new_bundle: &Path, manifest: &Manifest) -> Result<()> {
    info!("Replacing bundle at {:?} with {:?}", root_path, new_bundle);
    if let Some(temp_root) = tmp_path_old.parent() {
        fs::create_dir_all(temp_root)?;
    }
    match replace_bundle(root_path, tmp_path_old, new_bundle) {
        Ok(()) => info!("Bundle replaced at {:?}", root_path),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            error!("A permissions error occurred ({}), will attempt to elevate permissions and try again...", e);
            dialogs::ask_user_to_elevate(&manifest.title, &manifest.version.to_string())?;
            let script = format!(
                "do shell script \"mv -f '{}' '{}' && mv -f '{}' '{}' && rm -rf '{}'\" with administrator privileges",
                root_path.to_string_lossy(),
                tmp_path_old.to_string_lossy(),
                new_bundle.to_string_lossy(),
                root_path.to_string_lossy(),
                tmp_path_old.to_string_lossy()
            );
            info!("Running elevated process via osascript: {}", script);
            let output = Command::new("osascript").arg("-e").arg(&script).status()?;
            if !output.success() {
                bail!("elevated process failed: exited with code: {}", output);
            }
            info!("Bundle applied successfully via osascript.");
        }
        Err(e) => bail!("Failed to replace the bundle ({})", e),
    }

    // let LaunchServices know the bundle has changed (Sparkle does the same)
    if let Err(e) = touch(root_path) {
        warn!("Failed to update bundle modification time ({})", e);
    }
    Ok(())
}

/// Applies a full package file or a staged update folder. An update that cannot be read is deleted so the app does not
/// try it again on every start.
pub fn apply_package_impl(locator: &VelopackLocator, package: &Path, _hook_mode: super::HookRunMode) -> Result<VelopackLocator> {
    let _mutex = locator.try_get_exclusive_lock()?;
    let new_locator = if package.is_dir() {
        apply_staged(locator, package)?
    } else {
        apply_full(locator, package)?
    };
    super::remove_applied_update(&locator.get_packages_dir(), package);
    Ok(new_locator)
}

/// Swaps the staged update's `app` bundle into place. Nothing is extracted or rebuilt.
fn apply_staged(locator: &VelopackLocator, staged_dir: &Path) -> Result<VelopackLocator> {
    let manifest = locator::read_staged_manifest(staged_dir).map_err(|e| {
        warn!("Deleting staged update {:?} to prevent update loop: {}", staged_dir, e);
        let _ = remove_dir_all::remove_dir_all(staged_dir);
        e
    })?;
    let new_locator = locator.clone_self_with_new_manifest(&manifest);
    let root_path = locator.get_root_dir();
    let staged_app = staged_dir.join(STAGED_APP_DIR);
    let tmp_path_old = locator.get_temp_dir_rand16();
    shared::check_same_volume(&staged_app, &root_path)?;

    let reporter = dialogs::progress::show_apply_progress(&manifest.title, &manifest.version.to_string());
    reporter.set_indeterminate();
    let result = install_bundle(&root_path, &tmp_path_old, &staged_app, &manifest);
    reporter.close();
    let _ = fs::remove_dir_all(&tmp_path_old);
    result?;
    Ok(new_locator)
}

/// Extracts a full package beside the installed bundle and swaps it into place.
fn apply_full(locator: &VelopackLocator, pkg: &Path) -> Result<VelopackLocator> {
    let root_path = locator.get_root_dir();
    let tmp_path_new = locator.get_temp_dir_rand16();
    let tmp_path_old = locator.get_temp_dir_rand16();
    let mut bundle = bundle::load_bundle_from_file(pkg).map_err(|e| {
        warn!("Deleting package {:?} to prevent update loop: {}", pkg, e);
        let _ = fs::remove_file(pkg);
        e
    })?;
    let manifest = bundle.read_manifest().map_err(|e| {
        warn!("Deleting package {:?} to prevent update loop: {}", pkg, e);
        let _ = fs::remove_file(pkg);
        e
    })?;
    let new_locator = locator.clone_self_with_new_manifest(&manifest);

    let reporter = dialogs::progress::show_apply_progress(&manifest.title, &manifest.version.to_string());
    let action: Result<()> = (|| {
        fs::create_dir_all(&tmp_path_new)?;
        info!("Extracting bundle to {:?}", tmp_path_new);
        bundle.extract_lib_contents_to_path(&tmp_path_new, |p| reporter.set_progress(p))?;
        reporter.set_indeterminate();
        install_bundle(&root_path, &tmp_path_old, &tmp_path_new, &manifest)
    })();
    reporter.close();
    let _ = fs::remove_dir_all(&tmp_path_new);
    let _ = fs::remove_dir_all(&tmp_path_old);
    action?;
    Ok(new_locator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_base(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velopack_swap_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_bundle(root: &Path, plist: &str) {
        fs::create_dir_all(root.join("Contents/MacOS")).unwrap();
        fs::write(root.join("Contents/Info.plist"), plist).unwrap();
    }

    #[test]
    fn test_replace_bundle_swaps_atomically() {
        let base = temp_base("swap");
        let root = base.join("MyApp.app");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_bundle(&root, "old-plist");
        make_bundle(&tmp_new, "new-plist");

        replace_bundle(&root, &tmp_old, &tmp_new).unwrap();

        assert_eq!(fs::read_to_string(root.join("Contents/Info.plist")).unwrap(), "new-plist");
        // the old bundle was exchanged into tmp_new (deleted later by the caller), tmp_old unused
        assert_eq!(fs::read_to_string(tmp_new.join("Contents/Info.plist")).unwrap(), "old-plist");
        assert!(!tmp_old.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_replace_bundle_restores_old_bundle_on_failure() {
        let base = temp_base("undo");
        let root = base.join("MyApp.app");
        let tmp_old = base.join("tmp_old");
        let tmp_new = base.join("tmp_new");
        make_bundle(&root, "old-plist");
        // tmp_new does not exist, so the swap and the fallback rename both fail

        assert!(replace_bundle(&root, &tmp_old, &tmp_new).is_err());
        assert_eq!(fs::read_to_string(root.join("Contents/Info.plist")).unwrap(), "old-plist");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_install_bundle_swaps_a_staged_app_into_place() {
        let base = temp_base("staged");
        let root = base.join("MyApp.app");
        let staged = base.join("packages").join("MyApp-2.0.0-full.staged");
        let tmp_old = base.join("packages").join("VelopackTemp").join("tmp_old");
        make_bundle(&root, "old-plist");
        make_bundle(&staged.join(STAGED_APP_DIR), "new-plist");
        let manifest = Manifest::default();

        install_bundle(&root, &tmp_old, &staged.join(STAGED_APP_DIR), &manifest).unwrap();

        assert_eq!(fs::read_to_string(root.join("Contents/Info.plist")).unwrap(), "new-plist");
        // the old bundle is left in the staged folder, which is removed once the update is applied
        assert_eq!(fs::read_to_string(staged.join(STAGED_APP_DIR).join("Contents/Info.plist")).unwrap(), "old-plist");

        let _ = fs::remove_dir_all(&base);
    }
}
