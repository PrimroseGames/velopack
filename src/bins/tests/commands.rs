#![allow(unused_imports)]

mod common;
use common::*;
use std::hint::assert_unchecked;
use std::{fs, path::Path, path::PathBuf};
use tempfile::tempdir;

use velopack::bundle::load_bundle_from_file;
use velopack::locator::{auto_locate_app_manifest, LocationContext};
use velopack_bins::*;

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_install_apply_uninstall() {
    use velopack_bins::windows::known_path;

    dialogs::set_silent(true);

    let fixtures = find_fixtures();

    let app_id = "AvaloniaCrossPlat";
    let pkg_name = "AvaloniaCrossPlat-1.0.11-win-full.nupkg";

    let start_menu = PathBuf::from(known_path::get_start_menu().unwrap());
    let desktop = PathBuf::from(known_path::get_user_desktop().unwrap());

    let lnk_start_1 = start_menu.join(format!("{}.lnk", app_id));
    let lnk_desktop_1 = desktop.join(format!("{}.lnk", app_id));
    let lnk_start_2 = start_menu.join(format!("{}.lnk", "AvaloniaCross Updated"));
    let lnk_desktop_2 = desktop.join(format!("{}.lnk", "AvaloniaCross Updated"));
    let _ = fs::remove_file(&lnk_start_1);
    let _ = fs::remove_file(&lnk_desktop_1);
    let _ = fs::remove_file(&lnk_start_2);
    let _ = fs::remove_file(&lnk_desktop_2);

    let nupkg = fixtures.join(pkg_name);

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();

    assert!(!lnk_desktop_1.exists()); // desktop is created during update
    assert!(lnk_start_1.exists());

    assert!(tmp_buf.join("Update.exe").exists());
    assert!(tmp_buf.join("current").join("AvaloniaCrossPlat.exe").exists());
    assert!(tmp_buf.join("current").join("pkg.version").exists());

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    assert_eq!(app_id, locator.get_manifest_id());
    assert_eq!(semver::Version::parse("1.0.11").unwrap(), locator.get_manifest_version());

    let pkg_name_apply = "AvaloniaCrossPlat-1.0.15-win-full.nupkg";
    let nupkg_apply = fixtures.join(pkg_name_apply);
    commands::apply(
        &locator,
        false,
        shared::OperationWait::NoWait,
        Some(&nupkg_apply),
        None,
        commands::HookRunMode::None,
    )
    .unwrap();

    // shortcuts are renamed, and desktop is created
    assert!(!lnk_desktop_1.exists());
    assert!(!lnk_start_1.exists());
    assert!(lnk_desktop_2.exists());
    assert!(lnk_start_2.exists());

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    assert_eq!(semver::Version::parse("1.0.15").unwrap(), locator.get_manifest_version());

    commands::uninstall(&locator, false).unwrap();
    assert!(!tmp_buf.join("current").exists());

    assert!(!lnk_desktop_1.exists());
    assert!(!lnk_start_1.exists());
    assert!(!lnk_desktop_2.exists());
    assert!(!lnk_start_2.exists());
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_install_preserve_symlinks() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();
    let pkg_name = "Test.Squirrel-App-1.0.0-symlinks-full.nupkg";
    let nupkg = fixtures.join(pkg_name);

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();

    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();

    assert!(tmp_buf.join("current").join("actual").join("file.txt").exists());
    assert!(tmp_buf.join("current").join("other").join("syml").exists());
    assert!(tmp_buf.join("current").join("other").join("sym.txt").exists());
    assert!(tmp_buf.join("current").join("other").join("syml").join("file.txt").exists());

    assert_eq!(
        "hello",
        fs::read_to_string(tmp_buf.join("current").join("actual").join("file.txt")).unwrap()
    );
    assert_eq!(
        "hello",
        fs::read_to_string(tmp_buf.join("current").join("other").join("sym.txt")).unwrap()
    );
}

/// Copies the nupkg at `src` to `dest`, inserting `<channel>{channel}</channel>` into its nuspec.
#[cfg(target_os = "windows")]
fn repack_nupkg_with_channel(src: &Path, dest: &Path, channel: &str) {
    use std::io::{Read, Write};
    let mut src_zip = zip::ZipArchive::new(fs::File::open(src).unwrap()).unwrap();
    let mut dest_zip = zip::ZipWriter::new(fs::File::create(dest).unwrap());
    for i in 0..src_zip.len() {
        if src_zip.by_index(i).unwrap().name().unwrap().ends_with(".nuspec") {
            let mut entry = src_zip.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut nuspec = String::new();
            entry.read_to_string(&mut nuspec).unwrap();
            drop(entry);
            let patched = nuspec.replace("<version>", &format!("<channel>{}</channel><version>", channel));
            assert!(patched.contains("</channel>"), "fixture nuspec should gain a channel element");
            dest_zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            dest_zip.write_all(patched.as_bytes()).unwrap();
        } else {
            dest_zip.raw_copy_file(src_zip.by_index_raw(i).unwrap()).unwrap();
        }
    }
    dest_zip.finish().unwrap();
}

