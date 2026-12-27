//! Building a staged update folder from an installed folder and delta packages.

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
};

use common::delta::*;
use tempfile::{tempdir, TempDir};
use velopack::file_manifest::{read_installed_manifest, write_installed_manifest};
use velopack_bins::commands;
use zip::{CompressionMethod, ZipArchive};

fn is_root_file(path: &str) -> bool {
    path == "Update.exe" || path.ends_with("_ExecutionStub.exe")
}

/// `output/app` is `new` without the updater and stubs, plus its manifest; `output/root` is exactly `root`.
fn assert_staged(output: &Path, new: &Files, root: &Files) {
    let mut want: Files = new
        .iter()
        .filter(|(p, _)| !is_root_file(p))
        .map(|(p, d)| (format!("app/{p}"), d.clone()))
        .collect();
    if cfg!(not(target_os = "macos")) {
        want.insert("app/pkg.manifest".into(), manifest_bytes(new));
    }
    want.extend(root.iter().map(|(p, d)| (format!("root/{p}"), d.clone())));
    assert_eq!(
        read_installed_manifest(&output.join("app")).unwrap(),
        Some(manifest_bytes(new)),
        "the staged app's file manifest"
    );
    let got = read_tree(output);
    assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "staged file list");
    for (path, data) in &want {
        assert!(got[path] == *data, "contents of {path} differ");
    }
    assert_eq!(
        output.join("root").exists(),
        !root.is_empty(),
        "root folder exists only when it has files"
    );
    assert!(!partial(output).exists(), "the partial folder was left behind");
}

fn partial(output: &Path) -> PathBuf {
    let mut name = output.file_name().unwrap().to_os_string();
    name.push(".partial");
    output.with_file_name(name)
}

struct Fixture {
    tmp: TempDir,
    old_dir: PathBuf,
    output: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let old_dir = tmp.path().join("current");
        let output = tmp.path().join("App-2.0.0-full.staged");
        fs::create_dir_all(&old_dir).unwrap();
        Self { tmp, old_dir, output }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn assert_nothing_left(&self) {
        assert!(!self.output.exists(), "staged folder left behind");
        assert!(!partial(&self.output).exists(), "partial folder left behind");
    }
}

fn version_1() -> Files {
    files(&[
        (VERSION, nuspec("1.0.0")),
        ("App.exe", text_bytes(200 * 1024, 1)),
        ("empty.txt", Vec::new()),
        ("data/unchanged.bin", random_bytes(100 * 1024, 2)),
        ("data/removed.txt", text_bytes(10 * 1024, 3)),
        ("data/whole_zstd.txt", text_bytes(50 * 1024, 4)),
        ("data/whole_stored.bin", random_bytes(40 * 1024, 5)),
        ("data/patched.db", text_bytes(300 * 1024, 6)),
    ])
}

fn version_2(v1: &Files) -> Files {
    let mut v2 = v1.clone();
    v2.insert(VERSION.into(), nuspec("2.0.0"));
    v2.remove("data/removed.txt");
    v2.insert("data/whole_zstd.txt".into(), text_bytes(60 * 1024, 14));
    v2.insert("data/whole_stored.bin".into(), random_bytes(45 * 1024, 15));
    v2.insert("data/patched.db".into(), edited(&v1["data/patched.db"], 16));
    v2.insert("new/dir/added.txt".into(), text_bytes(20 * 1024, 17));
    v2
}

fn single_delta(fx: &Fixture, with_manifest: bool) -> (Files, Files, PathBuf) {
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, with_manifest);
    let delta = fx.path("App-2.0.0-delta.nupkg");
    write_delta(
        &delta,
        &manifest_bytes(&v1),
        &v1,
        &v2,
        &[
            ("data/whole_stored.bin", Carry::Whole(CompressionMethod::Stored)),
            ("data/patched.db", Carry::Patch),
        ],
    );
    (v1, v2, delta)
}

