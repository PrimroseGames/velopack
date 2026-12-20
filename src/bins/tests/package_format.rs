//! Packages mix Deflate (metadata), zstd (payload) and Stored (incompressible or empty) entries.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

use tempfile::tempdir;
use velopack_bins::shared::fastzip;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

const NUSPEC: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>FormatApp</id>
<title>Format App</title>
<description>Format App</description>
<authors>test</authors>
<version>1.2.3</version>
<channel>win</channel>
<mainExe>FormatApp.exe</mainExe>
<os>win</os>
<rid>win-x64</rid>
<machineArchitecture>x64</machineArchitecture>
</metadata>
</package>"#;

const UNICODE_NAME: &str = "lib/app/ünïcødé dir/日本語 файл.txt";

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
    const WORDS: [&str; 12] = [
        "shader", "mesh", "texture", "vertex", "pixel", "bone", "clip", "frame", "light", "probe", "voxel", "chunk",
    ];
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

/// Package contents keyed by entry name, with the method the format gives each.
fn package_contents(large_mb: usize) -> BTreeMap<String, (Vec<u8>, CompressionMethod)> {
    let mut entries = BTreeMap::new();
    let mut add = |name: &str, data: Vec<u8>, method: CompressionMethod| {
        entries.insert(name.to_string(), (data, method));
    };
    add(
        "[Content_Types].xml",
        b"<?xml version=\"1.0\"?><Types/>".to_vec(),
        CompressionMethod::Deflated,
    );
    add(
        "_rels/.rels",
        b"<?xml version=\"1.0\"?><Relationships/>".to_vec(),
        CompressionMethod::Deflated,
    );
    add("FormatApp.nuspec", NUSPEC.as_bytes().to_vec(), CompressionMethod::Deflated);
    add("lib/app/Squirrel.exe", text_bytes(300 * 1024, 1), CompressionMethod::Deflated);
    add("lib/app/sq.version", NUSPEC.as_bytes().to_vec(), CompressionMethod::Deflated);
    add("lib/app/FormatApp.exe", text_bytes(200 * 1024, 2), CompressionMethod::Zstd);
    add(
        "lib/app/content/large.bin",
        text_bytes(large_mb * 1024 * 1024, 3),
        CompressionMethod::Zstd,
    );
    add("lib/app/content/noise.bin", random_bytes(512 * 1024, 4), CompressionMethod::Stored);
    add("lib/app/empty.txt", Vec::new(), CompressionMethod::Stored);
    add("lib/app/a/b/c/nested.txt", text_bytes(40 * 1024, 5), CompressionMethod::Zstd);
    add(UNICODE_NAME, text_bytes(10 * 1024, 6), CompressionMethod::Zstd);
    entries
}

