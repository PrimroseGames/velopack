//! Packages mix Deflate (metadata), zstd (payload) and Stored (incompressible or empty) entries.

use std::{collections::BTreeMap, fs, io::Write, path::Path};

use tempfile::tempdir;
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
    add("lib/app/AutoUpdate.exe", text_bytes(20 * 1024, 4), CompressionMethod::Zstd);
    add("lib/app/Update.exe", text_bytes(300 * 1024, 1), CompressionMethod::Deflated);
    add("lib/app/pkg.version", NUSPEC.as_bytes().to_vec(), CompressionMethod::Deflated);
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

#[cfg(not(target_os = "linux"))]
fn assert_tree_matches(root: &Path, entries: &BTreeMap<String, (Vec<u8>, CompressionMethod)>) {
    let on_disk = walkdir::WalkDir::new(root)
        .into_iter()
        .filter(|e| e.as_ref().unwrap().file_type().is_file())
        .count();
    assert_eq!(on_disk, entries.len(), "extracted file count");
    for (name, (data, _)) in entries {
        let actual = fs::read(root.join(name)).unwrap_or_else(|e| panic!("reading {name}: {e}"));
        assert!(actual == *data, "contents of {name} differ ({} vs {} bytes)", actual.len(), data.len());
    }
}

#[test]
fn test_bundle_reads_mixed_methods() {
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
        .extract_zip_predicate_to_path(|name| name == velopack::file_manifest::UPDATER_ENTRY_NAME, &updater)
        .unwrap();
    assert!(fs::read(&updater).unwrap() == entries["lib/app/Update.exe"].0);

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
            .filter(|(name, _)| name.starts_with("lib/app/") && *name != "lib/app/Update.exe")
            .map(|(name, value)| (name["lib/app/".len()..].to_string(), value.clone()))
            .collect();
        assert_tree_matches(&current, &expected);
    }
}