#[test]
fn single_delta_builds_the_new_version() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, true);
    let installed_before = read_tree(&fx.old_dir);

    let archive = ZipArchive::new(fs::File::open(&delta).unwrap()).unwrap();
    let method = |name: &str| archive.by_index_data(archive.index_for_name(name).unwrap()).unwrap().compression();
    assert_eq!(method(&format!("lib/app/{VERSION}")), CompressionMethod::Deflated);
    assert_eq!(method("lib/app/data/whole_zstd.txt"), CompressionMethod::Zstd);
    assert_eq!(method("lib/app/data/whole_stored.bin"), CompressionMethod::Stored);
    assert_eq!(method("patch/data/patched.db"), CompressionMethod::Stored);
    let patch_size = archive
        .by_index_data(archive.index_for_name("patch/data/patched.db").unwrap())
        .unwrap()
        .size();
    assert!(patch_size < v2["data/patched.db"].len() as u64 / 20, "patch is {patch_size} bytes");
    drop(archive);

    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_staged(&fx.output, &v2, &Files::new());
    assert_eq!(summary.files, v2.len());
    assert_eq!(summary.copied, 3, "App.exe, empty.txt, data/unchanged.bin");
    assert_eq!(summary.extracted, 4, "pkg.version, whole_zstd, whole_stored, added");
    assert_eq!(summary.patched, 1);
    assert_eq!(summary.to_root, 0);
    assert!(summary.skipped.is_empty());
    assert_eq!(summary.bytes_written, v2.values().map(|d| d.len() as u64).sum::<u64>());
    assert_eq!(read_tree(&fx.old_dir), installed_before, "the installed folder changed");
}

#[test]
fn chain_of_deltas_resolves_each_file_through_the_chain() {
    let fx = Fixture::new();
    let v1 = files(&[
        (VERSION, nuspec("1.0.0")),
        ("a/patch_patch.db", text_bytes(256 * 1024, 21)),
        ("b/whole_then_patch.db", text_bytes(128 * 1024, 22)),
        ("c/patch_then_keep.db", text_bytes(128 * 1024, 23)),
        ("d/removed_later.txt", text_bytes(8 * 1024, 24)),
        ("f/unchanged.bin", random_bytes(64 * 1024, 25)),
        ("g/whole_then_keep.txt", text_bytes(16 * 1024, 26)),
    ]);
    let mut v2 = v1.clone();
    v2.insert(VERSION.into(), nuspec("2.0.0"));
    v2.insert("a/patch_patch.db".into(), edited(&v1["a/patch_patch.db"], 31));
    v2.insert("b/whole_then_patch.db".into(), text_bytes(130 * 1024, 32));
    v2.insert("c/patch_then_keep.db".into(), edited(&v1["c/patch_then_keep.db"], 33));
    v2.insert("g/whole_then_keep.txt".into(), text_bytes(17 * 1024, 34));
    let mut v3 = v2.clone();
    v3.insert(VERSION.into(), nuspec("3.0.0"));
    v3.insert("a/patch_patch.db".into(), edited(&v2["a/patch_patch.db"], 41));
    v3.insert("b/whole_then_patch.db".into(), edited(&v2["b/whole_then_patch.db"], 42));
    v3.remove("d/removed_later.txt");
    v3.insert("e/added_later.txt".into(), text_bytes(12 * 1024, 43));

    write_installed(&fx.old_dir, &v1, true);
    let d1 = fx.path("App-2-delta.nupkg");
    let d2 = fx.path("App-3-delta.nupkg");
    write_delta(
        &d1,
        &manifest_bytes(&v1),
        &v1,
        &v2,
        &[("a/patch_patch.db", Carry::Patch), ("c/patch_then_keep.db", Carry::Patch)],
    );
    write_delta(
        &d2,
        &manifest_bytes(&v2),
        &v2,
        &v3,
        &[("a/patch_patch.db", Carry::Patch), ("b/whole_then_patch.db", Carry::Patch)],
    );

    let summary = commands::stage(&fx.old_dir, &[&d1, &d2], &fx.output).unwrap();
    assert_staged(&fx.output, &v3, &Files::new());
    assert_eq!(
        summary.patched, 3,
        "a (patch on patch), b (patch on whole), c (patch from the first delta)"
    );
    assert_eq!(summary.extracted, 3, "pkg.version, e, g");
    assert_eq!(summary.copied, 1, "f");
}

