//! Downloading an update through the library: deltas are staged by the updater, or the full package is used.
#![cfg(windows)]

mod common;

use common::delta::*;
use sha2::Digest;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::{tempdir, TempDir};
use velopack::{locator::VelopackLocatorConfig, sources::FileSource, UpdateCheck, UpdateInfo, UpdateManager, UpdateOptions, VelopackAsset};
use zip::CompressionMethod;

struct App {
    _tmp: TempDir,
    root: PathBuf,
    packages: PathBuf,
    feed: PathBuf,
    v1: Files,
    v2: Files,
}

impl App {
    /// Version 1.0.0 installed with a file manifest, the real updater at the root, and the installed version's full
    /// package left in the packages dir.
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("root");
        let packages = root.join("packages");
        let feed = tmp.path().join("feed");
        fs::create_dir_all(&packages).unwrap();
        fs::create_dir_all(&feed).unwrap();

        let v1 = files(&[
            ("pkg.version", nuspec("1.0.0")),
            ("Update.exe", text_bytes(30 * 1024, 1)),
            ("App.exe", text_bytes(64 * 1024, 2)),
            ("data/unchanged.bin", random_bytes(256 * 1024, 3)),
            ("data/patched.db", text_bytes(128 * 1024, 4)),
        ]);
        let mut v2 = v1.clone();
        v2.insert("pkg.version".into(), nuspec("2.0.0"));
        v2.insert("Update.exe".into(), text_bytes(31 * 1024, 5));
        v2.insert("data/patched.db".into(), edited(&v1["data/patched.db"], 6));

        let mut installed = v1.clone();
        installed.remove("Update.exe");
        write_installed(&root.join("current"), &installed, false);
        fs::write(root.join("current").join("pkg.manifest"), manifest_bytes(&v1)).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_update"), root.join("Update.exe")).unwrap();
        fs::write(packages.join("App-1.0.0-full.nupkg"), b"installed package").unwrap();

        write_full_package(&feed.join("App-2.0.0-full.nupkg"), &v2);
        Self {
            _tmp: tmp,
            root,
            packages,
            feed,
            v1,
            v2,
        }
    }

    fn locator(&self) -> VelopackLocatorConfig {
        VelopackLocatorConfig {
            RootAppDir: self.root.clone(),
            UpdateExePath: self.root.join("Update.exe"),
            PackagesDir: self.packages.clone(),
            ManifestPath: self.root.join("current").join("pkg.version"),
            CurrentBinaryDir: self.root.join("current"),
            IsPortable: true,
        }
    }

    fn manager(&self) -> UpdateManager {
        let options = UpdateOptions {
            ExplicitChannel: Some("test".into()),
            ..Default::default()
        };
        UpdateManager::new(FileSource::new(&self.feed), Some(options), Some(self.locator())).unwrap()
    }

    fn write_delta(&self, base_manifest: &[u8]) -> PathBuf {
        let path = self.feed.join("App-2.0.0-delta.nupkg");
        write_delta(&path, base_manifest, &self.v1, &self.v2, &[("data/patched.db", Carry::Patch)]);
        path
    }

    fn asset(&self, file_name: &str, version: &str, kind: &str) -> VelopackAsset {
        let bytes = fs::read(self.feed.join(file_name)).unwrap();
        VelopackAsset {
            PackageId: "App".into(),
            Version: version.into(),
            Type: kind.into(),
            FileName: file_name.into(),
            SHA256: hex(&sha2::Sha256::digest(&bytes)),
            Size: bytes.len() as u64,
            ..Default::default()
        }
    }

    fn update(&self) -> UpdateInfo {
        UpdateInfo {
            TargetFullRelease: self.asset("App-2.0.0-full.nupkg", "2.0.0", "Full"),
            BaseRelease: None,
            DeltasToTarget: vec![self.asset("App-2.0.0-delta.nupkg", "2.0.0", "Delta")],
            IsDowngrade: false,
        }
    }

    fn packages_dir_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.packages)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        names
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02X}", b)).collect()
}

/// A full package holding `files` under `lib/app`, with its nuspec at the top.
fn write_full_package(path: &Path, files: &Files) {
    let mut entries: Entries = vec![("App.nuspec".into(), files["pkg.version"].clone(), CompressionMethod::Deflated)];
    for (name, data) in files {
        entries.push((format!("lib/app/{name}"), data.clone(), CompressionMethod::Stored));
    }
    entries.push(("lib/app/pkg.manifest".into(), manifest_bytes(files), CompressionMethod::Deflated));
    write_zip(path, &entries);
}

