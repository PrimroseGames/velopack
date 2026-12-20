//! Building a new version's app folder from an installed folder and delta packages.

mod common;

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use tempfile::{tempdir, TempDir};
use velopack::file_manifest::Sha256Hash;
use velopack_bins::{commands, shared::fastzip};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

type Files = BTreeMap<String, Vec<u8>>;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = XorShift(seed);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        out.extend_from_slice(&rng.next().to_le_bytes());
    }
    out.truncate(len);
    out
}

fn text_bytes(len: usize, seed: u64) -> Vec<u8> {
    const WORDS: [&str; 8] = ["shader", "mesh", "texture", "vertex", "bone", "clip", "probe", "chunk"];
    let mut rng = XorShift(seed);
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        out.extend_from_slice(WORDS[(rng.next() % WORDS.len() as u64) as usize].as_bytes());
        out.push(if rng.next() % 9 == 0 {
            b'\n'
        } else {
            b' '
        });
    }
    out.truncate(len);
    out
}

/// A copy of `data` with a few spans rewritten and some bytes inserted, so a patch against it is small.
fn edited(data: &[u8], seed: u64) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut rng = XorShift(seed);
    for _ in 0..4 {
        let at = (rng.next() as usize) % out.len().max(1);
        let span = random_bytes(64, rng.next());
        let end = (at + span.len()).min(out.len());
        out.splice(at..end, span);
    }
    let at = out.len() / 2;
    out.splice(at..at, text_bytes(1000, seed + 1));
    out
}

fn sha(bytes: &[u8]) -> String {
    Sha256Hash::of(bytes).to_string()
}

fn manifest_bytes(files: &Files) -> Vec<u8> {
    let mut text = String::from("sqmanifest 1\n");
    for (path, data) in files {
        text.push_str(&format!("{}\t{}\t{}\n", sha(data), data.len(), path));
    }
    text.into_bytes()
}

fn delta_header(base_manifest: &[u8]) -> Vec<u8> {
    format!("sqdelta 1\nbase\t{}\n", sha(base_manifest)).into_bytes()
}

fn highbit(v: u64) -> u32 {
    64 - v.leading_zeros()
}

/// A zstd patch of `old` into `new`, the way `zstd --patch-from` makes one: `old` as a referenced prefix.
fn make_patch(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::with_ref_prefix(Vec::new(), 19, old).unwrap();
    encoder.long_distance_matching(true).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.set_pledged_src_size(Some(new.len() as u64)).unwrap();
    encoder.window_log(highbit((old.len() + new.len()) as u64).max(10) + 1).unwrap();
    encoder.write_all(new).unwrap();
    encoder.finish().unwrap()
}

#[derive(Clone, Copy)]
enum Carry {
    Whole(CompressionMethod),
    Patch,
}

type Entries = Vec<(String, Vec<u8>, CompressionMethod)>;

/// The entries of a delta from `base` to `new`, per the format: changed and new files whole as zstd unless `carry`
/// says otherwise, nothing for unchanged or removed files, the manifest last.
fn delta_entries(base_manifest: &[u8], base: &Files, new: &Files, carry: &[(&str, Carry)]) -> Entries {
    let mut entries: Entries = vec![
        ("App.nuspec".into(), b"<package/>".to_vec(), CompressionMethod::Deflated),
        ("lib/app/sq.delta".into(), delta_header(base_manifest), CompressionMethod::Deflated),
    ];
    let overrides: BTreeMap<&str, Carry> = carry.iter().copied().collect();
    for (path, data) in new {
        let mode = match overrides.get(path.as_str()) {
            Some(mode) => *mode,
            None if base.get(path) == Some(data) => continue,
            None if path == "sq.version" || path == "Squirrel.exe" => Carry::Whole(CompressionMethod::Deflated),
            None => Carry::Whole(CompressionMethod::Zstd),
        };
        match mode {
            Carry::Whole(method) => entries.push((format!("lib/app/{path}"), data.clone(), method)),
            Carry::Patch => entries.push((format!("patch/{path}"), make_patch(&base[path], data), CompressionMethod::Stored)),
        }
    }
    entries.push(("lib/app/sq.manifest".into(), manifest_bytes(new), CompressionMethod::Deflated));
    entries
}