#[test]
fn staged_folder_is_the_base_of_the_next_stage() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, true);
    commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();

    // the staged app folder, once swapped in, is a valid installed folder for the next delta
    let mut v3 = v2.clone();
    v3.insert(VERSION.into(), nuspec("3.0.0"));
    v3.insert("data/patched.db".into(), edited(&v2["data/patched.db"], 61));
    let d3 = fx.path("App-3.0.0-delta.nupkg");
    write_delta(&d3, &manifest_bytes(&v2), &v2, &v3, &[("data/patched.db", Carry::Patch)]);
    let next = fx.path("App-3.0.0-full.staged");
    let summary = commands::stage(&fx.output.join("app"), &[&d3], &next).unwrap();
    assert_staged(&next, &v3, &Files::new());
    assert_eq!(summary.patched, 1);
}

#[test]
fn wrong_base_fails_before_any_work() {
    let fx = Fixture::new();
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, true);

    let mut other_base = v1.clone();
    other_base.insert("App.exe".into(), text_bytes(1000, 99));
    let delta = fx.path("wrong-base.nupkg");
    write_delta(&delta, &manifest_bytes(&other_base), &v1, &v2, &[]);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("installed manifest hashes to"), "{err:#}");
    fx.assert_nothing_left();

    // a second delta that does not follow the first
    let good = fx.path("good.nupkg");
    write_delta(&good, &manifest_bytes(&v1), &v1, &v2, &[]);
    let mut v3 = v2.clone();
    v3.insert(VERSION.into(), nuspec("3.0.0"));
    let unlinked = fx.path("unlinked.nupkg");
    write_delta(&unlinked, &manifest_bytes(&v1), &v2, &v3, &[]);
    let err = commands::stage(&fx.old_dir, &[&good, &unlinked], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("does not follow"), "{err:#}");
    fx.assert_nothing_left();
}

#[test]
fn corrupted_installed_file_is_caught_and_nothing_is_left() {
    for with_manifest in [true, false] {
        let fx = Fixture::new();
        let (_, _, delta) = single_delta(&fx, with_manifest);
        let target = fx.old_dir.join("data").join("unchanged.bin");
        let mut data = fs::read(&target).unwrap();
        data[1234] ^= 0x55;
        fs::write(&target, &data).unwrap();

        let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("data/unchanged.bin") && msg.contains("SHA-256"), "{msg}");
        fx.assert_nothing_left();
    }
}

#[test]
fn corrupted_patch_base_is_caught() {
    for with_manifest in [true, false] {
        let fx = Fixture::new();
        let (_, _, delta) = single_delta(&fx, with_manifest);
        let target = fx.old_dir.join("data").join("patched.db");
        let mut data = fs::read(&target).unwrap();
        data[100] ^= 0x01;
        fs::write(&target, &data).unwrap();

        let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
        assert!(format!("{err:#}").contains("data/patched.db"), "{err:#}");
        fx.assert_nothing_left();
    }
}

#[test]
fn patched_output_that_does_not_match_the_manifest_fails() {
    let fx = Fixture::new();
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, true);

    // the patch decodes to v2's file, but the manifest promises a different one of the same size
    let mut promised = v2.clone();
    let mut wrong = v2["data/patched.db"].clone();
    wrong[0] ^= 0xFF;
    promised.insert("data/patched.db".into(), wrong);
    let mut entries = delta_entries(&manifest_bytes(&v1), &v1, &v2, &[("data/patched.db", Carry::Patch)]);
    entries.last_mut().unwrap().1 = manifest_bytes(&promised);
    let delta = fx.path("bad-hash.nupkg");
    write_zip(&delta, &entries);

    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("Patched file 'data/patched.db' has SHA-256"), "{msg}");
    fx.assert_nothing_left();
}