fn write_package(path: &Path, entries: &BTreeMap<String, (Vec<u8>, CompressionMethod)>) {
    let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
    for (name, (data, method)) in entries {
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

fn write_tree(root: &Path, entries: &BTreeMap<String, (Vec<u8>, CompressionMethod)>) {
    for (name, (data, _)) in entries {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
}

fn assert_tree_matches(root: &Path, entries: &BTreeMap<String, (Vec<u8>, CompressionMethod)>) {
    let on_disk = fastzip::enumerate_files_relative(root);
    assert_eq!(on_disk.len(), entries.len(), "extracted file count");
    for (name, (data, _)) in entries {
        let actual = fs::read(root.join(name)).unwrap_or_else(|e| panic!("reading {name}: {e}"));
        assert!(actual == *data, "contents of {name} differ ({} vs {} bytes)", actual.len(), data.len());
    }
}

/// Reads the local header's flags, CRC-32 and 32-bit sizes for an entry.
fn local_header(file: &mut fs::File, header_start: u64) -> (u16, u16, u32, u32, u32) {
    let mut header = [0u8; 30];
    file.seek(SeekFrom::Start(header_start)).unwrap();
    file.read_exact(&mut header).unwrap();
    assert_eq!(&header[0..4], b"PK\x03\x04");
    let u16_at = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
    (u16_at(6), u16_at(8), u32_at(14), u32_at(18), u32_at(22))
}

#[test]
fn test_fastzip_extracts_mixed_methods() {
    let tmp = tempdir().unwrap();
    let entries = package_contents(4);
    let pkg = tmp.path().join("FormatApp-1.2.3-full.nupkg");
    write_package(&pkg, &entries);

    let archive = ZipArchive::new(fs::File::open(&pkg).unwrap()).unwrap();
    for (name, (_, method)) in &entries {
        let index = archive.index_for_name(name).unwrap();
        assert_eq!(archive.by_index_data(index).unwrap().compression(), *method, "{name}");
    }
    drop(archive);

    let out = tmp.path().join("out");
    fastzip::extract_to_directory(&pkg, &out, None).unwrap();
    assert_tree_matches(&out, &entries);
}

#[test]
fn test_bundle_reads_mixed_methods() {
    let tmp = tempdir().unwrap();
    let entries = package_contents(4);
    let pkg = tmp.path().join("FormatApp-1.2.3-full.nupkg");
    write_package(&pkg, &entries);

    let mut bundle = velopack::bundle::load_bundle_from_file(&pkg).unwrap();
    let manifest = bundle.read_manifest().unwrap();
    assert_eq!(manifest.id, "FormatApp");
    assert_eq!(manifest.version, semver::Version::new(1, 2, 3));

    let (compressed, uncompressed) = bundle.calculate_size();
    let expected_uncompressed: u64 = entries.values().map(|(data, _)| data.len() as u64).sum();
    assert_eq!(uncompressed, expected_uncompressed);
    assert!(compressed < uncompressed / 2, "compressed {compressed} of {uncompressed}");

    let mut names = bundle.get_file_names().unwrap();
    names.sort();
    assert_eq!(names, entries.keys().cloned().collect::<Vec<_>>());

    let updater = tmp.path().join("Update.exe");
    bundle
        .extract_zip_predicate_to_path(|name| name.ends_with("Squirrel.exe"), &updater)
        .unwrap();
    assert!(fs::read(&updater).unwrap() == entries["lib/app/Squirrel.exe"].0);

    let large_index = bundle.find_zip_file(|name| name == "lib/app/content/large.bin").unwrap();
    let large = tmp.path().join("large.bin");
    bundle.extract_zip_idx_to_path(large_index, &large).unwrap();
    assert!(fs::read(&large).unwrap() == entries["lib/app/content/large.bin"].0);

    #[cfg(not(target_os = "linux"))]
    {
        let current = tmp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        bundle.extract_lib_contents_to_path(&current, |_| {}).unwrap();
        let expected: BTreeMap<String, (Vec<u8>, CompressionMethod)> = entries
            .iter()
            .filter(|(name, _)| name.starts_with("lib/app/") && *name != "lib/app/Squirrel.exe")
            .map(|(name, value)| (name["lib/app/".len()..].to_string(), value.clone()))
            .collect();
        assert_tree_matches(&current, &expected);
    }
}

#[test]
fn test_compress_directory_round_trip() {
    let tmp = tempdir().unwrap();
    // large entries go past the in-memory limit, so both the in-memory and the spilled paths run
    let mut entries = package_contents(20);
    entries.insert(
        "lib/app/content/large_noise.bin".to_string(),
        (random_bytes(17 * 1024 * 1024, 7), CompressionMethod::Stored),
    );
    entries.insert(
        "lib/app/content/many/small_noise.bin".to_string(),
        (random_bytes(1000, 8), CompressionMethod::Stored),
    );

    let src = tmp.path().join("src");
    write_tree(&src, &entries);

    let pkg = tmp.path().join("FormatApp-1.2.3-full.nupkg");
    fastzip::compress_directory(&src, &pkg).unwrap();
    assert!(
        !tmp.path().join("FormatApp-1.2.3-full.nupkg.parts").exists(),
        "spill directory was left behind"
    );

    let mut raw = fs::File::open(&pkg).unwrap();
    let archive = ZipArchive::new(fs::File::open(&pkg).unwrap()).unwrap();
    assert_eq!(archive.len(), entries.len());
    for (name, (data, method)) in &entries {
        let index = archive.index_for_name(name).unwrap_or_else(|| panic!("{name} missing from package"));
        let entry = archive.by_index_data(index).unwrap();
        assert_eq!(entry.compression(), *method, "{name}");
        assert_eq!(entry.size(), data.len() as u64, "{name}");

        let (flags, local_method, crc, compressed, size) = local_header(&mut raw, entry.header_start());
        assert_eq!(flags & 0x0008, 0, "{name} uses a data descriptor");
        let expected_method_id = match method {
            CompressionMethod::Stored => 0,
            CompressionMethod::Deflated => 8,
            CompressionMethod::Zstd => 93,
            other => panic!("unexpected method {other:?}"),
        };
        assert_eq!(local_method, expected_method_id, "{name}");
        assert_eq!(crc, entry.crc32(), "{name}");
        assert_eq!(compressed as u64, entry.compressed_size(), "{name}");
        assert_eq!(size as u64, entry.size(), "{name}");
        if !name.is_ascii() {
            assert_ne!(flags & 0x0800, 0, "{name} is not flagged UTF-8");
        }
    }
    drop(archive);

    let out = tmp.path().join("out");
    fastzip::extract_to_directory(&pkg, &out, None).unwrap();
    assert_tree_matches(&out, &entries);

    let mut bundle = velopack::bundle::load_bundle_from_file(&pkg).unwrap();
    assert_eq!(bundle.read_manifest().unwrap().id, "FormatApp");
}

#[test]
fn test_deflate_entry_and_store_rules() {
    assert!(fastzip::is_deflate_entry("FormatApp.nuspec"));
    assert!(fastzip::is_deflate_entry("[Content_Types].xml"));
    assert!(fastzip::is_deflate_entry("package/services/metadata/core-properties/abc.psmdcp"));
    assert!(fastzip::is_deflate_entry("lib/app/Squirrel.exe"));
    assert!(fastzip::is_deflate_entry("lib/app/sq.version"));
    assert!(!fastzip::is_deflate_entry("lib/app/FormatApp.exe"));
    assert!(!fastzip::is_deflate_entry("lib/app/sub/Squirrel.exe"));
    assert!(!fastzip::is_deflate_entry("lib/app/sub/sq.version"));
    assert!(fastzip::is_deflate_entry("lib/app/sq.manifest"));
    assert!(fastzip::is_deflate_entry("lib/app/sq.delta"));
    assert!(!fastzip::is_deflate_entry("lib/app/sub/sq.manifest"));
    assert!(!fastzip::is_deflate_entry("patch/App.exe"));
    assert!(!fastzip::is_deflate_entry("patch/sub/data.db"));
    assert!(fastzip::is_patch_entry("patch/sub/data.db"));
    assert!(!fastzip::is_patch_entry("lib/app/patch/data.db"));

    assert!(fastzip::is_worth_compressing(97, 100));
    assert!(!fastzip::is_worth_compressing(98, 100));
    assert!(!fastzip::is_worth_compressing(0, 0));
    assert!(fastzip::is_worth_compressing(u64::MAX / 2, u64::MAX));
}