fn assert_no_artifacts_but(app: &App, keep: &str) {
    assert_eq!(app.packages_dir_names(), vec![keep.to_string()], "packages dir holds only the update");
}

#[test]
fn delta_update_is_staged_next_to_the_install() {
    let app = App::new();
    app.write_delta(&manifest_bytes(&app.v1));
    let manager = app.manager();

    manager.download_updates(&app.update(), None).unwrap();

    let staged = app.packages.join("App-2.0.0-full.staged");
    let app_files = read_tree(&staged.join("app"));
    let mut want: Files = app
        .v2
        .iter()
        .filter(|(p, _)| *p != "Update.exe")
        .map(|(p, d)| (p.clone(), d.clone()))
        .collect();
    want.insert("pkg.manifest".into(), manifest_bytes(&app.v2));
    assert_eq!(app_files, want);
    assert_eq!(fs::read(staged.join("root").join("Update.exe")).unwrap(), app.v2["Update.exe"]);
    assert_eq!(
        fs::read(app.root.join("Update.exe")).unwrap(),
        app.v2["Update.exe"],
        "root updater replaced"
    );
    assert_no_artifacts_but(&app, "App-2.0.0-full.staged");

    let pending = manager.get_update_pending_restart().expect("the staged update is pending");
    assert_eq!(pending.Version, "2.0.0");
    assert_eq!(pending.FileName, "App-2.0.0-full.nupkg");

    // already on disk: nothing is downloaded again
    manager.download_updates(&app.update(), None).unwrap();
    assert_no_artifacts_but(&app, "App-2.0.0-full.staged");
}

#[test]
fn bad_delta_falls_back_to_the_full_package() {
    let app = App::new();
    let mut other = app.v1.clone();
    other.insert("App.exe".into(), text_bytes(1000, 99));
    app.write_delta(&manifest_bytes(&other));
    let manager = app.manager();

    manager.download_updates(&app.update(), None).unwrap();

    assert_no_artifacts_but(&app, "App-2.0.0-full.nupkg");
    assert_eq!(
        fs::read(app.packages.join("App-2.0.0-full.nupkg")).unwrap(),
        fs::read(app.feed.join("App-2.0.0-full.nupkg")).unwrap()
    );
    assert_eq!(
        fs::read(app.root.join("Update.exe")).unwrap(),
        app.v2["Update.exe"],
        "root updater extracted"
    );
    let pending = manager.get_update_pending_restart().expect("the full package is pending");
    assert_eq!(pending.Version, "2.0.0");
}

#[test]
fn install_without_a_file_manifest_downloads_the_full_package() {
    let app = App::new();
    app.write_delta(&manifest_bytes(&app.v1));
    fs::remove_file(app.root.join("current").join("pkg.manifest")).unwrap();

    app.manager().download_updates(&app.update(), None).unwrap();
    assert_no_artifacts_but(&app, "App-2.0.0-full.nupkg");
}

#[test]
fn check_for_updates_offers_deltas_from_the_installed_version() {
    let app = App::new();
    app.write_delta(&manifest_bytes(&app.v1));
    write_full_package(&app.feed.join("App-1.0.0-full.nupkg"), &app.v1);
    let feed: Vec<String> = [
        app.asset("App-1.0.0-full.nupkg", "1.0.0", "Full"),
        app.asset("App-2.0.0-full.nupkg", "2.0.0", "Full"),
        app.asset("App-2.0.0-delta.nupkg", "2.0.0", "Delta"),
    ]
    .iter()
    .map(|a| {
        format!(
            r#"{{"PackageId":"{}","Version":"{}","Type":"{}","FileName":"{}","SHA256":"{}","Size":{}}}"#,
            a.PackageId, a.Version, a.Type, a.FileName, a.SHA256, a.Size
        )
    })
    .collect();
    fs::write(app.feed.join("releases.test.json"), format!(r#"{{"Assets":[{}]}}"#, feed.join(","))).unwrap();

    let manager = app.manager();
    let UpdateCheck::UpdateAvailable(update) = manager.check_for_updates().unwrap() else {
        panic!("no update found");
    };
    assert_eq!(update.TargetFullRelease.Version, "2.0.0");
    assert_eq!(update.DeltasToTarget.len(), 1);
    assert_eq!(update.BaseRelease.as_ref().map(|b| b.Version.as_str()), Some("1.0.0"));

    manager.download_updates(&update, None).unwrap();
    assert_no_artifacts_but(&app, "App-2.0.0-full.staged");
}