#[test]
fn unparsable_version_manifest_fails() {
    let fx = Fixture::new();
    let v1 = version_1();
    let mut v2 = version_2(&v1);
    v2.insert(VERSION.into(), b"<package><metadata><id>App</id></metadata></package>".to_vec());
    write_installed(&fx.old_dir, &v1, true);
    let delta = fx.path("bad-version.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);

    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("pkg.version does not parse"), "{err:#}");
    fx.assert_nothing_left();
}

#[test]
fn path_traversal_is_rejected() {
    let fx = Fixture::new();
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, true);
    let base = manifest_bytes(&v1);

    // in the manifest
    let mut evil = v2.clone();
    evil.insert("../evil.txt".into(), b"evil".to_vec());
    let mut entries = delta_entries(&base, &v1, &v2, &[]);
    entries.last_mut().unwrap().1 = manifest_bytes(&evil);
    let delta = fx.path("evil-manifest.nupkg");
    write_zip(&delta, &entries);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("'../evil.txt' is not a plain relative path"), "{err:#}");

    // in zip entry names
    for name in [
        "lib/app/../evil.txt",
        "lib/app/data/../../evil.txt",
        "patch/../evil.txt",
        "patch/../../evil.txt",
        "lib/app/C:/evil.txt",
        "lib/app/data\\..\\..\\evil.txt",
    ] {
        let mut entries = delta_entries(&base, &v1, &v2, &[]);
        entries.insert(1, (name.to_string(), b"evil".to_vec(), CompressionMethod::Stored));
        let delta = fx.path("evil-entry.nupkg");
        write_zip(&delta, &entries);
        let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(&format!("entry '{name}'")) && msg.contains("path"), "{name}: {msg}");
        fx.assert_nothing_left();
    }

    assert!(!fx.path("evil.txt").exists());
    assert!(!fx.tmp.path().parent().unwrap().join("evil.txt").exists());
}

#[test]
fn delta_inconsistent_with_its_manifests_is_rejected() {
    let fx = Fixture::new();
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, true);
    let base = manifest_bytes(&v1);

    // a changed file the delta does not carry
    let mut entries = delta_entries(&base, &v1, &v2, &[]);
    entries.retain(|(name, _, _)| name != "lib/app/data/whole_zstd.txt");
    let delta = fx.path("missing.nupkg");
    write_zip(&delta, &entries);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("changes 'data/whole_zstd.txt'"), "{err:#}");

    // an entry the manifest does not list
    let mut entries = delta_entries(&base, &v1, &v2, &[]);
    entries.insert(1, ("lib/app/unlisted.txt".into(), b"x".to_vec(), CompressionMethod::Deflated));
    write_zip(&delta, &entries);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("does not list"), "{err:#}");

    // a file carried both whole and as a patch
    let mut entries = delta_entries(&base, &v1, &v2, &[("data/patched.db", Carry::Patch)]);
    entries.insert(
        1,
        ("lib/app/data/patched.db".into(), v2["data/patched.db"].clone(), CompressionMethod::Zstd),
    );
    write_zip(&delta, &entries);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("more than once"), "{err:#}");
    fx.assert_nothing_left();
}

#[test]
fn existing_output_is_rejected_and_left_alone() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    fs::create_dir_all(&fx.output).unwrap();
    fs::write(fx.output.join("keep.txt"), b"mine").unwrap();

    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("already exists"), "{err:#}");
    assert_eq!(fs::read(fx.output.join("keep.txt")).unwrap(), b"mine");
    assert_eq!(read_tree(&fx.output).len(), 1);
    assert!(!partial(&fx.output).exists());
}

#[test]
fn leftover_partial_folder_is_replaced() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, true);
    let leftover = partial(&fx.output);
    fs::create_dir_all(leftover.join("app").join("junk")).unwrap();
    fs::write(leftover.join("app").join("junk").join("old.txt"), b"junk").unwrap();

    commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_staged(&fx.output, &v2, &Files::new());
}