/// Deletes the start menu shortcut created by installing the AvaloniaCrossPlat fixture.
#[cfg(target_os = "windows")]
fn remove_avalonia_shortcut() {
    use velopack_bins::windows::known_path;
    let start_menu = PathBuf::from(known_path::get_start_menu().unwrap());
    let _ = fs::remove_file(start_menu.join("AvaloniaCrossPlat.lnk"));
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_install_channel_override_patches_manifest() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().join("install");
    let nupkg = tmp_dir.path().join("AvaloniaCrossPlat-1.0.11-win-full.nupkg");
    repack_nupkg_with_channel(&fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg"), &nupkg, "win-stable");

    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, Some("beta")).unwrap();
    remove_avalonia_shortcut();

    let manifest = fs::read_to_string(tmp_buf.join("current").join("pkg.version")).unwrap();
    assert!(manifest.contains("<channel>beta</channel>"));
    assert!(!manifest.contains("win-stable"));

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    assert_eq!("beta", locator.get_manifest_channel());
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_install_channel_override_without_channel_element_is_non_fatal() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();
    // this fixture's nuspec has no <channel> element; the override cannot apply but the
    // install must still succeed
    let nupkg = fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg");

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, Some("beta")).unwrap();
    remove_avalonia_shortcut();

    assert!(tmp_buf.join("current").join("AvaloniaCrossPlat.exe").exists());
    let manifest = fs::read_to_string(tmp_buf.join("current").join("pkg.version")).unwrap();
    assert!(!manifest.contains("<channel>"));
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_apply_corrupt_package_is_deleted() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    // 1. Install a valid app so we have a working locator
    let nupkg = fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg");
    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();

    // 2. Create a corrupt package file (not a valid zip)
    let corrupt_pkg = tmp_buf.join("packages").join("corrupt-1.0.0-full.nupkg");
    fs::create_dir_all(corrupt_pkg.parent().unwrap()).unwrap();
    fs::write(&corrupt_pkg, b"THIS_IS_NOT_A_VALID_ZIP_FILE").unwrap();
    assert!(corrupt_pkg.exists());

    // 3. Apply should fail because the package is corrupt
    let result = commands::apply(
        &locator,
        false,
        shared::OperationWait::NoWait,
        Some(&corrupt_pkg),
        None,
        commands::HookRunMode::None,
    );
    assert!(result.is_err(), "Apply should fail with a corrupt package");

    // 4. The corrupt package should have been deleted to prevent an update loop
    assert!(!corrupt_pkg.exists(), "Corrupt package should be deleted after failed apply");
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_apply_locked_dir_does_not_delete_package() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    // 1. Install a valid app so we have a working locator
    let nupkg = fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg");
    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(nupkg).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();

    // 2. Copy the update package to a temp location (don't use the fixture directly)
    let update_pkg = tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.15-win-full.nupkg");
    fs::create_dir_all(update_pkg.parent().unwrap()).unwrap();
    fs::copy(fixtures.join("AvaloniaCrossPlat-1.0.15-win-full.nupkg"), &update_pkg).unwrap();
    assert!(update_pkg.exists());

    // 3. Hold a file handle open in the current dir to prevent the rename during install phase.
    //    On Windows, an open handle without FILE_SHARE_DELETE prevents the parent directory rename.
    let locked_file = tmp_buf.join("current").join("AvaloniaCrossPlat.exe");
    let _handle = fs::File::open(&locked_file).expect("should be able to open file to lock it");

    // 4. Apply should fail because the directory rename is blocked by the locked file
    let result = commands::apply(
        &locator,
        false,
        shared::OperationWait::NoWait,
        Some(&update_pkg),
        None,
        commands::HookRunMode::None,
    );
    assert!(result.is_err(), "Apply should fail when current dir is locked");

    // 5. The package should NOT be deleted — the failure was in the install phase, not staging
    assert!(update_pkg.exists(), "Valid package should be preserved when install phase fails");
}