fn write_zip(path: &Path, entries: &Entries) {
    let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
    for (name, data, method) in entries {
        let level = if *method == CompressionMethod::Zstd {
            Some(3)
        } else {
            None
        };
        let options = SimpleFileOptions::default().compression_method(*method).compression_level(level);
        zip.start_file(name.as_str(), options).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn write_delta(path: &Path, base_manifest: &[u8], base: &Files, new: &Files, carry: &[(&str, Carry)]) {
    write_zip(path, &delta_entries(base_manifest, base, new, carry));
}

fn write_installed(dir: &Path, files: &Files, with_manifest: bool) {
    for (path, data) in files {
        let full = dir.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, data).unwrap();
    }
    if with_manifest {
        fs::write(dir.join("sq.manifest"), manifest_bytes(files)).unwrap();
    }
}

fn read_tree(dir: &Path) -> Files {
    fastzip::enumerate_files_relative(dir)
        .into_iter()
        .map(|rel| {
            let data = fs::read(dir.join(&rel)).unwrap();
            (rel.to_string_lossy().replace('\\', "/"), data)
        })
        .collect()
}

fn assert_staged(output: &Path, expected: &Files) {
    let mut want = expected.clone();
    want.insert("sq.manifest".into(), manifest_bytes(expected));
    let got = read_tree(output);
    assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "staged file list");
    for (path, data) in &want {
        assert!(got[path] == *data, "contents of {path} differ");
    }
}

fn files(list: &[(&str, Vec<u8>)]) -> Files {
    list.iter().map(|(p, d)| (p.to_string(), d.clone())).collect()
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
        let output = tmp.path().join("staged");
        fs::create_dir_all(&old_dir).unwrap();
        Self { tmp, old_dir, output }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }
}

fn version_1() -> Files {
    files(&[
        ("sq.version", b"<version>1.0.0</version>".to_vec()),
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
    v2.insert("sq.version".into(), b"<version>2.0.0</version>".to_vec());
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
    assert_eq!(method("lib/app/sq.version"), CompressionMethod::Deflated);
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
    assert_staged(&fx.output, &v2);
    assert_eq!(summary.files, v2.len());
    assert_eq!(summary.copied, 3, "App.exe, empty.txt, data/unchanged.bin");
    assert_eq!(summary.extracted, 4, "sq.version, whole_zstd, whole_stored, added");
    assert_eq!(summary.patched, 1);
    assert!(summary.skipped.is_empty());
    assert_eq!(summary.bytes_written, v2.values().map(|d| d.len() as u64).sum::<u64>());
    assert_eq!(read_tree(&fx.old_dir), installed_before, "the installed folder changed");
}

#[test]
fn chain_of_deltas_resolves_each_file_through_the_chain() {
    let fx = Fixture::new();
    let v1 = files(&[
        ("sq.version", b"1".to_vec()),
        ("a/patch_patch.db", text_bytes(256 * 1024, 21)),
        ("b/whole_then_patch.db", text_bytes(128 * 1024, 22)),
        ("c/patch_then_keep.db", text_bytes(128 * 1024, 23)),
        ("d/removed_later.txt", text_bytes(8 * 1024, 24)),
        ("f/unchanged.bin", random_bytes(64 * 1024, 25)),
        ("g/whole_then_keep.txt", text_bytes(16 * 1024, 26)),
    ]);
    let mut v2 = v1.clone();
    v2.insert("sq.version".into(), b"2".to_vec());
    v2.insert("a/patch_patch.db".into(), edited(&v1["a/patch_patch.db"], 31));
    v2.insert("b/whole_then_patch.db".into(), text_bytes(130 * 1024, 32));
    v2.insert("c/patch_then_keep.db".into(), edited(&v1["c/patch_then_keep.db"], 33));
    v2.insert("g/whole_then_keep.txt".into(), text_bytes(17 * 1024, 34));
    let mut v3 = v2.clone();
    v3.insert("sq.version".into(), b"3".to_vec());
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
    assert_staged(&fx.output, &v3);
    assert_eq!(
        summary.patched, 3,
        "a (patch on patch), b (patch on whole), c (patch from the first delta)"
    );
    assert_eq!(summary.extracted, 3, "sq.version, e, g");
    assert_eq!(summary.copied, 1, "f");
    assert!(!fx.output.join(".sqstage").exists());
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
    assert!(!fx.output.exists());

    // a second delta that does not follow the first
    let good = fx.path("good.nupkg");
    write_delta(&good, &manifest_bytes(&v1), &v1, &v2, &[]);
    let mut v3 = v2.clone();
    v3.insert("sq.version".into(), b"3".to_vec());
    let unlinked = fx.path("unlinked.nupkg");
    write_delta(&unlinked, &manifest_bytes(&v1), &v2, &v3, &[]);
    let err = commands::stage(&fx.old_dir, &[&good, &unlinked], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("does not follow"), "{err:#}");
    assert!(!fx.output.exists());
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
        assert!(!fx.output.exists(), "partial output left behind");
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
        assert!(!fx.output.exists());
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
    assert!(!fx.output.exists());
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
        assert!(!fx.output.exists(), "{name}: {msg}");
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
    assert!(!fx.output.exists());
}

#[test]
fn non_empty_output_is_rejected_and_left_alone() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    fs::create_dir_all(&fx.output).unwrap();
    fs::write(fx.output.join("keep.txt"), b"mine").unwrap();

    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("not empty"), "{err:#}");
    assert_eq!(fs::read(fx.output.join("keep.txt")).unwrap(), b"mine");
    assert_eq!(read_tree(&fx.output).len(), 1);
}