#[test]
fn output_inside_the_installed_folder_is_rejected() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    let inside = fx.old_dir.join("App-2.0.0-full.staged");
    assert!(commands::stage(&fx.old_dir, &[&delta], &inside).is_err());
    assert!(!inside.exists());
    assert!(!partial(&inside).exists());
}

#[test]
fn failure_while_writing_leaves_nothing() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    // same size, different contents: caught only once the copy is hashed
    fs::write(fx.old_dir.join("App.exe"), text_bytes(200 * 1024, 999)).unwrap();

    assert!(commands::stage(&fx.old_dir, &[&delta], &fx.output).is_err());
    fx.assert_nothing_left();
}

#[test]
fn installed_folder_without_a_manifest_still_stages() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, false);
    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_staged(&fx.output, &v2, &Files::new());
    assert_eq!(summary.patched, 1);
}

#[test]
fn unchanged_updater_and_stubs_are_skipped() {
    let fx = Fixture::new();
    let mut v1 = version_1();
    v1.insert("Update.exe".into(), text_bytes(30 * 1024, 51));
    v1.insert("App_ExecutionStub.exe".into(), text_bytes(10 * 1024, 52));
    let v2 = version_2(&v1);

    // an installed folder holds neither, but its manifest lists both
    let mut installed = v1.clone();
    installed.remove("Update.exe");
    installed.remove("App_ExecutionStub.exe");
    write_installed(&fx.old_dir, &installed, false);
    write_installed_manifest(&fx.old_dir, &manifest_bytes(&v1)).unwrap();

    let delta = fx.path("unchanged-updater.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);
    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_eq!(summary.skipped, vec!["App_ExecutionStub.exe".to_string(), "Update.exe".to_string()]);
    assert_eq!(summary.to_root, 0);
    assert_staged(&fx.output, &v2, &Files::new());
}

#[test]
fn carried_updater_and_stubs_go_to_the_root_folder() {
    let fx = Fixture::new();
    let mut v1 = version_1();
    v1.insert("Update.exe".into(), text_bytes(30 * 1024, 51));
    v1.insert("App_ExecutionStub.exe".into(), text_bytes(10 * 1024, 52));
    v1.insert("tools/Tool_ExecutionStub.exe".into(), text_bytes(10 * 1024, 53));
    let mut v2 = version_2(&v1);
    v2.insert("Update.exe".into(), text_bytes(31 * 1024, 54));
    v2.insert("tools/Tool_ExecutionStub.exe".into(), text_bytes(11 * 1024, 55));

    let mut installed = v1.clone();
    installed.retain(|p, _| !is_root_file(p));
    write_installed(&fx.old_dir, &installed, false);
    write_installed_manifest(&fx.old_dir, &manifest_bytes(&v1)).unwrap();

    let delta = fx.path("new-updater.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);
    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_eq!(summary.skipped, vec!["App_ExecutionStub.exe".to_string()]);
    assert_eq!(summary.to_root, 2);
    let root = files(&[
        ("Update.exe", v2["Update.exe"].clone()),
        ("Tool.exe", v2["tools/Tool_ExecutionStub.exe"].clone()),
    ]);
    assert_staged(&fx.output, &v2, &root);
}

#[test]
fn root_files_must_not_collide_or_be_patched() {
    let fx = Fixture::new();
    let v1 = version_1();
    let mut v2 = version_2(&v1);
    v2.insert("App_ExecutionStub.exe".into(), text_bytes(10 * 1024, 71));
    v2.insert("sub/app_ExecutionStub.exe".into(), text_bytes(10 * 1024, 72));
    write_installed(&fx.old_dir, &v1, true);
    let delta = fx.path("collide.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("both go to the install root"), "{err:#}");
    fx.assert_nothing_left();

    let mut v1u = v1.clone();
    v1u.insert("Update.exe".into(), text_bytes(30 * 1024, 73));
    let mut v2u = version_2(&v1u);
    v2u.insert("Update.exe".into(), edited(&v1u["Update.exe"], 74));
    let delta = fx.path("patched-updater.nupkg");
    write_delta(&delta, &manifest_bytes(&v1u), &v1u, &v2u, &[("Update.exe", Carry::Patch)]);
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("only ever carried whole"), "{err:#}");
    fx.assert_nothing_left();
}

#[test]
fn patch_of_a_file_missing_from_the_installed_folder_fails() {
    let fx = Fixture::new();
    let (v1, _, delta) = single_delta(&fx, true);
    fs::remove_file(fx.old_dir.join("data").join("patched.db")).unwrap();
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("data/patched.db"), "{err:#}");
    fx.assert_nothing_left();
    assert!(v1.contains_key("data/patched.db"));
}

#[test]
fn patch_window_covers_base_and_output() {
    assert_eq!(commands::patch_window_log_max(1000, 1000), 27);
    assert_eq!(commands::patch_window_log_max(100 * 1024 * 1024, 1000), 27);
    assert_eq!(commands::patch_window_log_max(367 * 1024 * 1024, 300 * 1024 * 1024), 29);
    assert_eq!(commands::patch_window_log_max(100, 600 * 1024 * 1024), 30);
    #[cfg(target_pointer_width = "64")]
    assert_eq!(commands::patch_window_log_max(8 << 30, 1), 31);
}

/// Patches made by the zstd command line, as the packer makes them, decode the same way.
#[cfg(windows)]
#[test]
fn patch_from_the_zstd_command_line_applies() {
    let zstd_exe = common::find_fixtures()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("vendor")
        .join("zstd.exe");
    assert!(zstd_exe.exists(), "{:?}", zstd_exe);

    let fx = Fixture::new();
    let v1 = version_1();
    let v2 = version_2(&v1);
    write_installed(&fx.old_dir, &v1, true);

    let old = fx.path("old.db");
    let new = fx.path("new.db");
    let patch = fx.path("patch.zst");
    fs::write(&old, &v1["data/patched.db"]).unwrap();
    fs::write(&new, &v2["data/patched.db"]).unwrap();
    let status = std::process::Command::new(&zstd_exe)
        .args(["--patch-from"])
        .arg(&old)
        .arg("-o")
        .arg(&patch)
        .args(["--force", "--single-thread", "-q"])
        .arg(&new)
        .status()
        .unwrap();
    assert!(status.success());

    let mut entries = delta_entries(&manifest_bytes(&v1), &v1, &v2, &[("data/patched.db", Carry::Patch)]);
    let slot = entries.iter_mut().find(|(name, _, _)| name == "patch/data/patched.db").unwrap();
    slot.1 = fs::read(&patch).unwrap();
    let delta = fx.path("cli.nupkg");
    write_zip(&delta, &entries);

    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_staged(&fx.output, &v2, &Files::new());
    assert_eq!(summary.patched, 1);
}

#[test]
fn stage_command_line() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, true);
    let update = PathBuf::from(env!("CARGO_BIN_EXE_update"));
    let log = fx.path("update.log");

    let run = || {
        std::process::Command::new(&update)
            .arg("stage")
            .arg("--old-dir")
            .arg(&fx.old_dir)
            .arg("--delta")
            .arg(&delta)
            .arg("--output-dir")
            .arg(&fx.output)
            .arg("--silent")
            .arg("--log")
            .arg(&log)
            .status()
            .unwrap()
    };
    assert!(run().success());
    assert_staged(&fx.output, &v2, &Files::new());
    assert!(fs::read_to_string(&log).unwrap().contains("1 patched"));

    assert!(!run().success(), "staging over an existing staged folder succeeded");
    assert_staged(&fx.output, &v2, &Files::new());

    let status = std::process::Command::new(&update)
        .arg("stage")
        .arg("--old-dir")
        .arg("current")
        .arg("--delta")
        .arg(&delta)
        .arg("--output-dir")
        .arg(fx.path("relative.staged"))
        .arg("--silent")
        .arg("--log")
        .arg(&log)
        .status()
        .unwrap();
    assert!(!status.success(), "a relative path was accepted");
}