/// Builds `<packages>/<name>.staged` from a full package: `app` holds its files, `root` an updater and a stub.
#[cfg(target_os = "windows")]
fn stage_from_package(nupkg: &Path, staged: &Path) {
    let bundle = load_bundle_from_file(nupkg).unwrap();
    let app = staged.join(velopack::locator::STAGED_APP_DIR);
    let root = staged.join(velopack::locator::STAGED_ROOT_DIR);
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&root).unwrap();
    bundle.extract_lib_contents_to_path(&app, |_| {}).unwrap();
    fs::write(root.join("AvaloniaCrossPlat.exe"), "staged stub").unwrap();
    fs::write(root.join("Update.exe"), "staged updater").unwrap();
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_install_apply_staged_uninstall() {
    use velopack_bins::windows::known_path;

    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    let start_menu = PathBuf::from(known_path::get_start_menu().unwrap());
    let desktop = PathBuf::from(known_path::get_user_desktop().unwrap());
    let lnk_start_1 = start_menu.join("AvaloniaCrossPlat.lnk");
    let lnk_start_2 = start_menu.join("AvaloniaCross Updated.lnk");
    let lnk_desktop_2 = desktop.join("AvaloniaCross Updated.lnk");

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg")).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();
    assert!(lnk_start_1.exists());
    assert!(!tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.11-win-full.nupkg").exists());

    let staged = tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.15-win-full.staged");
    stage_from_package(&fixtures.join("AvaloniaCrossPlat-1.0.15-win-full.nupkg"), &staged);
    fs::create_dir_all(tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.16-win-full.staged.partial")).unwrap();

    // no --package: the staged folder is the newest update in the packages dir
    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    commands::apply(&locator, false, shared::OperationWait::NoWait, None, None, commands::HookRunMode::None).unwrap();

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    assert_eq!(semver::Version::parse("1.0.15").unwrap(), locator.get_manifest_version());
    assert!(tmp_buf.join("current").join("AvaloniaCrossPlat.exe").exists());
    assert_eq!(fs::read_to_string(tmp_buf.join("AvaloniaCrossPlat.exe")).unwrap(), "staged stub");
    assert_ne!(fs::read(tmp_buf.join("Update.exe")).unwrap(), b"staged updater");
    assert!(!staged.exists(), "the applied staged folder is removed");
    assert!(!lnk_start_1.exists());
    assert!(lnk_start_2.exists());
    assert!(lnk_desktop_2.exists());

    commands::uninstall(&locator, false).unwrap();
    assert!(!tmp_buf.join("current").exists());
    assert!(!lnk_start_2.exists());
    assert!(!lnk_desktop_2.exists());
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_apply_staged_locked_dir_keeps_staged_folder() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg")).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();
    remove_avalonia_shortcut();

    let staged = tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.15-win-full.staged");
    stage_from_package(&fixtures.join("AvaloniaCrossPlat-1.0.15-win-full.nupkg"), &staged);

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    let handle = fs::File::open(tmp_buf.join("current").join("AvaloniaCrossPlat.exe")).unwrap();
    let result = commands::apply(
        &locator,
        false,
        shared::OperationWait::NoWait,
        Some(&staged),
        None,
        commands::HookRunMode::None,
    );
    drop(handle);
    assert!(result.is_err(), "apply should fail while the current dir is locked");

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    assert_eq!(semver::Version::parse("1.0.11").unwrap(), locator.get_manifest_version());
    assert!(
        staged.join(velopack::locator::STAGED_APP_DIR).join("pkg.version").exists(),
        "the staged update can be applied again"
    );
    assert!(staged.join(velopack::locator::STAGED_ROOT_DIR).join("AvaloniaCrossPlat.exe").exists());
}

#[cfg(target_os = "windows")]
#[test]
#[serial_test::file_serial(shortcuts)]
pub fn test_apply_unreadable_staged_folder_is_deleted() {
    dialogs::set_silent(true);
    let fixtures = find_fixtures();

    let tmp_dir = tempdir().unwrap();
    let tmp_buf = tmp_dir.path().to_path_buf();
    let mut tmp_zip = load_bundle_from_file(fixtures.join("AvaloniaCrossPlat-1.0.11-win-full.nupkg")).unwrap();
    commands::install(&mut tmp_zip, Some(&tmp_buf), None, None).unwrap();
    remove_avalonia_shortcut();

    let staged = tmp_buf.join("packages").join("AvaloniaCrossPlat-1.0.15-win-full.staged");
    let app = staged.join(velopack::locator::STAGED_APP_DIR);
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("pkg.version"), "not a manifest").unwrap();

    let locator = auto_locate_app_manifest(LocationContext::FromSpecifiedRootDir(tmp_buf.clone(), None)).unwrap();
    let result = commands::apply(
        &locator,
        false,
        shared::OperationWait::NoWait,
        Some(&staged),
        None,
        commands::HookRunMode::None,
    );
    assert!(result.is_err());
    assert!(!staged.exists(), "an unreadable staged folder is deleted so it is not tried again");
    assert!(tmp_buf.join("current").join("AvaloniaCrossPlat.exe").exists());
}