#[test]
fn output_inside_the_installed_folder_is_rejected() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    let inside = fx.old_dir.join("staged");
    assert!(commands::stage(&fx.old_dir, &[&delta], &inside).is_err());
    assert!(!inside.exists());
}

#[test]
fn failure_into_an_existing_empty_output_leaves_it_empty() {
    let fx = Fixture::new();
    let (_, _, delta) = single_delta(&fx, true);
    fs::write(fx.old_dir.join("App.exe"), text_bytes(200 * 1024, 999)).unwrap();
    fs::create_dir_all(&fx.output).unwrap();

    assert!(commands::stage(&fx.old_dir, &[&delta], &fx.output).is_err());
    assert!(fx.output.is_dir());
    assert_eq!(fs::read_dir(&fx.output).unwrap().count(), 0);
}

#[test]
fn installed_folder_without_a_manifest_still_stages() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, false);
    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_staged(&fx.output, &v2);
    assert_eq!(summary.patched, 1);
}

#[test]
fn updater_and_stubs_absent_from_the_installed_folder_are_skipped() {
    let fx = Fixture::new();
    let mut v1 = version_1();
    v1.insert("Squirrel.exe".into(), text_bytes(30 * 1024, 51));
    v1.insert("App_ExecutionStub.exe".into(), text_bytes(10 * 1024, 52));
    let v2 = version_2(&v1);

    // an installed folder holds neither, but its manifest lists both
    let mut installed = v1.clone();
    installed.remove("Squirrel.exe");
    installed.remove("App_ExecutionStub.exe");
    write_installed(&fx.old_dir, &installed, false);
    fs::write(fx.old_dir.join("sq.manifest"), manifest_bytes(&v1)).unwrap();

    let delta = fx.path("unchanged-updater.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2, &[]);
    let summary = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap();
    assert_eq!(summary.skipped, vec!["App_ExecutionStub.exe".to_string(), "Squirrel.exe".to_string()]);
    let mut expected = v2.clone();
    expected.remove("Squirrel.exe");
    expected.remove("App_ExecutionStub.exe");
    let mut want = expected.clone();
    want.insert("sq.manifest".into(), manifest_bytes(&v2));
    assert_eq!(read_tree(&fx.output), want);

    // a changed updater is carried whole and written
    let mut v2b = v2.clone();
    v2b.insert("Squirrel.exe".into(), text_bytes(31 * 1024, 53));
    let delta = fx.path("new-updater.nupkg");
    write_delta(&delta, &manifest_bytes(&v1), &v1, &v2b, &[]);
    let out = fx.path("staged2");
    let summary = commands::stage(&fx.old_dir, &[&delta], &out).unwrap();
    assert_eq!(summary.skipped, vec!["App_ExecutionStub.exe".to_string()]);
    assert!(fs::read(out.join("Squirrel.exe")).unwrap() == v2b["Squirrel.exe"]);
}

#[test]
fn patch_of_a_file_missing_from_the_installed_folder_fails() {
    let fx = Fixture::new();
    let (v1, _, delta) = single_delta(&fx, true);
    fs::remove_file(fx.old_dir.join("data").join("patched.db")).unwrap();
    let err = commands::stage(&fx.old_dir, &[&delta], &fx.output).unwrap_err();
    assert!(format!("{err:#}").contains("data/patched.db"), "{err:#}");
    assert!(!fx.output.exists());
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
    assert_staged(&fx.output, &v2);
    assert_eq!(summary.patched, 1);
}

#[test]
fn stage_command_line() {
    let fx = Fixture::new();
    let (_, v2, delta) = single_delta(&fx, true);
    let update = PathBuf::from(env!("CARGO_BIN_EXE_update"));
    let log = fx.path("update.log");

    let status = std::process::Command::new(&update)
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
        .unwrap();
    assert!(status.success());
    assert_staged(&fx.output, &v2);
    assert!(fs::read_to_string(&log).unwrap().contains("1 patched"));

    let status = std::process::Command::new(&update)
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
        .unwrap();
    assert!(!status.success(), "staging into a non-empty folder succeeded");
}