/// Writes `files` as an installed app folder, making each '.__symlink' entry the link it stands for.
#[cfg(unix)]
fn write_installed_with_links(dir: &Path, files: &Files) {
    for (path, data) in files {
        let (path, link) = match path.strip_suffix(".__symlink") {
            Some(p) => (p, true),
            None => (path.as_str(), false),
        };
        let full = dir.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        if link {
            let target = String::from_utf8(data.clone()).unwrap();
            std::os::unix::fs::symlink(target.trim_end_matches('/'), &full).unwrap();
        } else {
            fs::write(full, data).unwrap();
        }
    }
    write_installed_manifest(dir, &manifest_bytes(files)).unwrap();
}

#[cfg(unix)]
#[test]
fn links_are_staged_as_links_and_files_get_mode_755() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let v1 = files(&[
        (VERSION, nuspec("1.0.0")),
        ("Contents/MacOS/App", text_bytes(64 * 1024, 1)),
        ("Contents/MacOS/pkg.version.__symlink", b"../Resources/pkg.version".to_vec()),
        ("Contents/Frameworks/A/lib.dylib", text_bytes(16 * 1024, 2)),
        ("Contents/Frameworks/B/lib.dylib", text_bytes(16 * 1024, 3)),
        ("Contents/Frameworks/Current.__symlink", b"A/".to_vec()),
    ]);
    let mut v2 = v1.clone();
    v2.insert(VERSION.into(), nuspec("2.0.0"));
    v2.insert("Contents/MacOS/App".into(), text_bytes(64 * 1024, 11));
    v2.insert("Contents/Frameworks/Current.__symlink".into(), b"B/".to_vec());
    v2.insert("Contents/MacOS/New.__symlink".into(), b"App".to_vec());
    write_installed_with_links(&fx.old_dir, &v1);
    let delta = fx.path("App-2.0.0-delta.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);

    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_eq!(summary.files, v2.len());

    let app = fx.output.join("app");
    let link = |p: &str| fs::read_link(app.join(p)).unwrap().to_string_lossy().into_owned();
    assert_eq!(link("Contents/MacOS/pkg.version"), "../Resources/pkg.version", "unchanged link");
    assert_eq!(link("Contents/Frameworks/Current"), "B", "changed folder link");
    assert_eq!(link("Contents/MacOS/New"), "App", "new link");
    assert_eq!(fs::read(app.join("Contents/MacOS/pkg.version")).unwrap(), v2[VERSION], "the link resolves");
    assert!(!app.join("Contents/MacOS/pkg.version.__symlink").exists());

    for (path, data) in v2.iter().filter(|(p, _)| !p.ends_with(".__symlink")) {
        let full = app.join(path);
        assert_eq!(&fs::read(&full).unwrap(), data, "contents of {path}");
        assert_eq!(fs::metadata(&full).unwrap().permissions().mode() & 0o777, 0o755, "mode of {path}");
    }
    assert_eq!(read_installed_manifest(&app).unwrap(), Some(manifest_bytes(&v2)));
}

#[cfg(unix)]
#[test]
fn a_changed_installed_link_fails_before_any_work() {
    let fx = Fixture::new();
    let v1 = files(&[(VERSION, nuspec("1.0.0")), ("a.txt", text_bytes(1024, 1)), ("l.__symlink", b"a.txt".to_vec())]);
    let mut v2 = v1.clone();
    v2.insert(VERSION.into(), nuspec("2.0.0"));
    write_installed_with_links(&fx.old_dir, &v1);
    fs::remove_file(fx.old_dir.join("l")).unwrap();
    std::os::unix::fs::symlink("elsewhere.txt", fx.old_dir.join("l")).unwrap();
    let delta = fx.path("App-2.0.0-delta.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);

    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("Installed link 'l'"), "{err:#}");
    fx.assert_nothing_left();
}
